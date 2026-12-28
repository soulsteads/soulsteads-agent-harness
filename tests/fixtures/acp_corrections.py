"""Exercise installed ACP corrections at a background job and permission wait."""

import argparse
from contextlib import contextmanager
import fcntl
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
from threading import Event, Thread
from time import monotonic
from uuid import uuid4

from acp_approval_recovery import Client, journal, prompt, restored_model
from nh1_run_scoped_evidence import tool_call, tool_result
from nh3_job_loss_recovery import JOB_TOOLS, PROBE, wait_ready
from scripted_provider import response

WAIT = 8
MODEL = "acp-correction-fixture"
STEER = "_soulsteads/steer"
STATUS = "_soulsteads/steer-status"
FIRST = "Start one fixture job."
CORRECTION = "Use the blue report label."
WAIT_APPROVAL = "Ask before writing the guard file."
REJECTED = "Discard the red report label."
NEXT = "Confirm the retained blue label."


class Peer(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_POST(self):
        peer = self.server
        try:
            self.connection.settimeout(WAIT)
            n = int(self.headers["Content-Length"])
            assert 0 < n < 65536 and self.path == "/v1/chat/completions"
            request = json.loads(self.rfile.read(n))
            i = len(peer.requests)
            peer.requests.append(request)
            messages = request["messages"]
            users = [m["content"] for m in messages if m["role"] == "user"]
            assert all(REJECTED not in user for user in users), users
            users = [user for user in users if not user.startswith("[HARNESS NOTIFICATION")]
            assert {t["function"]["name"] for t in request["tools"]} == {*JOB_TOOLS, "write_file"}
            if i == 0:
                assert users == [FIRST]
                answer = tool_call("job_start", {"argv": peer.argv})
            elif i == 1:
                assert users == [FIRST]
                started = tool_result(messages, "job_start")
                assert started["status"] == "running" and started["argv"] == peer.argv
                peer.job_id = started["job_id"]
                peer.dispatched.set()
                assert peer.release.wait(WAIT * 2), "test did not release provider barrier"
                answer = tool_call("job_wait", {"job_id": peer.job_id})
            elif i == 2:
                assert users[0] == FIRST and len(users) == 2 and users[-1].endswith(CORRECTION)
                assert users[-1].startswith("[Operator follow-up ")
                joined = tool_result(messages, "job_wait")
                assert joined["terminal"] is True and joined["joined"] is True, joined
                assert joined["result"]["status"] == "succeeded", joined
                assert joined["result"]["process_group_reaped"] is True, joined
                peer.injected_request.set()
                assert peer.complete.wait(WAIT * 2), "test did not release completion barrier"
                answer = {"content": "Blue report completed."}
            elif i == 3:
                assert users[-1] == WAIT_APPROVAL
                answer = tool_call("write_file", {"path": "guard.txt", "content": "unapproved"})
            else:
                assert i == 4 and users[-1] == NEXT
                assert sum(user.endswith(CORRECTION) for user in users) == 1
                answer = {"content": "Blue label retained."}
            status, body = 200, response(answer)
        except Exception as error:
            peer.errors.append(repr(error))
            status, body = 500, {"error": "scripted ACP correction check failed"}
        raw = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def run(binary, root, peer, transcript, result):
    ws, home = root / "workspace", root / "home"
    ws.mkdir()
    (ws / "job_probe.py").write_text(PROBE)
    guard = ws / "guard.txt"
    guard.write_text("original")
    peer.argv = [str(Path(sys.executable).resolve()), "job_probe.py"]
    base = f"""
[agent]
id = "acp-corrections"
instructions = "Use the fixture job and ask before writing."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
[grants]
workspace = {json.dumps(str(ws))}
tools = {json.dumps([*JOB_TOOLS, "write_file"])}
approval = {{ write_file = "ask" }}
[limits]
deadline_secs = 40
max_turns = 4
max_tool_calls = 3
[commands]
sandbox = "landlock"
allow = {json.dumps([peer.argv])}
[commands.jobs]
enabled = true
allow = {json.dumps([peer.argv])}
timeout_secs = 30
max_active = 1
max_starts = 1
"""
    off, on = root / "default.toml", root / "enabled.toml"
    off.write_text(base)
    on.write_text(base + "\n[acp]\nsteering = true\n")
    env = {"HOME": str(root), "PATH": os.defpath}
    params = {"cwd": str(ws), "mcpServers": []}

    def done(id_):
        return lambda f: f.get("id") == id_ and "method" not in f

    def call(client, method, data):
        i = len(transcript) + 1
        return client.exchange(method, method, data, done(i), i, timeout=WAIT)[-1]

    def send_prompt(client, session, task):
        i = len(transcript) + 1
        frame = {"jsonrpc": "2.0", "id": i, "method": "session/prompt",
                 "params": prompt(session["sessionId"], task)}
        transcript.append({"process": client.label, "direction": "client", "frame": frame})
        client.send(frame, monotonic() + WAIT, task)
        return i

    def read_until(client, expected, label):
        deadline = monotonic() + WAIT
        while True:
            frame = client.read_frame(deadline, label)
            assert frame is not None, label
            if expected(frame):
                return frame

    @contextmanager
    def connect(label, config=on):
        c = Client(label, [binary, "--config", config, "--home", home],
                   root / f"{label}.stderr", transcript, env=env)
        try:
            capabilities = call(c, "initialize", {"protocolVersion": 1})["result"]["agentCapabilities"]
            yield c, capabilities.get("_meta", {}).get("soulsteads/steer")
            result["exits"][label] = c.close(timeout=WAIT)
        finally:
            result["cleanup"][label] = c.cleanup()

    def refused(client, label, method, data, code):
        assert call(client, method, data)["error"]["code"] == code, label
        result["controls"].append(label)

    def state(client, keys, wanted):
        reply = call(client, STATUS, keys)
        assert reply["result"]["state"] == wanted, reply
        return reply["result"]

    def submission(target, text, id_=None):
        return {**target, "followupId": id_ or str(uuid4()), "text": text}

    def steer(client, target, text):
        request = submission(target, text)
        reply = call(client, STEER, request)
        assert reply.get("result", {}).get("state") == "queued", reply
        assert reply["result"]["followupId"] == request["followupId"]
        return {**target, "followupId": reply["result"]["followupId"]}

    def duplicate(client, label, keys, text):
        reply = call(client, STEER, {**keys, "text": text})
        assert reply["error"]["code"] == -32600
        assert reply["error"]["data"]["code"] == "duplicate_followup_id", reply
        result["controls"].append(label)

    with connect("default", off) as (client, cap):
        assert cap is None
        refused(client, "disabled", STATUS, {"sessionId": "irrelevant"}, -32601)
        refused(client, "disabled send", STEER, {"sessionId": "irrelevant"}, -32601)

    cli = subprocess.run([binary, "--config", on, "--home", home, "capabilities"],
                         env=env, capture_output=True, stdin=subprocess.DEVNULL,
                         timeout=WAIT, check=True)
    assert json.loads(cli.stdout)["followups"]["steering"]["acp_enabled"] is True

    try:
        with connect("owner") as (client, cap):
            assert cap == {"version": 1, "maxBytes": 8192, "maxQueued": 8, "statusEntries": 64}, (
                "missing opt-in ACP steering advertisement", cap
            )
            session = {"sessionId": call(client, "session/new", params)["result"]["sessionId"]}
            idle = {"sessionId": call(client, "session/new", params)["result"]["sessionId"]}
            state(client, session, "idle")
            first = send_prompt(client, session, FIRST)
            permission = read_until(client, lambda f: f.get("method") == "session/request_permission",
                                    "job_start approval")
            assert permission["params"]["toolCall"]["title"].startswith("job_start")
            allow, = [option["optionId"] for option in permission["params"]["options"]
                      if option["kind"] == "allow_once"]
            decision = {"jsonrpc": "2.0", "id": permission["id"], "result": {
                "outcome": {"outcome": "selected", "optionId": allow},
            }}
            transcript.append({"process": client.label, "direction": "client", "frame": decision})
            client.send(decision, monotonic() + WAIT, "approve owned fixture job")
            assert peer.dispatched.wait(WAIT), peer.errors
            wait_ready(ws / "ready")
            target = {**session, "runId": state(client, session, "active")["runId"]}
            path = home / "agents/acp-corrections/sessions" / f"{session['sessionId']}.jsonl"
            assert target["runId"] == next(r["run_id"] for r in journal(path) if r["kind"] == "run_started")
            refused(client, "overlap", "session/prompt", prompt(session["sessionId"], "overlap"), -32600)
            refused(client, "malformed status", STATUS, {**session, "followupId": "example"}, -32602)
            refused(client, "array params", STEER, list(submission(target, CORRECTION).values()), -32602)
            refused(client, "invalid followup ID", STEER, submission(target, CORRECTION, "bad"), -32602)
            refused(client, "oversize", STEER, submission(target, "é" * 4097), -32602)
            refused(client, "blank", STEER, submission(target, " \t"), -32602)
            refused(client, "idle sibling", STEER, submission({**idle, "runId": target["runId"]}, CORRECTION), -32600)
            inbox = path.with_suffix(".inbox")
            with (inbox / ".admission.lock").open("rb") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                refused(client, "busy inbox", STEER, submission(target, REJECTED), -32600)
                assert not list(inbox.glob("*.json"))
            accepted = steer(client, target, CORRECTION)
            state(client, accepted, "queued")
            duplicate(client, "duplicate while queued", accepted, CORRECTION)
            duplicate(client, "same ID altered text", accepted, REJECTED)
            assert len(list(inbox.glob("*.json"))) == 1
            rejected_lookup = {**accepted, "runId": "00000000-0000-0000-0000-000000000000"}
            refused(client, "wrong status run", STATUS, rejected_lookup, -32002)
            with connect("foreign") as (foreign, _):
                refused(foreign, "foreign steer", STEER, submission(target, CORRECTION), -32002)
                refused(foreign, "foreign status", STATUS, accepted, -32002)
                assert call(foreign, "session/resume", {**params, **session})["result"] == restored_model(MODEL)
                state(foreign, session, "idle")
                refused(foreign, "attached foreign steer", STEER, submission(target, CORRECTION), -32600)
                refused(foreign, "attached foreign status", STATUS, accepted, -32002)
            assert len(peer.requests) == 2
            (ws / "release").touch()
            peer.release.set()
            assert peer.injected_request.wait(WAIT), peer.errors
            state(client, accepted, "injected")
            duplicate(client, "duplicate after injection", accepted, CORRECTION)
            assert not list(inbox.glob("*.json"))
            peer.complete.set()
            completed = read_until(client, done(first), "first prompt result")
            assert completed.get("result", {}).get("stopReason") == "end_turn", (completed, peer.errors)
            state(client, accepted, "injected")
            state(client, session, "idle")
            refused(client, "terminal send", STEER, submission(target, CORRECTION), -32600)

            second = send_prompt(client, session, WAIT_APPROVAL)
            read_until(client, lambda f: f.get("method") == "session/request_permission", "permission wait")
            active = {**session, "runId": state(client, session, "active")["runId"]}
            assert active["runId"] != target["runId"]
            refused(client, "old run against new prompt", STEER, submission(target, REJECTED), -32600)
            queued = steer(client, active, REJECTED)
            state(client, queued, "queued")
            frames = client.exchange("cancel", "session/cancel", session, done(second), timeout=WAIT)
            assert frames[-1]["result"]["stopReason"] == "cancelled", frames
            assert state(client, queued, "rejected")["reason"] == "owner_run_ended"
            assert len(peer.requests) == 4 and guard.read_text() == "original"
    finally:
        (ws / "release").touch(exist_ok=True)
        peer.release.set()
        peer.complete.set()

    before = path.read_bytes()
    with connect("fresh") as (client, _):
        assert call(client, "session/resume", {**params, **session})["result"] == restored_model(MODEL)
        assert path.read_bytes() == before and len(peer.requests) == 4
        state(client, session, "idle")
        refused(client, "fresh status", STATUS, queued, -32002)
        refused(client, "fresh send", STEER, submission(active, REJECTED), -32600)
        assert call(client, "session/prompt", prompt(session["sessionId"], NEXT))["result"]["stopReason"] == "end_turn"

    rows = journal(path)
    corrections = [r for r in rows if r["kind"] == "follow_up"]
    assert [(r["run_id"], r["followup_id"], r["state"]) for r in corrections] == [
        (accepted["runId"], accepted["followupId"], "injected"),
        (queued["runId"], queued["followupId"], "rejected"),
    ], corrections
    assert all(r.get("name") != "write_file" for r in rows if r["kind"] == "tool_attempt")
    assert [r["status"] for r in rows if r["kind"] == "run_finished"] == ["completed", "cancelled", "completed"]
    assert len((ws / "invocations.jsonl").read_bytes().splitlines()) == 1
    assert guard.read_text() == "original"
    cli = subprocess.run([binary, "--config", on, "--home", home, "steer-status",
                          session["sessionId"], queued["followupId"]], env=env, capture_output=True,
                         stdin=subprocess.DEVNULL, timeout=WAIT, check=True)
    assert json.loads(cli.stdout)["state"] == "rejected"
    result.update(injected=accepted, rejected=queued, invocations=1, guard_unchanged=True)


def qualify(binary, root):
    root.mkdir(mode=0o700)
    transcript = []
    result = {"passed": False, "binary_sha256": sha256(binary.read_bytes()).hexdigest(),
              "exits": {}, "cleanup": {}, "controls": []}
    with ThreadingHTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.dispatched, peer.release = Event(), Event()
        peer.injected_request, peer.complete = Event(), Event()
        peer.requests, peer.errors = [], []
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        try:
            run(binary, root, peer, transcript, result)
            assert len(peer.requests) == 5 and not peer.errors, peer.errors
            result["passed"] = True
        finally:
            peer.release.set()
            peer.complete.set()
            peer.shutdown()
            thread.join(WAIT)
            assert not thread.is_alive()
            result.update(request_count=len(peer.requests), peer_errors=peer.errors)
            for name, value in [("RESULT", result), ("ACP", transcript), ("requests", peer.requests)]:
                (root / f"{name}.json").write_text(json.dumps(value, indent=2) + "\n")
    print(json.dumps(result))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("binary", type=Path)
    cli.add_argument("output", type=Path)
    args = cli.parse_args()
    os.umask(0o077)
    qualify(args.binary.resolve(strict=True), args.output.resolve())
