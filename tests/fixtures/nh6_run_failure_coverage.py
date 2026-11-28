"""Qualify per-run terminal provider failure coverage on the installed CLI."""

import argparse
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import subprocess
from threading import Thread

from scripted_provider import MODEL, ScriptedRequestHandler, response

WAIT = 8
TASKS = ("HTTP failure", "Transport failure", "Decoded but rejected", "Refused before dispatch")
PRIVATE = "PRIVATE_SCRIPTED_PROVIDER_BODY"
CALL = {"id": "duplicate", "type": "function",
        "function": {"name": "read_file", "arguments": '{"path":"note.txt"}'}}


class Peer(ScriptedRequestHandler):
    def do_POST(self):
        try:
            assert self.path == "/v1/chat/completions"
            assert self.headers["Authorization"] == "Bearer fixture-only"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 32768
            body = json.loads(self.rfile.read(size))
            index = len(self.server.requests)
            self.server.requests.append(body)
            assert body["model"] == MODEL and index < 3
            assert body["messages"][-1] == {"role": "user", "content": TASKS[index]}
            if index == 1:
                # End the HTTP/1 connection without sending response headers.
                self.close_connection = True
                return
            status, reply = (503, {"error": PRIVATE}) if index == 0 else (
                200, response({"tool_calls": [CALL, CALL]}, {"prompt_tokens": 11, "completion_tokens": 4}),
            )
            raw = json.dumps(reply).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        except Exception as error:
            self.server.errors.append(repr(error))


def qualify(binary, root, peer):
    work = root / "workspace"
    work.mkdir()
    cfg, home = root / "agent.toml", root / "home"
    cfg.write_text(f"""
[agent]
id = "run-failure-coverage"
instructions = "Follow the fixture."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
api_key_env = "FIXTURE_FAILURE_KEY"
model = "{MODEL}"
[grants]
workspace = {json.dumps(str(work))}
tools = ["read_file"]
[limits]
deadline_secs = 6
max_session_tokens = 10
""")
    offline = {"PATH": os.defpath, "HOME": str(root)}
    online = {**offline, "FIXTURE_FAILURE_KEY": "fixture-only"}

    def run(phase, *args, code=0, env=online):
        out = subprocess.run([binary, "--config", cfg, "--home", home, *args],
                             env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=WAIT)
        (root / f"{phase}.out").write_bytes(out.stdout)
        (root / f"{phase}.err").write_bytes(out.stderr)
        assert out.returncode == code, (phase, out.returncode, out.stdout, out.stderr)
        assert PRIVATE.encode() not in out.stdout + out.stderr
        return out.stdout

    sid = None
    for index, task in enumerate(TASKS):
        session = ("--session", sid) if sid else ()
        last = json.loads(run(f"run-{index + 1}", "run", *session, task,
                              code=6 if index == 3 else 3).splitlines()[-1])
        sid = last["session_id"]
        assert last["status"] == ("limit_exceeded" if index == 3 else "failed")
        if index == 3:
            assert last["reason"] == "max_session_tokens"
    journal = home / "agents" / "run-failure-coverage" / "sessions" / f"{sid}.jsonl"
    prior = journal.read_bytes()
    shown = json.loads(run("show", "show", sid, env=offline))
    human = run("human", "show", sid, "--human", env=offline).decode()
    assert prior == journal.read_bytes() and not list(work.iterdir())
    assert len(peer.requests) == 3 and not peer.errors, peer.errors
    assert PRIVATE.encode() not in prior

    rows = [json.loads(line) for line in prior.splitlines()]
    finished = [r for r in rows if r["kind"] == "run_finished"]
    diagnostics = [r["provider_failure"] for r in finished[:3]]
    assert [r["request_ordinal"] for r in diagnostics] == [1, 1, 1]
    assert [r.get("http_status") for r in diagnostics] == [503, None, None]
    used, = [r for r in rows if r["kind"] == "model_usage"]
    assert used["run_id"] == finished[2]["run_id"] and used["ordinal"] == 1
    assert not any(r["kind"] == "tool_attempt" for r in rows)
    observed = shown["usage"]["worker"]
    assert observed == {"requests": 1, "prompt_tokens": 11, "completion_tokens": 4,
                        "unknown_requests": 0}
    keys = ("terminal_provider_failures_without_usage_record", "with_recorded_http_status")
    counts = lambda total, http: dict(zip(keys, (total, http)))
    assert shown["model_failure_coverage"] == counts(2, 1)
    assert [r.get("model_failure_coverage") for r in shown["runs"]] == [
        counts(1, 1), counts(1, 0), counts(0, 0), counts(0, 0),
    ], "per-run model failure coverage"
    assert "run 1: 1 terminal provider failure(s) without a matching usage record; 1 with a recorded HTTP status" in human
    assert "run 2: 1 terminal provider failure(s) without a matching usage record; 0 with a recorded HTTP status" in human
    return {"verified": True, "session": sid, "loopback_requests": len(peer.requests),
            "upstream_requests": 0, "journal_sha256": sha256(prior).hexdigest(),
            "binary_sha256": sha256(binary.read_bytes()).hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    root = args.output.resolve()
    root.mkdir(mode=0o700)
    with HTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.requests, peer.errors = [], []
        listener = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        listener.start()
        try:
            result = qualify(args.binary.resolve(strict=True), root, peer)
            (root / "RESULT.json").write_text(json.dumps(result, indent=2) + "\n")
            print(json.dumps(result))
        finally:
            peer.shutdown()
            listener.join(timeout=WAIT)
            assert not listener.is_alive()
            (root / "requests.json").write_text(json.dumps(peer.requests, indent=2) + "\n")


if __name__ == "__main__":
    main()
