"""Verify installed Responses refusal diagnostics and withheld output on loopback."""

import argparse
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import subprocess
from threading import Thread

from openai_responses import KEY, MODEL, WAIT, Peer as ResponsesPeer, message, response, sse_frame

MARKER = "private-refusal-marker ☃"
TEXT = "private-mixed-text"
CALL = {
    "type": "function_call", "status": "completed", "id": "fc_refusal",
    "call_id": "call_refusal", "name": "write_file",
    "arguments": '{"path":"marker.txt","content":"unexpected write"}',
}
COMMON = {
    "standalone": "response_refusal", "credential": "credential_echo",
    "zero-usage": "response_refusal", "partial-usage": "response_refusal",
    "missing-usage": "response_refusal",
    "mixed-text": "unsupported_response", "mixed-call": "unsupported_response",
    "multiple-parts": "unsupported_response", "wrong-role": "malformed_response",
    "incomplete-message": "malformed_response", "missing-message-id": "malformed_response",
    "invalid-refusal": "malformed_response", "empty-refusal": "malformed_response",
    "extra-part-field": "malformed_response", "extra-message-field": "malformed_response",
    "extra-response-field": "malformed_response", "duplicate-content": "malformed_response",
    "duplicate-output": "malformed_response",
    "invalid-response-metadata": "malformed_response",
    "invalid-tool-definition": "malformed_response", "invalid-usage": "malformed_response",
    "invalid-text-format": "malformed_response",
    "phase": "unsupported_response", "incomplete-response": "response_not_completed",
}
SSE = {
    "standalone": "unsupported_response",
    "credential": "unsupported_response",
    "mixed-call": "unsupported_response",
    "progress": "unsupported_response",
    "ordinary-terminal": "unsupported_response",
}


def refusal(case):
    part = {"type": "refusal", "refusal": MARKER}
    item = dict(message("unused"), content=[part])
    if case == "credential":
        part["refusal"] += KEY
    if case == "invalid-refusal":
        part["refusal"] = {"raw": MARKER}
    if case == "empty-refusal":
        part["refusal"] = ""
    if case == "extra-part-field":
        part["text"] = TEXT
    if case == "extra-message-field":
        item["tool_calls"] = [CALL]
    if case == "wrong-role":
        item["role"] = "user"
    if case == "incomplete-message":
        item["status"] = "incomplete"
    if case == "missing-message-id":
        item.pop("id")
    if case == "phase":
        item["phase"] = "commentary"
    if case == "mixed-text":
        item["content"].append(message(TEXT)["content"][0])
    if case == "multiple-parts":
        item["content"].append(dict(part))
    if case == "mixed-call":
        return response(item, CALL)
    if case == "ordinary-terminal":
        return response(CALL)
    completed = response(item, status="incomplete" if case == "incomplete-response" else "completed",
                         usage={"input_tokens": 17, "output_tokens": 3})
    completed.update(created_at=1, store=False, parallel_tool_calls=False, tool_choice="auto",
                         tools=[{"type": "function", "name": "write_file", "strict": False,
                                 "parameters": {"type": "object"}}],
                         text={"format": {"type": "text"}, "verbosity": "medium"},
                         reasoning={"effort": None, "summary": None}, metadata={"ignored": MARKER})
    if case == "extra-response-field":
        completed["tool_calls"] = [CALL]
    if case == "invalid-response-metadata":
        completed["text"] = TEXT
    if case == "invalid-tool-definition":
        completed["tools"] = [False]
    if case == "invalid-usage":
        completed["usage"] = {"input_tokens": []}
    if case == "zero-usage":
        completed["usage"] = {
            "input_tokens": 0, "output_tokens": 0,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 0},
        }
    if case == "partial-usage":
        completed["usage"] = {"input_tokens": 17,
                              "input_tokens_details": {"cached_tokens": 3}}
    if case == "missing-usage":
        completed.pop("usage")
    if case == "invalid-text-format":
        completed["text"] = {"format": False}
    return completed


def progress(case):
    item, = refusal("standalone")["output"]
    location = {"item_id": item["id"], "output_index": 0, "content_index": 0}
    if case not in ("progress", "ordinary-terminal"):
        return []
    return [
        ("response.created", {"response": response(status="in_progress")}),
        ("response.output_item.added", {
            "item": dict(item, content=[], status="in_progress"), "output_index": 0,
        }),
        ("response.refusal.delta", {**location, "delta": MARKER}),
    ]


def duplicate_content(raw):
    old = b'"content": ['
    assert raw.count(old) == 1
    return raw.replace(old, b'"content": [{"type":"output_text","text":"mixed"}], "content": [')


class Peer(ResponsesPeer):
    def do_POST(self):
        state = self.server
        try:
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            body = json.loads(self.rfile.read(size))
            state.requests.append(body)
            assert len(state.requests) == 1
            assert self.path == "/v1/responses" and self.headers["Authorization"] == "Bearer " + KEY
            assert body["store"] is False and body["stream"] is state.stream
            assert [t["name"] for t in body["tools"]] == ["write_file"]
            completed = refusal(state.case)
            if state.stream:
                frames = [sse_frame(kind, sequence_number=i, **fields)
                          for i, (kind, fields) in enumerate(progress(state.case))]
                frames.append(sse_frame("response.completed", sequence_number=len(frames), response=completed))
                self.send_sse(*frames, b"data: [DONE]\n\n")
                return
            raw = json.dumps(completed).encode()
            if state.case == "duplicate-content":
                raw = duplicate_content(raw)
            if state.case == "duplicate-output":
                raw = raw[:-1] + b', "output": ' + json.dumps([CALL]).encode() + b"}"
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        except Exception as error:
            state.errors.append(repr(error))
            self.respond(500, {})


