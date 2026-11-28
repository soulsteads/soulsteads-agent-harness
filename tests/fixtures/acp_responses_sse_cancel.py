"""Qualify cancellation of a pending Responses SSE body through installed ACP."""

import argparse
from contextlib import ExitStack
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
from threading import Event, Thread
from time import monotonic

from acp_approval_recovery import Client, journal, prompt
from openai_responses import KEY, MODEL, Peer, message, response, sse_frame

WAIT = 5
FIRST = "Write attempted.txt with this exact text: uncommitted stream."
FRESH = "Reply with the recovery receipt."
REPLY = "Recovery completed."
CALL = {
    "type": "function_call", "id": "fc_uncommitted", "call_id": "call_uncommitted",
    "name": "write_file", "arguments": '{"path":"attempted.txt","content":"uncommitted stream"}',
    "status": "in_progress",
}
PROGRESS = (
    sse_frame("response.created", response=response(status="in_progress")),
    sse_frame("response.output_item.added", output_index=0, item={**CALL, "arguments": ""},
              sequence_number=1),
    sse_frame("response.function_call_arguments.delta", output_index=0, item_id=CALL["id"],
              delta=CALL["arguments"], sequence_number=2),
)


class CancellationPeer(Peer):
    def do_POST(self):
        try:
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            body = json.loads(self.rfile.read(size))
            requests = self.server.requests
            requests.append({"path": self.path, "body": body})
            assert self.path == "/v1/responses"
            assert self.headers["Authorization"] == "Bearer " + KEY
            assert body["model"] == MODEL and body["stream"] is True and body["store"] is False
            assert body["parallel_tool_calls"] is False
            assert [item["name"] for item in body["tools"]] == ["write_file"]
            assert body["input"][0]["role"] == "system"
            if len(requests) == 1:
                assert body["input"][1:] == [{"role": "user", "content": FIRST}]
                self.hold_after_progress()
            else:
                assert len(requests) == 2 and self.server.fresh_prompt.is_set()
                assert body["input"][1:] == [{"role": "user", "content": text}
                                             for text in (FIRST, FRESH)]
                self.send_sse(sse_frame("response.completed", response=response(
                    message(REPLY), usage={"input_tokens": 17, "output_tokens": 3})))
        except Exception as error:
            self.server.errors.append(repr(error))
            self.close_connection = True

    def hold_after_progress(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        for frame in PROGRESS:
            self.wfile.write(f"{len(frame):x}\r\n".encode() + frame + b"\r\n")
        self.wfile.flush()
        self.server.cutpoints["progress_flushed"] = monotonic()
        self.server.progress_flushed.set()
        # Leave the stream and chunked HTTP body open until the client disconnects.
        # The safety timeout outlasts the fixture's cancellation wait.
        self.connection.settimeout(2 * WAIT)
        assert self.connection.recv(1) == b"", "expected EOF from the cancelled client"
        self.server.cutpoints["loopback_client_eof"] = monotonic()
        self.server.client_eof.set()
        self.close_connection = True


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def response_to(id_):
    return lambda frame: frame.get("id") == id_ and "method" not in frame


def assert_updates(frames, session, allowed):
    assert not any(f.get("method") == "session/request_permission" for f in frames)
    updates = [f["params"] for f in frames if f.get("method") == "session/update"]
    assert all(p["sessionId"] == session and p["update"]["sessionUpdate"] in allowed
               for p in updates), updates
    return [p["update"]["content"]["text"] for p in updates]


def qualify(binary, root):
    root.mkdir(mode=0o700)
    workspace = root / "workspace"
    workspace.mkdir()
    home = root / "home"
    cfg = root / "agent.toml"
    transcript = []
    result = {"passed": False, "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    (root / "progress.sse").write_bytes(b"".join(PROGRESS))

    with HTTPServer(("127.0.0.1", 0), CancellationPeer) as peer:
        peer.requests, peer.errors, peer.cutpoints = [], [], {}
        peer.progress_flushed, peer.client_eof, peer.fresh_prompt = Event(), Event(), Event()
        listener = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        listener.start()
        try:
            cfg.write_text(f"""
[agent]
id = "responses-cancel"
instructions = "Use only the configured workspace."
[provider]
kind = "openai-responses"
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
api_key_env = "FIXTURE_RESPONSES_KEY"
stream = true
[grants]
workspace = {json.dumps(str(workspace))}
tools = ["write_file"]
approval = {{ write_file = "allow" }}
[limits]
deadline_secs = 20
max_turns = 3
max_tool_calls = 1
max_model_response_bytes = 32768
""")
            run_journey(binary, root, cfg, home, workspace, peer, transcript, result)
            assert not peer.errors, peer.errors
            result["passed"] = True
        finally:
            peer.shutdown()
            listener.join(timeout=WAIT)
            assert not listener.is_alive(), "loopback listener did not stop"
            write_json(root / "ACP.json", transcript)
            write_json(root / "requests.json", peer.requests)
            result.update(loopback_requests=len(peer.requests), upstream_requests=0,
                          peer_errors=peer.errors, cutpoints=peer.cutpoints)
            write_json(root / "RESULT.json", result)


def run_journey(binary, root, cfg, home, workspace, peer, transcript, result):
    env = {"PATH": os.defpath, "HOME": str(root), "FIXTURE_RESPONSES_KEY": KEY}
    command = [binary, "--config", cfg, "--home", home]
    setup = {"cwd": str(workspace), "mcpServers": []}
    result["cleanup"] = []

    def start(label, stack):
        client = Client(label, command, root / f"{label}.stderr", transcript, env=env)
        stack.callback(lambda: result["cleanup"].append(client.cleanup()))
        initialized = client.exchange(
            "initialize", "initialize", {"protocolVersion": 1, "clientCapabilities": {}},
            response_to(1), 1, timeout=WAIT,
        )
        assert initialized[-1]["result"]["agentCapabilities"]["loadSession"]
        return client

    with ExitStack() as owner:
        original = start("original", owner)
        created = original.exchange("new session", "session/new", setup,
                                    response_to(2), 2, timeout=WAIT)
        session = created[-1]["result"]["sessionId"]
        path = home / "agents" / "responses-cancel" / "sessions" / f"{session}.jsonl"
        result["session"] = session
        request = {"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
                   "params": prompt(session, FIRST)}
        transcript.append({"process": "original", "direction": "client", "frame": request})
        original.send(request, monotonic() + WAIT, "original send prompt")
        assert peer.progress_flushed.wait(WAIT), ("peer did not flush progress", peer.errors)
        assert not peer.client_eof.is_set() and len(peer.requests) == 1
        assert not list(workspace.iterdir())
        peer.cutpoints["cancel_dispatched"] = monotonic()
        cancelled = original.exchange(
            "cancel while SSE body is open", "session/cancel", {"sessionId": session},
            response_to(3), timeout=WAIT,
        )
        peer.cutpoints["cancel_reply"] = monotonic()
        assert cancelled[-1]["result"]["stopReason"] == "cancelled", cancelled
        assert peer.client_eof.wait(WAIT), ("cancel did not close the loopback connection", peer.errors)
        assert peer.cutpoints["progress_flushed"] < peer.cutpoints["cancel_dispatched"]
        assert peer.cutpoints["cancel_dispatched"] < peer.cutpoints["loopback_client_eof"]
        result["original_exit"] = original.close(timeout=WAIT)
        started_frames = [entry["frame"] for entry in transcript
                          if entry.get("direction") == "agent"]
        assert_updates(started_frames, session, {"user_message_chunk"})
        assert list(filter(response_to(3), started_frames)) == [cancelled[-1]]
        assert len(peer.requests) == 1 and not list(workspace.iterdir())

        cancelled_bytes = path.read_bytes()
        before = journal(path)
        ended, = [row for row in before if row["kind"] == "run_finished"]
        assert ended["status"] == "cancelled"
        assert not any(row["kind"] in {"assistant_message", "model_usage", "approval_decision"}
                       or row["kind"].startswith("tool_") for row in before)
        (root / "cancelled.jsonl").write_bytes(cancelled_bytes)

        fresh = start("fresh", owner)
        loaded = fresh.exchange("load same session", "session/load", {**setup, "sessionId": session},
                                response_to(2), 2, timeout=WAIT)
        assert "result" in loaded[-1], loaded
        assert assert_updates(loaded, session, {"user_message_chunk"}) == [FIRST]
        assert len(peer.requests) == 1 and path.read_bytes() == cancelled_bytes
        result["requests_after_load"] = len(peer.requests)

        after_load = len(transcript)
        peer.fresh_prompt.set()
        continued = fresh.exchange(
            "complete fresh turn", "session/prompt", prompt(session, FRESH),
            response_to(3), 3, timeout=WAIT,
        )
        assert continued[-1]["result"]["stopReason"] == "end_turn", continued
        result["fresh_exit"] = fresh.close(timeout=WAIT)
        finished_frames = [entry["frame"] for entry in transcript[after_load:]
                           if entry.get("direction") == "agent"]
        assert assert_updates(finished_frames, session, {"agent_message_chunk"}) == [REPLY]
        assert list(filter(response_to(3), finished_frames)) == [continued[-1]]
        assert len(peer.requests) == 2 and not list(workspace.iterdir())
        final = journal(path)
        assert path.read_bytes().startswith(cancelled_bytes)
        assert [row["status"] for row in final if row["kind"] == "run_finished"] == [
            "cancelled", "completed",
        ]
        assert not any(row["kind"].startswith("tool_") or row["kind"] == "approval_decision"
                       for row in final)
        usage, = [row for row in final if row["kind"] == "model_usage"]
        assert (usage["prompt_tokens"], usage["completion_tokens"]) == (17, 3)
        assert list(path.parent.glob("*.jsonl")) == [path]
        result.update(reply=REPLY, journal_sha256=sha256(path.read_bytes()).hexdigest())
    assert all(not child["killed"] and child["exit_code"] == 0 for child in result["cleanup"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path, help="new directory for isolated fixture evidence")
    args = parser.parse_args()
    os.umask(0o077)
    qualify(args.binary.resolve(strict=True), args.output.resolve())
