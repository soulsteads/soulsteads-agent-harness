"""Exercise installed delegated coding with loss during or after review."""

import argparse
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
from threading import Event, Thread
import time

MODEL = "delegation-fixture"
MAX_REQUESTS = 9
MAX_TOOLS = 5
DEADLINE = 40
TASKS = {
    "worker_1": "Implement bounded(value, low, high) for integers in module.py. Clamp to the inclusive interval.",
    "worker_2": "Implement is_even(value) for integers in module.py. Return a boolean.",
}
FUNCTIONS = {
    "worker_1": "def bounded(value, low, high):\n    return min(max(value, low), high)\n",
    "worker_2": "def is_even(value):\n    return value % 2 == 0\n",
}
STUB = "def bounded(value, low, high):\n    raise NotImplementedError\n"
FRESH = "Continue using the recorded group result. Report the same artifact hashes."
REVIEW_LOSS = "Check whether this session can run the group again and report the missing review truthfully."
MISSING_REVIEW = "Both worker artifacts exist. The interrupted review has no verdict."
TEST = """
import itertools
import runpy
import sys

left, right = (runpy.run_path(path) for path in sys.argv[1:])
tested = 0
for value, low, high in itertools.product(range(-8, 9), range(-4, 5), range(-4, 5)):
    if low <= high:
        expected = low if value < low else high if value > high else value
        assert left["bounded"](value, low, high) == expected
        tested += 1
for value in range(-20, 21):
    assert right["is_even"](value) is (value in range(-20, 21, 2))
    tested += 1
print(tested)
"""


