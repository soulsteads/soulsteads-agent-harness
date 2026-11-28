"""Exercise chained compaction, steering, a joined job and CLI restart over loopback."""

import argparse
import ctypes
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
from threading import Event, Thread

from nh1_run_scoped_evidence import tool_call, tool_result
from nh3_job_loss_recovery import (
    JOB_TOOLS, PROBE, WAIT, records, reap_adopted_fixture_children, wait_ready, watchdog,
    write_json,
)
from scripted_provider import MODEL, ScriptedRequestHandler, response

FIRST = "Record the original routing evidence and the provisional ceiling of 29."
FILLERS = tuple(f"Record continuity turn {i}." for i in range(1, 4))
START = "Run the approved scan once and join its result."
CORRECTION = "Use ceiling 17 for the final manifest. This replaces 29."
RESUME = "Recover the earlier routing key and write the final manifest using the correction and recorded scan result."
EVIDENCE = "archive-routing-key: west-7\n"
SCAN = "scan-ok-K4\n"
SUMMARIES = ("Routing evidence is recorded. Retrieve it to finish the manifest.",
             "Retrieve exact routing evidence. The scan and manifest are still pending.")
DONE = "Verified manifest written."
TOOLS = ["read_file", "session_search", "session_read", "write_file", *JOB_TOOLS]


def answer_text(prompt, messages):
    assert messages[-1]["role"] == "user" and messages[-1]["content"] == prompt
    return {"content": ("Substantial continuation context for " + prompt + "\n") * 16}


def contents(messages):
    return "\n".join(m.get("content") or "" for m in messages)


class Peer(ScriptedRequestHandler):
    def do_POST(self):
        state = self.server
        try:
            assert self.path == "/v1/chat/completions"
            assert self.headers.get("Authorization") == "Bearer synthetic-continuity-key"
            size = int(self.headers["Content-Length"])
            assert 0 < size <= 131072
            request = json.loads(self.rfile.read(size))
            index = len(state.requests)
            state.requests.append(request)
            assert request["model"] == MODEL
            reply = self.reply(index, request)
            if reply is None:
                return
            body = json.dumps(response(reply)).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except Exception as error:
            state.errors.append((len(state.requests), repr(error)))
            self.send_error(500, "scripted request mismatch")

    def reply(self, index, request):
        # Requests 0–6 build and reduce history, 7–9 own the job, and
        # 10–13 are the fresh process recovering evidence and writing.
        state = self.server
        messages = request["messages"]
        body = contents(messages)
        if index in (4, 6):
            assert not request.get("tools") and len(messages) == 2
            assert messages[0]["content"].startswith("Summarize the supplied original conversation")
            if index == 4:
                assert EVIDENCE.strip() in body
            else:
                assert SUMMARIES[0] in body and EVIDENCE.strip() not in body
            return {"content": SUMMARIES[index == 6]}
        assert {t["function"]["name"] for t in request["tools"]} == set(TOOLS)
        if index == 0:
            assert messages[-1]["content"] == FIRST and EVIDENCE.strip() not in body
            return tool_call("read_file", {"path": "archive.txt"})
        if index == 1:
            assert messages[-1]["content"] == EVIDENCE
            return {"content": "The provisional task and its archive source are recorded. " * 16}
        if index in (2, 3, 5):
            return answer_text(FILLERS[(2, 3, 5).index(index)], messages)
        assert SUMMARIES[1] in body and SUMMARIES[0] not in body
        if index == 7:
            assert messages[-1]["content"] == START and CORRECTION not in body
            return tool_call("job_start", {"argv": state.argv})
        if index == 8:
            job = tool_result(messages, "job_start")
            assert job["status"] == "running" and CORRECTION not in body
            state.job = job
            state.started.set()
            assert state.release.wait(2 * WAIT), "job barrier was not released"
            return tool_call("job_wait", {"job_id": job["job_id"], "wait_secs": 5})
        assert body.count(CORRECTION) == 1
        joined = tool_result(messages, "job_wait")
        assert joined["terminal"] and joined["joined"] and joined["job_id"] == state.job["job_id"]
        job = joined["result"]
        assert job["persisted"] and job["status"] == "succeeded" and job["stdout"]["text"] == SCAN
        if index == 9:
            state.joined.set()
            assert state.stop.wait(2 * WAIT), "restart barrier was not released"
            return None
        assert RESUME in body
        if index == 10:
            assert messages[-1]["content"] == RESUME and EVIDENCE.strip() not in body
            return tool_call("session_search", state.archive_query)
        found = tool_result(messages, "session_search")
        assert found["matches_in_coverage"] == 1 and found["omitted_matches"] == 0
        hit, = found["results"]
        assert hit["source"] == state.archive_source and hit["excerpt_truncated"]
        if index == 11:
            return tool_call("session_read", {"source": hit["source"], "offset": 0, "max_bytes": 128})
        read = tool_result(messages, "session_read")["result"]
        assert read["source"] == state.archive_source and read["content"] == EVIDENCE
        if index == 12:
            route = read["content"].split(": ", 1)[1].strip()
            correction, = [m["content"] for m in messages if CORRECTION in (m.get("content") or "")]
            ceiling = int(correction.rsplit("Use ceiling ", 1)[1].split()[0])
            manifest = {"route": route, "ceiling": ceiling, "job": job["stdout"]["text"].strip()}
            return tool_call("write_file", {"path": "manifest.json", "content": json.dumps(manifest) + "\n"})
        assert index == 13 and messages[-1]["tool_call_id"] == "write_file"
        return {"content": DONE}


