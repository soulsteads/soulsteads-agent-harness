"""Verify an approved brief finishes the coordinator turn before reviewer release."""

import argparse
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import signal
import subprocess
from threading import Thread

from a2a_task_readback import Recorder
from acp_approval_recovery import reap
from independent_a2a import (
    BRIEF, REVIEW, SOURCE, TASK, TOKEN, TOOL, WAIT, Model, config, load_lines,
    model, start_receiver, wait_for, write_json,
)
from nh1_run_scoped_evidence import tool_call

CASES = {
    "immediate": {"return_immediately": True},
    "reviewer-restart": {"return_immediately": True},
    "explicit-false": {"return_immediately": False},
    "default": {},
    "unapproved": {"return_immediately": True},
    "string": {"return_immediately": "true"},
    "null": {"return_immediately": None},
    "extra": {"return_immediately": True, "task_id": "foreign"},
}


class Coordinator(Model):
    def coordinator(self, request, index):
        assert index in (0, 1) and request["messages"][1] == {"role": "user", "content": TASK}
        if index == 0:
            return tool_call(TOOL, {"peer": "reviewer", "brief": BRIEF, **CASES[self.server.case]})
        result, = [m for m in request["messages"] if m.get("tool_call_id") == TOOL]
        assert result["role"] == "tool"
        return {"content": "The coordinator turn has finished."}


class BriefRecorder(Recorder):
    def end_headers(self):
        peer = self.server
        if peer.wait_for_dispatch and len(peer.requests) == 1:
            assert peer.reviewer.dispatched.wait(WAIT), "reviewer did not reach barrier before receipt"
            assert not peer.reviewer.release.is_set()
            peer.receipt_at_barrier = True
        super().end_headers()


def read_task(coordinator, root, env, task_id):
    readback = subprocess.run([*coordinator, "a2a", "get-task", "reviewer", task_id],
                              env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=WAIT)
    (root / "get-task.out").write_bytes(readback.stdout)
    (root / "get-task.err").write_bytes(readback.stderr)
    assert readback.returncode == 0 and not readback.stderr, readback
    return json.loads(readback.stdout)


def stop_reviewer(reviewer, phase):
    if reviewer.poll() is None:
        reviewer.terminate()
    try:
        assert reviewer.wait(timeout=WAIT) == 0, phase
    finally:
        reap(reviewer, phase)


