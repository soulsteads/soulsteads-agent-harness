"""Drive two installed agents through a brief-only A2A review and recovery."""

import argparse
from contextlib import contextmanager
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import signal
import subprocess
from threading import Event, Thread
from time import monotonic, sleep

from acp_approval_recovery import reap
from nh1_run_scoped_evidence import tool_call
from scripted_provider import ScriptedRequestHandler, response

WAIT = 8
TOKEN = "fixture-only-independent-reviewer-token"
WRONG_TOKEN = "fixture-only-invalid-reviewer-token-000"
TOOL = "a2a_send"
BRIEF = "PR #22 (synthetic): inspect pr22.txt and return your review."
TASK = "Private coordinator context. Ask the reviewer for a short PR #22 review."
NEXT = "Summarize the existing outcome without contacting the reviewer again."
SENDER_ROLE = "Coordinator-only instructions. You do not own the reviewer's files."
RECEIVER_ROLE = "Independent reviewer: read only your synthetic review workspace."
SOURCE = "PR #22\nCHECK-22: the proposed rename drops the validation step.\n"
REVIEW = "PR #22: request changes. CHECK-22 identifies dropped validation."
CASES = ("unconfigured", "no-approval", "unlisted-peer", "missing-token", "wrong-bearer",
         "allowed", "lost")


def load_lines(path):
    return [json.loads(line) for line in path.read_bytes().splitlines()]


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


class Model(ScriptedRequestHandler):
    def do_POST(self):
        peer = self.server
        try:
            assert self.path == "/v1/chat/completions"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            request = json.loads(self.rfile.read(size))
            index = len(peer.requests)
            peer.requests.append(request)
            assert request["model"] == peer.role + "-scripted"
            reply = self.reviewer(request, index) if peer.role == "reviewer" else self.coordinator(request, index)
            if reply is None:
                self.close_connection = True
                peer.closed_without_reply.set()
                return
            status, data = 200, response(reply)
            data["model"] = request["model"]
        except Exception as error:
            peer.errors.append(repr(error))
            status, data = 500, {"error": "fixture script mismatch"}
        raw = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def reviewer(self, request, index):
        peer = self.server
        messages = request["messages"]
        assert [t["function"]["name"] for t in request.get("tools", [])] == ["read_file"]
        assert messages[0]["role"] == "system" and messages[0]["content"].endswith("\n\n" + RECEIVER_ROLE)
        assert messages[1] == {"role": "user", "content": BRIEF}
        assert TASK not in json.dumps(messages) and SENDER_ROLE not in json.dumps(messages)
        if index == 0:
            assert peer.case in ("allowed", "lost", "reviewer-restart") and len(messages) == 2
            peer.dispatched.set()
            if peer.case in ("lost", "reviewer-restart"):
                assert peer.release.wait(2 * WAIT), "receiver read was not released"
            if peer.case == "reviewer-restart":
                return None
            return tool_call("read_file", {"path": "pr22.txt"})
        assert index == 1 and peer.case != "reviewer-restart", "reviewer dispatch was replayed"
        result, = [m["content"] for m in messages if m.get("tool_call_id") == "read_file"]
        assert result == SOURCE
        return {"content": REVIEW}

    def coordinator(self, request, index):
        peer = self.server
        messages = request["messages"]
        tools = {t["function"]["name"]: t["function"]["parameters"] for t in request.get("tools", [])}
        assert messages[0]["role"] == "system" and messages[0]["content"].endswith("\n\n" + SENDER_ROLE)
        assert set(tools) == ({"list_dir"} if peer.case == "unconfigured" else {"list_dir", TOOL})
        assert messages[1] == {"role": "user", "content": TASK}
        if index == 0:
            if TOOL in tools:
                schema = tools[TOOL]
                assert schema["additionalProperties"] is False
                assert set(schema["properties"]) == {"peer", "brief", "return_immediately"}
                assert set(schema["required"]) == {"peer", "brief"}
                assert schema["properties"]["return_immediately"]["type"] == "boolean"
                assert schema["properties"]["return_immediately"]["default"] is False
                assert schema["properties"]["peer"]["enum"] == ["reviewer"]
            alias = "foreign" if peer.case == "unlisted-peer" else "reviewer"
            return tool_call(TOOL, {"peer": alias, "brief": BRIEF})

        output, = [m["content"] for m in messages if m.get("tool_call_id") == TOOL]
        if peer.case == "allowed":
            result = json.loads(output)
            assert result["state"] == "TASK_STATE_COMPLETED" and result["untrusted_peer_text"] == REVIEW
            if index == 1:
                peer.task = result["task_id"]
            else:
                assert index == 2 and result["task_id"] == peer.task
                assert messages[-1] == {"role": "user", "content": NEXT}
        else:
            assert index == 1
            if peer.case == "lost":
                assert messages[-1] == {"role": "user", "content": NEXT}
                assert "effect is unknown" in output and "NOT replayed" in output
            else:
                expected = {
                    "unconfigured": "not granted", "no-approval": "requires approval",
                    "unlisted-peer": "unconfigured A2A peer",
                    "missing-token": "bearer environment value is missing or invalid",
                }
                assert expected[peer.case] in output
        return {"content": "The scripted coordinator has finished."}


