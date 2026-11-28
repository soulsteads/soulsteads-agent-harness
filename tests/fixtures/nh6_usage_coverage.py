"""Verify installed CLI usage coverage through checker interruption and recovery."""

import argparse
from hashlib import sha256
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import signal
import subprocess
from threading import Event, Thread

from scripted_provider import MODEL, ScriptedRequestHandler, response

OLD = "Read sample.txt and summarize the marker."
NEW = "Verify the marker already in this session and finish."
MARKER = "usage-fixture-marker"
PROPOSAL = f"The marker is {MARKER}."
TIMEOUT = 8


class Peer(ScriptedRequestHandler):
    def do_POST(self):
        state = self.server
        try:
            assert self.path == "/v1/chat/completions"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            request = json.loads(self.rfile.read(size))
            index = len(state.requests)
            state.requests.append(request)
            assert request["model"] == MODEL
            messages = request["messages"]
            is_checker = messages[0]["content"].startswith("You are the before_stop completion checker")
            assert is_checker == (index in (2, 4)), (index, messages)
            if index == 0:
                assert messages[-1]["content"] == OLD
                result = response({"tool_calls": [{"id": "read-once", "type": "function",
                    "function": {"name": "read_file", "arguments": '{"path":"sample.txt"}'}}]},
                    {"prompt_tokens": 11, "completion_tokens": 2})
            elif index in (1, 3):
                seen, = [m["content"] for m in messages if m.get("tool_call_id") == "read-once"]
                assert MARKER in seen
                if index == 3:
                    assert messages[-1]["content"] == NEW
                result = response({"content": PROPOSAL}, None if index == 1 else
                                  {"prompt_tokens": 17, "completion_tokens": 3})
            elif index == 2:
                assert any(PROPOSAL in m["content"] for m in messages)
                state.checker_dispatched.set()
                assert state.release.wait(3 * TIMEOUT), "held checker was not released"
                self.close_connection = True
                return
            elif index == 4:
                verdict = {"decision": "complete", "reason": "The marker was reported.",
                           "evidence": [{"ref": "final_message", "claim": PROPOSAL}]}
                result = response({"content": json.dumps(verdict)}, {"completion_tokens": 5})
            else:
                raise AssertionError(f"unexpected model request {index + 1}")
            body = json.dumps(result).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except Exception as error:
            state.errors.append(repr(error))


def coverage(worker, checker=(0, 0, 0), *, unknown_tail=False):
    keys = ("observed", "partial", "missing")
    return {"worker": dict(zip(keys, worker)), "checker": dict(zip(keys, checker)),
            "unknown_tail": unknown_tail}


