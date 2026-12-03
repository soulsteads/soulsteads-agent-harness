"""Run the shipped standing-role example files with installed CLI and scripted peers."""

import argparse
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import pty
from select import select
import shutil
import subprocess
import sys
from threading import Thread
from time import monotonic
import tomllib

from a2a_async_brief import stop_reviewer
from a2a_task_readback import Recorder
from acp_approval_recovery import reap
from independent_a2a import TOKEN, WAIT, Model, load_lines, model, start_receiver, write_json
from nh1_run_scoped_evidence import tool_call

EXAMPLE = Path(__file__).resolve().parents[2] / "examples/a2a-review"
TASK = "Review PR #22"
BRIEF = "Review PR #22."
DIFF = "pr-22.diff"
VERDICT = "REQUEST_CHANGES: pr-22.diff removes the check that rejects empty titles."
DENIAL = "The review request was declined at approval."
COORDINATOR_TOOLS = ["a2a_send", "a2a_get_task", "a2a_wait"]
REVIEWER_TOOLS = ["read_file"]
QUESTION = b"allow? [y]es / [N]o / [a]lways for this tool in this session: "
# Attach the slave in the exec helper. The fixture has HTTP threads, so avoid
# running Python code in a preexec_fn between fork and exec.
TTY_EXEC = """
import fcntl, os, sys, termios
os.setsid()
fd = int(sys.argv[1])
fcntl.ioctl(fd, termios.TIOCSCTTY, 0)
os.close(fd)
os.execv(sys.argv[2], sys.argv[2:])
"""


class RecipeModel(Model):
    def messages(self, request, role, tools):
        peer = self.server
        messages = request["messages"]
        own, other = (role, "reviewer" if role == "coordinator" else "coordinator")
        assert messages[0]["role"] == "system"
        assert messages[0]["content"].endswith("\n\n" + peer.instructions[own])
        assert all(peer.instructions[other] not in (message.get("content") or "") for message in messages)
        actual = [t["function"]["name"] for t in request["tools"]]
        assert sorted(actual) == sorted(tools), (actual, tools)
        return messages

    def coordinator(self, request, index):
        messages = self.messages(request, "coordinator", COORDINATOR_TOOLS)
        assert messages[1] == {"role": "user", "content": TASK}
        if index == 0:
            assert len(messages) == 2
            return tool_call("a2a_send", {"peer": "reviewer", "brief": BRIEF})
        assert index == 1
        output, = [m["content"] for m in messages if m.get("tool_call_id") == "a2a_send"]
        if self.server.case == "deny":
            assert "DENIED" in output
            return {"content": DENIAL}
        receipt = json.loads(output)
        assert receipt["state"] == "TASK_STATE_COMPLETED" and receipt["untrusted_peer_text"] == VERDICT
        self.server.task_id = receipt["task_id"]
        return {"content": "Reviewer verdict: " + receipt["untrusted_peer_text"]}

    def reviewer(self, request, index):
        messages = self.messages(request, "reviewer", REVIEWER_TOOLS)
        assert self.server.case == "approve" and messages[1] == {"role": "user", "content": BRIEF}
        if index == 0:
            assert len(messages) == 2
            return tool_call("read_file", {"path": DIFF})
        assert index == 1
        diff, = [m["content"] for m in messages if m.get("tool_call_id") == "read_file"]
        assert diff == self.server.diff and "-    if not title.strip():" in diff
        return {"content": VERDICT}


def read_approval(master, wire, root):
    transcript = bytearray()
    deadline = monotonic() + WAIT
    while QUESTION not in transcript:
        remaining = deadline - monotonic()
        assert remaining > 0 and select([master], [], [], remaining)[0], "approval question did not arrive"
        transcript.extend(os.read(master, 4096))
        assert len(transcript) < 16384, "approval transcript exceeded the fixture limit"
    assert b'"peer": "reviewer"' in transcript and b'"brief": "Review PR #22."' in transcript
    assert not wire.requests, "brief dispatched before the operator's answer"
    (root / "approval.tty").write_bytes(transcript)


def run_coordinator(command, env, wire, root, cwd, answer):
    master, slave = pty.openpty()
    try:
        with (root / "coordinator.out").open("wb") as out, (root / "coordinator.err").open("wb") as err:
            proc = subprocess.Popen([sys.executable, "-c", TTY_EXEC, str(slave), *command],
                                    env=env, cwd=cwd, pass_fds=(slave,), stdin=subprocess.DEVNULL,
                                    stdout=out, stderr=err)
            try:
                read_approval(master, wire, root)
                assert os.write(master, answer) == len(answer)
                assert proc.wait(timeout=WAIT) == 0, (root / "coordinator.err").read_text()
            finally:
                reap(proc, "recipe coordinator")
    finally:
        os.close(slave)
        os.close(master)


def configured_copy(path, old, new):
    source = path.read_text()
    assert source.count(old) == 1
    path.write_text(source.replace(old, new))


