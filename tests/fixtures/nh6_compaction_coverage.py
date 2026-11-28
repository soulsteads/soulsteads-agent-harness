"""Verify session-level compaction response coverage on the installed CLI."""

import argparse
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import signal
import subprocess
from threading import Event, Thread

from scripted_provider import MODEL, ScriptedRequestHandler, response

WAIT = 8
KINDS = ("zero", "partial", "missing", "provider_failure", "unresolved")
REPLIES = {
    "zero": (200, response({"content": "Checkpoint one."},
                           {"prompt_tokens": 0, "completion_tokens": 0})),
    "partial": (200, response({"content": "Checkpoint two."}, {"completion_tokens": 7})),
    "missing": (200, response({"content": "Decoded summary with no usage."})),
    "provider_failure": (503, {"error": "scripted compaction failure"}),
}
# A decoded response can lack usage even when its summary is rejected.
REPLIES["missing"][1]["choices"][0]["finish_reason"] = "length"


class Peer(ScriptedRequestHandler):
    def do_POST(self):
        peer = self.server
        try:
            assert self.path == "/v1/chat/completions"
            assert self.headers["Authorization"] == "Bearer synthetic-compaction-key"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 131072
            request = json.loads(self.rfile.read(size))
            peer.requests.append(request)
            assert request["model"] == MODEL
            messages = request["messages"]
            summary = messages[0]["content"].startswith("Summarize the supplied original conversation")
            if summary:
                assert len(messages) == 2 and request["max_tokens"] == 1024
                assert "tools" not in request
                kind = KINDS[len(peer.compactions)]
                peer.compactions.append(kind)
                if kind == "unresolved":
                    peer.dispatched.set()
                    assert peer.release.wait(3 * WAIT), "interrupted request was not released"
                    return
                status, reply = REPLIES[kind]
            else:
                assert messages[-1]["role"] == "user"
                prompt = messages[-1]["content"]
                status, reply = 200, response({"content": (prompt + "\n") * 85},
                                              {"prompt_tokens": 2, "completion_tokens": 1})
            body = json.dumps(reply).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except Exception as error:
            peer.errors.append(repr(error))


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def qualify(binary, root, peer):
    work = root / "workspace"
    work.mkdir()
    home = root / "home"
    config = root / "agent.toml"
    limited = root / "limited.toml"
    settings = f"""
[agent]
id = "compaction-coverage"
instructions = "Provide the requested deterministic history."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
api_key_env = "FIXTURE_COMPACTION_KEY"
[grants]
workspace = {json.dumps(str(work))}
[limits]
deadline_secs = 35
"""
    config.write_text(settings)
    limited.write_text(settings + "max_session_tokens = 10000\n")
    offline = {"PATH": os.defpath, "HOME": str(root)}
    online = {**offline, "FIXTURE_COMPACTION_KEY": "synthetic-compaction-key"}

    def cmd(*args, cfg=config):
        return [binary, "--config", cfg, "--home", home, *args]

    def run(phase, *args, env=online, cfg=config, code=0):
        result = subprocess.run(cmd(*args, cfg=cfg), env=env, stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=WAIT)
        (root / f"{phase}.out").write_bytes(result.stdout)
        (root / f"{phase}.err").write_bytes(result.stderr)
        assert result.returncode == code, (phase, result.returncode, result.stdout, result.stderr)
        return result.stdout

    def last(data):
        return json.loads(data.splitlines()[-1])

    def add_turn(number):
        result = last(run(f"worker-{number}", "run", "--session", sid,
                          f"Session turn {number}: keep the numbered evidence available."))
        assert result["status"] == "completed"

    first = last(run("first", "run", "Session turn 1: establish substantial history."))
    assert first["status"] == "completed"
    sid = first["session_id"]
    journal, = home.glob("agents/*/sessions/*.jsonl")
    assert journal.stem == sid
    compact = ("context", "compact", "--session", sid)

    def readback(phase):
        original = journal.read_bytes()
        count = len(peer.requests)
        shown = last(run(phase, "show", sid, env=offline))
        assert not peer.errors and len(peer.requests) == count and journal.read_bytes() == original
        return shown

    by_phase = {"before-compaction": readback("before-compaction")}
    add_turn(2)
    add_turn(3)
    for turn, kind in enumerate(KINDS[:-1], 4):
        accepted = kind in ("zero", "partial")
        output = run(kind, *compact, code=0 if accepted else 2)
        if accepted:
            assert last(output)["kind"] == "semantic_summary_completed"
        by_phase[kind] = readback(f"show-{kind}")
        add_turn(turn)

    with (root / "held.out").open("wb") as out, (root / "held.err").open("wb") as err:
        child = subprocess.Popen(cmd(*compact), env=online, stdin=subprocess.DEVNULL,
                                 stdout=out, stderr=err)
        try:
            assert peer.dispatched.wait(WAIT), ("held compaction never dispatched", peer.errors)
            live = readback("live")
            assert live["writer_live"]
            child.kill()
            assert child.wait(timeout=WAIT) == -signal.SIGKILL
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=WAIT)
            peer.release.set()

    prior = journal.read_bytes()
    (root / "interrupted.jsonl").write_bytes(prior)
    interrupted = readback("interrupted")
    assert not interrupted["writer_live"]
    human = run("interrupted-human", "show", sid, "--human", env=offline).decode()
    assert journal.read_bytes() == prior and len(peer.requests) == 12
    limited_out = last(run("limited", "run", "--session", sid, "This prompt must hit the ceiling.",
                           cfg=limited, code=6))
    assert limited_out["reason"] == "session_token_usage_unverifiable", limited_out
    assert len(peer.requests) == 12
    add_turn(8)
    recovered = readback("recovered")
    final = journal.read_bytes()
    assert final.startswith(prior) and len(peer.requests) == 13
    assert not list(work.iterdir())

    rows = [json.loads(line) for line in final.splitlines()]
    starts = [r["request"] for r in rows if r["kind"] == "compaction_started"]
    finishes = [r["result"] for r in rows if r["kind"] == "compaction_finished"]
    assert len(starts) == 5 and [row["id"] for row in finishes] == [row["id"] for row in starts[:-1]]
    assert [(r["status"], r["prompt_tokens"], r["completion_tokens"], bool(r["diagnostic"]))
            for r in finishes] == [
        ("completed", 0, 0, False),
        ("completed", None, 7, False),
        ("failed", None, None, False),
        ("failed", None, None, True),
    ]
    assert finishes[3]["diagnostic"]["http_status"] == 503
    assert not any(r["kind"] == "tool_attempt" for r in rows)
    assert peer.compactions == list(KINDS)

    expected = {"observed": 1, "partial": 1, "missing": 1}
    gaps = {"finished_without_decoded_response": 1, "reservations_without_result": 1}
    totals = {"requests": 4, "prompt_tokens": 0, "completion_tokens": 7, "unknown_requests": 3}
    for view in (live, interrupted, recovered):
        assert view["usage"]["compaction"] == totals
        assert all(view["usage"]["compaction_coverage"][k] == v for k, v in gaps.items())
        assert all("compaction_coverage" not in record for record in view["runs"])
    assert interrupted["usage"]["worker"]["requests"] == 7
    assert recovered["usage"]["worker"]["requests"] == 8
    for label, counts in {
        "before-compaction": (0, 0, 0), "zero": (1, 0, 0), "partial": (1, 1, 0),
        "missing": (1, 1, 1), "provider_failure": (1, 1, 1),
    }.items():
        actual = by_phase[label]["usage"]["compaction_coverage"].get("responses")
        wanted = dict(zip(expected, counts))
        assert actual == wanted, (label, "compaction response coverage", actual, wanted)
    for label, view in [("live", live), ("interrupted", interrupted), ("recovered", recovered)]:
        actual = view["usage"]["compaction_coverage"].get("responses")
        assert actual == expected, (label, "compaction response coverage", actual, expected)
    assert ("responses 1 observed / 1 partial / 1 missing; "
            "1 finished without a decoded response; 1 without a recorded result") in human, human

    return {"verified": True, "session": sid, "coverage": recovered["usage"]["compaction_coverage"],
            "totals": totals, "ceiling_reason": limited_out["reason"], "owned_kill_pid": child.pid,
            "loopback_requests": len(peer.requests), "upstream_requests": 0,
            "journal_sha256": sha256(final).hexdigest(),
            "binary_sha256": sha256(binary.read_bytes()).hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path, help="new directory for fixture evidence")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    root = args.output.resolve()
    os.umask(0o077)
    root.mkdir(mode=0o700)
    with HTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.requests, peer.compactions, peer.errors = [], [], []
        peer.dispatched, peer.release = Event(), Event()
        listener = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        listener.start()
        try:
            result = qualify(binary, root, peer)
            write_json(root / "RESULT.json", result)
            print(json.dumps(result, indent=2))
        finally:
            peer.release.set()
            peer.shutdown()
            listener.join(timeout=WAIT)
            assert not listener.is_alive()
            write_json(root / "requests.json", peer.requests)
            write_json(root / "errors.json", peer.errors)


if __name__ == "__main__":
    main()
