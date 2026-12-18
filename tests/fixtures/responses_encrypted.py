"""Run the installed Harness against credential-free Responses protocol fixtures."""
import argparse
from http.server import HTTPServer
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread

from openai_responses import KEY, MODEL, WAIT, Peer as ResponsesPeer, message, response as fixture_response, sse_frame


OPAQUE = "encrypted-opaque-fixture-deny-export-88"
R = {"type": "reasoning", "id": "rs_fixture", "summary": [], "encrypted_content": OPAQUE}
C = {"type": "function_call", "id": "fc_fixture", "call_id": "call_fixture", "status": "completed",
     "name": "write_file", "arguments": r'{"path":"proof.txt","content":"written once"}'}


def response(*items, **kwargs):
    return dict(fixture_response(*items, **kwargs), model=MODEL)


class Peer(ResponsesPeer):
    def do_POST(self):
        s = self.server
        try:
            assert self.path == "/v1/responses"
            assert self.headers["Authorization"] == "Bearer " + KEY
            size = int(self.headers["Content-Length"])
            assert 0 < size < 64 * 1024
            data = json.loads(self.rfile.read(size))
            assert data["model"] == MODEL and data["store"] is False and data["stream"] == s.stream
            assert data.get("include") == (None if s.case == "off" else ["reasoning.encrypted_content"])
            assert "previous_response_id" not in data and "conversation" not in data
            n = len(s.requests)
            s.requests.append(data)
            if n == 0:
                assert all(item.get("type") != "reasoning" for item in data["input"])
                items = [C] if s.case == "no_opaque" else [R, C]
                if s.case == "bad":
                    items = [dict(R, summary=[{"type": "summary_text", "text": OPAQUE}]), C]
                terminal = response(*items)
                if s.case == "model":
                    terminal["model"] = "unqualified-model"
                if s.stream:
                    started = {"type": "reasoning", "id": R["id"], "summary": [],
                               "status": "in_progress"}
                    frames = [
                        sse_frame("response.created", response=response(status="in_progress")),
                        sse_frame("response.output_item.added", item=started,
                                  output_index=0, sequence_number=1),
                        sse_frame("response.output_item.done", item=items[0],
                                  output_index=0, sequence_number=2),
                        sse_frame("response.output_item.done", item=C, output_index=1,
                                  sequence_number=3),
                    ]
                    if s.case == "no_opaque":
                        frames = frames[:1] + [sse_frame("response.output_item.done", item=C,
                                   output_index=0, sequence_number=1)]
                    if s.case == "mismatched":
                        terminal["output"][0] = dict(R, encrypted_content=OPAQUE + "different")
                    if s.case != "interrupted":
                        frames.append(sse_frame("response.completed", response=terminal,
                                                sequence_number=4))
                    if s.case == "dirty_tail":
                        frames.append(sse_frame("error", sequence_number=5, code="error"))
                    self.send_sse(*frames)
                else:
                    self.respond(200, terminal)
            elif n == 1:
                assert s.case in ("pass", "echo", "denied", "duplicate", "interrupted_followup")
                assert data["input"][2:4] == [R, C], data["input"][2:4]
                result = data["input"][4]
                assert len(data["input"]) == 5 and result["call_id"] == C["call_id"]
                assert result["type"] == "function_call_output"
                assert ("not granted" if s.case == "denied" else "wrote 12 bytes") in result["output"]
                if s.case == "interrupted_followup":
                    # The previous tool result was committed and sent. An EOF
                    # without a completed event must neither retry nor succeed.
                    assert s.stream
                    self.send_sse(sse_frame("response.created",
                                            response=response(status="in_progress")))
                    return
                if s.case == "duplicate":
                    terminal = response(
                        dict(R, id="rs_distinct", encrypted_content=OPAQUE + "second"),
                        dict(C, id="fc_distinct", arguments='{"path":"proof.txt","content":"MUST NOT WRITE"}'),
                    )
                else:
                    terminal = response(message(OPAQUE if s.case == "echo" else "done"))
                if s.stream:
                    self.send_sse(sse_frame("response.completed", response=terminal))
                else:
                    self.respond(200, terminal)
            elif n == 2 and s.case == "pass":
                assert data["input"][-1]["content"] == "fresh turn"
                assert all(item.get("type") != "reasoning" for item in data["input"])
                terminal = response(message("fresh turn complete"))
                if s.stream:
                    self.send_sse(sse_frame("response.completed", response=terminal))
                else:
                    self.respond(200, terminal)
            else:
                raise AssertionError("unexpected repeat request")
        except Exception as ex:
            s.errors.append(type(ex).__name__)
            self.send_error(500)