def exercise(binary, root, case, send, receive, wire):
    env = {"HOME": str(root), "PATH": os.defpath, "FIXTURE_A2A": TOKEN}
    coord_home, review_home = root / "coordinator-home", root / "reviewer-home"
    coord_cfg, review_cfg = root / "coordinator.toml", root / "reviewer.toml"
    work, review_work = root / "coordinator-work", root / "reviewer-work"
    work.mkdir()
    review_work.mkdir()
    (review_work / "pr22.txt").write_text(SOURCE)
    (work / "pr22.txt").write_text("COORDINATOR PRIVATE DECOY\n")
    coord_cfg.write_text(config("coordinator", send, work, [TOOL]) + f"""
[a2a_peers.reviewer]
address = "127.0.0.1:{wire.server_port}"
token_env = "FIXTURE_A2A"
""")
    review_cfg.write_text(config("reviewer", receive, review_work, ["read_file"]) + """
[a2a]
enabled = true
bind = "127.0.0.1:0"
token_env = "FIXTURE_A2A"
request_timeout_secs = 12
""")
    coordinator = [binary, "--config", coord_cfg, "--home", coord_home]
    reviewer_cmd = [binary, "--config", review_cfg, "--home", review_home]
    reviewer, wire.address = start_receiver(reviewer_cmd, root, env)
    wire.requests, wire.errors, wire.fault = [], [], None
    immediate = case in ("immediate", "reviewer-restart")
    wire.wait_for_dispatch = immediate
    wire.reviewer = receive
    wire.receipt_at_barrier = False
    thread = Thread(target=wire.serve_forever, kwargs={"poll_interval": 0.05})
    thread.start()
    try:
        approved = [] if case == "unapproved" else ["--approve-ask"]
        blocking = case in ("default", "explicit-false")
        with (root / "coordinator.out").open("wb") as out, (root / "coordinator.err").open("wb") as err:
            owner = subprocess.Popen([*coordinator, "run", *approved, TASK], env=env,
                                     stdin=subprocess.DEVNULL, stdout=out, stderr=err)
            try:
                if blocking:
                    assert receive.dispatched.wait(WAIT), ("reviewer did not reach barrier", wire.errors)
                    journal, = coord_home.glob("agents/coordinator/sessions/*.jsonl")
                    assert owner.poll() is None and not receive.release.is_set()
                    assert not any(r["kind"] in ("tool_result", "run_finished") for r in load_lines(journal))
                    receive.release.set()
                assert owner.wait(timeout=WAIT) == 0, (case, (root / "coordinator.err").read_text())
            finally:
                reap(owner, f"{case} coordinator")

        journal, = coord_home.glob("agents/coordinator/sessions/*.jsonl")
        local = load_lines(journal)
        assert local[-1]["kind"] == "run_finished" and local[-1]["status"] == "completed"
        result, = [r for r in local if r["kind"] == "tool_result"]
        attempts = [r for r in local if r["kind"] == "tool_attempt"]
        assert len(send.requests) == 2 and not send.errors, send.errors
        if not blocking and not immediate:
            reason = {"unapproved": "requires approval",
                      "string": "return_immediately must be a boolean",
                      "null": "return_immediately must be a boolean",
                      "extra": "accepts only peer, brief and return_immediately"}[case]
            assert result["status"] == "denied" and reason in result["content"], result
            assert not attempts and not wire.requests and not receive.requests
            assert not list(review_home.glob("agents/*/sessions/*.jsonl"))
            return {"send_message": 0, "get_task": 0, "model_requests": 2, "status": "denied"}

        assert result["status"] == "ok", ("approved brief did not return a receipt", result)
        attempt, = attempts
        approval, = [r for r in local if r["kind"] == "approval_decision"]
        assert attempt["effect"] == "unknown" and approval["decision"] == "allow"
        assert approval["attempt_id"] == attempt["attempt_id"]
        assert json.loads(attempt["arguments"]) == {
            "peer": "reviewer", "brief": BRIEF, **CASES[case],
        }
        schema, = [t["function"]["parameters"] for t in send.requests[0]["tools"]
                   if t["function"]["name"] == TOOL]
        assert set(schema["required"]) == {"peer", "brief"} and not schema["additionalProperties"]
        field = schema["properties"]["return_immediately"]
        assert field["type"] == "boolean" and field["default"] is False
        receipt = json.loads(result["content"])
        task_id = receipt["task_id"]
        submit, = wire.requests
        assert submit["method"] == "SendMessage"
        assert submit["params"]["configuration"] == {
            "returnImmediately": immediate, "historyLength": 0,
            "acceptedOutputModes": ["text/plain"],
        }
        assert submit["params"]["message"] == {
            "messageId": submit["id"], "role": "ROLE_USER",
            "parts": [{"text": BRIEF, "mediaType": "text/plain"}],
        }
        remote, = review_home.glob("agents/reviewer/sessions/*.jsonl")
        if immediate:
            assert receipt == {"state": "TASK_STATE_WORKING", "task_id": task_id}
            assert wire.receipt_at_barrier and not receive.release.is_set() and len(receive.requests) == 1
            before = remote.read_bytes()
            rows = [json.loads(line) for line in before.splitlines()]
            assert [r["run_id"] for r in rows if r["kind"] == "run_started"] == [task_id]
            assert not any(r["kind"] in ("assistant_message", "tool_attempt", "run_finished") for r in rows)
            (root / "before-release-reviewer.jsonl").write_bytes(before)
            write_json(root / "before-release.json", {
                "coordinator_exit": owner.returncode, "coordinator_status": local[-1]["status"],
                "task_id": task_id, "peer_state": receipt["state"],
                "receipt_at_reviewer_barrier": True, "reviewer_released": False,
            })
            if case == "reviewer-restart":
                coordinator_before = journal.read_bytes()
                config_before = coord_cfg.read_bytes()
                address = wire.address
                killed_pid = reviewer.pid
                assert reviewer.poll() is None and not receive.release.is_set()
                reviewer.kill()
                assert reviewer.wait(timeout=WAIT) == -signal.SIGKILL
                reviewer = None
                assert remote.read_bytes() == before
                receive.release.set()
                assert receive.closed_without_reply.wait(WAIT), "first provider connection did not close"
                assert len(receive.requests) == 1

                # The first listener used port zero to obtain a fixture-owned
                # port. Its replacement must bind that exact address.
                config_text = review_cfg.read_text()
                assert config_text.count('bind = "127.0.0.1:0"') == 1
                review_cfg.write_text(config_text.replace('bind = "127.0.0.1:0"', f'bind = "{address}"'))
                restart = root / "restart"
                restart.mkdir()
                reviewer, rebound = start_receiver(reviewer_cmd, restart, env)
                assert rebound == address and reviewer.pid != killed_pid
                assert remote.read_bytes() == before and len(receive.requests) == 1
                snapshot = read_task(coordinator, root, env, task_id)
                assert snapshot == {
                    "state": "TASK_STATE_FAILED",
                    "untrusted_peer_text": "The run did not finish: the server stopped or the run was abandoned. Nothing was replayed or resumed.",
                }
                assert [r["method"] for r in wire.requests] == ["SendMessage", "GetTask"]
                assert wire.requests[1]["params"] == {"id": task_id, "historyLength": 0}
                assert remote.read_bytes() == before and journal.read_bytes() == coordinator_before
                assert len(send.requests) == 2 and len(receive.requests) == 1
                restarted_pid = reviewer.pid
                stop_reviewer(reviewer, "restarted reviewer")
                reviewer = None
                assert len(send.requests) == 2 and len(receive.requests) == 1
                assert not receive.errors and not send.errors and not wire.errors
                assert list(remote.parent.glob("*.jsonl")) == [remote]
                assert remote.read_bytes() == before and journal.read_bytes() == coordinator_before
                assert coord_cfg.read_bytes() == config_before
                (root / "after-readback-reviewer.jsonl").write_bytes(remote.read_bytes())
                write_json(root / "restart.json", {
                    "task_id": task_id, "reviewer_session_id": remote.stem,
                    "reviewer_home": str(review_home), "reviewer_address": address,
                    "peer_alias_address": f"127.0.0.1:{wire.server_port}",
                    "killed_pid": killed_pid, "killed_exit": -signal.SIGKILL,
                    "restarted_pid": restarted_pid, "restarted_exit": 0,
                    "reviewer_journal_sha256": sha256(before).hexdigest(),
                    "coordinator_journal_sha256": sha256(coordinator_before).hexdigest(),
                    "coordinator_model_requests": 2, "reviewer_model_requests": 1,
                })
                return {"send_message": 1, "get_task": 1, "model_requests": 3, "status": "failed"}
            receive.release.set()
        else:
            assert receipt == {"state": "TASK_STATE_COMPLETED", "task_id": task_id,
                               "untrusted_peer_text": REVIEW}

        def finished():
            raw = remote.read_bytes()
            if raw.endswith(b"\n") and json.loads(raw.splitlines()[-1])["kind"] == "run_finished":
                return raw
            return None

        terminal = wait_for("reviewer did not complete after release", finished)
        rows = [json.loads(line) for line in terminal.splitlines()]
        assert [r["run_id"] for r in rows if r["kind"] == "run_started"] == [task_id]
        assert [r["name"] for r in rows if r["kind"] == "tool_attempt"] == ["read_file"]
        assert rows[-1]["status"] == "completed"
        if case == "immediate":
            assert read_task(coordinator, root, env, task_id) == {
                "state": "TASK_STATE_COMPLETED", "untrusted_peer_text": REVIEW,
            }
            assert wire.requests[1]["params"] == {"id": task_id, "historyLength": 0}
            assert remote.read_bytes() == terminal
        gets = int(case == "immediate")
        assert [r["method"] for r in wire.requests] == ["SendMessage"] + ["GetTask"] * gets
        assert not wire.errors and not receive.errors and len(receive.requests) == 2
        return {"send_message": 1, "get_task": gets, "model_requests": 4, "status": "ok"}
    finally:
        receive.release.set()
        try:
            wire.shutdown()
            thread.join(timeout=WAIT)
            assert not thread.is_alive()
            write_json(root / "wire.json", wire.requests)
            assert not wire.errors, wire.errors
        finally:
            if reviewer is not None:
                stop_reviewer(reviewer, f"{case} reviewer")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--case", choices=CASES)
    args = parser.parse_args()
    os.umask(0o077)
    binary, root = args.binary.resolve(strict=True), args.output.resolve()
    root.mkdir(mode=0o700)
    outcomes = {}
    for case in (args.case,) if args.case else CASES:
        folder = root / case
        folder.mkdir()
        reviewer_case = "reviewer-restart" if case == "reviewer-restart" else "lost"
        with (model(folder, "coordinator", case, Coordinator) as send,
              model(folder, "reviewer", reviewer_case) as receive,
              HTTPServer(("127.0.0.1", 0), BriefRecorder) as wire):
            outcomes[case] = exercise(binary, folder, case, send, receive, wire)
    report = {"verified": True, "cases": outcomes, "upstream_requests": 0,
              "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    write_json(root / "RESULT.json", report)
    print(json.dumps(report))


if __name__ == "__main__":
    main()