@contextmanager
def model(root, role, case, handler=Model):
    with HTTPServer(("127.0.0.1", 0), handler) as peer:
        peer.role, peer.case, peer.requests, peer.errors = role, case, [], []
        peer.dispatched, peer.release = Event(), Event()
        peer.closed_without_reply = Event()
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            yield peer
        finally:
            peer.release.set()
            peer.shutdown()
            thread.join(timeout=WAIT)
            assert not thread.is_alive(), role
            write_json(root / f"{role}-requests.json", peer.requests)
            write_json(root / f"{role}-errors.json", peer.errors)


def config(role, peer, workspace, tools):
    role_text = RECEIVER_ROLE if role == "reviewer" else SENDER_ROLE
    return f"""
[agent]
id = "{role}"
instructions = {json.dumps(role_text)}
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{role}-scripted"
[grants]
workspace = {json.dumps(str(workspace))}
tools = {json.dumps(tools)}
[limits]
deadline_secs = 20
max_turns = 4
max_tool_calls = 3
"""


def wait_for(phase, condition):
    deadline = monotonic() + WAIT
    while monotonic() < deadline:
        result = condition()
        if result:
            return result
        sleep(0.01)
    raise TimeoutError(phase)


def start_receiver(command, root, env, *, cwd=None):
    out, err = root / "receiver.out", root / "receiver.err"
    with out.open("wb") as stdout, err.open("wb") as stderr:
        proc = subprocess.Popen([*command, "a2a", "serve"], env=env, cwd=cwd,
                                stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr)
    try:
        def listening():
            assert proc.poll() is None, ("receiver exited before binding", err.read_text())
            ready = out.read_bytes()
            if ready.endswith(b"\n"):
                value = json.loads(ready.splitlines()[0])
                assert value["type"] == "a2a_listening" and value["protocol_version"] == "1.0"
                return value["addr"]
            return None
        return proc, wait_for("receiver did not publish its listener", listening)
    except BaseException:
        reap(proc, "receiver startup")
        raise


