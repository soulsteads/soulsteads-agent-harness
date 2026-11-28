"""Exercise installed GetTask waits against a counted loopback peer."""

import argparse
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import subprocess
from threading import Event, Thread
from time import monotonic

from independent_a2a import TOKEN, WAIT, write_json
from scripted_provider import ScriptedRequestHandler

TASK = "known-review-task"
WORKING = "TASK_STATE_WORKING"
COMPLETED = "TASK_STATE_COMPLETED"
TERMINAL = {"failed": "TASK_STATE_FAILED", "canceled": "TASK_STATE_CANCELED",
            "rejected": "TASK_STATE_REJECTED"}
CASES = ("default", "completed", *TERMINAL, "expiry", "late", "silent", "error", "zero", "over")


class TaskPeer(ScriptedRequestHandler):
    def do_POST(self):
        peer = self.server
        held = False
        try:
            size = int(self.headers["Content-Length"])
            assert 0 < size < 8192
            request = json.loads(self.rfile.read(size))
            index = len(peer.requests)
            peer.requests.append(request)
            peer.times.append(monotonic())
            assert self.path == "/a2a" and self.headers["A2A-Version"] == "1.0"
            assert self.headers["Authorization"] == "Bearer " + TOKEN
            assert request["jsonrpc"] == "2.0" and request["method"] == "GetTask"
            assert request["params"] == {"id": TASK, "historyLength": 0}

            state, task_id = WORKING, TASK
            if peer.case == "completed":
                state = ("TASK_STATE_SUBMITTED", WORKING, COMPLETED)[index]
            elif peer.case in TERMINAL:
                state = TERMINAL[peer.case]
            elif peer.case == "expiry":
                state = "TASK_STATE_SUBMITTED" if index == 0 else "TASK_STATE_INPUT_REQUIRED"
            elif peer.case == "error" and index == 1:
                task_id = "different-task"
            elif peer.case == "silent" or (peer.case == "late" and index == 1):
                held = True
                state = COMPLETED

            task = {"id": task_id, "contextId": "fixture-review", "status": {"state": state}}
            if state == COMPLETED:
                task["artifacts"] = [{"artifactId": "review-result", "parts": [{"text": "Review finished."}]}]
            elif state == "TASK_STATE_INPUT_REQUIRED":
                task["status"]["message"] = {
                    "messageId": "input-note", "contextId": "fixture-review", "taskId": TASK,
                    "role": "ROLE_AGENT", "parts": [{"text": "Awaiting evidence."}],
                }
            raw = json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": task}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            if held:
                self.wfile.write(raw[:1])
                self.wfile.flush()
                peer.held.set()
                assert peer.release.wait(WAIT), "fixture never released the held response body"
                raw = raw[1:]
            self.wfile.write(raw)
        except (BrokenPipeError, ConnectionResetError) as error:
            if not held:
                peer.errors.append(repr(error))
        except Exception as error:
            peer.errors.append(repr(error))


def exercise(binary, root, case):
    with HTTPServer(("127.0.0.1", 0), TaskPeer) as peer:
        peer.case, peer.requests, peer.times, peer.errors = case, [], [], []
        peer.held, peer.release = Event(), Event()
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            cfg, home = root / "agent.toml", root / "unused-home"
            cfg.write_text(f"""
[agent]
id = "operator"
[a2a_peers.reviewer]
address = "127.0.0.1:{peer.server_port}"
token_env = "FIXTURE_WAIT_TOKEN"
""")
            wait = {"expiry": 2, "late": 1, "silent": 1, "zero": 0, "over": 61}.get(case, 3)
            args = [] if case == "default" else ["--wait", str(wait)]
            env = {"PATH": os.defpath, "HOME": str(root), "FIXTURE_WAIT_TOKEN": TOKEN}
            started = monotonic()
            out = subprocess.run([binary, "--config", cfg, "--home", home, "a2a", "get-task",
                                  "reviewer", TASK, *args], env=env, stdin=subprocess.DEVNULL,
                                 capture_output=True, timeout=5)
            elapsed = monotonic() - started
            (root / "stdout.jsonl").write_bytes(out.stdout)
            (root / "stderr.jsonl").write_bytes(out.stderr)
            expected_exit = (5 if case in ("expiry", "late", "silent")
                             else 2 if case in ("error", "zero", "over") else 0)
            assert out.returncode == expected_exit, (case, out.returncode, out.stdout, out.stderr)
            assert not home.exists() and TOKEN.encode() not in out.stdout + out.stderr
            snapshot = json.loads(out.stdout) if out.stdout else None
            states = {"expiry": "TASK_STATE_INPUT_REQUIRED", **TERMINAL}
            expected = {"state": states.get(case, WORKING)}
            if case == "completed":
                expected = {"state": COMPLETED, "untrusted_peer_text": "Review finished."}
            elif case == "expiry":
                expected["untrusted_peer_text"] = "Awaiting evidence."
            elif case in ("silent", "error", "zero", "over"):
                expected = None
            assert snapshot == expected

            if expected_exit:
                diagnostic = json.loads(out.stderr)
                code = "a2a_wait_expired" if expected_exit == 5 else "a2a_readback_failed"
                assert diagnostic["code"] == code, diagnostic
                if case == "error":
                    assert "task ID did not match" in diagnostic["message"]
                elif case in ("zero", "over"):
                    assert "--wait must be between 1 and 60 seconds" in diagnostic["message"]
            else:
                assert not out.stderr
            count = len(peer.requests)
            expected_counts = {"completed": 3, "late": 2, "error": 2, "zero": 0, "over": 0}
            if case == "expiry":
                assert 2 <= count <= 4
            else:
                assert count == expected_counts.get(case, 1)
            assert len({r["id"] for r in peer.requests}) == count
            gaps = [b - a for a, b in zip(peer.times, peer.times[1:])]
            assert all(gap >= 0.45 for gap in gaps), gaps
            assert peer.held.is_set() == (case in ("late", "silent"))
            if expected_exit == 5:
                assert wait <= elapsed < wait + 1.5, (case, elapsed)
            return {"exit": out.returncode, "state": None if snapshot is None else snapshot["state"],
                    "requests": count, "elapsed": elapsed, "gaps": gaps,
                    "held": peer.held.is_set()}
        finally:
            peer.release.set()
            peer.shutdown()
            thread.join(timeout=WAIT)
            assert not thread.is_alive()
            write_json(root / "wire.json", peer.requests)
            write_json(root / "wire-errors.json", peer.errors)
            assert not peer.errors, peer.errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--case", choices=CASES)
    args = parser.parse_args()
    os.umask(0o077)
    binary, root = args.binary.resolve(strict=True), args.output.resolve()
    root.mkdir(mode=0o700)
    outcomes = {}
    for case in (args.case,) if args.case else CASES:
        path = root / case
        path.mkdir()
        outcomes[case] = exercise(binary, path, case)
    result = {"verified": True, "cases": outcomes, "loopback_model_requests": 0,
              "upstream_requests": 0, "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    write_json(root / "RESULT.json", result)
    print(json.dumps(result))


if __name__ == "__main__":
    main()
