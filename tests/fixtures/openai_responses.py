"""Drive the installed CLI through synthetic Responses and Chat Completions peers."""

import argparse
import base64
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
from threading import Thread

from acp_approval_recovery import Client

MODEL = "scripted-model"
KEY = "synthetic-loopback-key"
TASK = "Read the fixture note."
CALL = {"type": "function_call", "id": "fc_item", "call_id": "call_note",
        "name": "read_file", "arguments": r'{"path":"n\u006fte.txt"}', "status": "completed"}
WAIT = 8
PNG64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC"
GIF64 = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7"
VISION_CASES = {"vision", "vision-invalid", "vision-image-limit", "vision-context-limit", "acp-vision"}


def image_refs(images):
    return [{"sha256": sha256(base64.b64decode(data)).hexdigest(), "mime": mime,
             "bytes": len(base64.b64decode(data))} for mime, data in images]


def response(*output, status="completed", usage=None):
    return {"object": "response", "id": "resp_fixture", "model": MODEL + "-served",
            "status": status, "output": list(output), "error": None, "incomplete_details": None,
            "usage": usage}


def sse_frame(kind, *, end="\r\n\r\n", sequence_number=0, **fields):
    event = {"type": kind, **fields}
    if sequence_number is not None:
        event["sequence_number"] = sequence_number
    data = json.dumps(event, ensure_ascii=False, indent=2)
    lines = [f"event: {kind}", *[f"data: {line}" for line in data.split("\n")]]
    return ("\r\n".join(lines) + end).encode()