def qualify(binary, root, peer):
    workspace = root / "work"
    workspace.mkdir()
    (workspace / "sample.txt").write_text(MARKER + "\n")
    home = root / "data"
    config = root / "agent.toml"
    offline = root / "offline.toml"
    cfg = f"""
[agent]
id = "usage-coverage"
instructions = "Use evidence from the workspace."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
[grants]
workspace = {json.dumps(str(workspace))}
tools = ["read_file"]
[limits]
deadline_secs = 40
[hooks.before_stop]
enabled = true
prompt = "Verify the marker was reported."
"""
    config.write_text(cfg)
    offline.write_text(cfg.replace("[provider]", '[provider]\napi_key_env = "FIXTURE_ABSENT_KEY"'))
    env = {"PATH": os.defpath, "HOME": str(root)}

    def cmd(path, *args):
        return [binary, "--config", path, "--home", home, *args]

    def run(phase, path, *args):
        result = subprocess.run(cmd(path, *args), env=env, stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=TIMEOUT)
        (root / f"{phase}.out").write_bytes(result.stdout)
        (root / f"{phase}.err").write_bytes(result.stderr)
        assert result.returncode == 0, (phase, result.returncode, result.stderr)
        return result.stdout

    with (root / "old.out").open("wb") as out, (root / "old.err").open("wb") as err:
        old = subprocess.Popen(cmd(config, "run", OLD), env=env, stdin=subprocess.DEVNULL,
                               stdout=out, stderr=err)
        try:
            assert peer.checker_dispatched.wait(TIMEOUT), ("checker dispatch", peer.errors)
            journal, = home.glob("agents/*/sessions/*.jsonl")
            session = journal.stem
            live = json.loads(run("live", offline, "show", session))
            assert live["writer_live"] and live["status"] == "running"
            old.kill()
            assert old.wait(timeout=TIMEOUT) == -signal.SIGKILL
        finally:
            if old.poll() is None:
                old.kill()
                old.wait(timeout=TIMEOUT)
            peer.release.set()

    prior = journal.read_bytes()
    old_records = [json.loads(line) for line in prior.splitlines()]
    assert not any(r["kind"] == "run_finished" for r in old_records)
    assert sum(r["kind"] == "before_stop_check" for r in old_records) == 1
    assert sum(r["kind"] == "model_usage" for r in old_records) == 2
    before = json.loads(run("interrupted", offline, "show", session))
    assert before["status"] == "uncertain" and not before["writer_live"]
    assert journal.read_bytes() == prior and len(peer.requests) == 3
    run("fresh", config, "run", "--session", session, NEW)
    journal_after = journal.read_bytes()
    after = json.loads(run("recovered", offline, "show", session))
    human = run("human", offline, "show", session, "--human").decode()
    assert journal.read_bytes() == journal_after and journal_after.startswith(prior)
    assert len(peer.requests) == 5 and not peer.errors, peer.errors
    rows = [json.loads(line) for line in journal_after.splitlines()]
    old_run, new_run = (r["run_id"] for r in after["runs"])
    assert [(r["run_id"], r["ordinal"], r.get("check_id") is not None,
             r["prompt_tokens"], r["completion_tokens"])
            for r in rows if r["kind"] == "model_usage"] == [
        (old_run, 1, False, 11, 2),
        (old_run, 2, False, None, None),
        (new_run, 1, False, 17, 3),
        (new_run, 2, True, None, 5),
    ]
    assert sum(r["kind"] == "tool_attempt" for r in rows) == 1
    assert [r["decision"] for r in rows if r["kind"] == "before_stop_decision"] == [
        "interrupted", "complete"]
    assert [r["status"] for r in rows if r["kind"] == "run_finished"] == ["failed", "completed"]
    expected = coverage((1, 0, 1), unknown_tail=True)
    for phase, shown in [("live", live), ("interrupted", before), ("recovered", after)]:
        actual = shown["runs"][0].get("model_usage_coverage")
        assert actual == expected, (phase, "old run model_usage_coverage", actual, expected)
    assert after["runs"][1]["model_usage_coverage"] == coverage((1, 0, 0), (0, 1, 0))
    assert after["usage"]["worker"] == {
        "requests": 3, "prompt_tokens": 28, "completion_tokens": 5, "unknown_requests": 1}
    assert after["usage"]["checker"] == {
        "requests": 1, "prompt_tokens": 0, "completion_tokens": 5, "unknown_requests": 1}
    assert "worker 1 observed / 0 partial / 1 missing" in human and "unknown tail" in human
    return {"session": session, "old_run": after["runs"][0], "new_run": after["runs"][1],
            "loopback_requests": len(peer.requests), "upstream_requests": 0,
            "journal_sha256": sha256(journal_after).hexdigest(),
            "binary_sha256": sha256(binary.read_bytes()).hexdigest(), "verified": True}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    root = args.output.resolve()
    root.mkdir(mode=0o700)
    os.umask(0o077)
    with ThreadingHTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.requests, peer.errors = [], []
        peer.checker_dispatched, peer.release = Event(), Event()
        listener = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        listener.start()
        try:
            result = qualify(binary, root, peer)
            (root / "RESULT.json").write_text(json.dumps(result, indent=2) + "\n")
            print(json.dumps(result, indent=2))
        finally:
            peer.release.set()
            peer.shutdown()
            listener.join(timeout=TIMEOUT)
            assert not listener.is_alive()
            (root / "requests.json").write_text(json.dumps(peer.requests, indent=2) + "\n")
            (root / "errors.json").write_text(json.dumps(peer.errors, indent=2) + "\n")


if __name__ == "__main__":
    main()
