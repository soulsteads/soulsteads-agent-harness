"""Qualify installed ACP v1 resume and load over stdio with a loopback model."""

import argparse
from contextlib import contextmanager
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import sys
from threading import Thread
from time import monotonic

from acp_approval_recovery import Client, journal, prompt, restored_model

WAIT = 8
FIRST = "Remember the handoff code copper-37. Record one invocation."
FIRST_ANSWER = "Invocation recorded."
FOLLOWUP = "Return the handoff code from the previous turn."
FOLLOWUP_ANSWER = "copper-37"
MODEL = "fixture-resume"
CALL_ID = "count-once"


class ScriptedModel(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_POST(self):
        peer = self.server
        try:
            self.connection.settimeout(WAIT)
            length = int(self.headers["Content-Length"])
            assert 0 < length < 65536
            request = json.loads(self.rfile.read(length))
            peer.requests.append(request)
            assert self.path == "/v1/chat/completions" and request["model"] == MODEL
            messages = request["messages"]
            assert messages[0]["role"] == "system"
            assert messages[1] == {"role": "user", "content": FIRST}
            if len(peer.requests) == 1:
                assert len(messages) == 2
                reply = {"role": "assistant", "tool_calls": [{
                    "id": CALL_ID, "type": "function",
                    "function": {"name": "run_command", "arguments": json.dumps({"argv": peer.argv})},
                }]}
                finish = "tool_calls"
            else:
                assert [m["role"] for m in messages[:4]] == ["system", "user", "assistant", "tool"]
                call, = messages[2]["tool_calls"]
                assert call["id"] == messages[3]["tool_call_id"] == CALL_ID
                assert "fixture invocation" in messages[3]["content"]
                if len(peer.requests) == 2:
                    assert len(messages) == 4
                    answer = FIRST_ANSWER
                else:
                    assert len(peer.requests) == 3 and len(messages) == 6
                    assert messages[4] == {"role": "assistant", "content": FIRST_ANSWER}
                    assert messages[5] == {"role": "user", "content": FOLLOWUP}
                    answer = FOLLOWUP_ANSWER
                reply = {"role": "assistant", "content": answer}
                finish = "stop"
            status = 200
            body = {"model": MODEL, "choices": [{"message": reply, "finish_reason": finish}]}
        except Exception as error:
            peer.errors.append(repr(error))
            status, body = 500, {"error": "resume fixture rejected provider request"}
        raw = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def run(binary, root, peer, transcript, receipt):
    ws, home = root / "workspace", root / "home"
    sub = ws / "sub"
    sub.mkdir(parents=True)
    first_config, fresh_config = root / "original.toml", root / "fresh.toml"
    counter = ws / "invocations.txt"
    script = ws / "count.py"
    script.write_text(
        'with open("invocations.txt", "a") as out:\n    out.write("once\\n")\n'
        'print("fixture invocation")\n'
    )
    peer.argv = [str(Path(sys.executable).resolve()), script.name]
    for config, slots in [(first_config, 2), (fresh_config, 1)]:
        config.write_text(f"""
[agent]
id = "resume-fixture"
instructions = "Use the configured fixture command."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
[grants]
workspace = {json.dumps(str(ws))}
tools = ["run_command"]
approval = {{ run_command = "ask" }}
[commands]
sandbox = "landlock"
allow = {json.dumps([peer.argv])}
[limits]
max_acp_sessions = {slots}
max_turns = 3
max_tool_calls = 1
deadline_secs = 35
""")
    env = {"PATH": os.defpath, "HOME": str(root)}
    create = {"cwd": str(ws), "mcpServers": []}

    def request(client, method, params, expected=None):
        rpc_id = len(transcript) + 1
        expected = expected or (lambda f: f.get("id") == rpc_id and "method" not in f)
        frames = client.exchange(method, method, params, expected, rpc_id, timeout=WAIT)
        return rpc_id, frames

    def only_response(client, method, params):
        _, frames = request(client, method, params)
        assert len(frames) == 1, (method, frames)
        return frames[0]

    @contextmanager
    def process(label, config=fresh_config):
        client = Client(label, [binary, "--config", config, "--home", home],
                        root / f"{label}.stderr", transcript, env=env)
        try:
            cap = only_response(client, "initialize", {"protocolVersion": 1})["result"]["agentCapabilities"]
            assert cap["loadSession"] is True
            yield client, cap["sessionCapabilities"]
            receipt["shutdown"][label] = client.close(timeout=WAIT)
        finally:
            receipt["cleanup"][label] = client.cleanup()

    with process("original", first_config) as (client, _):
        sid = only_response(client, "session/new", create)["result"]["sessionId"]
        other = only_response(client, "session/new", create)["result"]["sessionId"]
        params = {**create, "sessionId": sid}
        prompt_id, frames = request(client, "session/prompt", prompt(sid, FIRST),
                                    lambda f: f.get("method") == "session/request_permission")
        permission = frames[-1]
        assert permission["params"]["sessionId"] == sid
        busy = only_response(client, "session/resume", params)
        assert not counter.exists() and len(peer.requests) == 1
        allow, = [entry["optionId"] for entry in permission["params"]["options"]
                  if entry["kind"] == "allow_once"]
        decision = {"jsonrpc": "2.0", "id": permission["id"], "result": {
            "outcome": {"outcome": "selected", "optionId": allow},
        }}
        transcript.append({"process": "original", "direction": "client", "frame": decision})
        deadline = monotonic() + WAIT
        client.send(decision, deadline, "original permission decision")
        while True:
            frame = client.read_frame(deadline, "original approved prompt")
            assert frame is not None, "original disconnected before prompt result"
            if frame.get("id") == prompt_id and "method" not in frame:
                assert frame["result"]["stopReason"] == "end_turn", (frame, peer.errors)
                break

    path = home / "agents" / "resume-fixture" / "sessions" / f"{sid}.jsonl"
    before = {p.relative_to(home): p.read_bytes() for p in home.rglob("*") if p.is_file()}
    completed = path.read_bytes()
    assert counter.read_bytes() == b"once\n" and len(peer.requests) == 2

    with process("load-control") as (client, _):
        _, frames = request(client, "session/load", params)
        assert frames[-1]["result"] == restored_model(MODEL)
        assert all(f["method"] == "session/update" and f["params"]["sessionId"] == sid
                   for f in frames[:-1])
        updates = [f["params"]["update"] for f in frames[:-1]]
        assert [u["sessionUpdate"] for u in updates] == [
            "user_message_chunk", "tool_call", "tool_call_update", "tool_call_update",
            "agent_message_chunk",
        ], updates
        assert updates[0]["content"]["text"] == FIRST
        assert updates[-1]["content"]["text"] == FIRST_ANSWER

    with process("fresh") as (client, capabilities):
        resumed = only_response(client, "session/resume", params)
        assert resumed.get("result") == restored_model(MODEL), f"fresh session/resume did not succeed: {resumed}"
        assert capabilities["resume"] == {}
        assert "in flight" in busy["error"]["message"] and busy["error"]["code"] == -32600
        receipt["rejections"].append("busy")
        assert only_response(client, "session/resume", params)["result"] == restored_model(MODEL)
        wrong_cwd = only_response(client, "session/resume", {**params, "cwd": str(sub)})
        assert wrong_cwd["error"]["data"]["code"] == "grants_changed"
        receipt["rejections"].append("attached grant mismatch")
        full_params = {**params, "sessionId": other}
        for method in ("session/load", "session/resume"):
            full = only_response(client, method, full_params)["error"]
            assert full["code"] == -32600 and "session limit" in full["message"], full
            receipt["rejections"].append(f"{method} slot full")
        assert {p.relative_to(home): p.read_bytes() for p in home.rglob("*") if p.is_file()} == before
        assert counter.read_bytes() == b"once\n" and len(peer.requests) == 2
        receipt["requests_before_prompt"] = len(peer.requests)
        receipt["resume_updates"] = 0
        _, frames = request(client, "session/prompt", prompt(sid, FOLLOWUP))
        assert frames[-1]["result"]["stopReason"] == "end_turn", (frames[-1], peer.errors)
        assert [f["method"] for f in frames[:-1]] == ["session/update"]
        assert frames[0]["params"]["sessionId"] == sid
        assert frames[0]["params"]["update"] == {
            "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": FOLLOWUP_ANSWER},
        }

    with process("admission-controls") as (client, _):
        for label, param, code in [
            ("unknown", {"sessionId": "missing-session"}, -32002),
            ("workspace mismatch", {"cwd": str(sub)}, -32600),
            ("additional roots", {"additionalDirectories": [str(sub)]}, -32602),
            ("system prompt", {"systemPrompt": {"mode": "append", "content": [
                {"type": "text", "text": "fixture request"},
            ]}}, -32602),
            ("client MCP denied", {"mcpServers": [
                {"name": "fixture", "command": "/bin/true", "args": [], "env": []},
            ]}, -32602),
        ]:
            reply = only_response(client, "session/resume", {**params, **param})
            assert reply["error"]["code"] == code, (label, reply)
            if label == "workspace mismatch":
                assert reply["error"]["data"]["code"] == "grants_changed"
            if label == "client MCP denied":
                assert "client_mcp_servers" in reply["error"]["message"]
            receipt["rejections"].append(label)
        # The earlier refusals released any slot they reserved.
        assert only_response(client, "session/resume", full_params)["result"] == restored_model(MODEL)

    assert path.read_bytes().startswith(completed)
    records = journal(path)
    attempt, = [r for r in records if r["kind"] == "tool_attempt"]
    result, = [r for r in records if r["kind"] == "tool_result"]
    assert attempt["attempt_id"] == result["attempt_id"] and result["status"] == "ok"
    assert [r["status"] for r in records if r["kind"] == "run_finished"] == ["completed", "completed"]
    assert [r["content"] for r in records if r["kind"] == "user_message"] == [FIRST, FOLLOWUP]
    assert counter.read_bytes() == b"once\n" and len(peer.requests) == 3
    receipt.update(session_id=sid, invocation_count=1, tool_attempts=1, load_updates=len(updates),
                   same_context=True, journal_prefix_preserved=True)


def qualify(binary, root):
    root.mkdir(mode=0o700)
    transcript = []
    receipt = {"passed": False, "binary_sha256": sha256(binary.read_bytes()).hexdigest(),
               "shutdown": {}, "cleanup": {}, "rejections": []}
    with ThreadingHTTPServer(("127.0.0.1", 0), ScriptedModel) as peer:
        peer.requests, peer.errors = [], []
        worker = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        worker.start()
        try:
            run(binary, root, peer, transcript, receipt)
            assert not peer.errors, peer.errors
            receipt["passed"] = True
        finally:
            peer.shutdown()
            worker.join(timeout=WAIT)
            assert not worker.is_alive()
            receipt.update(loopback_requests=len(peer.requests), peer_errors=peer.errors)
            for name, value in [("RESULT", receipt), ("ACP", transcript), ("requests", peer.requests)]:
                (root / f"{name}.json").write_text(json.dumps(value, indent=2) + "\n")
    print(json.dumps(receipt))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("binary", type=Path)
    cli.add_argument("output", type=Path)
    args = cli.parse_args()
    qualify(args.binary.resolve(strict=True), args.output.resolve())