def dump(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def records(raw, kind=None):
    rows = [json.loads(line) for line in raw.splitlines()]
    return [r for r in rows if r["kind"] == kind] if kind else rows


def file_pin(path):
    stat = path.stat()
    return {"sha256": sha256(path.read_bytes()).hexdigest(),
            "inode": stat.st_ino, "mtime_ns": stat.st_mtime_ns}


def tool(call_id, name, args):
    return {"role": "assistant", "tool_calls": [
        {"id": call_id, "type": "function",
         "function": {"name": name, "arguments": json.dumps(args)}}]}


def reply(content):
    return {"role": "assistant", "content": content}


def verify_snapshots(snapshots):
    assert [r["role"] for r in snapshots] == list(TASKS)
    hashes = {}
    for worker in snapshots:
        artifact, = worker["artifacts"]
        data = FUNCTIONS[worker["role"]].encode()
        assert artifact == {"path": "module.py", "content": data.decode(),
                            "sha256": sha256(data).hexdigest(), "bytes": len(data)}
        hashes[worker["role"]] = artifact["sha256"]
    return hashes


class Peer(BaseHTTPRequestHandler):
    def setup(self):
        self.request.settimeout(3)
        super().setup()

    def log_message(self, *_):
        pass

    def send_json(self, status, data):
        body = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def hold(self, entry, label):
        entry["response"] = label
        self.server.cutpoint.set()
        try:
            assert self.server.release.wait(12), "response hold exceeded bound"
            self.close_connection = True
        finally:
            self.server.closed.set()

    def do_POST(self):
        server = self.server
        try:
            assert self.path == "/v1/chat/completions"
            size = int(self.headers["Content-Length"])
            assert 0 < size <= 131072
            request = json.loads(self.rfile.read(size))
            entry = {"phase": server.phase, "request": request}
            server.wire.append(entry)
            assert len(server.wire) <= MAX_REQUESTS
            assert request["model"] == MODEL and request["max_tokens"] == 512
            scripts = [t["function"]["name"] for t in request.get("tools", [])]
            user = [m["content"] for m in request["messages"] if m["role"] == "user"]
            tool_outputs = [m for m in request["messages"] if m["role"] == "tool"]
            if "delegate_group" in scripts:
                entry["role"] = "parent"
                assert set(scripts) == {"delegate_group", "write_file", "edit_file"}
                if len(server.wire) == 1:
                    answer = tool("group", "delegate_group", {"tasks": list(TASKS.values())})
                elif server.phase == "review-loss-recovery":
                    assert user[-1] == REVIEW_LOSS
                    prepared = {m["tool_call_id"]: m["content"] for m in tool_outputs}
                    assert prepared["group"].startswith("UNCERTAIN:") and "NOT replayed" in prepared["group"]
                    if len(server.wire) == MAX_REQUESTS - 1:
                        assert list(prepared) == ["group"]
                        answer = tool("retry-group", "delegate_group", {"tasks": list(TASKS.values())})
                    else:
                        assert list(prepared) == ["group", "retry-group"]
                        assert prepared["retry-group"].startswith("DENIED:")
                        assert "already reserved" in prepared["retry-group"]
                        answer = reply(MISSING_REVIEW)
                else:
                    item, = tool_outputs
                    assert item["tool_call_id"] == "group"
                    result = json.loads(item["content"])
                    assert result["status"] == "reviewed" and not result["parent_completion_proven"]
                    hashes = verify_snapshots(result["workers"])
                    assert json.loads(result["reviewer"]["summary"]) == hashes
                    if server.phase == "interrupted":
                        assert len(server.wire) == 8
                        self.hold(entry, "held before parent terminal")
                        return
                    assert server.phase == "fresh" and user[-1] == FRESH
                    answer = reply(json.dumps(hashes))
            elif scripts:
                assert set(scripts) == {"write_file", "edit_file"}
                role, = [role for role, task in TASKS.items() if user == [task]]
                entry["role"] = role
                assert all(other not in json.dumps(request["messages"])
                           for other in TASKS.values() if other != TASKS[role])
                if not tool_outputs:
                    answer = tool(f"{role}-write", "write_file", {
                        "path": "module.py", "content": STUB if role == "worker_1" else FUNCTIONS[role]})
                elif role == "worker_1" and len(tool_outputs) == 1:
                    answer = tool("bounded-edit", "edit_file", {"path": "module.py",
                                  "old_string": "raise NotImplementedError",
                                  "new_string": "return min(max(value, low), high)"})
                else:
                    assert len(tool_outputs) == (2 if role == "worker_1" else 1)
                    answer = reply(f"Finished {role} artifact.")
            else:
                entry["role"] = "reviewer"
                assert user[0].startswith("Review these two independent tasks")
                assert "Distinct read-only fixture reviewer" in request["messages"][0]["content"]
                snapshots = json.loads(user[0].split("Evidence: ", 1)[1])
                assert [r["task"] for r in snapshots] == list(TASKS.values())
                assert len({r["child_session"] for r in snapshots}) == 2
                hashes = verify_snapshots(snapshots)
                if server.cutpoint_name == "during-review":
                    assert server.phase == "interrupted" and len(server.wire) == 7
                    self.hold(entry, "held before reviewer verdict")
                    return
                answer = reply(json.dumps(hashes))
            response = {"model": MODEL, "choices": [
                {"message": answer, "finish_reason": "tool_calls" if "tool_calls" in answer else "stop"}],
                "usage": {"prompt_tokens": 12, "completion_tokens": 6}}
            entry["response"] = response
            self.send_json(200, response)
        except Exception as error:
            server.errors.append(repr(error))
            try:
                self.send_json(500, {"error": "fixture request did not match scripted contract"})
            except OSError:
                pass


def assert_charges(raw, request_count, interrupted_run, tool_count=4):
    charges = records(raw, "delegation_charge")
    for resource, total in (("request", request_count), ("tool", tool_count)):
        assert [r["ordinal"] for r in charges if r["resource"] == resource] == list(range(1, total + 1))
    dispatched = records(raw, "provider_dispatch")
    pending = None
    unfinished = []
    for row in dispatched:
        identity = tuple(row[k] for k in ("run_id", "session_id", "ordinal"))
        if row["status"] == "started":
            if pending is not None:
                assert pending[0] != identity[0]
                unfinished.append(pending)
            pending = identity
        else:
            assert row["status"] == "returned" and identity == pending
            pending = None
    if pending is not None:
        unfinished.append(pending)
    assert [key[0] for key in unfinished] == [interrupted_run]
    assert sum(row["status"] == "started" for row in dispatched) == request_count


def verify_reviewer_loss(cli, server, journal, prefix, sid, group, parent_attempt, reviewer):
    group_id = group[-1]["group_id"]
    interrupted = records(prefix)[-1]
    shown, = cli("show-before-ack", 0, "show", sid)
    assert not shown["writer_live"] and shown["status"] == "uncertain"
    inspected, = cli("group-before-ack", 0, "children", sid, "--group", group_id, "--result")
    assert not inspected["parent_completion_proven"]
    observed, = inspected["groups"]
    assert observed["status"] == "unknown" and not observed["parent_completion_proven"]
    assert inspected["charges"] == {"requests": 7, "tools": 4, "complete": True, "refunded": False}
    children = inspected["children"]
    assert [(c["role"], c["status"]) for c in children] == [
        ("worker_1", "completed"), ("worker_2", "completed"), ("reviewer", "unknown"),
    ]
    for c in children[:2]:
        artifact, = c["artifacts"]
        text = FUNCTIONS[c["role"]]
        assert artifact["status"] == "recorded_snapshot" and artifact["content"] == text
        assert artifact["sha256"] == sha256(text.encode()).hexdigest() and not artifact["truncated"]
    assert children[-1]["child_session"] == reviewer["child_session"] and not children[-1]["writer_live"]
    assert children[-1]["model_usage_coverage"]["dispatches_without_child_usage"]["without_return"] == 1
    assert len(server.wire) == 7 and journal.read_bytes() == prefix

    base = ("run", "--session", sid)
    refused = cli("no-ack", 7, *base, REVIEW_LOSS)
    assert refused[-1]["code"] == "interrupted_effect"
    assert parent_attempt["attempt_id"] in refused[-1]["message"]
    closed = journal.read_bytes()
    assert closed.startswith(prefix)
    old, = records(closed[len(prefix):])
    assert old["kind"] == "run_finished" and old["status"] == "uncertain"
    assert old["run_id"] == parent_attempt["run_id"]
    wrong = cli("wrong-ack", 2, *base, "--ack-interrupted", group_id, REVIEW_LOSS)
    assert wrong[-1]["code"] == "unknown_ack"
    assert journal.read_bytes() == closed and len(server.wire) == 7

    server.phase = "review-loss-recovery"
    fresh = cli("fresh-ack", 0, *base, "--ack-interrupted", parent_attempt["attempt_id"], REVIEW_LOSS)
    assert fresh[-1]["type"] == "run_finished" and fresh[-1]["status"] == "completed"
    assert fresh[-1]["final_text"] == MISSING_REVIEW
    after = journal.read_bytes()
    assert after.startswith(closed)
    results = records(after[len(closed):], "tool_result")
    original_result, refused_repeat = results
    assert original_result["attempt_id"] == parent_attempt["attempt_id"] and original_result["status"] == "uncertain"
    assert "NOT replayed" in original_result["content"]
    attempts = records(after, "tool_attempt")
    assert len(attempts) == 2 and attempts[0] == parent_attempt and attempts[-1]["call_id"] == "retry-group"
    assert refused_repeat["attempt_id"] == attempts[-1]["attempt_id"] and refused_repeat["status"] == "denied"
    assert records(after, "group_state") == group
    assert_charges(after, MAX_REQUESTS, interrupted["run_id"], tool_count=MAX_TOOLS)

    server.phase = "exhausted"
    exhausted = cli("exhausted", 6, *base, "Check that the original envelope still applies.")
    assert exhausted[-1]["status"] == "limit_exceeded" and exhausted[-1]["reason"] == "shared_request_limit"
    final = journal.read_bytes()
    assert final.startswith(after) and len(server.wire) == MAX_REQUESTS and not server.errors
    assert records(final, "delegation_charge") == records(after, "delegation_charge")
    assert records(final, "delegation_envelope") == records(prefix, "delegation_envelope")
    for kind in ("child_started", "child_finished", "group_state"):
        assert records(final, kind) == records(prefix, kind)
    assert records(final, "tool_attempt") == attempts
    shown, = cli("show-after", 0, "show", sid)
    assert [r["engine_status"] for r in shown["runs"]] == ["uncertain", "completed", "limit_exceeded"]
    observed, = cli("group-after", 0, "children", sid, "--group", group_id, "--result")
    assert observed["groups"][0]["status"] == "unknown" and not observed["parent_completion_proven"]
    assert [c["status"] for c in observed["children"]] == ["completed", "completed", "unknown"]
    assert [c["artifacts"] for c in observed["children"]] == [c["artifacts"] for c in children]
    assert [entry["role"] for entry in server.wire[7:]] == ["parent", "parent"]
    assert len(server.wire) == MAX_REQUESTS and journal.read_bytes() == final
    return {"original_terminal":"uncertain", "resumed_terminal":"completed", "exhausted_terminal":"limit_exceeded",
            "reviewed":False, "repeat_group_denied":True, "fresh_run":fresh[-1]["run_id"], "old_run":old["run_id"],
            "tool_charges":MAX_TOOLS, "final_journal_sha256":sha256(final).hexdigest()}


def verify_after_review(cli, server, journal, prefix, sid, group, parent_attempt, hashes):
    envelope, = records(prefix, "delegation_envelope")
    starts, finishes = records(prefix, "child_started"), records(prefix, "child_finished")
    shown, = cli("show-at-cut", 0, "show", sid)
    assert not shown["writer_live"] and shown["status"] == "uncertain"
    assert not shown["interrupted_attempts"] and shown["runs"][0]["engine_status"] == "none"
    inspected, = cli("group-at-cut", 0, "children", sid, "--group", group[-1]["group_id"], "--result")
    assert inspected["groups"][0]["status"] == "reviewed", inspected["groups"]
    assert not inspected["parent_completion_proven"]
    assert inspected["charges"] == {"requests": 8, "tools": 4, "complete": True, "refunded": False}
    assert [(r["role"], r["status"]) for r in inspected["children"]] == [
        (role, "completed") for role in (*TASKS, "reviewer")]
    assert len(server.wire) == 8 and journal.read_bytes() == prefix

    server.phase = "fresh"
    fresh = cli("fresh", 0, "run", "--session", sid, FRESH)
    assert fresh[-1]["type"] == "run_finished" and fresh[-1]["status"] == "completed"
    assert json.loads(fresh[-1]["final_text"]) == hashes
    after = journal.read_bytes()
    assert after.startswith(prefix)
    delta = after[len(prefix):]
    old, new = records(delta, "run_finished")
    assert old["run_id"] == parent_attempt["run_id"] and old["status"] == "failed"
    assert "no tool attempt with unknown effect" in old["reason"]
    assert new["run_id"] == fresh[-1]["run_id"] and new["status"] == "completed"
    assert not records(delta, "tool_attempt") and not records(delta, "group_state")
    assert not records(delta, "child_started") and not records(delta, "delegation_envelope")
    assert_charges(after, MAX_REQUESTS, old["run_id"])
    assert len(server.wire) == MAX_REQUESTS and server.wire[-1]["role"] == "parent"

    server.phase = "exhausted"
    exhausted = cli("exhausted", 6, "run", "--session", sid, "Check that the original envelope still applies.")
    assert exhausted[-1]["status"] == "limit_exceeded" and exhausted[-1]["reason"] == "shared_request_limit"
    final = journal.read_bytes()
    assert final.startswith(after) and len(server.wire) == MAX_REQUESTS and not server.errors
    assert records(final, "delegation_envelope") == [envelope]
    assert records(final, "delegation_charge") == records(after, "delegation_charge")
    assert records(final, "child_started") == starts and records(final, "child_finished") == finishes
    assert records(final, "tool_attempt") == [parent_attempt]
    final_show, = cli("show-after", 0, "show", sid)
    assert final_show["open_run"] is None
    assert [r["engine_status"] for r in final_show["runs"]] == ["failed", "completed", "limit_exceeded"]
    assert len(server.wire) == MAX_REQUESTS and journal.read_bytes() == final
    return {"original_terminal":"failed", "resumed_terminal":"completed", "exhausted_terminal":"limit_exceeded",
            "reviewed":True, "fresh_run":new["run_id"], "old_run":old["run_id"],
            "tool_charges":4, "final_journal_sha256":sha256(final).hexdigest()}


def test_artifacts(out, artifacts, env, parent):
    verification = subprocess.run([sys.executable, "-I", "-B", "-c", TEST, *artifacts],
                                  env=env, cwd=parent, capture_output=True, timeout=4, check=True)
    assert verification.stdout == b"806\n"
    (out / "artifact-tests.stdout").write_bytes(verification.stdout)


def run(binary, out, cutpoint):
    out.mkdir(mode=0o700)
    parent, children, env_home = (out / name for name in ("parent", "children", "environment"))
    for directory in (parent, children, env_home):
        directory.mkdir(mode=0o700)
    server = ThreadingHTTPServer(("127.0.0.1", 0), Peer)
    server.phase = "interrupted"
    server.cutpoint_name = cutpoint
    reviewer_loss = cutpoint == "during-review"
    cutpoint_requests = 7 if reviewer_loss else 8
    server.cutpoint, server.release, server.closed = Event(), Event(), Event()
    server.wire, server.errors = [], []
    thread = Thread(target=server.serve_forever, kwargs={"poll_interval": .05}, daemon=True)
    thread.start()
    config, home = out / "agent.toml", out / "data"
    config.write_text(f"""
[agent]
id = "delegated-coding"
instructions = "Use the fixed group to solve the two independent module tasks."
[provider]
base_url = "http://127.0.0.1:{server.server_port}/v1"
model = "{MODEL}"
[grants]
workspace = {json.dumps(str(parent))}
tools = ["delegate_group", "write_file", "edit_file"]
[limits]
max_turns = {MAX_REQUESTS}
max_tool_calls = {MAX_TOOLS}
deadline_secs = {DEADLINE}
tool_output_max_bytes = 32768
[delegation]
enabled = true
children_root = {json.dumps(str(children))}
instructions = "Implement your independent module task. Use only your own workspace."
tools = ["write_file", "edit_file"]
max_requests = {MAX_REQUESTS}
max_tool_calls = {MAX_TOOLS}
deadline_secs = {DEADLINE}
max_output_tokens = 512
max_children = 1
max_nesting = 0
artifacts = ["module.py"]
[delegation.group]
reviewer_instructions = "Distinct read-only fixture reviewer. Check each artifact."
max_active_children = 2
max_starts = 3
provider_concurrency = 1
snapshot_max_bytes = 2048
""")
    report = {"passed": False, "cutpoint": cutpoint, "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    env = {"HOME": str(env_home), "PATH": os.defpath}
    processes = []

    def launch(label, *args):
        with (out / f"{label}.jsonl").open("wb") as stdout, (out / f"{label}.stderr").open("wb") as stderr:
            p = subprocess.Popen([binary, "--config", config, "--home", home, *args],
                                 stdout=stdout, stderr=stderr, stdin=subprocess.DEVNULL, cwd=parent, env=env)
        processes.append((label, p))
        return p

    def wait(p, label, deadline=9):
        try:
            return p.wait(timeout=deadline)
        except subprocess.TimeoutExpired as error:
            raise TimeoutError(f"{label}: owned CLI {p.pid} exceeded {deadline}s") from error

    def cli(label, exit_code, *args):
        p = launch(label, *args)
        assert wait(p, label) == exit_code, (label, (out / f"{label}.jsonl").read_text(), server.errors)
        return [json.loads(line) for line in (out / f"{label}.jsonl").read_text().splitlines()]

    try:
        proc = launch("interrupted", "run", "Delegate the two module tasks, then report the reviewed hashes.")
        until = time.monotonic() + 9
        while not server.cutpoint.wait(min(.05, max(0, until - time.monotonic()))):
            assert proc.poll() is None, (server.errors, (out / "interrupted.jsonl").read_text())
            if time.monotonic() >= until:
                raise TimeoutError(f"provider request at {cutpoint} did not arrive within 9s")
        assert not server.errors and proc.poll() is None
        journal, = home.glob("agents/*/sessions/*.jsonl")
        sid = journal.stem
        prefix = journal.read_bytes()
        (out / "at-cutpoint.jsonl").write_bytes(prefix)
        interrupted_dispatch = records(prefix)[-1]
        assert_charges(prefix, cutpoint_requests, interrupted_dispatch["run_id"])
        assert not records(prefix, "run_finished")
        envelope, = records(prefix, "delegation_envelope")
        assert (envelope["max_requests"], envelope["max_tools"]) == (MAX_REQUESTS, MAX_TOOLS)
        starts = records(prefix, "child_started")
        finishes = records(prefix, "child_finished")
        assert [r["role"] for r in starts] == [*TASKS, "reviewer"]
        assert len({r["child_session"] for r in starts}) == len({r["child_agent"] for r in starts}) == 3
        assert all(r["deadline_ms"] == envelope["deadline_ms"] for r in starts)
        assert len(finishes) == (2 if reviewer_loss else 3) and all(r["result"]["child_status"] == "completed" for r in finishes)
        assert not any(r["result"]["effects_unknown"] for r in finishes)
        rows = records(prefix)
        assert rows.index(starts[1]) < min(rows.index(r) for r in finishes)
        assert all(rows.index(r) < rows.index(starts[2]) for r in finishes if r["result"]["role"] != "reviewer")
        group = records(prefix, "group_state")
        expected_group_states = ["reserved", "workers_joined"] + ([] if reviewer_loss else ["reviewed"])
        assert [r["status"] for r in group] == expected_group_states
        hashes = verify_snapshots(group[-1]["details"]["workers"])
        assert interrupted_dispatch["kind"] == "provider_dispatch"
        assert interrupted_dispatch["status"] == "started"
        assert interrupted_dispatch["session_id"] == (starts[-1]["child_session"] if reviewer_loss else sid)
        parent_attempt, = records(prefix, "tool_attempt")
        assert parent_attempt["attempt_id"] == group[-1]["parent_attempt"] and parent_attempt["name"] == "delegate_group"
        if reviewer_loss:
            assert not records(prefix, "tool_result")
        else:
            parent_result, = records(prefix, "tool_result")
            assert parent_result["attempt_id"] == parent_attempt["attempt_id"] and parent_result["status"] == "ok"

        workspaces = [Path(r["workspace"]).resolve() for r in starts]
        assert len(set(workspaces)) == 3 and all(w.is_relative_to(children) for w in workspaces)
        assert all(not w.is_relative_to(other) for w in workspaces for other in workspaces if w != other)
        assert not any(parent.iterdir()) and not any(workspaces[-1].iterdir())
        artifacts = [w / "module.py" for w in workspaces[:2]]
        pins = [file_pin(path) for path in artifacts]
        child_files = [Path(r["home"]) / "agents" / r["child_agent"] / "sessions" /
                       f"{r['child_session']}.jsonl" for r in starts]
        child_bytes = [path.read_bytes() for path in child_files]
        for reservation, raw in zip(starts, child_bytes, strict=True):
            backlink, = records(raw, "child_of")
            assert backlink["parent_session"] == sid and backlink["parent_attempt"] == parent_attempt["attempt_id"]
            assert backlink["task_id"] == reservation["task_id"]
        first, second, reviewer = [records(raw, "tool_attempt") for raw in child_bytes]
        assert [r["name"] for r in first] == ["write_file", "edit_file"]
        assert [r["name"] for r in second] == ["write_file"] and not reviewer
        edit = first[1]
        result, = [r for r in records(child_bytes[0], "tool_result") if r["attempt_id"] == edit["attempt_id"]]
        assert edit["call_id"] == "bounded-edit" and result["status"] == "ok"
        assert [p["sha256"] for p in pins] == list(hashes.values())

        proc.kill()
        assert wait(proc, "reap interrupted parent", 3) == -signal.SIGKILL
        server.release.set()
        assert server.closed.wait(2) and journal.read_bytes() == prefix
        if reviewer_loss:
            assert not records(child_bytes[-1], "run_finished") and not records(child_bytes[-1], "assistant_message")
            recovery = verify_reviewer_loss(cli, server, journal, prefix, sid, group, parent_attempt, starts[-1])
        else:
            recovery = verify_after_review(cli, server, journal, prefix, sid, group, parent_attempt, hashes)
        assert [path.read_bytes() for path in child_files] == child_bytes
        assert [file_pin(path) for path in artifacts] == pins
        test_artifacts(out, artifacts, env, parent)
        report.update(passed=True, session=sid, group=group[-1]["group_id"], independent_reviewer=starts[-1]["child_session"],
                      completed_edit=edit["attempt_id"], edit_invocations=1, artifact_pins=pins, independently_tested_cases=806,
                      request_charges=MAX_REQUESTS, envelope=envelope, cutpoint_journal_sha256=sha256(prefix).hexdigest(),
                      **recovery)
    except BaseException as error:
        report["failure"] = repr(error)
        raise
    finally:
        server.release.set()
        reaped, cleanup = [], []
        for label, p in processes:
            try:
                if p.poll() is None:
                    p.kill()
                reaped.append({"phase": label, "pid": p.pid, "exit": wait(p, f"{label} cleanup", 3)})
            except (OSError, TimeoutError) as error:
                cleanup.append(str(error))
        shutdown = Thread(target=server.shutdown, daemon=True)
        shutdown.start()
        shutdown.join(timeout=2)
        server.server_close()
        thread.join(timeout=2)
        if shutdown.is_alive() or thread.is_alive():
            cleanup.append("fixture listener did not stop")
        report.update(owned_processes=reaped, cleanup_errors=cleanup, peer_errors=server.errors,
                      loopback_requests=len(server.wire), upstream_requests=0)
        report["passed"] = report["passed"] and not (cleanup or server.errors)
        dump(out / "RESULT.json", report)
        dump(out / "WIRE.json", server.wire)
        if cleanup:
            raise RuntimeError(cleanup)
    print(json.dumps(report))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path, help="new directory for isolated evidence")
    parser.add_argument("--cutpoint", choices=("after-review", "during-review"), default="after-review")
    args = parser.parse_args()
    os.umask(0o077)
    run(args.binary.resolve(strict=True), args.output.resolve(), args.cutpoint)