def exercise(binary, root, case, send, receive):
    coordinator_ws, reviewer_ws = root / "coordinator-work", root / "reviewer-work"
    coordinator_ws.mkdir()
    reviewer_ws.mkdir()
    (reviewer_ws / "pr22.txt").write_text(SOURCE)
    (coordinator_ws / "pr22.txt").write_text("COORDINATOR PRIVATE DECOY\n")
    coordinator_cfg, reviewer_cfg = root / "coordinator.toml", root / "reviewer.toml"
    coordinator_home, reviewer_home = root / "coordinator-home", root / "reviewer-home"
    coordinator = [binary, "--config", coordinator_cfg, "--home", coordinator_home]
    reviewer = [binary, "--config", reviewer_cfg, "--home", reviewer_home]
    env = {"PATH": os.defpath, "HOME": str(root)}
    reviewer_cfg.write_text(config("reviewer", receive, reviewer_ws, ["read_file"]) + """
[a2a]
enabled = true
bind = "127.0.0.1:0"
token_env = "FIXTURE_REVIEWER_TOKEN"
request_timeout_secs = 12
""")
    server, address = start_receiver(reviewer, root, {**env, "FIXTURE_REVIEWER_TOKEN": TOKEN})
    try:
        tools = ["list_dir"] if case == "unconfigured" else ["list_dir", TOOL]
        configured = config("coordinator", send, coordinator_ws, tools)
        if case != "unconfigured":
            configured += f'\n[a2a_peers.reviewer]\naddress = "{address}"\ntoken_env = "FIXTURE_SENDER_TOKEN"\n'
        coordinator_cfg.write_text(configured)
        online = {**env, "FIXTURE_SENDER_TOKEN": WRONG_TOKEN if case == "wrong-bearer" else TOKEN}
        if case == "missing-token":
            online = env

        def cli(phase, *args, code=0):
            out = subprocess.run([*coordinator, *args], env=online, stdin=subprocess.DEVNULL,
                                 capture_output=True, timeout=WAIT)
            (root / f"{phase}.out").write_bytes(out.stdout)
            (root / f"{phase}.err").write_bytes(out.stderr)
            assert out.returncode == code, (phase, out.returncode, out.stdout, out.stderr)
            return load_lines(root / f"{phase}.out")[-1]

        def reviewer_finished():
            files = list(reviewer_home.glob("agents/reviewer/sessions/*.jsonl"))
            if len(files) == 1:
                raw = files[0].read_bytes()
                if raw.endswith(b"\n") and json.loads(raw.splitlines()[-1])["kind"] == "run_finished":
                    return files[0], raw
            return None

        if case == "lost":
            with (root / "first.out").open("wb") as out, (root / "first.err").open("wb") as err:
                parent = subprocess.Popen([*coordinator, "run", "--approve-ask", TASK], env=online,
                                          stdin=subprocess.DEVNULL, stdout=out, stderr=err)
                try:
                    assert receive.dispatched.wait(WAIT), (parent.poll(), receive.errors, send.errors)
                    journal, = coordinator_home.glob("agents/coordinator/sessions/*.jsonl")
                    before = journal.read_bytes()
                    attempt, = [r for r in load_lines(journal) if r["kind"] == "tool_attempt"]
                    assert not any(r["kind"] == "tool_result" for r in load_lines(journal))
                    parent.kill()
                    assert parent.wait(timeout=WAIT) == -signal.SIGKILL
                    write_json(root / "lost-owner.json", {"pid": parent.pid, "exit_code": parent.returncode})
                finally:
                    reap(parent, "lost coordinator")
                    receive.release.set()
            assert journal.read_bytes() == before and len(send.requests) == 1
            refused = cli("no-ack", "run", "--session", journal.stem, NEXT, code=7)
            assert refused["code"] == "interrupted_effect" and attempt["attempt_id"] in refused["message"]
            assert len(send.requests) == 1
            _, inspected = wait_for("reviewer did not finish before acknowledgement", reviewer_finished)
            assert json.loads(inspected.splitlines()[-1])["status"] == "completed"
            (root / "pre-ack-reviewer.jsonl").write_bytes(inspected)
            end = cli("ack", "run", "--session", journal.stem, "--ack-interrupted",
                      attempt["attempt_id"], NEXT)
            assert end["status"] == "completed" and journal.read_bytes().startswith(before)
        else:
            flag = () if case == "no-approval" else ("--approve-ask",)
            end = cli("first", "run", *flag, TASK, code=7 if case == "wrong-bearer" else 0)
            if case == "wrong-bearer":
                assert end["status"] == "uncertain" and "authentication refusal" in end["reason"]
            else:
                assert end["status"] == "completed"
            journal, = coordinator_home.glob("agents/coordinator/sessions/*.jsonl")
            if case == "allowed":
                before = journal.read_bytes()
                end = cli("resume", "run", "--session", journal.stem, NEXT)
                assert end["status"] == "completed" and journal.read_bytes().startswith(before)

        local = load_lines(journal)
        attempts = [r for r in local if r["kind"] == "tool_attempt"]
        results = [r for r in local if r["kind"] == "tool_result"]
        expected = {"allowed": "ok", "lost": "uncertain",
                    "unconfigured": "denied", "no-approval": "denied", "unlisted-peer": "denied",
                    "missing-token": "denied"}
        if case == "wrong-bearer":
            assert not results
            refused = cli("no-ack", "run", "--session", journal.stem, NEXT, code=7)
            assert refused["code"] == "interrupted_effect"
            assert attempts[0]["attempt_id"] in refused["message"]
            status = "uncertain"
        else:
            result, = results
            status = result["status"]
            assert status == expected[case] and result["call_id"] == TOOL
        assert [r["name"] for r in attempts] == (
            [TOOL] if case in ("allowed", "lost", "wrong-bearer") else []
        )
        assert all("child_id" not in r and r["kind"] != "child_started" for r in local)
        if case in ("allowed", "lost"):
            remote_path, raw = wait_for("reviewer's single task did not finish", reviewer_finished)
            remote = [json.loads(line) for line in raw.splitlines()]
            started, = [r for r in remote if r["kind"] == "run_started"]
            assert remote[-1]["status"] == "completed" and remote_path.stem != journal.stem
            assert [r["content"] for r in remote if r["kind"] == "user_message"] == [BRIEF]
            assert [r["name"] for r in remote if r["kind"] == "tool_attempt"] == ["read_file"]
            assert len(receive.requests) == 2
            if case == "allowed":
                projected = json.loads(result["content"])
                assert projected["task_id"] == started["run_id"] == send.task
                assert projected == {
                    "task_id": started["run_id"], "state": "TASK_STATE_COMPLETED",
                    "untrusted_peer_text": REVIEW,
                }
                assert len(send.requests) == 3
            else:
                assert len(send.requests) == 2 and "NOT replayed" in result["content"]
                assert started["run_id"] not in journal.read_text()
                assert raw == (root / "pre-ack-reviewer.jsonl").read_bytes()
        else:
            assert not receive.requests and not list(reviewer_home.glob("agents/*/sessions/*.jsonl"))
            assert len(send.requests) == (1 if case == "wrong-bearer" else 2)
        for path in root.glob("*.out"):
            assert TOKEN.encode() not in path.read_bytes() and WRONG_TOKEN.encode() not in path.read_bytes()
        assert TOKEN not in journal.read_text() and WRONG_TOKEN not in journal.read_text()
        assert not send.errors and not receive.errors, (send.errors, receive.errors)
        return {"coordinator_requests": len(send.requests), "reviewer_requests": len(receive.requests),
                "status": status, "tool_attempts": len(attempts)}
    finally:
        if server.poll() is None:
            server.terminate()
        try:
            outcome = server.wait(timeout=WAIT)
            write_json(root / "receiver-exit.json", {"pid": server.pid, "exit_code": outcome})
            assert outcome == 0, ("receiver shutdown", outcome)
        finally:
            reap(server, "receiver shutdown")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--case", choices=CASES)
    args = parser.parse_args()
    binary, root = args.binary.resolve(strict=True), args.output.resolve()
    os.umask(0o077)
    root.mkdir(mode=0o700)
    results = {}
    for case in (args.case,) if args.case else CASES:
        folder = root / case
        folder.mkdir()
        with model(folder, "coordinator", case) as coordinator, model(folder, "reviewer", case) as reviewer:
            results[case] = exercise(binary, folder, case, coordinator, reviewer)
    report = {"verified": True, "cases": results,
              "loopback_model_requests": sum(v["coordinator_requests"] + v["reviewer_requests"] for v in results.values()),
              "upstream_requests": 0, "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    write_json(root / "RESULT.json", report)
    print(json.dumps(report))


if __name__ == "__main__":
    main()
