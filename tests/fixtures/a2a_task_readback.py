"""Qualify installed operator GetTask against an independent installed agent."""

import argparse
from hashlib import sha256
from http.client import HTTPConnection
from http.server import HTTPServer
import json
import os
from pathlib import Path
import subprocess
from threading import Thread
from uuid import uuid4

from acp_approval_recovery import reap
from independent_a2a import (
    BRIEF, REVIEW, SOURCE, TOKEN, WAIT, WRONG_TOKEN, config, load_lines,
    model, start_receiver, wait_for, write_json,
)
from scripted_provider import ScriptedRequestHandler


class Recorder(ScriptedRequestHandler):
    """Record request counts and forward to the installed peer."""

    def do_POST(self):
        peer = self.server
        try:
            size = int(self.headers["Content-Length"])
            assert 0 < size < 8192
            body = self.rfile.read(size)
            request = json.loads(body)
            authorization = self.headers["Authorization"]
            assert self.path == "/a2a" and self.headers["A2A-Version"] == "1.0"
            assert request["jsonrpc"] == "2.0"
            assert authorization in ("Bearer " + TOKEN, "Bearer " + WRONG_TOKEN)
            peer.requests.append(request)
            if request["method"] == "GetTask":
                assert set(request["params"]) == {"id", "historyLength"}
                assert request["params"]["historyLength"] == 0
            else:
                assert request["method"] == "SendMessage" and len(peer.requests) == 1
            conn = HTTPConnection(peer.address, timeout=WAIT)
            try:
                conn.request("POST", "/a2a", body, {
                    "Authorization": authorization, "A2A-Version": "1.0",
                    "Content-Type": "application/json",
                })
                reply = conn.getresponse()
                status, data = reply.status, json.loads(reply.read(65536))
            finally:
                conn.close()
            if peer.fault:
                assert status == 200 and request["method"] == "GetTask"
                if peer.fault == "wrong-task":
                    data["result"]["id"] = "different-valid-task"
                elif peer.fault == "wrong-rpc":
                    data["id"] = "unrelated-request"
                else:
                    text = {"echo": TOKEN, "large-text": "x" * 5000,
                            "large-body": "x" * 17000}[peer.fault]
                    data["result"]["artifacts"][0]["parts"][0]["text"] = text
            raw = json.dumps(data).encode()
        except Exception as error:
            peer.errors.append(repr(error))
            status, raw = 500, b"{}"
        self.send_response(status)
        if status == 401:
            self.send_header("WWW-Authenticate", "Bearer")
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def exercise(binary, root):
    env = {"HOME": str(root), "PATH": os.defpath}
    work, reviewer_home = root / "reviewer-work", root / "reviewer-home"
    work.mkdir()
    (work / "pr22.txt").write_text(SOURCE)
    reviewer_cfg, caller_cfg = root / "reviewer.toml", root / "caller.toml"
    caller_home = root / "unused-caller-home"
    reviewer = [binary, "--config", reviewer_cfg, "--home", reviewer_home]
    caller = [binary, "--config", caller_cfg, "--home", caller_home]

    with model(root, "reviewer", "lost") as receive, HTTPServer(("127.0.0.1", 0), Recorder) as peer:
        reviewer_cfg.write_text(config("reviewer", receive, work, ["read_file"]) + """
[a2a]
enabled = true
bind = "127.0.0.1:0"
token_env = "FIXTURE_REVIEWER_TOKEN"
""")
        caller_cfg.write_text(f"""
[agent]
id = "operator"
[a2a_peers.reviewer]
address = "127.0.0.1:{peer.server_port}"
token_env = "FIXTURE_READBACK_TOKEN"
""")
        owned, peer.address = start_receiver(reviewer, root, {**env, "FIXTURE_REVIEWER_TOKEN": TOKEN})
        peer.requests, peer.errors, peer.fault = [], [], None
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            rpc_id = str(uuid4())
            message = {"messageId": rpc_id, "role": "ROLE_USER", "parts": [{"text": BRIEF}]}
            conn = HTTPConnection("127.0.0.1", peer.server_port, timeout=WAIT)
            try:
                conn.request("POST", "/a2a", json.dumps({
                    "jsonrpc": "2.0", "id": rpc_id, "method": "SendMessage",
                    "params": {"message": message, "configuration": {
                        "returnImmediately": True, "historyLength": 0,
                    }},
                }), {"Content-Type": "application/json", "A2A-Version": "1.0",
                     "Authorization": "Bearer " + TOKEN})
                reply = conn.getresponse()
                assert reply.status == 200
                seed = json.loads(reply.read(65536))
            finally:
                conn.close()
            assert seed["id"] == rpc_id and receive.dispatched.wait(WAIT)
            task_id = seed["result"]["task"]["id"]
            write_json(root / "seed.json", seed)

            def cli(phase, task=task_id, alias="reviewer", token=TOKEN, error=None):
                run_env = env if token is None else {**env, "FIXTURE_READBACK_TOKEN": token}
                out = subprocess.run([*caller, "a2a", "get-task", alias, task],
                                     env=run_env, stdin=subprocess.DEVNULL,
                                     capture_output=True, timeout=WAIT)
                (root / f"{phase}.out").write_bytes(out.stdout)
                (root / f"{phase}.err").write_bytes(out.stderr)
                assert out.returncode == (2 if error else 0), (phase, out.returncode, out.stdout, out.stderr)
                assert not caller_home.exists()
                for secret in (TOKEN, WRONG_TOKEN):
                    assert secret.encode() not in out.stdout + out.stderr
                if error:
                    assert not out.stdout
                    diagnostic = json.loads(out.stderr)
                    assert diagnostic["code"] == "a2a_readback_failed"
                    assert diagnostic["message"].endswith(error), (phase, diagnostic)
                    return
                assert not out.stderr
                result, = load_lines(root / f"{phase}.out")
                return result

            assert cli("working") == {"state": "TASK_STATE_WORKING"}
            receive.release.set()
            journal, = reviewer_home.glob("agents/reviewer/sessions/*.jsonl")

            def finished():
                raw = journal.read_bytes()
                if raw.endswith(b"\n") and json.loads(raw.splitlines()[-1])["kind"] == "run_finished":
                    return raw
                return None

            terminal = wait_for("reviewer did not finish", finished)
            expected = {"state": "TASK_STATE_COMPLETED", "untrusted_peer_text": REVIEW}
            assert cli("completed") == expected
            invalid_receipt = "A2A response did not contain a supported correlated task receipt"
            cli("unknown-task", "missing-task", error=invalid_receipt)
            cli("wrong-bearer", token=WRONG_TOKEN,
                error="A2A peer reported authentication refusal (HTTP 401)")
            faults = {
                "wrong-task": "A2A response task ID did not match the request",
                "wrong-rpc": invalid_receipt,
                "echo": "A2A response echoed the configured credential",
                "large-body": "A2A response exceeded 16384 bytes",
                "large-text": None,
            }
            for fault, error in faults.items():
                peer.fault = fault
                snapshot = cli(fault, error=error)
                if not error:
                    assert snapshot == {"state": "TASK_STATE_COMPLETED"}
            peer.fault = None

            count = len(peer.requests)
            cli("unknown-alias", alias="foreign", error="unconfigured A2A peer")
            cli("invalid-task", "../foreign", error="invalid A2A task ID")
            cli("missing-bearer", token=None,
                error="A2A peer bearer environment value is missing or invalid")
            assert len(peer.requests) == count
            assert [r["method"] for r in peer.requests] == ["SendMessage"] + ["GetTask"] * 9
            assert len({r["id"] for r in peer.requests}) == len(peer.requests) and not peer.errors
            assert not receive.errors and len(receive.requests) == 2
            assert journal.read_bytes() == terminal
            rows = [json.loads(line) for line in terminal.splitlines()]
            assert [r["run_id"] for r in rows if r["kind"] == "run_started"] == [task_id]
            assert [r["name"] for r in rows if r["kind"] == "tool_attempt"] == ["read_file"]
            assert rows[-1]["status"] == "completed"
            assert list(journal.parent.glob("*.jsonl")) == [journal]
        finally:
            receive.release.set()
            try:
                peer.shutdown()
                thread.join(timeout=WAIT)
                assert not thread.is_alive()
                write_json(root / "wire.json", peer.requests)
                write_json(root / "wire-errors.json", peer.errors)
            finally:
                if owned.poll() is None:
                    owned.terminate()
                try:
                    assert owned.wait(timeout=WAIT) == 0
                finally:
                    reap(owned, "readback receiver")
        write_json(root / "RESULT.json", {
            "binary_sha256": sha256(binary.read_bytes()).hexdigest(),
            "get_task": count - 1, "send_message": 1, "loopback_model_requests": 2,
            "upstream_requests": 0, "task_id": task_id, "verified": True,
        })


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    args.output.mkdir(mode=0o700)
    exercise(args.binary.resolve(strict=True), args.output.resolve())