def message(*parts):
    return {"type": "message", "id": "msg_fixture", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": part, "annotations": []} for part in parts]}


class Peer(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def setup(self):
        self.request.settimeout(WAIT)
        super().setup()

    def do_GET(self):
        self.server.errors.append("unexpected image URI fetch")
        self.respond(404, {})

    def do_POST(self):
        state = self.server
        try:
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            body = json.loads(self.rfile.read(size))
            n = len(state.requests)
            state.requests.append({"path": self.path, "body": body})
            assert self.headers["Authorization"] == "Bearer " + KEY
            if state.case == "default-chat":
                assert n == 0 and self.path == "/v1/chat/completions"
                assert "messages" in body and "input" not in body and "store" not in body
                self.respond(200, {"model": MODEL, "choices": [{"finish_reason": "stop",
                    "message": {"role": "assistant", "content": "Chat default."}}]})
                return
            assert self.path == "/v1/responses" and body["model"] == MODEL
            assert body["store"] is False and body["stream"] is state.case.startswith("sse-")
            assert body["parallel_tool_calls"] is False and body["max_output_tokens"] == 128
            assert not set(body) & {"messages", "conversation", "previous_response_id",
                                    "background", "include", "max_tokens"}
            assert body["input"][0]["role"] == "system"
            assert body["input"][0]["content"].endswith("\n\nUse only the configured workspace.")
            menus = body.get("tools", [])
            assert all(t["type"] == "function" and t["strict"] is False and
                       "description" in t and "parameters" in t and "function" not in t for t in menus)
            usage = {"input_tokens": 17, "output_tokens": 3, "total_tokens": 20,
                     "input_tokens_details": {"cached_tokens": 5}}
            if state.case.startswith("sse-"):
                self.respond_sse_case(n, body, menus, usage)
            elif state.case in {"vision", "acp-vision"}:
                assert not menus
                images = [("image/png", PNG64)]
                if state.case == "vision":
                    images.append(("image/gif", GIF64))
                    assert n in (0, 1)
                    if n == 1:
                        assert body["input"][-1] == {"role": "user", "content": "Continue."}
                else:
                    assert n == 0 and "/unused-image" not in json.dumps(body)
                part, = [m for m in body["input"]
                         if m["role"] == "user" and isinstance(m.get("content"), list)]
                assert part == {"role": "user", "content": [
                    {"type": "input_text", "text": TASK},
                    *[{"type": "input_image", "image_url": f"data:{mime};base64,{data}"}
                      for mime, data in images]]}, part
                self.respond(200, response(message("Image received."), usage=usage))
            elif state.case == "tool":
                assert [t["name"] for t in menus] == ["read_file"]
                if n == 0:
                    assert body["input"][-1] == {"role": "user", "content": TASK}
                    self.respond(200, response(CALL, usage=usage))
                elif n in (1, 2):
                    calls = [m for m in body["input"] if m.get("type") == "function_call"]
                    assert calls == [{k: CALL[k] for k in ("type", "call_id", "name", "arguments")}]
                    output, = [m for m in body["input"] if m.get("type") == "function_call_output"]
                    assert output == {"type": "function_call_output", "call_id": "call_note",
                                      "output": "fixture note\n"}
                    if n == 2:
                        assert body["input"][-2] == {"role": "assistant", "content": "Read it."}
                        assert body["input"][-1] == {"role": "user", "content": "Continue."}
                    self.respond(200, response(message("Read it."), usage={"output_tokens": 4}))
                else:
                    raise AssertionError("extra call")
            elif state.case == "ungranted":
                assert not menus
                if n == 0:
                    self.respond(200, response(CALL))
                else:
                    assert n == 1
                    assert body["input"][-1]["type"] == "function_call_output"
                    assert body["input"][-1]["call_id"] == "call_note"
                    assert "not granted" in body["input"][-1]["output"]
                    self.respond(200, response(message("Denied.")))
            elif state.case == "text":
                assert n == 0 and not menus
                self.respond(200, response(message("Hello", " there."), usage=usage))
            elif state.case == "redirect":
                assert n == 0
                self.respond(307, {"error": KEY}, location="/credential-sink")
            elif state.case == "hosted":
                assert n == 0
                self.respond(200, response(CALL, {"type": "web_search_call", "id": "ws_test"}))
            elif state.case == "incomplete":
                assert n == 0
                self.respond(200, response(CALL, status="incomplete"))
            elif state.case == "refusal":
                assert n == 0
                refused = dict(message("unused"), content=[{"type": "refusal", "refusal": KEY}])
                self.respond(200, response(refused))
            elif state.case == "missing-call-id":
                assert n == 0
                self.respond(200, response({k: v for k, v in CALL.items() if k != "call_id"}))
            elif state.case == "oversize":
                assert n == 0
                self.respond(200, response(message("x" * 3000)))
            elif state.case == "annotated":
                assert n == 0
                annotated = message("Referenced text.")
                annotated["content"][0]["annotations"] = [{"type": "url_citation",
                    "start_index": 0, "end_index": 10, "url": "https://example.invalid",
                    "title": "Fixture citation"}]
                self.respond(200, response(annotated))
            elif state.case == "key-in-text":
                assert n == 0
                self.respond(200, response(message(KEY[:9], KEY[9:])))
            elif state.case == "key-in-function":
                assert n == 0
                self.respond(200, response(dict(CALL, arguments=json.dumps({"path": KEY}))))
            elif state.case == "escaped-key":
                assert n == 0
                arguments = '{"path":"\\u%04x%s"}' % (ord(KEY[0]), KEY[1:])
                assert KEY not in arguments and json.loads(arguments)["path"] == KEY
                self.respond(200, response(dict(CALL, arguments=arguments)))
            elif state.case == "duplicate-key":
                assert n == 0
                arguments = '{"path":"\\u%04x%s","path":"note.txt"}' % (ord(KEY[0]), KEY[1:])
                pairs = json.loads(arguments, object_pairs_hook=list)
                assert KEY not in arguments and pairs == [("path", KEY), ("path", "note.txt")]
                self.respond(200, response(dict(CALL, arguments=arguments)))
            elif state.case == "logprobs":
                assert n == 0
                annotated = message("A token.")
                annotated["content"][0]["logprobs"] = [
                    {"token": "A", "logprob": -0.1, "bytes": [65], "top_logprobs": []}]
                self.respond(200, response(annotated))
            else:
                raise AssertionError("unexpected request for " + state.case)
        except Exception as error:
            state.errors.append(repr(error))

    def respond_sse_case(self, n, body, menus, usage):
        case = self.server.case
        completed_text = response(message("Ready ☃."), usage=usage)
        if case in {"sse-text", "sse-mixed-line-endings"}:
            assert n == 0 and not menus
            if case == "sse-mixed-line-endings":
                self.send_sse(b"\xef\xbb\xbf: keepalive\r",
                              sse_frame("response.completed", response=completed_text)
                              .replace(b"\r\n", b"\r"),
                              b"data: [DONE]\n\n")
                return
            text_item = completed_text["output"][0]
            text_part = text_item["content"][0]
            self.send_sse(
                sse_frame("response.created", response=response(status="in_progress"), sequence_number=0),
                sse_frame("response.in_progress", response=response(status="in_progress"), sequence_number=1),
                sse_frame("response.output_item.added", output_index=0, sequence_number=2,
                          item=dict(text_item, status="in_progress", content=[])),
                sse_frame("response.content_part.added", item_id="msg_fixture", content_index=0,
                          output_index=0, sequence_number=3, part=dict(text_part, text="")),
                sse_frame("response.output_text.delta", item_id="msg_fixture", content_index=0,
                          output_index=0, delta=KEY, logprobs=[], sequence_number=4),
                sse_frame("response.output_text.done", item_id="msg_fixture", content_index=0,
                          output_index=0, text=text_part["text"], logprobs=[], sequence_number=5),
                sse_frame("response.content_part.done", item_id="msg_fixture", content_index=0,
                          output_index=0, sequence_number=6, part=text_part),
                sse_frame("response.output_item.done", output_index=0, item=text_item, sequence_number=7),
                sse_frame("response.completed", response=completed_text, sequence_number=8),
                b"data: [DONE]\n\n",
            )
            return
        if case == "sse-tool":
            assert [tool["name"] for tool in menus] == ["read_file"]
            if n == 0:
                self.send_sse(
                    sse_frame("response.output_item.added", output_index=0,
                              item=dict(CALL, arguments="", status="in_progress")),
                    sse_frame("response.function_call_arguments.delta", item_id="fc_item", output_index=0,
                              delta=CALL["arguments"], sequence_number=1),
                    sse_frame("response.function_call_arguments.done", item_id="fc_item", output_index=0,
                              arguments=CALL["arguments"], sequence_number=2),
                    sse_frame("response.output_item.done", output_index=0, item=CALL, sequence_number=3),
                    sse_frame("response.completed", response=response(CALL, usage=usage), sequence_number=4),
                )
            else:
                assert n == 1
                call, output = body["input"][-2:]
                assert call == {k: CALL[k] for k in ("type", "call_id", "name", "arguments")}
                assert output == {"type": "function_call_output", "call_id": "call_note",
                                  "output": "fixture note\n"}
                self.send_sse(sse_frame("response.completed", response=completed_text))
            return

        assert n == 0 and [tool["name"] for tool in menus] == ["read_file"]
        provisional = sse_frame("response.output_item.done", output_index=0, item=CALL)
        if case == "sse-json":
            self.respond(200, response(CALL))
            return
        if case == "sse-redirect":
            self.respond(307, {"error": KEY}, location="/credential-sink")
            return
        if case == "sse-eof":
            self.send_sse(provisional)
            return
        if case == "sse-cut-terminal":
            self.send_sse(provisional, sse_frame("response.completed", end="\r\n", response=response(CALL)))
            return
        if case == "sse-done":
            self.send_sse(provisional, b"data: [DONE]\n\n")
            return
        if case in {"sse-failed", "sse-incomplete"}:
            status = case.removeprefix("sse-")
            terminal = dict(response(CALL, status=status), error={"message": KEY})
            self.send_sse(provisional, sse_frame(f"response.{status}", response=terminal))
            return
        if case == "sse-status":
            self.send_sse(provisional, sse_frame("response.completed", response=response(CALL, status="incomplete")))
            return
        if case == "sse-error":
            self.send_sse(provisional, sse_frame("error", message=KEY))
            return
        if case == "sse-key":
            echo = response(message(KEY[:9], KEY[9:]))
            self.send_sse(sse_frame("response.completed", response=echo))
            return
        if case == "sse-refusal":
            refused = dict(message("unused"), content=[{"type": "refusal", "refusal": KEY}])
            self.send_sse(sse_frame("response.completed", response=response(refused)))
            return
        if case == "sse-malformed":
            self.send_sse(provisional, b"event: response.completed\ndata: {\n\n")
            return
        if case == "sse-malformed-progress":
            self.send_sse(sse_frame("response.output_text.delta", item_id="msg_fixture", content_index=0,
                                    output_index=0, delta=42, logprobs=[]),
                          sse_frame("response.completed", response=response(CALL), sequence_number=1))
            return
        if case == "sse-missing-logprobs":
            self.send_sse(sse_frame("response.output_text.delta", item_id="msg_fixture", content_index=0,
                                    output_index=0, delta="progress"),
                          sse_frame("response.completed", response=response(CALL), sequence_number=1))
            return
        if case == "sse-lifecycle-mismatch":
            self.send_sse(sse_frame("response.queued", response=response(status="in_progress")),
                          sse_frame("response.completed", response=response(CALL), sequence_number=1))
            return
        if case == "sse-async-progress":
            self.send_sse(sse_frame("response.output_item.done", output_index=0,
                                    item={**CALL, "async": True}),
                          sse_frame("response.completed", response=response(CALL), sequence_number=1))
            return
        if case == "sse-done-in-progress":
            self.send_sse(sse_frame("response.output_item.done", output_index=0,
                                    item=dict(CALL, status="in_progress")),
                          sse_frame("response.completed", response=response(CALL), sequence_number=1))
            return
        if case == "sse-invalid-arguments":
            self.send_sse(sse_frame("response.completed", response=response(dict(CALL, arguments="{"))))
            return
        if case == "sse-mismatch":
            mismatch = sse_frame("response.completed", response=response(CALL))
            self.send_sse(mismatch.replace(b"event: response.completed", b"event: response.output_item.done"))
            return
        if case == "sse-wrong-id":
            self.send_sse(
                sse_frame("response.created", response=response(status="in_progress")),
                sse_frame("response.completed",
                          response=dict(response(CALL), id="resp_different")),
            )
            return
        if case == "sse-missing-sequence":
            self.send_sse(sse_frame("response.completed", response=response(CALL), sequence_number=None))
            return
        if case == "sse-trailing-error":
            self.send_sse(sse_frame("response.completed", response=response(CALL)),
                          sse_frame("error", message=KEY))
            return
        if case == "sse-trailing-cr-error":
            self.send_sse(sse_frame("response.completed", response=response(CALL)),
                          b': keepalive\revent: error\rdata: {"type":"error","sequence_number":1}\r\n\r\n')
            return
        if case == "sse-bom-mismatch":
            completed = sse_frame("response.completed", response=response(CALL))
            self.send_sse(b"\xef\xbb\xbf" + completed.replace(
                b"event: response.completed", b"event: response.failed", 1))
            return
        if case == "sse-trailing-cut":
            self.send_sse(sse_frame("response.completed", response=response(CALL)),
                          b"data: {")
            return
        if case == "sse-trailing-limit":
            self.send_sse(sse_frame("response.completed", response=response(CALL)),
                          b": " + b"x" * 1500 + b"\r\n\r\n")
            return
        if case == "sse-limit":
            self.send_sse(b": " + b"x" * 1500 + b"\r\n\r\n",
                          sse_frame("response.completed", response=response(CALL)))
            return
        raise AssertionError("unexpected SSE case " + case)

    def send_sse(self, *frames):
        raw = b"".join(frames)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Connection", "close")
        self.close_connection = True
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        # Split frame boundaries and the UTF-8 character without relying on TCP timing.
        cuts = {0, len(raw), *range(1, len(raw), 37)}
        snowman = raw.find("☃".encode())
        if snowman != -1:
            cuts.add(snowman + 1)
        positions = sorted(cuts)
        try:
            for start, end in zip(positions, positions[1:]):
                chunk = raw[start:end]
                self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n")
            self.wfile.write(b"0\r\n\r\n")
        except (BrokenPipeError, ConnectionResetError):
            # The client can close as soon as validation fails.
            pass

    def respond(self, status, body, location=None):
        raw = json.dumps(body).encode()
        self.send_response(status)
        if location is not None:
            self.send_header("Location", location)
        self.send_header("Content-Type", "application/json")
        self.send_header("Connection", "close")
        self.close_connection = True
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


CONFIG_REFUSALS = {
    "missing-reference": ("", "config_invalid"),
    "missing-key": ("", "missing_credential"),
    "extras": ("extra_body = { store = true }", "unsupported"),
    "temperature": ("temperature = 1", "unsupported"),
    "cleartext": ("", "config_invalid"),
    "query": ("", "config_invalid"),
    "image": ("", "unsupported_media"),
    "vision-invalid": ("", "invalid_image"),
    "vision-image-limit": ("", "invalid_image"),
}
REMOTE_REFUSALS = {
    "redirect": "http_status", "hosted": "unsupported_response",
    "incomplete": "response_not_completed", "refusal": "credential_echo",
    "missing-call-id": "malformed_response", "oversize": "response_too_large",
    "annotated": "unsupported_response", "key-in-text": "credential_echo",
    "key-in-function": "credential_echo",
    "escaped-key": "credential_echo", "duplicate-key": "credential_echo",
    "logprobs": "unsupported_response",
    "sse-json": "unexpected_content_type", "sse-redirect": "http_status",
    "sse-eof": "stream_incomplete",
    "sse-cut-terminal": "stream_incomplete", "sse-done": "malformed_response",
    "sse-failed": "response_not_completed", "sse-incomplete": "response_not_completed",
    "sse-status": "response_not_completed", "sse-error": "stream_error",
    "sse-key": "credential_echo", "sse-refusal": "unsupported_response",
    "sse-malformed": "malformed_response", "sse-mismatch": "malformed_response",
    "sse-malformed-progress": "malformed_response", "sse-invalid-arguments": "malformed_response",
    "sse-missing-logprobs": "malformed_response", "sse-lifecycle-mismatch": "malformed_response",
    "sse-async-progress": "unsupported_response",
    "sse-done-in-progress": "malformed_response",
    "sse-wrong-id": "malformed_response",
    "sse-missing-sequence": "malformed_response", "sse-trailing-error": "malformed_response",
    "sse-trailing-cr-error": "malformed_response", "sse-bom-mismatch": "malformed_response",
    "sse-trailing-cut": "stream_incomplete", "sse-trailing-limit": "response_too_large",
    "sse-limit": "response_too_large",
}


def qualify_acp(binary, cfg, home, work, root, env, peer, enabled):
    transcript = []
    client = Client("responses-image", [binary, "--config", cfg, "--home", home],
                    root / "acp.err", transcript, env=env)
    try:
        def call(id_, method, params):
            return client.exchange(method, method, params,
                                   lambda frame: frame.get("id") == id_, id_, WAIT)[-1]

        init = call(1, "initialize", {"protocolVersion": 1})
        capabilities = init["result"]["agentCapabilities"]["promptCapabilities"]
        assert capabilities.get("image", False) is enabled
        new = call(2, "session/new", {"cwd": str(work), "mcpServers": []})
        session = new["result"]["sessionId"]
        journal = home / "agents" / "response-fixture" / "sessions" / f"{session}.jsonl"
        before = journal.read_bytes()
        uri = f"http://127.0.0.1:{peer.server_port}/unused-image"

        def prompt(id_, data, mime):
            return call(id_, "session/prompt", {"sessionId": session, "prompt": [
                {"type": "text", "text": TASK},
                {"type": "image", "data": data, "mimeType": mime, "uri": uri}]})

        if enabled:
            assert prompt(3, "", "image/png")["error"]["code"] == -32602
            assert prompt(4, PNG64, "image/jpeg")["error"]["code"] == -32602
        else:
            assert prompt(3, PNG64, "image/png")["error"]["code"] == -32602
        assert not peer.requests and journal.read_bytes() == before
        if enabled:
            assert prompt(5, PNG64, "image/png")["result"]["stopReason"] == "end_turn"
            rows = [json.loads(line) for line in journal.read_bytes().splitlines()]
            user, = [row for row in rows if row["kind"] == "user_message"]
            assert user["images"] == image_refs([("image/png", PNG64)])
            assert PNG64.encode() not in journal.read_bytes()
            assert len(peer.requests) == 1
        client.close(timeout=WAIT)
    finally:
        client.cleanup()
        (root / "acp.json").write_text(json.dumps(transcript, indent=2) + "\n")


def qualify_cli_vision(journal, cfg, command, peer, original):
    session = journal.stem
    first = journal.read_bytes()
    rows = [json.loads(line) for line in first.splitlines()]
    user, = [row for row in rows if row["kind"] == "user_message"]
    images = [("image/png", PNG64), ("image/gif", GIF64)]
    assert user["images"] == image_refs(images)
    paths = [journal.with_suffix(".images") / image["sha256"] for image in user["images"]]
    for path, (_, data) in zip(paths, images):
        assert path.read_bytes() == base64.b64decode(data)
        assert data.encode() not in first
    caps = json.loads(command("capabilities", "capabilities").stdout)
    assert caps["provider"]["vision"] is True
    assert caps["images"]["wire"] == "OpenAI Responses input_image data URLs"
    resumed = command("resume", "run", "--session", session, "Continue.")
    assert resumed.returncode == 0 and journal.read_bytes().startswith(first), resumed
    before = journal.read_bytes()
    preview = command("preview", "context", "preview", "--session", session, "Offline.",
                      with_key=False)
    assert preview.returncode == 0, preview
    try:
        cfg.write_text(original.replace("vision = true", "vision = false"))
        refused = command("disabled-history", "run", "--session", session, "Continue.")
        assert refused.returncode != 0 and json.loads(refused.stdout)["code"] == "unsupported_media"
    finally:
        cfg.write_text(original)
    paths[0].unlink()
    refused = command("missing-sidecar", "run", "--session", session, "Continue.")
    assert refused.returncode != 0 and json.loads(refused.stdout)["code"] == "session_invalid"
    assert len(peer.requests) == 2 and journal.read_bytes() == before


def qualify(binary, root, peer, case):
    root.mkdir()
    work = root / "work"
    work.mkdir()
    (work / "note.txt").write_text("fixture note\n")
    cfg = root / "agent.toml"
    home = root / "data"
    base = f"http://127.0.0.1:{peer.server_port}/v1"
    if case == "cleartext":
        base = "http://example.invalid/v1"
    elif case == "query":
        base += "?unsupported=1"
    tools = ["read_file"] if case in {
        "tool", "hosted", "incomplete", "missing-call-id", "key-in-function", "escaped-key",
        "duplicate-key",
    } else []
    if case == "sse-tool" or (case.startswith("sse-") and case in REMOTE_REFUSALS):
        tools = ["read_file"]
    stream = "stream = true" if case.startswith("sse-") else ""
    selector = '' if case == "default-chat" else 'kind = "openai-responses"'
    key_ref = '' if case == "missing-reference" else 'api_key_env = "FIXTURE_RESPONSES_KEY"'
    vision = "vision = true" if case in VISION_CASES else ""
    image_limit = "max_image_bytes = 1024" if case == "vision-image-limit" else ""
    context_limit = "max_context_bytes = 360" if case == "vision-context-limit" else ""
    config = f"""
[agent]
id = "response-fixture"
instructions = "Use only the configured workspace."
[provider]
{selector}
base_url = {json.dumps(base)}
model = "{MODEL}"
{key_ref}
max_tokens = 128
{vision}
{stream}
{CONFIG_REFUSALS.get(case, ("", ""))[0]}
[grants]
workspace = {json.dumps(str(work))}
tools = {json.dumps(tools)}
[limits]
deadline_secs = 5
max_model_response_bytes = {1024 if case in {"oversize", "sse-limit", "sse-trailing-limit"} else 32768}
{image_limit}
{context_limit}
"""
    cfg.write_text(config)
    env = {"PATH": os.defpath, "HOME": str(root)}
    if case != "missing-key":
        env["FIXTURE_RESPONSES_KEY"] = KEY
    peer.case, peer.requests, peer.errors = case, [], []

    def command(phase, *args, with_key=True):
        environ = env if with_key else {"PATH": os.defpath, "HOME": str(root)}
        result = subprocess.run([binary, "--config", cfg, "--home", home, *args],
                                env=environ, stdin=subprocess.DEVNULL, capture_output=True, timeout=WAIT)
        (root / f"{phase}.out").write_bytes(result.stdout)
        (root / f"{phase}.err").write_bytes(result.stderr)
        assert KEY.encode() not in result.stdout + result.stderr
        return result

    if case.startswith("acp-"):
        qualify_acp(binary, cfg, home, work, root, env, peer, case == "acp-vision")
        assert not peer.errors, (case, peer.errors)
        (root / "requests.json").write_text(json.dumps(peer.requests, indent=2) + "\n")
        return len(peer.requests)

    cmd = ["run", TASK]
    if case == "image" or case in VISION_CASES:
        png = root / "image.png"
        raw = base64.b64decode(PNG64)
        if case == "vision-invalid":
            raw = b"non-image bytes"
        elif case == "vision-image-limit":
            raw += bytes(1025 - len(raw))
        png.write_bytes(raw)
        cmd += ["--image", png]
        if case == "vision":
            gif = root / "second.gif"
            gif.write_bytes(base64.b64decode(GIF64))
            cmd += ["--image", gif]
    result = command("run", *cmd)
    if case in CONFIG_REFUSALS:
        code = CONFIG_REFUSALS[case][1]
        assert result.returncode != 0 and json.loads(result.stdout)["code"] == code, (case, result)
        assert not peer.requests and not list(home.glob("agents/*/sessions/*.jsonl"))
    elif case == "vision-context-limit":
        terminal = json.loads(result.stdout.splitlines()[-1])
        assert result.returncode == 6 and terminal["reason"] == "max_context_bytes", result
        limit = terminal["context_limit"]
        assert limit["system_bytes"] + len(TASK.encode()) <= 360 < limit["request_bytes"]
        assert limit["latest_user_bytes"] > len(TASK.encode()) and not peer.requests
    else:
        if case not in REMOTE_REFUSALS:
            assert result.returncode == 0, (case, result.stdout, result.stderr, peer.errors)
        journal, = home.glob("agents/*/sessions/*.jsonl")
        rows = [json.loads(line) for line in journal.read_bytes().splitlines()]
        assert KEY.encode() not in journal.read_bytes()
        assert rows[0]["provider"] == ("openai-compat" if case == "default-chat" else "openai-responses")
        attempts = [r["name"] for r in rows if r["kind"] == "tool_attempt"]
        if case.startswith("sse-"):
            assert not any(json.loads(line).get("type") == "assistant_delta"
                           for line in result.stdout.splitlines())
        if case in REMOTE_REFUSALS:
            assert result.returncode != 0 and len(peer.requests) == 1 and not attempts, case
            diag = rows[-1]["provider_failure"]
            assert diag["kind"] == REMOTE_REFUSALS[case], (case, diag)
            assert diag["http_status"] == (307 if case in {"redirect", "sse-redirect"} else 200)
            if case.startswith("sse-"):
                assert diag["stream_requested"] is True
                assert not any(r["kind"] in {"assistant_message", "model_usage"} for r in rows)
                assert not any(json.loads(line).get("type") == "tool_proposed"
                               for line in result.stdout.splitlines())
        else:
            assert result.returncode == 0 and rows[-1]["status"] == "completed", (case, result)
            if case == "vision":
                qualify_cli_vision(journal, cfg, command, peer, config)
            elif case in {"sse-text", "sse-tool", "sse-mixed-line-endings"}:
                expected = 2 if case == "sse-tool" else 1
                assert len(peer.requests) == expected
                assert attempts == (["read_file"] if case == "sse-tool" else [])
                assert any(row.get("content") == "Ready ☃." for row in rows)
                fields = [(r["prompt_tokens"], r["completion_tokens"])
                          for r in rows if r["kind"] == "model_usage"]
                assert fields == [(17, 3)] * expected
                caps = json.loads(command("capabilities", "capabilities").stdout)["provider"]
                assert caps["streaming"] is True
            elif case == "tool":
                assert attempts == ["read_file"]
                resumed = command("resume", "run", "--session", journal.stem, "Continue.")
                assert resumed.returncode == 0, resumed
                before = journal.read_bytes()
                shown = command("show", "show", journal.stem, with_key=False)
                assert shown.returncode == 0 and journal.read_bytes() == before, shown
                usage = json.loads(shown.stdout)["usage"]["worker"]
                assert usage == {
                    "requests": 3, "prompt_tokens": 17, "completion_tokens": 11,
                    "unknown_requests": 2,
                    "reported_breakdowns": {
                        "cached_input_tokens": 5, "cached_input_reported": 1,
                        "reasoning_output_tokens": 0, "reasoning_output_reported": 0,
                    },
                }
                preview = command("preview", "context", "preview", "--session", journal.stem,
                                  "Offline inspection.", with_key=False)
                assert preview.returncode == 0 and journal.read_bytes() == before, preview
                capabilities = command("capabilities", "capabilities")
                caps = json.loads(capabilities.stdout)["provider"]
                assert capabilities.returncode == 0 and caps["provider"] == "openai-responses"
                assert caps["tool_calls"] and not caps["streaming"] and not caps["vision"]
                original = cfg.read_text()
                try:
                    cfg.write_text(original.replace('kind = "openai-responses"', 'kind = "openai-compat"'))
                    wrong = command("provider-mismatch", "run", "--session", journal.stem, "Continue.")
                    assert wrong.returncode != 0 and json.loads(wrong.stdout)["code"] == "provider_mismatch"
                    assert journal.read_bytes() == before
                finally:
                    cfg.write_text(original)
                assert len(peer.requests) == 3
            elif case == "ungranted":
                assert not attempts and len(peer.requests) == 2
            else:
                assert not attempts and len(peer.requests) == 1
                if case == "text":
                    usage, = [r for r in rows if r["kind"] == "model_usage"]
                    assert usage["prompt_tokens"] == 17 and usage["completion_tokens"] == 3
                    assert usage["served_model"] == MODEL + "-served"
                    assert any(r.get("content") == "Hello there." for r in rows)
    assert not peer.errors, (case, peer.errors)
    (root / "requests.json").write_text(json.dumps(peer.requests, indent=2) + "\n")
    return len(peer.requests)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    cases = ["sse-text", "sse-tool", "sse-mixed-line-endings",
             "vision", "acp-vision", "acp-image-disabled", "vision-context-limit",
             "text", "tool", "ungranted", "default-chat", *REMOTE_REFUSALS, *CONFIG_REFUSALS]
    parser.add_argument("--case", choices=cases)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    root = args.output.resolve()
    root.mkdir(mode=0o700)
    os.umask(0o077)
    if args.case:
        cases = [args.case]
    with ThreadingHTTPServer(("127.0.0.1", 0), Peer) as peer:
        listener = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        listener.start()
        try:
            calls = {case: qualify(binary, root / case, peer, case) for case in cases}
            result = {"verified": True, "cases": calls, "loopback_requests": sum(calls.values()),
                      "upstream_requests": 0, "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
            (root / "RESULT.json").write_text(json.dumps(result, indent=2) + "\n")
            print(json.dumps(result, indent=2))
        finally:
            peer.shutdown()
            listener.join(timeout=WAIT)
            assert not listener.is_alive()


if __name__ == "__main__":
    main()