def exercise(binary, root, case, send, receive, wire):
    recipe = root / "recipe"
    shutil.copytree(EXAMPLE, recipe)
    roles = ("coordinator", "reviewer")
    instructions = {role: (recipe / f"{role}.md").read_text() for role in roles}
    send.instructions = receive.instructions = instructions
    receive.diff = (recipe / "reviewer-work" / DIFF).read_text()
    (recipe / "coordinator-work").mkdir()
    workspaces = {role: recipe / f"{role}-work" for role in roles}
    before = {role: [(p.relative_to(workspace), p.read_bytes()) for p in sorted(workspace.rglob("*"))]
              for role, workspace in workspaces.items()}
    coord_cfg, review_cfg = (recipe / f"{role}.toml" for role in roles)
    configured_copy(coord_cfg, 'address = "127.0.0.1:8470"', f'address = "127.0.0.1:{wire.server_port}"')
    configured_copy(review_cfg, 'bind = "127.0.0.1:8470"', 'bind = "127.0.0.1:0"')
    for path, allowed in ((coord_cfg, COORDINATOR_TOOLS), (review_cfg, REVIEWER_TOOLS)):
        cfg = tomllib.loads(path.read_text())
        assert cfg["grants"]["tools"] == allowed
        assert not ({"commands", "delegation", "mcp_servers"} & cfg.keys())
    assert tomllib.loads(coord_cfg.read_text())["grants"]["approval"] == {"a2a_send": "ask"}
    coord_home, review_home = (root / f"{role}-home" for role in roles)
    env = {"PATH": os.defpath, "HOME": str(root), "REVIEWER_A2A_TOKEN": TOKEN,
           "COORDINATOR_MODEL_URL": f"http://127.0.0.1:{send.server_port}/v1",
           "REVIEWER_MODEL_URL": f"http://127.0.0.1:{receive.server_port}/v1"}
    reviewer, wire.address = start_receiver([binary, "--config", review_cfg.name, "--home", review_home],
                                            root, env, cwd=recipe)
    wire.requests, wire.errors, wire.fault = [], [], None
    thread = Thread(target=wire.serve_forever, kwargs={"poll_interval": 0.05})
    thread.start()
    try:
        approved = case == "approve"
        run_coordinator([binary, "--config", coord_cfg.name, "--home", coord_home, "run", "--ask-tty", TASK],
                        env, wire, root, recipe, b"y\n" if approved else b"n\n")
        local, = coord_home.glob("agents/coordinator/sessions/*.jsonl")
        rows = load_lines(local)
        decision, = [r for r in rows if r["kind"] == "approval_decision"]
        assert decision["decision"] == ("allow" if approved else "deny")
        assert decision["source"] == "tty"
        assert rows[-1]["kind"] == "run_finished" and rows[-1]["status"] == "completed"
        attempts = [r for r in rows if r["kind"] == "tool_attempt"]
        assert [r["name"] for r in attempts] == (["a2a_send"] if approved else [])
        assert not any(r["kind"].startswith("child_") for r in rows)
        final = [r["content"] for r in rows if r["kind"] == "assistant_message"][-1]
        assert len(send.requests) == 2 and not send.errors
        if approved:
            request, = wire.requests
            assert set(request) == {"jsonrpc", "id", "method", "params"} and request["method"] == "SendMessage"
            assert request["params"] == {
                "message": {"messageId": request["id"], "role": "ROLE_USER",
                            "parts": [{"text": BRIEF, "mediaType": "text/plain"}]},
                "configuration": {"returnImmediately": False, "historyLength": 0,
                                  "acceptedOutputModes": ["text/plain"]},
            }
            assert attempts[0]["attempt_id"] == decision["attempt_id"]
            assert final == "Reviewer verdict: " + VERDICT and len(receive.requests) == 2
            remote, = review_home.glob("agents/reviewer/sessions/*.jsonl")
            reviewed = load_lines(remote)
            assert [r["run_id"] for r in reviewed if r["kind"] == "run_started"] == [send.task_id]
            assert [r["content"] for r in reviewed if r["kind"] == "user_message"] == [BRIEF]
            check, = [r for r in reviewed if r["kind"] == "tool_attempt"]
            assert check["name"] == "read_file" and json.loads(check["arguments"]) == {"path": DIFF}
            assert reviewed[-1]["status"] == "completed"
            assert not any(r["kind"].startswith("child_") for r in reviewed)
        else:
            assert final == DENIAL and not wire.requests and not receive.requests
            assert not list(review_home.glob("agents/*/sessions/*.jsonl"))
        for home, role in ((coord_home, "coordinator"), (review_home, "reviewer")):
            assert all(p.name == role for p in (home / "agents").glob("*"))
        for role, workspace in workspaces.items():
            after = [(p.relative_to(workspace), p.read_bytes()) for p in sorted(workspace.rglob("*"))]
            assert after == before[role]
        assert not wire.errors and not receive.errors
        return {"send_message": len(wire.requests), "coordinator_requests": len(send.requests),
                "reviewer_requests": len(receive.requests), "workspaces_unchanged": True}
    finally:
        try:
            wire.shutdown()
            thread.join(timeout=WAIT)
            assert not thread.is_alive()
            write_json(root / "wire.json", wire.requests)
            write_json(root / "wire-errors.json", wire.errors)
        finally:
            stop_reviewer(reviewer, "recipe reviewer")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    binary, root = args.binary.resolve(strict=True), args.output.resolve()
    root.mkdir(mode=0o700)
    cases = {}
    for case in ("approve", "deny"):
        folder = root / case
        folder.mkdir()
        with (model(folder, "coordinator", case, RecipeModel) as send,
              model(folder, "reviewer", case, RecipeModel) as receive,
              HTTPServer(("127.0.0.1", 0), Recorder) as wire):
            cases[case] = exercise(binary, folder, case, send, receive, wire)
    report = {"verified": True, "cases": cases, "upstream_requests": 0,
              "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    write_json(root / "RESULT.json", report)
    print(json.dumps(report))


if __name__ == "__main__":
    main()