def trial(binary, case, stream):
    with TemporaryDirectory() as name:
        root = Path(name)
        work, home, config = root / "work", root / "home", root / "agent.toml"
        work.mkdir()
        with HTTPServer(("127.0.0.1", 0), Peer) as peer:
            peer.case, peer.stream, peer.requests, peer.errors = case, stream, [], []
            thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
            thread.start()
            try:
                config.write_text(f"""
[agent]
id = "fixture"
instructions = "Fixture"
[provider]
kind = "openai-responses"
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
api_key_env = "FIXTURE_RESPONSES_KEY"
stream = {json.dumps(stream)}
responses_encrypted_replay = {json.dumps(case != 'off')}
[grants]
workspace = {json.dumps(str(work))}
tools = {json.dumps([] if case == 'denied' else ['write_file'])}
[limits]
max_turns = 3
max_tool_calls = 1
deadline_secs = 5
retry_interrupted_stream = true
""")
                result = subprocess.run([binary, "--config", config, "--home", home, "run", "fixture"],
                    env={"PATH": os.defpath, "HOME": name, "FIXTURE_RESPONSES_KEY": KEY},
                    stdin=subprocess.DEVNULL, capture_output=True, timeout=WAIT)
                logs = result.stdout + result.stderr + b"".join(p.read_bytes() for p in home.rglob("*.jsonl"))
                assert OPAQUE.encode() not in logs and KEY.encode() not in logs
                assert not peer.errors, (case, stream, peer.errors)
                events = [json.loads(line) for line in result.stdout.splitlines()]
                twice = case in ("pass", "echo", "denied", "duplicate", "interrupted_followup")
                assert len(peer.requests) == (2 if twice else 1), (case, stream, events)
                ok = case in ("pass", "denied")
                assert (result.returncode == 0) == ok, (case, stream, events)
                assert (events[-1]["status"] == "completed") == ok, (case, stream, events)
                calls = [e for e in events if e["type"] == "tool_result"]
                assert len(calls) == int(twice), (case, stream, events)
                file = work / "proof.txt"
                if case in ("pass", "echo", "duplicate", "interrupted_followup"):
                    assert file.read_text() == "written once"
                else:
                    assert not file.exists()
                if case == "pass":
                    journal, = list(home.glob("agents/*/sessions/*.jsonl"))
                    resumed = subprocess.run(
                        [binary, "--config", config, "--home", home, "run", "--session",
                         journal.stem, "fresh turn"],
                        env={"PATH": os.defpath, "HOME": name, "FIXTURE_RESPONSES_KEY": KEY},
                        stdin=subprocess.DEVNULL, capture_output=True, timeout=WAIT,
                    )
                    resumed_events = [json.loads(line) for line in resumed.stdout.splitlines()]
                    assert resumed.returncode == 0 and resumed_events[-1]["final_text"] == "fresh turn complete"
                    assert not peer.errors and len(peer.requests) == 3
                    assert OPAQUE.encode() not in resumed.stdout + resumed.stderr + journal.read_bytes()
                    assert file.read_text() == "written once"
            finally:
                peer.shutdown()
                thread.join()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    for stream in (False, True):
        for case in ("pass", "off", "bad", "model", "echo", "denied", "no_opaque", "duplicate"):
            trial(args.binary.resolve(), case, stream)
    trial(args.binary.resolve(), "interrupted", True)
    trial(args.binary.resolve(), "interrupted_followup", True)
    trial(args.binary.resolve(), "dirty_tail", True)
    trial(args.binary.resolve(), "mismatched", True)
    print("20 installed CLI Responses encrypted replay checks passed")
