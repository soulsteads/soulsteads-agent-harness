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
                    if s.case in ("added_id_changed", "added_opaque_changed", "lifecycle_omitted",
                                  "lifecycle_moved", "added_wrong_slot", "duplicate_added",
                                  "non_reasoning_progress_at_leading_slot", "terminal_only"):
                        frames = [sse_frame("response.created", response=response(status="in_progress"))]
                    if s.case == "added_id_changed":
                        frames.append(sse_frame("response.output_item.added", item=dict(started, id="rs_other"),
                                                output_index=0, sequence_number=1))
                    if s.case == "added_opaque_changed":
                        frames.append(sse_frame("response.output_item.added",
                                                item=dict(R, encrypted_content=OPAQUE + "-distinct"),
                                                output_index=0, sequence_number=1))
                    if s.case == "lifecycle_omitted":
                        frames.append(sse_frame("response.in_progress", response=response(R, status="in_progress"),
                                                sequence_number=1))
                        terminal = response(message("This output must not be emitted."))
                    if s.case == "lifecycle_moved":
                        frames.append(sse_frame("response.in_progress", response=response(C, R, status="in_progress"),
                                                sequence_number=1))
                    if s.case == "added_wrong_slot":
                        frames.append(sse_frame("response.output_item.added", item=started,
                                                output_index=1, sequence_number=1))
                    if s.case == "duplicate_added":
                        frames.extend([sse_frame("response.output_item.added", item=started,
                                                 output_index=0, sequence_number=1),
                                       sse_frame("response.output_item.added", item=started,
                                                 output_index=0, sequence_number=2)])
                    if s.case == "non_reasoning_progress_at_leading_slot":
                        frames.append(sse_frame("response.output_text.delta", item_id="msg_first",
                                                delta="ab", logprobs=[], content_index=0, output_index=0, sequence_number=1))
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
                assert s.case in ("pass", "echo", "denied", "duplicate", "interrupted_followup", "terminal_only")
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
                twice = case in ("pass", "echo", "denied", "duplicate", "interrupted_followup", "terminal_only")
                assert len(peer.requests) == (2 if twice else 1), (case, stream, events)
                ok = case in ("pass", "denied", "terminal_only")
                assert (result.returncode == 0) == ok, (case, stream, events)
                assert (events[-1]["status"] == "completed") == ok, (case, stream, events)
                calls = [e for e in events if e["type"] == "tool_result"]
                assert len(calls) == int(twice), (case, stream, events)
                if not twice:
                    assert not any(e["type"] in ("assistant_delta", "tool_proposed") for e in events)
                file = work / "proof.txt"
                if case in ("pass", "echo", "duplicate", "interrupted_followup", "terminal_only"):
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


COMPACTION_RESULT = "Earlier fixture writes remain verified. Continue the planned synthetic checks."


class CompactionPeer(ResponsesPeer):
    def do_POST(self):
        server = self.server
        try:
            assert self.path == "/v1/responses"
            assert self.headers["Authorization"] == "Bearer " + KEY
            wire = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert wire["store"] is False and wire["model"] == MODEL
            if "include" not in wire:
                server.compaction += 1
                assert wire["stream"] is False and not wire.get("tools") and "reasoning" not in wire
                assert OPAQUE not in json.dumps(wire)
                self.respond(200, response(message(COMPACTION_RESULT)))
                return
            request_count = server.working
            server.working += 1
            assert wire["include"] == ["reasoning.encrypted_content"]
            assert wire["max_output_tokens"] == 1024
            assert wire.get("reasoning") == ({"effort": "medium"} if server.typed_effort else None)
            if request_count == 5:
                assert server.typed_effort and OPAQUE not in json.dumps(wire)
                assert wire["input"][-1]["content"] == "Follow up on the four proofs"
                self.send_sse(sse_frame("response.completed", response=response(message("Follow-up complete"))))
                return
            expected = []
            for prior in range(request_count):
                item, call = compact_items(prior)
                expected.extend([item, call, {"type": "function_call_output", "call_id": call["call_id"]}])
            assert len(wire["input"]) == 2 + len(expected)
            for actual, item in zip(wire["input"][2:], expected):
                if item["type"] == "function_call_output":
                    assert actual["type"] == item["type"] and actual["call_id"] == item["call_id"]
                    assert "wrote 3000 bytes" in actual["output"]
                else:
                    assert actual == item
            items = compact_items(request_count) if request_count < 4 else (message("fixture complete"),)
            self.send_sse(sse_frame("response.completed", response=response(*items)))
        except Exception as error:
            server.errors.append(type(error).__name__)
            self.send_error(500)


def compact_items(index):
    return (
        dict(R, id=f"rs_round_{index}", encrypted_content=f"{OPAQUE}-{index}"),
        dict(C, id=f"fc_round_{index}", call_id=f"call_round_{index}",
             arguments=json.dumps({"path": f"proof-{index}.txt", "content": str(index) * 3000})),
    )


