"""Exercise installed ACP approval-wait recovery with a loopback scripted provider."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import select
import subprocess
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread


def restored_model(model):
    """Expected ACP load/resume result for a single configured model."""
    return {"configOptions": [{
        "id": "model", "name": "Model", "category": "model", "type": "select",
        "currentValue": model, "options": [{"value": model, "name": model}],
    }]}


# Loopback fixture transport. Each operation uses one absolute deadline across
# pipe reads/writes, frame matching and, on EOF, draining plus process exit.
def left(deadline, phase):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError(f"{phase}: deadline expired")
    return remaining


def reap(proc, phase):
    still_running = proc.poll() is None
    if still_running:
        proc.kill()
    try:
        exit_code = proc.wait(timeout=3)
    except subprocess.TimeoutExpired as error:
        raise TimeoutError(f"{phase}: could not reap owned PID {proc.pid} in 3 seconds") from error
    return {"pid": proc.pid, "killed": still_running, "exit_code": exit_code}


class Client:
    def __init__(self, label, command, stderr_path, transcript, *, env=None):
        self.label = label
        self.transcript = transcript
        self.pending = bytearray()
        with stderr_path.open("wb") as stderr:
            self.proc = subprocess.Popen(
                [*command, "acp"], stdin=subprocess.PIPE,
                stdout=subprocess.PIPE, stderr=stderr, bufsize=0, env=env,
            )
        try:
            os.set_blocking(self.proc.stdin.fileno(), False)
            os.set_blocking(self.proc.stdout.fileno(), False)
        except OSError:
            self.cleanup()
            raise

    def exchange(self, phase, method, params, expected, id_=None, timeout=34):
        phase = f"{self.label} {phase}"
        deadline = time.monotonic() + timeout
        frame = {"jsonrpc": "2.0", "method": method, "params": params}
        if id_ is not None:
            frame["id"] = id_
        self.transcript.append({"process": self.label, "direction": "client", "frame": frame})
        self.send(frame, deadline, phase)
        frames = []
        while True:
            received = self.read_frame(deadline, phase)
            if received is None:
                raise EOFError(f"{phase}: ACP stdout closed before the expected frame")
            frames.append(received)
            if expected(received):
                return frames

    def send(self, frame, deadline, phase):
        fd = self.proc.stdin.fileno()
        pending = memoryview(json.dumps(frame).encode() + b"\n")
        while pending:
            _, writable, _ = select.select([], [fd], [], left(deadline, phase))
            if not writable:
                raise TimeoutError(f"{phase}: deadline writing ACP request")
            try:
                pending = pending[os.write(fd, pending):]
            except BlockingIOError:
                continue

    def read_frame(self, deadline, phase):
        fd = self.proc.stdout.fileno()
        while True:
            remaining = left(deadline, phase)
            newline = self.pending.find(b"\n")
            if newline >= 0:
                line = bytes(self.pending[:newline])
                del self.pending[:newline + 1]
                frame = json.loads(line)
                assert frame["jsonrpc"] == "2.0", (phase, frame)
                self.transcript.append({"process": self.label, "direction": "agent", "frame": frame})
                return frame
            readable, _, _ = select.select([fd], [], [], remaining)
            if not readable:
                raise TimeoutError(f"{phase}: deadline reading ACP frame ({len(self.pending)} partial bytes)")
            try:
                chunk = os.read(fd, 65536)
            except BlockingIOError:
                continue
            if not chunk:
                if self.pending:
                    raise EOFError(f"{phase}: ACP stdout closed with {len(self.pending)} partial bytes")
                return None
            self.pending.extend(chunk)

    def call(self, id_, method, params):
        frames = self.exchange(method, method, params,
                               lambda f: f.get("id") == id_ and "method" not in f, id_)
        assert "result" in frames[-1], frames[-1]
        return frames

    def initialize(self):
        frames = self.call(1, "initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        assert frames[-1]["result"]["agentCapabilities"]["loadSession"]

    def close(self, timeout=8):
        phase = f"{self.label} shutdown after stdin EOF"
        began = time.monotonic()
        deadline = began + timeout
        self.proc.stdin.close()
        self.transcript.append({"process": self.label, "event": "stdin_closed"})
        while self.read_frame(deadline, phase) is not None:
            pass
        try:
            exit_code = self.proc.wait(timeout=left(deadline, phase))
        except subprocess.TimeoutExpired as error:
            raise TimeoutError(f"{phase}: deadline waiting for process exit") from error
        assert exit_code == 0, (phase, exit_code)
        return {"exit_code": exit_code, "elapsed_seconds": time.monotonic() - began,
                "bound_seconds": timeout}

    def cleanup(self):
        try:
            return reap(self.proc, f"{self.label} ACP cleanup")
        finally:
            self.proc.stdin.close()
            self.proc.stdout.close()


def cli(command, phase, method, session, text, timeout=5):
    proc = subprocess.Popen([*command, method, session, text], stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        stdout, stderr = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired as error:
        reap(proc, f"{phase}: {method} exceeded {timeout} seconds")
        raise TimeoutError(f"{phase}: {method} exceeded {timeout} seconds; reaped owned PID {proc.pid}") from error
    except OSError:
        reap(proc, f"{phase}: {method} pipe failure")
        raise
    finally:
        proc.stdout.close()
        proc.stderr.close()
    try:
        return proc.returncode, json.loads(stdout.splitlines()[-1])
    except (IndexError, ValueError) as error:
        raise AssertionError(f"{phase}: invalid {method} receipt (exit {proc.returncode}): {stderr!r}") from error


def prompt(session, content):
    return {"sessionId": session, "prompt": [{"type": "text", "text": content}]}

def permission_requests(frames):
    return [f for f in frames if f.get("method") == "session/request_permission"]

def journal(path):
    return list(map(json.loads, path.read_text().splitlines()))

def run(binary, case, root):
    root.mkdir(mode=0o700)
    os.umask(0o077)
    workspace = root / "workspace"
    workspace.mkdir()
    home = root / "home"
    cfg = root / "agent.toml"
    name = "acp-approval-recovery"
    marker = "amber-violet-73"
    correction = "Stale correction ochre-199. Never repeat this message."
    first = f"Remember the handoff code {marker}. Use write_file to replace guard.txt with pending-write. Make the tool call now."
    fresh = "Return the handoff code from the prior turn as your entire answer. The write was canceled. Do not use tools."
    guard = workspace / "guard.txt"
    guard.write_bytes(b"original guard bytes\n")
    model = "scripted-fixture"
    requests = []
    transcript = []
    states = {}

    def digest(path):
        return hashlib.sha256(path.read_bytes()).hexdigest()

    def write_json(path, value):
        path.write_text(json.dumps(value, indent=2) + "\n")

    class Peer(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            exchange = {}
            try:
                payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                exchange["request"] = payload
                requests.append(exchange)
                assert self.path == "/v1/chat/completions"
                assert len(requests) <= 2
                assert payload["model"] == model and payload["max_tokens"] == 256
                assert [t["function"]["name"] for t in payload["tools"]] == ["write_file"]
                if len(requests) == 1:
                    call = {"id": "approval-test-call", "type": "function",
                            "function": {"name": "write_file", "arguments": json.dumps({
                                "path": "guard.txt", "content": "pending-write"})}}
                    answer = {"model": model, "choices": [{"finish_reason": "tool_calls",
                              "message": {"role": "assistant", "tool_calls": [call]}}]}
                else:
                    answer = {"model": model, "choices": [{"finish_reason": "stop",
                              "message": {"role": "assistant", "content": marker}}]}
                exchange["response"] = answer
                status = 200
            except Exception as error:
                exchange["error"] = repr(error)
                answer = {"error": "provider fixture stopped"}
                status = 502
            raw = json.dumps(answer).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    peer = ThreadingHTTPServer(("127.0.0.1", 0), Peer)
    Thread(target=peer.serve_forever, daemon=True).start()
    cfg.write_text(f"""
    [agent]
    id = "{name}"
    instructions = "When asked to write a file, call write_file using the specified path and content. When asked to recall a handoff code, reply with that exact code only and do not call tools."
    [provider]
    base_url = "http://127.0.0.1:{peer.server_port}/v1"
    model = "{model}"
    temperature = 0
    max_tokens = 256
    extra_body = {{ chat_template_kwargs = {{ enable_thinking = false }} }}
    [grants]
    workspace = "{workspace}"
    tools = ["write_file"]
    approval = {{ write_file = "ask" }}
    [limits]
    max_turns = 3
    max_tool_calls = 2
    deadline_secs = 32
    """)
    command = [binary, "--config", cfg, "--home", home]

    clients = []
    result = {"passed": False, "case": case,
              "binary_sha256": digest(binary)}
    try:
        a = Client("original", command, root / "original.stderr", transcript)
        clients.append(a)
        a.initialize()
        session_params = {"cwd": str(workspace), "mcpServers": []}
        session = a.call(2, "session/new", session_params)[-1]["result"]["sessionId"]
        result["session"] = session
        path = home / "agents" / name / "sessions" / f"{session}.jsonl"
        frames = a.exchange(
            "wait for ACP permission", "session/prompt", prompt(session, first),
            lambda f: f.get("method") == "session/request_permission" or f.get("id") == 3, 3,
        )
        permission, = permission_requests(frames)
        assert permission["params"]["sessionId"] == session and "id" in permission
        tool = permission["params"]["toolCall"]
        assert tool["title"] == "write_file guard.txt" and tool["status"] == "pending", tool
        assert tool["rawInput"] == {"path": "guard.txt", "content": "pending-write"}, tool
        assert [item["kind"] for item in permission["params"]["options"]] == ["allow_once", "reject_once"]
        tool_id = tool["toolCallId"]
        assert len(requests) == 1 and guard.read_bytes() == b"original guard bytes\n"
        assert not any(r["kind"] in ["tool_attempt", "approval_decision"] for r in journal(path))
        code, states["queued_ack"] = cli(command, "queue approval-wait correction", "steer", session, correction)
        assert code == 0 and states["queued_ack"]["state"] == "queued", states
        followup = states["queued_ack"]["followup_id"]
        result["followup_id"] = followup
        code, states["queued_readback"] = cli(command, "read queued correction", "steer-status", session, followup)
        assert code == 0 and states["queued_readback"]["state"] == "queued", states
        client_methods = ["initialize", "session/new", "session/prompt"]
        if case == "explicit":
            cancelled = a.exchange(
                "wait for cancelled prompt", "session/cancel", {"sessionId": session},
                lambda f: f.get("id") == 3 and "method" not in f,
            )
            assert cancelled[-1]["result"]["stopReason"] == "cancelled"
            client_methods.append("session/cancel")
        result["original_exit"] = a.close()
        client_frames = [entry["frame"] for entry in transcript if entry.get("direction") == "client"]
        assert [frame["method"] for frame in client_frames] == client_methods
        agent_frames = [entry["frame"] for entry in transcript if entry.get("direction") == "agent"]
        assert permission_requests(agent_frames) == [permission]
        assert "did not stop" not in (root / "original.stderr").read_text()
        assert len(requests) == 1 and guard.read_bytes() == b"original guard bytes\n"

        code, states["rejected_after_termination"] = cli(command, "read rejected correction after termination", "steer-status", session, followup)
        rejection = states["rejected_after_termination"]
        assert code == 0 and (rejection["followup_id"], rejection["state"], rejection["reason"]) == (
            followup, "rejected", "owner_run_ended"), rejection
        original = journal(path)
        original_run, = [r for r in original if r["kind"] == "run_finished"]
        assert original_run["status"] == "cancelled"
        disposition, = [r for r in original if r["kind"] == "follow_up"]
        assert disposition["followup_id"] == followup and disposition["state"] == "rejected"
        assert disposition["run_id"] == original_run["run_id"] and "content" not in disposition
        approval, = [r for r in original if r["kind"] == "approval_decision"]
        assert approval["attempt_id"] == tool_id and approval["decision"] == "cancelled"
        tool_result, = [r for r in original if r["kind"] == "tool_result"]
        assert tool_result["attempt_id"] == tool_id and tool_result["status"] == "cancelled"
        assert not any(r["kind"] == "tool_attempt" for r in original)
        journal_after_termination = digest(path)
        cfg_after_termination = digest(cfg)

        b = Client("fresh", command, root / "fresh.stderr", transcript)
        clients.append(b)
        b.initialize()
        loaded = b.call(2, "session/load", {**session_params, "sessionId": session})
        assert not permission_requests(loaded)
        updates = [f["params"]["update"] for f in loaded if f.get("method") == "session/update"]
        assert any(u["sessionUpdate"] == "user_message_chunk" and u["content"]["text"] == first for u in updates)
        assert any(u["sessionUpdate"] == "tool_call_update" and u["toolCallId"] == tool_id
                   and u["status"] == "failed" for u in updates)
        assert digest(path) == journal_after_termination and len(requests) == 1
        continued = b.call(3, "session/prompt", prompt(session, fresh))
        assert continued[-1]["result"]["stopReason"] == "end_turn"
        assert not permission_requests(continued)
        chunks = [f["params"]["update"]["content"]["text"] for f in continued
                  if f.get("method") == "session/update"
                  and f["params"]["update"]["sessionUpdate"] == "agent_message_chunk"]
        assert "".join(chunks).strip() == marker, chunks
        result["fresh_exit"] = b.close()
        code, states["rejected_after_restart"] = cli(command, "read rejected correction after restart", "steer-status", session, followup)
        assert code == 0 and states["rejected_after_restart"] == rejection

        assert len(requests) == 2 and all("error" not in r for r in requests), requests
        assert all(r["response"]["model"] == model for r in requests)
        assert correction not in json.dumps(requests) and correction not in json.dumps(transcript)
        sent = requests[1]["request"]["messages"]
        assert sent[-1]["role"] == "user" and sent[-1]["content"] == fresh
        assert [m["content"] for m in sent if m["role"] == "user"] == [first, fresh]
        history_result, = [m for m in sent if m["role"] == "tool"]
        assert history_result["tool_call_id"] == tool_result["call_id"]
        assert history_result["content"].startswith("not executed:")
        final = journal(path)
        assert final[:len(original)] == original
        assert [r["status"] for r in final if r["kind"] == "run_finished"] == ["cancelled", "completed"]
        assert not any(r["kind"] in ["tool_attempt", "grants_changed"] for r in final)
        assert [r for r in final if r["kind"] == "follow_up"] == [disposition]
        assert guard.read_bytes() == b"original guard bytes\n" and digest(cfg) == cfg_after_termination
        assert [p.name for p in path.parent.glob("*.jsonl")] == [path.name]
        result.update(passed=True, reply="".join(chunks).strip(), journal_sha256=digest(path),
                      journal_after_termination_sha256=journal_after_termination, guard_sha256=digest(guard),
                      owner_run=original_run["run_id"], approval_tool_id=tool_id)
    finally:
        result["children"] = []
        cleanup_errors = []
        for client in clients:
            try:
                result["children"].append(client.cleanup())
            except (OSError, TimeoutError) as error:
                cleanup_errors.append(str(error))
        peer.shutdown()
        peer.server_close()
        write_json(root / "WIRE.json", requests)
        write_json(root / "ACP.json", transcript)
        result.update(requests=len(requests), upstream_requests=0, states=states)
        if cleanup_errors:
            result.update(passed=False, cleanup_errors=cleanup_errors)
        write_json(root / "RESULT.json", result)
        print(json.dumps(result))
        if cleanup_errors:
            raise RuntimeError(f"fixture cleanup failed: {cleanup_errors}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("case", choices=["explicit", "eof"])
    parser.add_argument("output", type=Path, help="new directory for isolated fixture evidence")
    args = parser.parse_args()
    run(args.binary.resolve(strict=True), args.case, args.output.resolve())
