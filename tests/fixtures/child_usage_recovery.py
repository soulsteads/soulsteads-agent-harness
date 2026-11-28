"""Verify installed children usage inspection after interrupting an owned child."""

import argparse
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import signal
import subprocess
from threading import Event, Thread

MODEL = "child-usage-scripted"
PARENT_TASK = "Delegate the isolated artifact write."
CHILD_TASK = "Create result.txt once, then verify the existing result."
ARTIFACT = "child usage fixture artifact\n"
TIMEOUT = 8


class Peer(BaseHTTPRequestHandler):
    def setup(self):
        self.request.settimeout(TIMEOUT)
        super().setup()

    def log_message(self, *_):
        pass

    def do_POST(self):
        peer = self.server
        try:
            assert self.path == "/v1/chat/completions"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            request = json.loads(self.rfile.read(size))
            index = len(peer.requests)
            peer.requests.append(request)
            assert request["model"] == MODEL
            messages = request["messages"]
            menu = {t["function"]["name"] for t in request.get("tools", [])}
            if index == 0:
                assert menu == {"delegate", "write_file", "read_file"}
                assert messages[-1]["content"] == PARENT_TASK
                name, call_id, args = "delegate", "start-child", {"task": CHILD_TASK}
                usage = {"prompt_tokens": 8, "completion_tokens": 3}
            elif index == 1:
                assert menu == {"write_file", "read_file"}
                assert messages[-1]["content"] == CHILD_TASK
                name, call_id = "write_file", "write-once"
                args = {"path": "result.txt", "content": ARTIFACT}
                usage = {"prompt_tokens": 13, "completion_tokens": 0}
            elif index == 2:
                assert menu == {"write_file", "read_file"}
                assert messages[-1].get("tool_call_id") == "write-once"
                name, call_id, args = "read_file", "read-once", {"path": "result.txt"}
                usage = None
            elif index == 3:
                assert menu == {"write_file", "read_file"}
                assert messages[-1].get("tool_call_id") == "read-once"
                assert "child usage fixture artifact" in messages[-1]["content"]
                peer.dispatched.set()
                assert peer.release.wait(3 * TIMEOUT), "controller did not release held child"
                self.close_connection = True
                return
            else:
                raise AssertionError(f"unexpected provider request {index + 1}")
            message = {"role": "assistant", "tool_calls": [{"id": call_id, "type": "function",
                "function": {"name": name, "arguments": json.dumps(args)}}]}
            body = {"model": MODEL, "choices": [{"message": message, "finish_reason": "tool_calls"}]}
            if usage is not None:
                body["usage"] = usage
            raw = json.dumps(body).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        except Exception as error:
            peer.errors.append(repr(error))


def records(data):
    return [json.loads(line) for line in data.splitlines()]


def artifact_state(path):
    st = path.stat()
    return (path.read_bytes(), st.st_ino, st.st_mtime_ns)


