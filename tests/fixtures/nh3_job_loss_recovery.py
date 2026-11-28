"""Qualify installed recovery of a lost job and a queued correction."""

import argparse
import ctypes
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
from threading import Event, Thread
from time import monotonic, sleep

from nh1_run_scoped_evidence import tool_call, tool_result
from scripted_provider import MODEL, ScriptedRequestHandler, response

WAIT = 8
FIRST = "Start the allowlisted fixture job and keep the run open."
RECOVER = "Continue after acknowledging the interrupted job."
AGAIN = "Confirm that the reconciled session still continues."
CORRECTION = "Do not schedule the violet inventory scan."
USERS_BY_REQUEST = ([FIRST], [FIRST], [FIRST, RECOVER], [FIRST, RECOVER, AGAIN])
JOB_TOOLS = ["job_start", "job_status", "job_wait", "job_cancel"]
REPLY = "Continuation completed."
PROBE = """import json
import os
from pathlib import Path
from time import monotonic, sleep

with open("invocations.jsonl", "a", encoding="utf-8") as log:
    log.write(json.dumps({"pid": os.getpid(), "parent": os.getppid(),
                          "group": os.getpgrp()}) + "\\n")
    log.flush()
    os.fsync(log.fileno())
Path("ready").touch()
deadline = monotonic() + 35
while not Path("release").exists():
    if monotonic() >= deadline:
        raise SystemExit(70)
    sleep(0.01)
"""


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def records(data):
    return [json.loads(line) for line in data.splitlines()]


def proc_identity(pid):
    stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return int(stat[1]), int(stat[2]), int(stat[19])  # parent, group, start time


def open_owned_job(pid, expected):
    assert proc_identity(pid) == expected, "job identity changed before pidfd open"
    fd = os.pidfd_open(pid)
    try:
        assert proc_identity(pid) == expected, "job identity changed after pidfd open"
    except BaseException:
        os.close(fd)
        raise
    return fd


def wait_ready(path):
    deadline = monotonic() + WAIT
    while not path.exists():
        if monotonic() >= deadline:
            raise TimeoutError(f"job did not fsync its invocation within {WAIT} seconds")
        sleep(0.01)


def reap_adopted_fixture_children():
    # This standalone controller launches only the CLI and its exact no-fork
    # probe. Popen/subprocess.run own the CLI waits. After the owner dies, the
    # subreaper owns any residual orphan, including on an assertion failure.
    deadline = monotonic() + WAIT
    reaped = []
    while True:
        try:
            pid, status = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            return reaped
        if pid:
            reaped.append({"pid": pid, "exit_code": os.waitstatus_to_exitcode(status)})
        elif monotonic() >= deadline:
            raise TimeoutError("owned orphan did not exit within the cleanup bound")
        else:
            sleep(0.01)


class Peer(ScriptedRequestHandler):
    def do_POST(self):
        peer = self.server
        try:
            assert self.path == "/v1/chat/completions"
            assert self.headers["Authorization"] == "Bearer synthetic-job-key"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            body = json.loads(self.rfile.read(size))
            index = len(peer.requests)
            peer.requests.append(body)
            assert index < len(USERS_BY_REQUEST) and body["model"] == MODEL
            assert {t["function"]["name"] for t in body["tools"]} == set(JOB_TOOLS)
            messages = body["messages"]
            assert CORRECTION not in json.dumps(messages)
            users = [m["content"] for m in messages if m["role"] == "user"]
            assert users == USERS_BY_REQUEST[index]
            if index == 0:
                reply = tool_call("job_start", {"argv": peer.argv})
            else:
                started = tool_result(messages, "job_start")
                assert started["status"] == "running" and started["argv"] == peer.argv
                if index == 1:
                    peer.job = started
                    peer.followup_dispatched.set()
                    assert peer.release_http.wait(3 * WAIT), "held provider request not released"
                    return
                assert started == peer.job  # historical start receipt only
                reply = {"content": REPLY}
            raw = json.dumps(response(reply)).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        except Exception as error:
            peer.errors.append(repr(error))