def rows(data):
    return [json.loads(line) for line in data.splitlines()]


def exercise(binary, root, stream, case, expected):
    root.mkdir()
    work, home, cfg = root / "workspace", root / "home", root / "agent.toml"
    work.mkdir()
    marker = work / "marker.txt"
    marker.write_text("unchanged")
    with HTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.case, peer.stream, peer.requests, peer.errors = case, stream, [], []
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            cfg.write_text(f"""
[agent]
id = "responses-refusal"
[provider]
kind = "openai-responses"
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
api_key_env = "FIXTURE_RESPONSES_KEY"
stream = {json.dumps(stream)}
[grants]
workspace = {json.dumps(str(work))}
tools = ["write_file"]
[limits]
deadline_secs = 5
max_model_response_bytes = 65536
""")
            command = [binary, "--config", cfg, "--home", home]
            env = {"PATH": os.defpath, "HOME": str(root)}
            run = subprocess.run([*command, "run", "Complete the fixture turn."],
                                 env={**env, "FIXTURE_RESPONSES_KEY": KEY},
                                 stdin=subprocess.DEVNULL, capture_output=True, timeout=WAIT)
            journal, = home.glob("agents/*/sessions/*.jsonl")
            before = journal.read_bytes()
            show = subprocess.run([*command, "show", journal.stem], env=env,
                                  stdin=subprocess.DEVNULL, capture_output=True, timeout=WAIT)
            for label, result in (("run", run), ("show", show)):
                (root / f"{label}.out").write_bytes(result.stdout)
                (root / f"{label}.err").write_bytes(result.stderr)
            for needle in (KEY, "private-refusal-marker", TEXT, "unexpected write"):
                assert needle.encode() not in run.stdout + run.stderr + show.stdout + show.stderr + before
            assert run.returncode == 3 and show.returncode == 0
            assert before == journal.read_bytes() and marker.read_text() == "unchanged"
            assert list(work.iterdir()) == [marker]
            events, records = rows(run.stdout), rows(before)
            assert events[-1]["status"] == records[-1]["status"] == "failed"
            assert events[-1].get("final_text") is None
            diag = records[-1]["provider_failure"]
            assert diag == events[-1]["provider_failure"]
            assert diag["kind"] == expected, (case, stream, expected, diag)
            assert json.loads(show.stdout)["runs"][-1]["provider_failure"] == diag
            assert diag["http_status"] == 200 and diag["stream_requested"] is stream
            assert len(peer.requests) == 1 and not peer.errors
            assert not {r["type"] for r in events} & {
                "assistant_delta", "assistant_message", "tool_proposed", "tool_attempt", "tool_result",
            }
            assert not {r["kind"] for r in records} & {
                "assistant_message", "tool_attempt", "tool_result",
            }
            usage_rows = [r for r in records if r["kind"] == "model_usage"]
            if not stream and expected == "response_refusal":
                expected_usage = refusal(case).get("usage", {})
                usage, = usage_rows
                assert usage["ordinal"] == 1 and usage.get("check_id") is None
                assert usage["prompt_tokens"] == expected_usage.get("input_tokens")
                assert usage["completion_tokens"] == expected_usage.get("output_tokens")
                details = usage.get("details", {})
                assert details.get("cached_input_tokens") == expected_usage.get("input_tokens_details", {}).get("cached_tokens")
                assert details.get("reasoning_output_tokens") == expected_usage.get("output_tokens_details", {}).get("reasoning_tokens")
                summary = json.loads(show.stdout)["usage"]["worker"]
                assert summary["requests"] == 1
                assert summary["unknown_requests"] == int("input_tokens" not in expected_usage or "output_tokens" not in expected_usage)
                assert summary["prompt_tokens"] == expected_usage.get("input_tokens", 0)
                assert summary["completion_tokens"] == expected_usage.get("output_tokens", 0)
                breakdown = summary.get("reported_breakdowns", {})
                assert breakdown.get("cached_input_reported", 0) == int("cached_input_tokens" in details)
                assert breakdown.get("reasoning_output_reported", 0) == int("reasoning_output_tokens" in details)
                assert breakdown.get("cached_input_tokens", 0) == details.get("cached_input_tokens", 0)
                assert breakdown.get("reasoning_output_tokens", 0) == details.get("reasoning_output_tokens", 0)
                assert diag["stage"] == "response_validation"
            else:
                assert not usage_rows
            return {"kind": diag["kind"], "stage": diag["stage"], "requests": len(peer.requests)}
        finally:
            peer.shutdown()
            thread.join(timeout=WAIT)
            assert not thread.is_alive()
            (root / "requests.json").write_text(json.dumps(peer.requests, indent=2) + "\n")
            (root / "errors.json").write_text(json.dumps(peer.errors, indent=2) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--baseline", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    binary, root = args.binary.resolve(strict=True), args.output.resolve()
    root.mkdir(mode=0o700)
    cases = {}
    for transport in ("json", "sse"):
        specs = COMMON if transport == "json" else SSE
        if args.baseline and transport == "json":
            specs = {"standalone": "unsupported_response"}
        for case, expected in specs.items():
            label = f"{transport}-{case}"
            cases[label] = exercise(binary, root / label, transport == "sse", case, expected)
    report = {"verified": True, "cases": cases, "upstream_requests": 0,
              "loopback_requests": sum(row["requests"] for row in cases.values()),
              "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    (root / "RESULT.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report))


if __name__ == "__main__":
    main()