def qualify(binary, root, peer):
    work = root / "work"
    work.mkdir()
    child_root = root / "children"
    child_root.mkdir()
    home = root / "data"
    cfg = root / "agent.toml"
    offline = root / "offline.toml"
    foreign = root / "foreign.toml"
    config = f"""
[agent]
id = "child-usage"
instructions = "Use delegation when requested."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
[grants]
workspace = {json.dumps(str(work))}
tools = ["delegate", "write_file", "read_file"]
[limits]
deadline_secs = 30
[delegation]
enabled = true
children_root = {json.dumps(str(child_root))}
instructions = "Carry out the child task."
tools = ["write_file", "read_file"]
max_requests = 4
max_tool_calls = 4
deadline_secs = 30
max_output_tokens = 128
max_children = 1
max_nesting = 0
artifacts = ["result.txt"]
"""
    cfg.write_text(config)
    no_provider = config.replace("[provider]", '[provider]\napi_key_env = "ABSENT_FIXTURE_KEY"')
    offline.write_text(no_provider)
    foreign.write_text(no_provider.replace('id = "child-usage"', 'id = "foreign-agent"'))
    env = {"HOME": str(root), "PATH": os.defpath}

    def command(path, *args):
        return [binary, "--config", path, "--home", home, *args]

    def run(phase, path, *args):
        result = subprocess.run(command(path, *args), env=env, stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=TIMEOUT)
        (root / f"{phase}.out").write_bytes(result.stdout)
        (root / f"{phase}.err").write_bytes(result.stderr)
        return result

    with (root / "parent.out").open("wb") as out, (root / "parent.err").open("wb") as err:
        parent = subprocess.Popen(command(cfg, "run", PARENT_TASK), env=env, stdin=subprocess.DEVNULL,
                                  stdout=out, stderr=err)
        try:
            assert peer.dispatched.wait(TIMEOUT), ("child request dispatch", peer.errors)
            parent_journal, = home.glob("agents/*/sessions/*.jsonl")
            session = parent_journal.stem
            starts = [r for r in records(parent_journal.read_bytes()) if r["kind"] == "child_started"]
            start, = starts
            task = start["task_id"]
            child_journal = child_root / task / "home" / "agents" / start["child_agent"] / (
                "sessions/" + start["child_session"] + ".jsonl")
            artifact = child_root / task / "workspace" / "result.txt"
            live = run("live", offline, "children", session, "--child", task)
            assert live.returncode == 0, live.stderr
            assert json.loads(live.stdout)["children"][0]["writer_live"] is True
            parent.kill()
            assert parent.wait(timeout=TIMEOUT) == -signal.SIGKILL
        finally:
            if parent.poll() is None:
                parent.kill()
                parent.wait(timeout=TIMEOUT)
            peer.release.set()

    parent_bytes, child_bytes = parent_journal.read_bytes(), child_journal.read_bytes()
    artifact_before = artifact_state(artifact)
    assert artifact_before[0] == ARTIFACT.encode()
    pr, cr = records(parent_bytes), records(child_bytes)
    assert [(r["ordinal"], r["status"]) for r in pr
            if r["kind"] == "provider_dispatch" and r["session_id"] == start["child_session"]] == [
        (1, "started"), (1, "returned"), (2, "started"), (2, "returned"), (3, "started")]
    assert [(r["ordinal"], r["prompt_tokens"], r["completion_tokens"]) for r in cr
            if r["kind"] == "model_usage"] == [(1, 13, 0), (2, None, None)]
    assert [r["name"] for r in cr if r["kind"] == "tool_attempt"] == ["write_file", "read_file"]
    assert not any(r["kind"] == "run_finished" for r in cr)
    original_attempt = start["parent_attempt"]
    inspected = run("after-loss", offline, "children", session, "--child", task)
    assert inspected.returncode == 0, inspected.stderr
    view = json.loads(inspected.stdout)
    child, = view["children"]
    assert child["status"] == "unknown" and child["effects_unknown"] is True
    assert child["writer_live"] is False and child["charges"]["requests"] == 3
    assert view["charges"] == {"requests": 4, "tools": 3, "complete": True, "refunded": False}
    assert "result" not in child
    assert parent_journal.read_bytes() == parent_bytes and child_journal.read_bytes() == child_bytes

    recovery = run("recovery", cfg, "run", "--session", session, "--ack-interrupted",
                   original_attempt, "Recover without relaunching the child.")
    emitted = records(recovery.stdout)
    terminal, = [r for r in emitted if r["type"] == "run_finished"]
    assert recovery.returncode != 0 and terminal["status"] == "limit_exceeded"
    assert terminal["reason"] == "shared_request_limit"
    recovered_parent_bytes = parent_journal.read_bytes()
    assert recovered_parent_bytes.startswith(parent_bytes)
    appended = records(recovered_parent_bytes[len(parent_bytes):])
    assert [r["kind"] for r in appended if r["kind"] in {
        "child_started", "delegation_charge", "tool_attempt", "provider_dispatch"}] == []
    reconciled, = [r for r in appended if r["kind"] == "tool_result"]
    assert reconciled["attempt_id"] == original_attempt and reconciled["status"] == "uncertain"
    recovered = run("after-recovery", offline, "children", session, "--child", task)
    assert recovered.returncode == 0, recovered.stderr
    after = json.loads(recovered.stdout)
    assert after["envelope"] == view["envelope"] and after["charges"] == view["charges"]
    assert after["children"] == view["children"]
    human = run("human", offline, "children", session, "--child", task, "--human")
    assert human.returncode == 0, human.stderr
    foreign_task = run("foreign-task", offline, "children", session, "--child", "other-child")
    assert foreign_task.returncode != 0 and b"outside this agent session" in (
        foreign_task.stdout + foreign_task.stderr)
    foreign_agent = run("foreign-agent", foreign, "children", session)
    assert foreign_agent.returncode != 0
    for refused in (foreign_task, foreign_agent):
        assert b"model_usage_coverage" not in refused.stdout + refused.stderr
        assert task.encode() not in refused.stdout + refused.stderr
    assert len(peer.requests) == 4 and not peer.errors, peer.errors
    assert parent_journal.read_bytes() == recovered_parent_bytes
    assert child_journal.read_bytes() == child_bytes
    assert artifact_state(artifact) == artifact_before

    observed = {"observed": 1, "partial": 0, "missing": 1}
    expected = {
        "child_responses": {"worker": observed, "checker": {"observed": 0, "partial": 0, "missing": 0}},
        "parent_responses": observed,
        "dispatches_without_child_usage": {"without_return": 1, "returned": 0},
        "unknown_tail": True,
        "total_request_coverage": "unknown",
    }
    actual = child.get("model_usage_coverage")
    assert actual == expected, ("interrupted child model_usage_coverage", actual, expected)
    assert json.loads(live.stdout)["children"][0]["model_usage_coverage"] == expected
    human_text = human.stdout.decode()
    human_child, _ = json.JSONDecoder().raw_decode(human_text[human_text.index("\n{\n") + 1:])
    assert human_child["task_id"] == task and human_child["model_usage_coverage"] == expected
    return {"verified": True, "session": session, "child": task, "coverage": actual,
            "upstream_requests": 0, "loopback_requests": len(peer.requests),
            "recovery": "acknowledged original attempt; shared request limit; no relaunch",
            "denied_scope": ["foreign task", "foreign agent"],
            "binary_sha256": sha256(binary.read_bytes()).hexdigest(),
            "parent_sha256": sha256(parent_bytes).hexdigest(),
            "child_sha256": sha256(child_bytes).hexdigest()}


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
        peer.dispatched, peer.release = Event(), Event()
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
