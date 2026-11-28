"""Verify installed Responses text-then-function decoding and replay on loopback."""

import argparse
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import subprocess
from threading import Thread

from openai_responses import KEY, MODEL, WAIT, Peer as ResponsesPeer, message, response, sse_frame

TASK = "Write the fixture artifact."
CONTINUE = "Confirm that the artifact is already present."
TEXT = "Writing the fixture. ☃"
FINAL = "Turn completed."
RESUMED = "The session continued."
ARTIFACT = "The mixed turn ran once.\n"
CALL = {"type": "function_call", "id": "fc_mixed", "call_id": "call_mixed",
        "name": "write_file", "arguments": r'{"path":"artif\u0061ct.txt","content":"The mixed turn ran once.\n"}',
        "status": "completed"}
USAGE = {"input_tokens": 17, "output_tokens": 3}
RESULT_STATUS = {"allowed": "ok", "denied": "denied", "invalid-parameter": "error"}
REFUSALS = {
    "reversed": "unsupported_response", "phase": "unsupported_response",
    "second-call": "unsupported_response", "second-message": "unsupported_response",
    "hosted": "unsupported_response", "refusal": "unsupported_response",
    "async": "unsupported_response", "incomplete-message": "malformed_response",
    "missing-call-id": "malformed_response", "invalid-json": "malformed_response",
    "non-object": "malformed_response", "key-text": "credential_echo",
    "key-argument": "credential_echo", "trailing-error": "malformed_response",
}


def output(case):
    text, call = message("Writing the fixture. ", "☃"), dict(CALL)
    if case == "reversed":
        return [call, text]
    if case == "second-call":
        return [text, call, dict(call, call_id="call_extra")]
    if case == "second-message":
        return [text, message("Another message."), call]
    if case == "phase":
        text["phase"] = "commentary"
    elif case == "hosted":
        call = {"type": "web_search_call", "id": "ws_test", "status": "completed"}
    elif case == "refusal":
        text["content"] = [{"type": "refusal", "refusal": KEY}]
    elif case == "async":
        call["async"] = True
    elif case == "incomplete-message":
        text["status"] = "incomplete"
    elif case == "missing-call-id":
        del call["call_id"]
    elif case == "invalid-json":
        call["arguments"] = "{"
    elif case == "non-object":
        call["arguments"] = "[]"
    elif case == "invalid-parameter":
        call["arguments"] = '{"path":42,"content":"invalid"}'
    elif case == "key-text":
        text = message(KEY[:9], KEY[9:])
    elif case == "key-argument":
        encoded = "\\u%04x%s" % (ord(KEY[0]), KEY[1:])
        call["arguments"] = '{"path":"%s","path":"artifact.txt","content":"unsafe"}' % encoded
        assert KEY not in call["arguments"]
        assert (json.loads(call["arguments"], object_pairs_hook=list)[0]) == ("path", KEY)
    return [text, call]


class Peer(ResponsesPeer):
    def do_POST(self):
        state = self.server
        try:
            assert self.path == "/v1/responses" and self.headers["Authorization"] == "Bearer " + KEY
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            body = json.loads(self.rfile.read(size))
            index = len(state.requests)
            state.requests.append(body)
            assert body["model"] == MODEL and body["store"] is False and body["stream"] is state.stream
            assert body["parallel_tool_calls"] is False
            assert not set(body) & {"previous_response_id", "conversation", "background"}
            assert [t["name"] for t in body.get("tools", [])] == (
                [] if state.case == "denied" else ["write_file"]
            )
            inputs = body["input"]
            assert inputs[0]["role"] == "system" and inputs[1] == {"role": "user", "content": TASK}
            progress = []
            if index == 0:
                assert len(inputs) == 2
                items = output(state.case)
                if state.stream and state.case in RESULT_STATUS:
                    progress = [
                        sse_frame("response.created", response=response(status="in_progress")),
                        sse_frame("response.output_item.done", item=items[0], output_index=0,
                                  sequence_number=1),
                        sse_frame("response.output_item.added", output_index=1, sequence_number=2,
                                  item=dict(items[1], status="in_progress", arguments="")),
                        sse_frame("response.function_call_arguments.delta", item_id=CALL["id"],
                                  output_index=1, delta=items[1]["arguments"], sequence_number=3),
                        sse_frame("response.output_item.done", item=items[1], output_index=1,
                                  sequence_number=4),
                    ]
            else:
                assert state.case in RESULT_STATUS and index in (1, 2)
                assert inputs[2] == {"role": "assistant", "content": TEXT}
                call = output(state.case)[1]
                assert inputs[3] == {k: call[k] for k in ("type", "call_id", "name", "arguments")}
                result = inputs[4]
                assert result["type"] == "function_call_output" and result["call_id"] == CALL["call_id"]
                if state.case == "allowed":
                    assert result["output"] == f"wrote {len(ARTIFACT.encode())} bytes"
                else:
                    assert ("not granted" if state.case == "denied" else "path") in result["output"]
                if index == 1:
                    assert len(inputs) == 5
                    items = [message(FINAL)]
                else:
                    assert state.case == "allowed" and inputs[5:] == [
                        {"role": "assistant", "content": FINAL},
                        {"role": "user", "content": CONTINUE},
                    ]
                    items = [message(RESUMED)]
            complete = response(*items, usage=USAGE)
            if state.stream:
                terminal = sse_frame("response.completed", response=complete,
                                     sequence_number=len(progress))
                tail = [sse_frame("error", message=KEY, sequence_number=1)] if state.case == "trailing-error" else []
                self.send_sse(*progress, terminal, *tail)
            else:
                self.respond(200, complete)
        except Exception as error:
            state.errors.append(repr(error))
            self.respond(500, {})


