"""Qualify checklist recovery on an installed CLI using a disposable Git repository."""

import argparse
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import signal
import subprocess
from threading import Event, Thread
import time

MODEL = "nh5-scripted"
INITIAL = "def clamp(value, low, high):\n    raise NotImplementedError\n"
FIXED = "def clamp(value, low, high):\n    return min(max(value, low), high)\n"
TEST = """from clamp import clamp

for value, low, high, expected in [(-3, 0, 9, 0), (4, 0, 9, 4), (12, 0, 9, 9)]:
    assert clamp(value, low, high) == expected
print("PASS: 3 clamp cases")
"""
INSPECT = "Inspect clamp.py and add its regression test"
IMPLEMENT = "Implement clamp in clamp.py"
BEFORE = "Inspect the clamp stub, add a regression test, then implement clamp."
AFTER = "Continue the interrupted checklist and complete the pending implementation."
READ_ARGS = {"path": "clamp.py", "start_line": 1, "end_line": 2}
SAVED_NOTE = "Read exact source lines and saved test_clamp.py."


def jsonl(raw):
    return [json.loads(line) for line in raw.splitlines()]


def save(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def file_receipt(path):
    st = path.stat()
    return {"sha256": sha256(path.read_bytes()).hexdigest(), "inode": st.st_ino, "mtime_ns": st.st_mtime_ns}


def tool_response(*calls):
    return {"role": "assistant", "tool_calls": [
        {"type": "function", "id": id_, "function": {"name": name, "arguments": json.dumps(args)}}
        for id_, name, args in calls
    ]}


def menu(request, call_id):
    message, = [m for m in request["messages"] if m.get("tool_call_id") == call_id]
    return json.loads(message["content"])


def cite(request, call_id, name, path):
    result = menu(request, call_id)
    entry, = [item for item in result["citable_tool_results"]
              if item["tool"] == name and path in item["arguments"]]
    return entry["attempt_id"]


def compact(tasks):
    return [{**{k: task[k] for k in ("id", "title", "status", "note") if k in task},
             "evidence_count": len(task.get("evidence", []))} for task in tasks]


class Peer(BaseHTTPRequestHandler):
    def setup(self):
        self.request.settimeout(3)
        super().setup()

    def log_message(self, *_):
        pass

    def reply(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        s = self.server
        try:
            assert self.path == "/v1/chat/completions"
            size = int(self.headers["Content-Length"])
            assert 0 < size <= 65536
            request = json.loads(self.rfile.read(size))
            assert request["model"] == MODEL
            assert {item["function"]["name"] for item in request["tools"]} == {
                "task_list", "read_file", "write_file", "edit_file"}
            receipt = {"phase": s.phase, "request": request}
            s.wire.append(receipt)
            step = len(s.wire)
            assert s.phase == ("original" if step <= 6 else "fresh"), (step, s.phase)
            if step == 1:
                answer = tool_response(("add-inspect", "task_list", {"op": "add", "title": INSPECT}),
                                       ("add-implement", "task_list", {"op": "add", "title": IMPLEMENT}))
            elif step == 2:
                assert [(item["id"], item["status"]) for item in menu(request, "add-implement")["tasks"]] == [
                    ("t1", "pending"), ("t2", "pending")]
                answer = tool_response(("inspect-source", "read_file", READ_ARGS))
            elif step == 3:
                source, = [m["content"] for m in request["messages"] if m.get("tool_call_id") == "inspect-source"]
                assert source == "[range complete]\n1: def clamp(value, low, high):\n2:     raise NotImplementedError"
                answer = tool_response(("save-test", "write_file", {"path": "test_clamp.py", "content": TEST}))
            elif step == 4:
                answer = tool_response(("old-evidence", "task_list", {"op": "evidence", "title": "clamp.py test_clamp.py"}))
            elif step == 5:
                evidence = [cite(request, "old-evidence", "read_file", "clamp.py"),
                            cite(request, "old-evidence", "write_file", "test_clamp.py")]
                answer = tool_response(("done-inspect", "task_list", {"op": "update", "id": "t1",
                                      "status": "done", "note": SAVED_NOTE, "evidence": evidence}))
            elif step == 6:
                assert [(t["status"], t["evidence_count"]) for t in menu(request, "done-inspect")["tasks"]] == [
                    ("done", 2), ("pending", 0)]
                receipt["response"] = "held before pending edit"
                s.cut.set()
                try:
                    assert s.release.wait(12), "controller did not release original request"
                    self.close_connection = True
                finally:
                    s.held_finished.set()
                return
            elif step == 7:
                assert request["messages"][-1]["content"] == AFTER
                answer = tool_response(("fresh-list", "task_list", {"op": "list"}))
            elif step == 8:
                recovered = menu(request, "fresh-list")
                assert recovered["tasks"] == s.expected_tasks and recovered["count"] == 2
                answer = tool_response(("fresh-edit", "edit_file", {"path": "clamp.py",
                                      "old_string": "raise NotImplementedError",
                                      "new_string": "return min(max(value, low), high)"}))
            elif step == 9:
                answer = tool_response(("fresh-evidence", "task_list", {"op": "evidence", "title": "edit_file clamp.py"}))
            elif step == 10:
                answer = tool_response(("done-implementation", "task_list", {"op": "update", "id": "t2",
                                      "status": "done", "note": "Applied the clamp edit.",
                                      "evidence": [cite(request, "fresh-evidence", "edit_file", "clamp.py")]}))
            else:
                assert step == 11
                assert [(t["status"], t["evidence_count"]) for t in menu(request, "done-implementation")["tasks"]] == [
                    ("done", 2), ("done", 1)]
                answer = {"role": "assistant", "content": "The pending implementation is now recorded as done."}
            response = {"model": MODEL, "choices": [{"message": answer,
                        "finish_reason": "tool_calls" if "tool_calls" in answer else "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}
            receipt["response"] = response
            self.reply(200, response)
        except Exception as error:
            s.errors.append(repr(error))
            try:
                self.reply(500, {"error": "checklist fixture mismatch"})
            except OSError:
                pass


def run(binary, root):
    os.umask(0o077)
    root.mkdir(mode=0o700)
    workspace, env_home = root / "repo", root / "environment"
    workspace.mkdir()
    env_home.mkdir()
    env = {"HOME": str(env_home), "PATH": os.defpath, "GIT_CONFIG_NOSYSTEM": "1", "NO_PROXY": "127.0.0.1"}
    subprocess.run(["git", "-c", "init.templateDir=", "init", "--quiet"], cwd=workspace,
                   env=env, stdin=subprocess.DEVNULL, timeout=4, check=True)
    source, test = workspace / "clamp.py", workspace / "test_clamp.py"
    source.write_text(INITIAL)
    subprocess.run(["git", "add", "--", "clamp.py"], cwd=workspace,
                   env=env, stdin=subprocess.DEVNULL, timeout=4, check=True)
    home, config = root / "data", root / "agent.toml"
    peer = ThreadingHTTPServer(("127.0.0.1", 0), Peer)
    peer.cut, peer.release, peer.held_finished = Event(), Event(), Event()
    peer.wire, peer.errors = [], []
    listener = Thread(target=peer.serve_forever, kwargs={"poll_interval": .05}, daemon=True)
    listener.start()
    config.write_text(f"""
[agent]
id = "nh5-checklist"
instructions = "Use the fixture checklist and retain actual tool evidence."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
[grants]
workspace = {json.dumps(str(workspace))}
tools = ["task_list", "read_file", "write_file", "edit_file"]
[limits]
max_turns = 12
max_tool_calls = 10
deadline_secs = 20
""")
    command = [binary, "--config", config, "--home", home]
    children = []
    report = {"passed": False, "upstream_requests": 0, "binary_sha256": sha256(binary.read_bytes()).hexdigest()}

    def launch(label, *argv):
        with (root / f"{label}.out").open("wb") as out, (root / f"{label}.err").open("wb") as err:
            proc = subprocess.Popen([*command, *argv], cwd=workspace, env=env,
                                    stdin=subprocess.DEVNULL, stdout=out, stderr=err)
        children.append((label, proc))
        return proc

    def wait(proc, label, timeout=8):
        try:
            return proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired as error:
            raise TimeoutError(f"{label}: owned CLI {proc.pid} exceeded {timeout} seconds") from error

    def completed(label, *argv):
        status = wait(launch(label, *argv), label)
        output = (root / f"{label}.out").read_bytes()
        assert status == 0, (label, status, output[-1200:], peer.errors)
        assert not peer.errors, peer.errors
        return output

    try:
        peer.phase = "original"
        initial = launch("original", "run", BEFORE)
        deadline = time.monotonic() + 8
        while not peer.cut.wait(min(.05, max(0, deadline - time.monotonic()))):
            assert initial.poll() is None, (peer.errors, (root / "original.out").read_text())
            if time.monotonic() >= deadline:
                raise TimeoutError("original: pending-edit cutpoint was not observed within 8 seconds")
        assert not peer.errors and initial.poll() is None and len(peer.wire) == 6
        journal, = home.glob("agents/*/sessions/*.jsonl")
        prefix = journal.read_bytes()
        old = jsonl(prefix)
        old_results = {r["call_id"]: r for r in old if r["kind"] == "tool_result"}
        evidence = [old_results[k]["attempt_id"] for k in ("inspect-source", "save-test")]
        assert all(old_results[k]["status"] == "ok" for k in ("inspect-source", "save-test", "done-inspect"))
        assert not any(r["kind"] == "run_finished" for r in old)
        assert source.read_text() == INITIAL and test.read_text() == TEST
        saved_test = file_receipt(test)
        stub = file_receipt(source)
        assert not any(r["kind"] == "tool_attempt" and r["name"] == "edit_file" for r in old)
        (root / "at-interruption.jsonl").write_bytes(prefix)
        initial.kill()
        assert wait(initial, "SIGKILL reap", 3) == -signal.SIGKILL
        peer.release.set()
        assert peer.held_finished.wait(2)
        assert journal.read_bytes() == prefix
        sid = journal.stem
        shown = json.loads(completed("show-before", "show", sid))
        human = completed("show-human-before", "show", "--human", sid).decode()
        run_id = shown["open_run"]
        assert shown["session_id"] == sid and shown["writer_live"] is False
        assert shown["status"] == "uncertain" and shown["runs"][0]["engine_status"] == "none"
        assert shown["interrupted_attempts"] == [] and shown["runs"][0]["unknown_effect_attempts"] == []
        assert f"run 1/1 {run_id}  UNCERTAIN (recorded none)" in human
        assert "tool attempt(s) with UNKNOWN effect" not in human
        assert shown["tasks"] == [
            {"id": "t1", "title": INSPECT, "status": "done", "note": SAVED_NOTE, "evidence": evidence,
             "added_in_run": run_id, "updated_in_run": run_id},
            {"id": "t2", "title": IMPLEMENT, "status": "pending",
             "added_in_run": run_id, "updated_in_run": run_id},
        ]
        assert f"t1 [done] {INSPECT} (evidence: 2)" in human and f"t2 [pending] {IMPLEMENT}" in human
        assert journal.read_bytes() == prefix and len(peer.wire) == 6
        assert file_receipt(source) == stub and file_receipt(test) == saved_test
        test_argv = ["/usr/bin/python3", "-B", "test_clamp.py"]
        baseline_test = subprocess.run(test_argv, cwd=workspace, env=env, capture_output=True, timeout=4)
        (root / "baseline-test.stderr").write_bytes(baseline_test.stderr)
        assert baseline_test.returncode == 1 and b"NotImplementedError" in baseline_test.stderr
        peer.expected_tasks = compact(shown["tasks"])
        peer.phase = "fresh"
        fresh = jsonl(completed("fresh", "run", "--session", sid, AFTER))
        final = journal.read_bytes()
        assert final.startswith(prefix) and len(peer.wire) == 11
        assert fresh[-1]["type"] == "run_finished" and fresh[-1]["status"] == "completed"
        appended = jsonl(final[len(prefix):])
        old_terminal, new_terminal = [r for r in appended if r["kind"] == "run_finished"]
        assert old_terminal["run_id"] == run_id and old_terminal["status"] == "failed"
        assert "no tool attempt with unknown effect" in old_terminal["reason"]
        fresh_run = new_terminal["run_id"]
        assert fresh_run == fresh[-1]["run_id"] != run_id
        result, = [r for r in appended if r["kind"] == "tool_result" and r["call_id"] == "fresh-edit"]
        assert result["status"] == "ok"
        coding_attempt, = [r for r in appended if r["kind"] == "tool_attempt" and r["name"] != "task_list"]
        assert coding_attempt["name"] == "edit_file" and coding_attempt["attempt_id"] == result["attempt_id"]
        final_show = json.loads(completed("show-after", "show", sid))
        assert final_show["status"] == "completed" and final_show["open_run"] is None
        assert final_show["runs"][0]["engine_status"] == "failed"
        assert final_show["tasks"] == [shown["tasks"][0], {
            **shown["tasks"][1], "status": "done", "note": "Applied the clamp edit.",
            "evidence": [result["attempt_id"]], "updated_in_run": fresh_run,
        }]
        assert [r["task_id"] for r in appended if r["kind"] == "task_event"] == ["t2"]
        assert file_receipt(test) == saved_test and source.read_text() == FIXED
        verification = subprocess.run(test_argv, cwd=workspace, env=env,
                                      capture_output=True, timeout=4, check=True)
        assert verification.stdout == b"PASS: 3 clamp cases\n"
        changed = subprocess.run(["git", "diff", "--name-only", "--"], cwd=workspace, env=env,
                                 capture_output=True, timeout=4, check=True)
        assert changed.stdout == b"clamp.py\n"
        assert journal.read_bytes() == final and len(peer.wire) == 11
        report.update(passed=True, session=sid, prior_run=run_id, fresh_run=fresh_run,
                      before=shown["tasks"], after=final_show["tasks"], actual_edit_attempt=result["attempt_id"],
                      completed_test=saved_test, baseline_test_exit=baseline_test.returncode,
                      completed_test_stdout=verification.stdout.decode().strip(),
                      old_journal_sha256=sha256(prefix).hexdigest(), final_journal_sha256=sha256(final).hexdigest(),
                      show_provider_requests=0, fresh_coding_attempts=1)
    except BaseException as error:
        report["failure"] = repr(error)
        raise
    finally:
        peer.release.set()
        cleanup_errors = []
        reaped = []
        for label, proc in children:
            try:
                if proc.poll() is None:
                    proc.kill()
                reaped.append({"phase": label, "pid": proc.pid, "exit": wait(proc, label + " cleanup", 3)})
            except (OSError, TimeoutError) as error:
                cleanup_errors.append(str(error))
        shutdown = Thread(target=peer.shutdown, daemon=True)
        shutdown.start()
        shutdown.join(timeout=2)
        peer.server_close()
        listener.join(timeout=2)
        if shutdown.is_alive() or listener.is_alive():
            cleanup_errors.append("listener cleanup exceeded deadline")
        report.update(loopback_requests=len(peer.wire), peer_errors=peer.errors, cleanup_errors=cleanup_errors,
                      owned_processes=reaped)
        report["passed"] = report["passed"] and not (cleanup_errors or peer.errors)
        save(root / "WIRE.json", peer.wire)
        save(root / "RESULT.json", report)
        if cleanup_errors:
            raise RuntimeError(f"checklist fixture cleanup failed: {cleanup_errors}")
    print(json.dumps(report))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path, help="new directory for isolated evidence")
    arguments = parser.parse_args()
    run(arguments.binary.resolve(strict=True), arguments.output.resolve())