def compact_trial(binary, typed_effort=False):
    with TemporaryDirectory() as name:
        root = Path(name)
        workspace, home, config = (root / path for path in ("workspace", "home", "agent.toml"))
        workspace.mkdir()
        with HTTPServer(("127.0.0.1", 0), CompactionPeer) as peer:
            peer.working, peer.compaction, peer.errors = 0, 0, []
            peer.typed_effort = typed_effort
            thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
            thread.start()
            try:
                reasoning = f"""
[provider.reasoning]
model = "{MODEL}"
supported_levels = ["medium"]
mode = "fixed"
baseline = "medium"
""" if typed_effort else ""
                auto_compact = "" if typed_effort else "auto_compact_bytes = 4096"
                config.write_text(f"""
[agent]
id = "fixture"
instructions = "Fixture"
[provider]
kind = "openai-responses"
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
api_key_env = "FIXTURE_RESPONSES_KEY"
stream = true
responses_encrypted_replay = true
{reasoning}
[grants]
workspace = {json.dumps(str(workspace))}
tools = ["write_file"]
[limits]
max_turns = 8
max_tool_calls = 4
deadline_secs = 10
{auto_compact}
[limits.model_context]
model = "{MODEL}"
window_tokens = {16000 if typed_effort else 5300}
reserve_output_tokens = 1024
""")
                def run(*args):
                    return subprocess.run([binary, "--config", config, "--home", home, *args],
                        env={"PATH": os.defpath, "HOME": name, "FIXTURE_RESPONSES_KEY": KEY},
                        stdin=subprocess.DEVNULL, capture_output=True, timeout=WAIT)

                result = run("run", "fixture")
                journal, = list(home.glob("agents/*/sessions/*.jsonl"))
                output = result.stdout + result.stderr + journal.read_bytes()
                assert OPAQUE.encode() not in output and KEY.encode() not in output
                entries = [json.loads(line) for line in result.stdout.splitlines()]
                records = [json.loads(line) for line in journal.read_bytes().splitlines()]
                attempts = [row.get("call_id") for row in records if row["kind"] == "tool_attempt"]
                results = [row for row in entries if row["type"] == "tool_result"]
                observed = {"returncode": result.returncode, "status": entries[-1]["status"],
                            "compaction_requests": peer.compaction, "working_requests": peer.working,
                            "tool_attempts": attempts, "tool_results": len(results), "errors": peer.errors,
                            "completed_checkpoints": sum(
                                event.get("type") == "in_run_auto_compaction" and event.get("status") == "completed"
                                for event in entries)}
                print(json.dumps(observed), flush=True)
                assert result.returncode == 0 and entries[-1]["final_text"] == "fixture complete", observed
                assert peer.working == 5 and not peer.compaction and not peer.errors, observed
                assert attempts == [f"call_round_{index}" for index in range(4)]
                assert len(results) == 4 and all(row["status"] == "ok" for row in results)
                assert all((workspace / f"proof-{i}.txt").read_text() == str(i) * 3000 for i in range(4))
                if typed_effort:
                    follow_up = run("run", "--session", journal.stem, "Follow up on the four proofs")
                    assert follow_up.returncode == 0, follow_up.stdout + follow_up.stderr
                    compacted = run("context", "compact", "--session", journal.stem)
                    assert compacted.returncode == 0, compacted.stdout + compacted.stderr
                    assert peer.working == 6 and peer.compaction == 1 and not peer.errors
                    output = compacted.stdout + compacted.stderr + journal.read_bytes()
                    assert OPAQUE.encode() not in output and KEY.encode() not in output
            finally:
                peer.shutdown()
                thread.join()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("--case")
    args = parser.parse_args()
    if args.case == "typed-effort":
        compact_trial(args.binary.resolve(), typed_effort=True)
        print("Typed Responses effort and plain manual compaction passed")
        raise SystemExit
    if args.case == "compaction":
        compact_trial(args.binary.resolve())
        print("Responses working continuation with compaction enabled passed")
        raise SystemExit
    if args.case:
        trial(args.binary.resolve(), args.case, True)
        print("Responses SSE case passed: " + args.case)
        raise SystemExit
    for stream in (False, True):
        for case in ("pass", "off", "bad", "model", "echo", "denied", "no_opaque", "duplicate"):
            trial(args.binary.resolve(), case, stream)
    trial(args.binary.resolve(), "interrupted", True)
    trial(args.binary.resolve(), "interrupted_followup", True)
    trial(args.binary.resolve(), "dirty_tail", True)
    trial(args.binary.resolve(), "mismatched", True)
    for case in ("added_id_changed", "added_opaque_changed", "lifecycle_omitted", "lifecycle_moved",
                 "added_wrong_slot", "duplicate_added", "non_reasoning_progress_at_leading_slot", "terminal_only"):
        trial(args.binary.resolve(), case, True)
    compact_trial(args.binary.resolve())
    compact_trial(args.binary.resolve(), typed_effort=True)
    print("30 installed Responses continuation checks passed")