def rows(data):
    return [json.loads(line) for line in data.splitlines()]


def run(binary, root, case, stream):
    root.mkdir()
    work, home, cfg = root / "workspace", root / "home", root / "agent.toml"
    work.mkdir()
    artifact = work / "artifact.txt"
    env = {"PATH": os.defpath, "HOME": str(root), "FIXTURE_RESPONSES_KEY": KEY}
    with HTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.case, peer.stream, peer.requests, peer.errors = case, stream, [], []
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            cfg.write_text(f"""
[agent]
id = "responses-text-call"
instructions = "Use only the configured workspace."
[provider]
kind = "openai-responses"
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
api_key_env = "FIXTURE_RESPONSES_KEY"
stream = {json.dumps(stream)}
[grants]
workspace = {json.dumps(str(work))}
tools = {json.dumps([] if case == "denied" else ["write_file"])}
[limits]
deadline_secs = 5
max_turns = 3
max_tool_calls = 1
""")

            def cli(phase, *args):
                result = subprocess.run(
                    [binary, "--config", cfg, "--home", home, *args], env=env,
                    stdin=subprocess.DEVNULL, capture_output=True, timeout=WAIT,
                )
                (root / (phase + ".out")).write_bytes(result.stdout)
                (root / (phase + ".err")).write_bytes(result.stderr)
                assert KEY.encode() not in result.stdout + result.stderr
                return result.returncode, rows(result.stdout)

            status, events = cli("run", "run", TASK)
            path, = home.glob("agents/*/sessions/*.jsonl")
            before = path.read_bytes()
            assert KEY.encode() not in before and not peer.errors, peer.errors
            records = rows(before)
            names = [event["type"] for event in events]
            assert "assistant_delta" not in names
            if case in REFUSALS:
                assert status == 3 and len(peer.requests) == 1
                assert records[-1]["status"] == "failed"
                assert records[-1]["provider_failure"]["kind"] == REFUSALS[case]
                assert not set(names) & {"assistant_message", "tool_proposed", "tool_attempt", "tool_result"}
                assert not {row["kind"] for row in records} & {"model_usage", "assistant_message",
                                                               "tool_attempt", "tool_result"}
                assert not list(work.iterdir())
            else:
                assert status == 0, (case, stream, status, events[-1])
                assert len(peer.requests) == 2 and events[-1]["status"] == "completed"
                assert events[-1]["final_text"] == FINAL
                assert names.index("assistant_message") < names.index("tool_proposed") < names.index("tool_result")
                call = output(case)[1]
                assistant, = [row for row in records if row["kind"] == "assistant_message" and row["tool_calls"]]
                assert assistant["content"] == TEXT
                assert assistant["tool_calls"] == [
                    {"id": call["call_id"], "name": call["name"], "arguments": call["arguments"]},
                ]
                result, = [row for row in records if row["kind"] == "tool_result"]
                assert result["status"] == RESULT_STATUS[case] and result["call_id"] == CALL["call_id"]
                assert assistant["attempt_ids"] == [result["attempt_id"]]
                # A well-formed object with an invalid path parameter reaches
                # write_file's existing validation, where it fails before I/O.
                attempted = ["write_file"] if case != "denied" else []
                assert [row["name"] for row in records if row["kind"] == "tool_attempt"] == attempted
                assert [(row["prompt_tokens"], row["completion_tokens"]) for row in records
                        if row["kind"] == "model_usage"] == [(17, 3), (17, 3)]
                if case == "allowed":
                    assert artifact.read_text() == ARTIFACT
                    (root / "before-resume.jsonl").write_bytes(before)
                    original = artifact.stat()
                    end, resumed = cli("resume", "run", "--session", path.stem, CONTINUE)
                    assert end == 0 and resumed[-1]["final_text"] == RESUMED
                    assert resumed[-1]["status"] == "completed" and len(peer.requests) == 3
                    after = path.read_bytes()
                    assert after.startswith(before) and KEY.encode() not in after
                    assert not any(row["kind"] == "tool_attempt" for row in rows(after[len(before):]))
                    assert artifact.read_text() == ARTIFACT and artifact.stat().st_mtime_ns == original.st_mtime_ns
                else:
                    assert not list(work.iterdir())
            assert not peer.errors
            return len(peer.requests)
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
    parser.add_argument("--transport", choices=("json", "sse"))
    parser.add_argument("--case", choices=(*RESULT_STATUS, *REFUSALS))
    args = parser.parse_args()
    binary, root = args.binary.resolve(strict=True), args.output.resolve()
    os.umask(0o077)
    root.mkdir(mode=0o700)
    cases = {}
    for transport in (args.transport,) if args.transport else ("json", "sse"):
        for case in (args.case,) if args.case else (*RESULT_STATUS, *REFUSALS):
            if case == "trailing-error" and transport != "sse":
                continue
            label = transport + "-" + case
            cases[label] = run(binary, root / label, case, transport == "sse")
    report = {"verified": True, "cases": cases, "loopback_requests": sum(cases.values()),
              "upstream_requests": 0, "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    (root / "RESULT.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report))


if __name__ == "__main__":
    main()
