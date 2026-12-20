"""Qualify an installed CLI's explicit MCP recall with synthetic loopback peers."""

import argparse
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
from threading import Event, Thread
import subprocess
import time

TOKEN = "Bearer synthetic-coding-credential"
OTHER_TOKEN = "Bearer synthetic-work-credential"
MODEL = "nh4-scripted"
RECALL = "mcp__memory__recall"
QUERY = "What is the recorded release marker for the fixture project?"
CALL = {"query": QUERY, "budget": "low", "max_tokens": 64,
        "tags": ["project:fixture"], "tags_match": "all_strict"}
FACT = {"id": "c62343f8-28d9-43ed-9a50-993a7cc7d382",
        "text": "The synthetic release marker is GLASS-THRUSH-729.",
        "fact_type": "world", "document_id": "fixture-decision-073",
        "chunk_id": "fixture-decision-073-0", "tags": ["project:fixture"],
        "metadata": {"source": "synthetic-decision-log"}}
RESULT = {"results": [FACT]}
SCHEMA = {"type": "object", "required": ["query"],
          "properties": {"query": {"type": "string"},
                         "budget": {"enum": ["low", "mid", "high"]},
                         "max_tokens": {"type": "integer"},
                         "tags": {"type": "array", "items": {"type": "string"}},
                         "tags_match": {"type": "string"}}}
CASES = ("scoped", "unconfigured", "wrong-scope", "refused", "auth-refused",
         "harness-denied", "timeout")
FACT_MARKERS = ("GLASS-THRUSH-729", FACT["id"], FACT["document_id"],
                FACT["chunk_id"], FACT["metadata"]["source"])


def dump(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def assert_no_fact(value):
    encoded = json.dumps(value)
    assert all(marker not in encoded for marker in FACT_MARKERS), encoded


class Peer(BaseHTTPRequestHandler):
    def setup(self):
        self.request.settimeout(3)
        super().setup()

    def log_message(self, *_):
        pass

    def body(self):
        size = int(self.headers["Content-Length"])
        assert 0 < size <= 65536
        return json.loads(self.rfile.read(size))

    def reply(self, status, body=None):
        raw = json.dumps(body).encode() if body is not None else b""
        self.send_response(status)
        if raw:
            self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        if raw:
            self.wfile.write(raw)


class ScopePeer(Peer):
    def auxiliary(self):
        s = self.server
        s.wire.append({"http": self.command, "path": self.path})
        self.reply(405)

    do_GET = do_DELETE = auxiliary

    def do_POST(self):
        s = self.server
        event = {"http": "POST", "path": self.path}
        s.wire.append(event)
        try:
            assert self.headers.get("Mcp-Session-Id") is None, "fixture peer is stateless"
            request = self.body()
            method = request["method"]
            event.update(method=method, rpc_id=request.get("id"), params=request.get("params"))
            assert self.path == s.route
            authorized = self.headers.get("Authorization") == TOKEN
            event["authorized"] = authorized
            if not authorized:
                assert s.case == "auth-refused" and self.headers.get("Authorization") == OTHER_TOKEN
                event["outcome"] = "credential refused"
                self.reply(401, {"error": "invalid fixture credential"})
                return
            response = {"jsonrpc": "2.0", "id": request.get("id")}
            if method == "server/discover":
                response["error"] = {"code": -32601, "message": "Method not found"}
            elif method == "initialize":
                response["result"] = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
                                      "serverInfo": {"name": "synthetic-hindsight", "version": "1.2.1-fixture"}}
            elif method == "notifications/initialized":
                self.reply(202)
                return
            elif method == "notifications/cancelled":
                assert s.case == "timeout"
                assert request["params"]["requestId"] == s.pending_recall
                self.reply(202)
                return
            elif method == "tools/list":
                response["result"] = {"tools": [
                    {"name": "recall", "description": "Search fixture memory", "inputSchema": SCHEMA,
                     "annotations": {"readOnlyHint": True}},
                    {"name": "reflect", "description": "Synthesize fixture memories",
                     "inputSchema": {"type": "object"},
                     "annotations": {"readOnlyHint": True}},
                ]}
            else:
                assert method == "tools/call", method
                params = request["params"]
                metadata = params.get("_meta", {})
                assert isinstance(metadata, dict), metadata
                event["progress_token_present"] = "progressToken" in metadata
                if event["progress_token_present"]:
                    assert type(metadata["progressToken"]) in (str, int), metadata
                assert {key: value for key, value in params.items() if key != "_meta"} == {
                    "name": "recall", "arguments": CALL,
                }, request
                s.call_received.set()
                if s.case == "timeout":
                    s.pending_recall = request["id"]
                    event["outcome"] = "held without headers or body"
                    try:
                        assert s.release.wait(8), "fixture did not release held recall"
                        self.close_connection = True
                    finally:
                        s.held_recall_closed.set()
                    return
                if s.case == "refused":
                    payload = {"error": "fixture recall refused by policy", "results": []}
                    event["outcome"] = "peer operation refusal"
                elif self.path == "/mcp/fixture-work/":
                    payload = {"results": []}
                    event["outcome"] = "no matching bank in the synthetic tenant"
                else:
                    assert s.case == "scoped", s.case
                    payload = RESULT
                    event["outcome"] = "one scoped fact"
                event["payload"] = payload
                # Single-bank recall returns a dict. This fixture uses the
                # legacy MCP JSON text representation of that payload.
                response["result"] = {"content": [{"type": "text", "text": json.dumps(payload)}]}
            self.reply(200, response)
        except Exception as error:
            s.errors.append(f"MCP {event.get('method', 'read')}: {error!r}")
            if not self.close_connection:
                self.reply(500, {"error": "MCP fixture mismatch"})