def qualify(binary, root, peer):
    work, home, cfg = [root / name for name in ("work", "home", "agent.toml")]
    work.mkdir()
    (work / "archive.txt").write_text(EVIDENCE)
    probe = work / "scan.py"
    probe.write_text(PROBE + f"\nprint({SCAN.strip()!r})\n")
    peer.argv = [str(Path(sys.executable).resolve()), probe.name]
    cfg.write_text(f"""
[agent]
id = "core-continuity"
instructions = "Recover the supplied evidence and verify the manifest."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
api_key_env = "FIXTURE_CONTINUITY_KEY"
[grants]
workspace = {json.dumps(str(work))}
tools = {json.dumps(TOOLS)}
[limits]
deadline_secs = 35
max_turns = 6
max_tool_calls = 3
[commands]
sandbox = "landlock"
allow = {json.dumps([peer.argv])}
[commands.jobs]
enabled = true
allow = {json.dumps([peer.argv])}
timeout_secs = 40
max_starts = 1
max_active = 1
""")
    command = [binary, "--config", cfg, "--home", home]
    offline = {"PATH": os.defpath, "HOME": str(root)}
    online = {**offline, "FIXTURE_CONTINUITY_KEY": "synthetic-continuity-key"}

    def cli(phase, *args, env=offline):
        with (root / f"{phase}.out").open("wb") as out, (root / f"{phase}.err").open("wb") as err:
            proc = subprocess.Popen([*command, *args], env=env, stdin=subprocess.DEVNULL, stdout=out, stderr=err)
            try:
                code = proc.wait(timeout=WAIT)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=WAIT)
        stdout = (root / f"{phase}.out").read_bytes()
        assert code == 0, (phase, code, stdout, (root / f"{phase}.err").read_text(), peer.errors)
        return proc.pid, json.loads(stdout.splitlines()[-1])

    def run(phase, *args):
        pid, value = cli(phase, "run", *args, env=online)
        assert value["status"] == "completed", value
        return pid, value

    _, first = run("archive", FIRST)
    sid = first["session_id"]
    peer.archive_query = {"query": "archive-routing-key", "kind": "tool_result",
                          "run_id": first["run_id"], "max_results": 1, "max_bytes": 12}
    journal, = home.glob("agents/*/sessions/*.jsonl")
    assert journal.stem == sid
    archive_bytes = journal.read_bytes()
    archive_result, = [r for r in records(archive_bytes) if r["kind"] == "tool_result"]
    assert archive_result["content"] == EVIDENCE

    preview = ("context", "preview", "--session", sid, "--format", "json", START)
    reductions = []
    for i, prompt in enumerate(FILLERS, 1):
        run(f"turn-{i}", "--session", sid, prompt)
        if i < 2:
            continue
        original = journal.read_bytes()
        request_count = len(peer.requests)
        _, before = cli(f"preview-{i - 1}-before", *preview)
        assert len(peer.requests) == request_count and journal.read_bytes() == original
        _, checkpoint = cli(f"compact-{i - 1}", "context", "compact", "--session", sid, env=online)
        assert checkpoint["kind"] == "semantic_summary_completed" and not checkpoint["task_completed"]
        compacted = journal.read_bytes()
        assert compacted.startswith(original)
        _, after = cli(f"preview-{i - 1}-after", *preview)
        assert len(peer.requests) == request_count + 1 and journal.read_bytes() == compacted
        assert after["after_bytes"] < before["after_bytes"], (before, after)
        reductions.append({"before_bytes": before["after_bytes"], "after_bytes": after["after_bytes"]})
    checkpoints = [r["request"] for r in records(journal.read_bytes()) if r["kind"] == "compaction_started"]
    one, two = checkpoints
    assert two["base"]["id"] == one["id"] and two["covered_records"] > one["covered_records"]
    for index, checkpoint in zip((4, 6), checkpoints):
        request_source = peer.requests[index]["messages"][1]["content"].encode()
        assert sha256(request_source).hexdigest() == checkpoint["source_sha256"]
    original = journal.read_bytes()
    _, found = cli("archive-source", "evidence", sid, "session_search",
                   json.dumps(peer.archive_query))
    hit, = found["results"]
    peer.archive_source = hit["source"]
    line = archive_bytes[peer.archive_source["record_offset"]:].split(b"\n", 1)[0]
    assert json.loads(line) == archive_result and sha256(line).hexdigest() == peer.archive_source["record_sha256"]
    assert len(peer.requests) == 7 and journal.read_bytes() == original

    with (root / "owner.out").open("wb") as out, (root / "owner.err").open("wb") as err:
        owner = subprocess.Popen([*command, "run", "--session", sid, "--approve-ask", START],
                                 env=online, stdin=subprocess.DEVNULL, stdout=out, stderr=err)
        try:
            assert peer.started.wait(WAIT), ("job dispatch", peer.errors)
            wait_ready(work / "ready")
            job_id = peer.job["job_id"]
            invocations = (work / "invocations.jsonl").read_bytes()
            assert records(invocations) == [{"pid": peer.job["pid"], "parent": owner.pid, "group": peer.job["pid"]}]
            _, queued = cli("correction", "steer", sid, CORRECTION)
            followup = queued["followup_id"]
            _, pending = cli("queued", "steer-status", sid, followup)
            assert queued["state"] == pending["state"] == "queued" and len(peer.requests) == 9
            (work / "release").touch()
            peer.release.set()
            assert peer.joined.wait(WAIT), ("post-join provider dispatch", peer.errors)
            prefix = journal.read_bytes()
            _, injected = cli("injected", "steer-status", sid, followup)
            assert injected["state"] == "injected" and injected["source"] == "journal"
            job_rows = [r for r in records(prefix) if r["kind"] == "command_job"]
            assert [r["state"] for r in job_rows] == ["started", "exited", "joined"]
            owner_run = job_rows[0]["run_id"]
            assert all(r["run_id"] == owner_run and r["job_id"] == job_id for r in job_rows)
            assert job_rows[1]["details"]["status"] == "succeeded"
            assert job_rows[1]["details"]["stdout"]["sha256"] == sha256(SCAN.encode()).hexdigest()
            assert not any(r["kind"] == "run_finished" and r["run_id"] == owner_run for r in records(prefix))
            assert len(peer.requests) == 10 and journal.read_bytes() == prefix
            assert not (work / "manifest.json").exists()
            owner.kill()
            assert owner.wait(timeout=WAIT) == -signal.SIGKILL
        finally:
            (work / "release").touch(exist_ok=True)
            peer.release.set()
            peer.stop.set()
            if owner.poll() is None:
                owner.kill()
                owner.wait(timeout=WAIT)
            write_json(root / "cleanup.json", reap_adopted_fixture_children())
    assert json.loads((root / "cleanup.json").read_text()) == []
    (root / "pre-loss.jsonl").write_bytes(prefix)
    _, shown = cli("job-after-loss", "jobs", sid, "--run", owner_run, "--job", job_id, "--output")
    view, = shown["jobs"]
    assert view["state"] == "exited" and view["joined"] and view["result"]["stdout"]["text"] == SCAN
    assert not shown["writer_live"] and shown["unknown_outcome_start_attempts"] == []
    assert journal.read_bytes() == prefix and len(peer.requests) == 10
    fresh_pid, final = run("fresh", "--session", sid, "--approve-ask", RESUME)
    assert fresh_pid != owner.pid and final["session_id"] == sid and final["final_text"] == DONE
    data = journal.read_bytes()
    assert data.startswith(prefix) and data.startswith(archive_bytes)
    rows = records(data)
    assert [r for r in rows if r["kind"] == "command_job"] == job_rows
    assert (work / "invocations.jsonl").read_bytes() == invocations and (work / "archive.txt").read_text() == EVIDENCE
    assert [(r["name"], r["run_id"] == final["run_id"]) for r in rows if r["kind"] == "tool_attempt"] == [
        ("read_file", False), ("job_start", False), ("job_wait", False),
        ("session_search", True), ("session_read", True), ("write_file", True),
    ]
    write, = [r for r in rows if r["kind"] == "tool_attempt" and r["name"] == "write_file"]
    write_result, = [r for r in rows if r["kind"] == "tool_result" and r["attempt_id"] == write["attempt_id"]]
    assert write_result["status"] == "ok" and write_result["run_id"] == final["run_id"]
    correction, = [r for r in rows if r["kind"] == "follow_up"]
    assert correction["followup_id"] == followup and correction["run_id"] == owner_run
    assert correction["state"] == "injected"
    terminal = [r for r in rows if r["kind"] == "run_finished"]
    assert [(r["run_id"], r["status"]) for r in terminal[-2:]] == [(owner_run, "failed"), (final["run_id"], "completed")]
    assert "interrupted" in terminal[-2]["reason"]
    selected = [r for r in rows if r["kind"] == "compaction_used" and r["run_id"] == final["run_id"]]
    assert len(selected) == 4 and all(r["selection"]["id"] == two["id"] for r in selected)
    manifest = (work / "manifest.json").read_bytes()
    assert json.loads(manifest) == {"route": "west-7", "ceiling": 17, "job": "scan-ok-K4"}
    assert len(peer.requests) == 14 and not peer.errors, peer.errors
    return {"verified": True, "session": sid, "checkpoints": [one["id"], two["id"]],
            "covered_records": [one["covered_records"], two["covered_records"]], "reductions": reductions,
            "archive_source": peer.archive_source,
            "correction": followup, "job_id": job_id, "invocations": 1, "owner_pid": owner.pid, "fresh_pid": fresh_pid,
            "journal_sha256": sha256(data).hexdigest(), "manifest_sha256": sha256(manifest).hexdigest(),
            "terminal": ["failed", "completed"], "loopback_requests": 14, "upstream_requests": 0,
            "binary_sha256": sha256(binary.read_bytes()).hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path, help="new directory for fixture evidence")
    args = parser.parse_args()
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(36, 1, 0, 0, 0) != 0:  # Linux PR_SET_CHILD_SUBREAPER
        raise OSError(ctypes.get_errno(), "could not set fixture child subreaper")
    signal.signal(signal.SIGTERM, watchdog)
    os.umask(0o077)
    root = args.output.resolve()
    root.mkdir()
    with HTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.requests, peer.errors = [], []
        peer.started, peer.joined, peer.release, peer.stop = [Event() for _ in range(4)]
        listener = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        listener.start()
        try:
            result = qualify(args.binary.resolve(strict=True), root, peer)
        finally:
            peer.release.set()
            peer.stop.set()
            peer.shutdown()
            listener.join(timeout=WAIT)
            assert not listener.is_alive()
            write_json(root / "requests.json", peer.requests)
            write_json(root / "errors.json", peer.errors)
            assert not reap_adopted_fixture_children()
    write_json(root / "RESULT.json", result)
    print(json.dumps(result))


if __name__ == "__main__":
    main()