def qualify(binary, root, peer):
    work = root / "workspace"
    work.mkdir()
    probe = work / "job_probe.py"
    probe.write_text(PROBE)
    invocation = work / "invocations.jsonl"
    allow = [str(Path(sys.executable).resolve()), probe.name]
    peer.argv = allow
    home, cfg = root / "home", root / "agent.toml"
    cfg.write_text(f"""
[agent]
id = "job-loss"
instructions = "Use only the configured fixture job."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
api_key_env = "FIXTURE_JOB_KEY"
[grants]
workspace = {json.dumps(str(work))}
tools = {json.dumps(JOB_TOOLS)}
[limits]
deadline_secs = 25
max_turns = 3
max_tool_calls = 1
[commands]
sandbox = "landlock"
allow = {json.dumps([allow])}
[commands.jobs]
enabled = true
allow = {json.dumps([allow])}
timeout_secs = 40
max_starts = 1
max_active = 1
""")
    command = [binary, "--config", cfg, "--home", home]
    offline = {"PATH": os.defpath, "HOME": str(root)}
    online = {**offline, "FIXTURE_JOB_KEY": "synthetic-job-key"}

    def cli(phase, *args, code=0, env=offline):
        out = subprocess.run([*command, *args], env=env, stdin=subprocess.DEVNULL,
                             capture_output=True, timeout=WAIT)
        (root / f"{phase}.out").write_bytes(out.stdout)
        (root / f"{phase}.err").write_bytes(out.stderr)
        assert out.returncode == code, (phase, out.stdout, out.stderr, peer.errors)
        return json.loads(out.stdout.splitlines()[-1])

    ownership = {"controller_pid": os.getpid(), "forced_job_signal": False}
    pidfd = None
    with (root / "original.out").open("wb") as out, (root / "original.err").open("wb") as err:
        owner = subprocess.Popen([*command, "run", "--approve-ask", FIRST], env=online,
                                 stdin=subprocess.DEVNULL, stdout=out, stderr=err)
        ownership["owner_pid"] = owner.pid
        try:
            assert peer.followup_dispatched.wait(WAIT), ("post-start dispatch", peer.errors)
            wait_ready(work / "ready")
            journal, = home.glob("agents/*/sessions/*.jsonl")
            sid = journal.stem
            before = journal.read_bytes()
            (root / "pre-loss.jsonl").write_bytes(before)
            started, = [r for r in records(before) if r["kind"] == "command_job"]
            attempt, = [r for r in records(before) if r["kind"] == "tool_attempt"]
            details = started["details"]
            pid = details["pid"]
            job_id, attempt_id = started["job_id"], attempt["attempt_id"]
            assert started["state"] == "started" and peer.job["job_id"] == job_id
            assert attempt["name"] == "job_start" and details["start_attempt"] == attempt_id
            assert details["harness_pid"] == owner.pid and details["argv"] == allow
            assert details["sandbox"] == "landlock"
            assert not any(r["kind"] in ("run_finished", "job_notification") for r in records(before))
            single_invocation = invocation.read_bytes()
            assert records(single_invocation) == [{"pid": pid, "parent": owner.pid, "group": pid}]
            assert details["boot_id"] == Path("/proc/sys/kernel/random/boot_id").read_text().strip()
            generation = details["proc_starttime"]
            assert details["pgid"] == pid
            pidfd = open_owned_job(pid, (owner.pid, pid, generation))
            ownership.update(job_pid=pid, proc_starttime=generation)

            # The first owner cannot drain its inbox while this confirmed
            # post-start model request is held. Queue through a separate CLI.
            queued = cli("queue-correction", "steer", sid, CORRECTION)
            correction_id = queued["followup_id"]
            pending = cli("queued-correction", "steer-status", sid, correction_id)
            assert queued["state"] == pending["state"] == "queued"
            assert pending["followup_id"] == correction_id and pending["source"] == "inbox"
            assert journal.read_bytes() == before and len(peer.requests) == 2

            owner.kill()
            ownership["owner_exit"] = owner.wait(timeout=WAIT)
            assert ownership["owner_exit"] == -signal.SIGKILL
            peer.release_http.set()
            assert proc_identity(pid) == (os.getpid(), pid, generation)
            ownership["job_adopted"] = True
            observed = cli("survivor", "jobs", sid, "--job", job_id)["jobs"][0]
            assert observed["state"] == "unknown_unowned"
            assert observed["observation_now"]["observed"] == "surviving"
            assert observed["observation_now"]["members"] == [pid]
            assert journal.read_bytes() == before

            (work / "release").touch()
            assert select.select([pidfd], [], [], WAIT)[0], "job did not exit after fixture release"
            waited, exit_status = os.waitpid(pid, os.WNOHANG)
            assert waited == pid
            ownership["job_exit"] = os.waitstatus_to_exitcode(exit_status)
            assert ownership["job_exit"] == 0 and journal.read_bytes() == before
        finally:
            if owner.poll() is None:
                owner.kill()
                ownership["owner_exit"] = owner.wait(timeout=WAIT)
            peer.release_http.set()
            (work / "release").touch(exist_ok=True)
            if pidfd is not None:
                try:
                    if not select.select([pidfd], [], [], WAIT)[0]:
                        signal.pidfd_send_signal(pidfd, signal.SIGKILL)
                        ownership["forced_job_signal"] = True
                finally:
                    os.close(pidfd)
            try:
                ownership["cleanup_reaps"] = reap_adopted_fixture_children()
            finally:
                write_json(root / "PROCESSES.json", ownership)
    assert not ownership["cleanup_reaps"] and not ownership["forced_job_signal"]

    lost_run = started["run_id"]
    gone_view = cli("gone", "jobs", sid, "--job", job_id, "--output")
    assert cli("gone-run", "jobs", sid, "--run", lost_run, "--output") == gone_view
    assert gone_view["unknown_outcome_start_attempts"] == [attempt_id]
    gone = gone_view["jobs"][0]
    assert gone["state"] == "unknown_unowned" and "result" not in gone
    assert gone["observation_now"]["observed"] == "gone" and not gone["observation_now"]["members"]
    shown = cli("show", "show", sid)
    assert not shown["writer_live"] and shown["status"] == "uncertain"
    assert shown["open_command_jobs"] == [
        {"job_id": job_id, "run_id": started["run_id"], "start_attempt": attempt_id, "outcome": "unknown"}
    ]
    assert journal.read_bytes() == before and len(peer.requests) == 2

    interrupted_compaction = cli("interrupted-compaction", "context", "compact", "--session", sid,
                                 code=2, env=online)
    assert interrupted_compaction["code"] == "session_invalid"
    assert "refuses interrupted" in interrupted_compaction["message"]
    assert journal.read_bytes() == before and len(peer.requests) == 2

    base = ("run", "--session", sid)
    refused = cli("no-ack", *base, RECOVER, code=7, env=online)
    assert refused["code"] == "interrupted_effect" and attempt_id in refused["message"]
    closed = journal.read_bytes()
    rejected = cli("rejected-correction", "steer-status", sid, correction_id)
    assert rejected["followup_id"] == correction_id and rejected["state"] == "rejected"
    assert rejected["reason"] == "owner_run_ended" and rejected["source"] == "journal"
    unknown_compaction = cli("unknown-job-compaction", "context", "compact", "--session", sid,
                             code=2, env=online)
    assert unknown_compaction["code"] == "session_invalid"
    assert "refuses unknown effects" in unknown_compaction["message"]
    assert journal.read_bytes() == closed and len(peer.requests) == 2
    wrong = cli("wrong-ack", *base, "--ack-interrupted", job_id, RECOVER, code=2, env=online)
    assert wrong["code"] == "unknown_ack" and job_id in wrong["message"]
    after_refusal = journal.read_bytes()
    assert after_refusal == closed and after_refusal.startswith(before)
    correction, refusal_tail = records(after_refusal[len(before):])
    assert correction["kind"] == "follow_up" and correction["followup_id"] == correction_id
    assert correction["state"] == "rejected" and correction["details"] == {"reason": "owner_run_ended"}
    assert correction.get("content") is None
    assert refusal_tail["kind"] == "run_finished" and refusal_tail["status"] == "uncertain"
    assert refusal_tail["run_id"] == started["run_id"]
    (root / "after-refusal.jsonl").write_bytes(after_refusal)
    assert len(peer.requests) == 2 and invocation.read_bytes() == single_invocation

    recovered = cli("ack", *base, "--ack-interrupted", attempt_id, RECOVER, env=online)
    continued = cli("next", *base, AGAIN, env=online)
    assert all(r["status"] == "completed" and r["final_text"] == REPLY
               for r in (recovered, continued))
    final = journal.read_bytes()
    view = cli("reconciled", "jobs", sid, "--job", job_id, "--output")["jobs"][0]
    assert view["state"] == "reconciled_unknown" and "result" not in view
    assert view["reconciled"]["start_attempt"] == attempt_id
    assert view["reconciled"]["outcome"] == "unknown" and view["reconciled"]["relaunched"] is False
    assert view["reconciled"]["observation"]["observed"] == "gone"
    assert journal.read_bytes() == final and final.startswith(after_refusal)
    rows = records(final)
    assert [r for r in rows if r["kind"] == "follow_up"] == [correction]
    assert not any(r["kind"].startswith("compaction_") for r in rows)
    assert CORRECTION.encode() not in final
    assert cli("rejected-after-continuation", "steer-status", sid, correction_id) == rejected
    assert journal.read_bytes() == final
    other_run = [r for r in rows if r["kind"] == "run_started"][-1]["run_id"]
    assert other_run != lost_run
    scoped = cli("reconciled-run", "jobs", sid, "--run", lost_run, "--job", job_id, "--output")
    assert scoped["jobs"] == [view] and scoped["unknown_outcome_start_attempts"] == []
    assert scoped == cli("reconciled-run-all", "jobs", sid, "--run", lost_run, "--output")
    empty = cli("empty-run", "jobs", sid, "--run", other_run)
    assert empty["jobs"] == [] and empty["jobs_omitted"] == 0
    assert empty["unknown_outcome_start_attempts"] == []
    absent = cli("foreign-run", "jobs", sid, "--run", sid, code=2)
    assert absent["code"] == "session_invalid" and "run" in absent["message"]
    absent_job = cli("foreign-job", "jobs", sid, "--run", other_run, "--job", job_id, code=2)
    assert absent_job["code"] == "session_invalid" and "job" in absent_job["message"]
    assert journal.read_bytes() == final
    job_rows = [r for r in rows if r["kind"] == "command_job"]
    assert [(r["job_id"], r["state"]) for r in job_rows] == [
        (job_id, "started"), (job_id, "reconciled_unknown"),
    ]
    assert [r for r in rows if r["kind"] == "tool_attempt"] == [attempt]
    assert not any(r["kind"] == "job_notification" for r in rows)
    assert b"HARNESS NOTIFICATION" not in (root / "ack.out").read_bytes() + (root / "next.out").read_bytes()
    assert "HARNESS NOTIFICATION" not in json.dumps(peer.requests)
    assert [r["status"] for r in rows if r["kind"] == "run_finished"] == [
        "uncertain", "completed", "completed",
    ]
    assert invocation.read_bytes() == single_invocation and not peer.errors
    assert len(peer.requests) == 4
    return {"verified": True, "session": sid, "job_id": job_id, "start_attempt": attempt_id,
            "invocations": 1, "job_process": ownership,
            "correction": {"id": correction_id, "states": ["queued", "rejected"],
                           "provider_replay": False, "reason": "owner_run_ended"},
            "compaction_refusals": ["interrupted_run", "unknown_job"],
            "loopback_requests": len(peer.requests), "upstream_requests": 0,
            "journal_sha256": sha256(final).hexdigest(),
            "binary_sha256": sha256(binary.read_bytes()).hexdigest()}


def watchdog(_signal, _frame):
    raise TimeoutError("outer fixture watchdog interrupted the controller")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path, help="new directory for fixture evidence")
    args = parser.parse_args()
    # Linux PR_SET_CHILD_SUBREAPER gives this isolated controller ownership
    # of the one orphan after SIGKILL, including the ability to reap it.
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(36, 1, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "could not set fixture child subreaper")
    signal.signal(signal.SIGTERM, watchdog)
    os.umask(0o077)
    root = args.output.resolve()
    root.mkdir(mode=0o700)
    with HTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.requests, peer.errors = [], []
        peer.followup_dispatched, peer.release_http = Event(), Event()
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            result = qualify(args.binary.resolve(strict=True), root, peer)
        finally:
            peer.release_http.set()
            peer.shutdown()
            thread.join(timeout=WAIT)
            assert not thread.is_alive()
            write_json(root / "requests.json", peer.requests)
            write_json(root / "errors.json", peer.errors)
            final_reaps = reap_adopted_fixture_children()
            write_json(root / "FINAL_REAPS.json", final_reaps)
    assert not final_reaps, "an unexpected fixture child remained after continuation"
    write_json(root / "RESULT.json", result)
    print(json.dumps(result))


if __name__ == "__main__":
    main()