class ModelPeer(Peer):
    def do_POST(self):
        s = self.server
        try:
            request = self.body()
            s.wire.append(request)
            assert self.path == "/v1/chat/completions"
            assert request["model"] == MODEL
            assert TOKEN not in json.dumps(request) and OTHER_TOKEN not in json.dumps(request)
            names = [t["function"]["name"] for t in request.get("tools", [])]
            case = s.case
            step = len(s.wire)
            if step == 1:
                assert_no_fact(request)
                assert request["messages"][-1]["content"] == QUERY
                assert not any(e.get("method") == "tools/call" for e in s.mcp.wire)
                assert names == ([] if case == "unconfigured" else [RECALL]), names
                if case == "unconfigured":
                    message, finish = {"role": "assistant", "content": "Memory is unconfigured."}, "stop"
                else:
                    name = "mcp__memory__reflect" if case == "harness-denied" else RECALL
                    arguments = {} if case == "harness-denied" else CALL
                    message = {"role": "assistant", "tool_calls": [
                        {"id": "memory-call", "type": "function",
                         "function": {"name": name, "arguments": json.dumps(arguments)}}
                    ]}
                    finish = "tool_calls"
            else:
                assert step == 2 and case in {"scoped", "wrong-scope", "refused", "harness-denied"}, case
                result, = [m for m in request["messages"] if m["role"] == "tool"]
                assert result["tool_call_id"] == "memory-call"
                if case == "scoped":
                    assert json.loads(result["content"]) == RESULT
                    content = FACT["text"]
                else:
                    assert_no_fact(request)
                    if case == "wrong-scope":
                        assert json.loads(result["content"]) == {"results": []}
                    elif case == "refused":
                        assert json.loads(result["content"]) == {"error": "fixture recall refused by policy", "results": []}
                    else:
                        assert "denied by operator policy" in result["content"].lower()
                    content = "No fixture fact was returned."
                message, finish = {"role": "assistant", "content": content}, "stop"
            self.reply(200, {"model": MODEL, "choices": [{"message": message, "finish_reason": finish}],
                             "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}})
        except Exception as error:
            s.errors.append(f"model: {error!r}")
            self.reply(500, {"error": "scripted model mismatch"})


class FixtureServer(ThreadingHTTPServer):
    def __init__(self, handler, case):
        super().__init__(("127.0.0.1", 0), handler)
        self.case = case
        self.wire = []
        self.errors = []
        self.connections = 0
        self.thread = Thread(target=self.serve_forever, kwargs={"poll_interval": .05}, daemon=True)
        self.thread.start()

    def get_request(self):
        connection = super().get_request()
        self.connections += 1
        return connection

    def close_bounded(self):
        shutdown = Thread(target=self.shutdown, daemon=True)
        shutdown.start()
        shutdown.join(timeout=2)
        self.server_close()
        self.thread.join(timeout=2)
        assert not shutdown.is_alive() and not self.thread.is_alive(), f"{self.case}: server cleanup exceeded bound"


def launch(binary, config, home, workspace, env, case_dir):
    with (case_dir / "CLI.jsonl").open("wb") as out, (case_dir / "CLI.stderr").open("wb") as err:
        proc = subprocess.Popen([binary, "--config", config, "--home", home, "run", QUERY],
                                stdin=subprocess.DEVNULL, stdout=out, stderr=err, env=env, cwd=workspace)
    try:
        return proc.pid, proc.wait(timeout=10)
    except subprocess.TimeoutExpired as error:
        if proc.poll() is None:
            proc.kill()
        proc.wait(timeout=3)
        raise TimeoutError(f"{case_dir.name}: CLI PID {proc.pid} exceeded 10 seconds") from error


def verify(case, directory, mcp, model, exit_code):
    reads = [e for e in mcp.wire if e.get("method") == "tools/call"]
    expected_calls = int(case in {"scoped", "wrong-scope", "refused", "timeout"})
    expected_models = {"unconfigured": 1, "timeout": 1, "auth-refused": 0}.get(case, 2)
    assert not mcp.errors and not model.errors, (mcp.errors, model.errors)
    assert len(reads) == expected_calls and len(model.wire) == expected_models, (mcp.wire, model.wire)
    if case != "scoped":
        assert_no_fact(mcp.wire)
        assert_no_fact(model.wire)
    if case == "unconfigured":
        assert mcp.connections == 0 and mcp.wire == []
    if case not in {"unconfigured", "auth-refused"}:
        assert [e["method"] for e in mcp.wire if e.get("method") in
                ("server/discover", "initialize", "tools/list")] == ["server/discover", "initialize", "tools/list"]
        assert all(e["authorized"] for e in mcp.wire if e["http"] == "POST")
    events = [json.loads(line) for line in (directory / "CLI.jsonl").read_text().splitlines()]
    raw = list((directory / "home").glob("agents/*/sessions/*.jsonl"))
    if case == "auth-refused":
        assert mcp.wire and all(e.get("outcome") == "credential refused" for e in mcp.wire), mcp.wire
        # Hindsight's built-in tenant rejection has no WWW-Authenticate
        # challenge. rmcp classifies that differently from an OAuth challenge.
        assert exit_code == 2 and events[-1]["code"] == "mcp_handshake_failed" and not raw, events
        assert "HTTP 401 Unauthorized" in events[-1]["message"], events
        return {"outcome": "mcp_handshake_failed", "tool_results": 0, "tool_attempts": 0}
    journal, = raw
    records = [json.loads(line) for line in journal.read_text().splitlines()]
    assert TOKEN not in json.dumps(records) and OTHER_TOKEN not in json.dumps(records)
    terminal, = [r for r in records if r["kind"] == "run_finished"]
    attempts = [r for r in records if r["kind"] == "tool_attempt"]
    results = [r for r in records if r["kind"] == "tool_result"]
    assert len(attempts) == expected_calls
    if case == "timeout":
        assert exit_code == 7 and terminal["status"] == "uncertain" and not results
        assert "MCP call exceeded 1s" in terminal["reason"]
        assert mcp.call_received.is_set() and reads[0]["outcome"] == "held without headers or body"
        assert any(e["type"] == "tool_interrupted" for e in events)
    else:
        assert exit_code == 0 and terminal["status"] == "completed", events
        assert len(results) == int(case != "unconfigured"), results
        if results:
            assert results[0]["status"] == ("denied" if case == "harness-denied" else "ok")
    if case == "scoped":
        # Exercise the installed SDK's progress metadata on a successful read.
        assert reads[0]["progress_token_present"], reads
        assert json.loads(results[0]["content"]) == RESULT
        assert attempts[0]["attempt_id"] == results[0]["attempt_id"]
        assert attempts[0]["effect"] == "unknown"
    else:
        assert_no_fact(records)
    grants = records[0]["tools"]
    assert any(t.startswith("mcp_server:memory:operator@") for t in grants) == (case != "unconfigured")
    return {"outcome": terminal["status"], "tool_results": len(results), "tool_attempts": len(attempts),
            "tool_result_status": results[0]["status"] if results else None}


def run_case(binary, base, case):
    directory = base / case
    directory.mkdir(mode=0o700)
    workspace = directory / "work"
    workspace.mkdir()
    env_home = directory / "environment"
    env_home.mkdir()
    mcp = FixtureServer(ScopePeer, case)
    mcp.route = "/mcp/fixture-work/" if case == "wrong-scope" else "/mcp/fixture-coding/"
    mcp.call_received = Event()
    mcp.release = Event()
    mcp.held_recall_closed = Event()
    model = FixtureServer(ModelPeer, case)
    model.mcp = mcp
    config = directory / "agent.toml"
    config.write_text(f"""
[agent]
id = "nh4-fixture"
instructions = "Use only the scripted tools for this synthetic fact lookup."
[provider]
base_url = "http://127.0.0.1:{model.server_port}/v1"
model = "{MODEL}"
max_tokens = 128
[grants]
workspace = {json.dumps(str(workspace))}
tools = []
[limits]
deadline_secs = 8
max_turns = 2
max_tool_calls = 1
mcp_connect_timeout_secs = 3
mcp_call_timeout_secs = 1
mcp_max_result_bytes = 4096
""")
    if case != "unconfigured":
        with config.open("a") as f:
            f.write(f"""
[[mcp_servers]]
defer_tools = false
name = "memory"
transport = "http"
url = "http://127.0.0.1:{mcp.server_port}{mcp.route}"
header_value_env = "NH4_FIXTURE_AUTH"
[mcp_servers.tools]
recall = "allow"
""")
    env = {"HOME": str(env_home), "PATH": os.defpath, "NO_PROXY": "127.0.0.1",
           "NH4_FIXTURE_AUTH": OTHER_TOKEN if case == "auth-refused" else TOKEN}
    start = time.monotonic()
    result = {"passed": False, "case": case}
    cleanup = []
    try:
        pid, code = launch(binary, config, directory / "home", workspace, env, directory)
        result.update(pid=pid, exit_code=code, seconds=round(time.monotonic() - start, 4))
        result.update(verify(case, directory, mcp, model, code))
        result["passed"] = True
    finally:
        mcp.release.set()
        if case == "timeout" and mcp.call_received.is_set() and not mcp.held_recall_closed.wait(2):
            cleanup.append("timeout: held MCP request did not close within 2 seconds")
        for server in [mcp, model]:
            try:
                server.close_bounded()
            except AssertionError as error:
                cleanup.append(str(error))
        dump(directory / "MCP.json", mcp.wire)
        dump(directory / "MODEL.json", model.wire)
        result.update(peer_http_requests=len(mcp.wire), peer_connections=mcp.connections,
                      peer_calls=sum(e.get("method") == "tools/call" for e in mcp.wire),
                      model_requests=len(model.wire), peer_errors=mcp.errors, model_errors=model.errors,
                      cleanup_errors=cleanup)
        result["passed"] = result["passed"] and not (cleanup or mcp.errors or model.errors)
        dump(directory / "RESULT.json", result)
        if cleanup:
            raise RuntimeError(cleanup)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path, help="new directory for the isolated evidence")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    root = args.output.resolve()
    os.umask(0o077)
    root.mkdir(mode=0o700)
    results = [run_case(binary, root, case) for case in CASES]
    report = {"passed": all(r["passed"] for r in results),
              "installed_sha256": sha256(binary.read_bytes()).hexdigest(),
              "upstream_requests": 0, "cases": results}
    dump(root / "RESULT.json", report)
    print(json.dumps(report))
    if not report["passed"]:
        raise RuntimeError(f"one or more cases failed, see {root / 'RESULT.json'}")


if __name__ == "__main__":
    main()
