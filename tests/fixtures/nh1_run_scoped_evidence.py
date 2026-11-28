"""Qualify run-scoped session evidence through installed CLI and model tools."""

import argparse
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import subprocess
from threading import Thread

from scripted_provider import MODEL, ScriptedRequestHandler, response

WAIT = 8
TASKS = (
    "needle older copy",
    "needle selected café",
    "needle private to another session",
    "Retrieve needle from the selected earlier run.",
)
REPLY = "Verified the selected run's original evidence."


def tool_call(name, arguments):
    return {"tool_calls": [{"id": name, "type": "function",
                           "function": {"name": name, "arguments": json.dumps(arguments)}}]}


def tool_result(messages, name):
    content, = [m["content"] for m in messages if m.get("tool_call_id") == name]
    return json.loads(content)


class Peer(ScriptedRequestHandler):
    def do_POST(self):
        peer = self.server
        try:
            assert self.path == "/v1/chat/completions"
            assert self.headers["Authorization"] == "Bearer synthetic-evidence-key"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            body = json.loads(self.rfile.read(size))
            index = len(peer.requests)
            peer.requests.append(body)
            assert body["model"] == MODEL and index < 6
            tools = {item["function"]["name"]: item["function"]["parameters"] for item in body["tools"]}
            assert set(tools) == {"session_search", "session_read"}
            messages = body["messages"]
            assert [m for m in messages if m["role"] == "user"][-1]["content"] == TASKS[min(index, 3)]
            if index < 3:
                reply = {"content": "Recorded."}
            elif index == 3:
                assert "run_id" in tools["session_search"]["properties"]
                assert "run_id" not in tools["session_search"]["required"]
                reply = tool_call("session_search", {**peer.query, "run_id": peer.target_run})
            elif index == 4:
                found = tool_result(messages, "session_search")
                assert found["coverage"]["covered_end"] == peer.prior_bytes
                assert found["matches_in_coverage"] == 1 and found["omitted_matches"] == 0
                hit, = found["results"]
                assert hit["source"] == peer.source and hit["content"] == "needle s"
                reply = tool_call("session_read", {"source": hit["source"], "offset": 0, "max_bytes": 200})
            else:
                evidence = tool_result(messages, "session_read")
                assert evidence["result"]["source"] == peer.source
                assert evidence["result"]["content"] == TASKS[1]
                assert not evidence["result"]["excerpt_truncated"]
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
    home, cfg, ungranted = (root / name for name in ("home", "agent.toml", "ungranted.toml"))
    settings = f"""
[agent]
id = "scoped-evidence"
instructions = "Retrieve earlier evidence only when asked."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
api_key_env = "FIXTURE_EVIDENCE_KEY"
[grants]
workspace = {json.dumps(str(work))}
tools = ["session_search", "session_read"]
[limits]
deadline_secs = 6
max_turns = 5
max_tool_calls = 2
"""
    cfg.write_text(settings)
    ungranted.write_text(settings.replace('tools = ["session_search", "session_read"]', 'tools = []'))
    offline = {"PATH": os.defpath, "HOME": str(root)}
    online = {**offline, "FIXTURE_EVIDENCE_KEY": "synthetic-evidence-key"}

    def cli(phase, *args, env=offline, config=cfg):
        out = subprocess.run([binary, "--config", config, "--home", home, *args],
                             env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=WAIT)
        (root / f"{phase}.out").write_bytes(out.stdout)
        (root / f"{phase}.err").write_bytes(out.stderr)
        return out

    def complete(phase, *args):
        out = cli(phase, "run", *args, env=online)
        assert out.returncode == 0, (phase, out.stdout, out.stderr, peer.errors)
        last = json.loads(out.stdout.splitlines()[-1])
        assert last["status"] == "completed"
        return last

    older = complete("older", TASKS[0])
    sid = older["session_id"]
    selected = complete("selected", "--session", sid, TASKS[1])
    foreign = complete("foreign", TASKS[2])
    assert selected["session_id"] == sid and foreign["session_id"] != sid
    sessions = home / "agents" / "scoped-evidence" / "sessions"
    journal = sessions / f"{sid}.jsonl"
    other_journal = sessions / f"{foreign['session_id']}.jsonl"
    prior, other_prior = journal.read_bytes(), other_journal.read_bytes()
    (root / "before.jsonl").write_bytes(prior)
    query = {"query": "needle", "max_results": 1, "max_bytes": 8}
    peer.query, peer.target_run, peer.prior_bytes = query, selected["run_id"], len(prior)

    def inspect(phase, args, tool="session_search", session=sid, denied=None, config=cfg):
        out = cli(phase, "evidence", session, tool, json.dumps(args), config=config)
        assert journal.read_bytes() == prior and other_journal.read_bytes() == other_prior
        assert len(peer.requests) == 3 and not peer.errors, peer.errors
        if denied is not None:
            assert out.returncode == 2 and denied in out.stdout + out.stderr, (phase, out)
            return None
        assert out.returncode == 0, (phase, out.stdout, out.stderr)
        return json.loads(out.stdout)

    all_matches = inspect("unfiltered", query)
    assert all_matches["matches_in_coverage"] == 2 and all_matches["omitted_matches"] == 1
    assert all_matches["results"][0]["content"] == "needle o"
    scoped = inspect("scoped-selection", {**query, "run_id": selected["run_id"]})
    assert scoped["matches_in_coverage"] == 1 and scoped["omitted_matches"] == 0
    hit, = scoped["results"]
    assert hit["content"] == "needle s" and hit["excerpt_truncated"]
    source = hit["source"]
    line = prior[source["record_offset"]:].split(b"\n", 1)[0]
    assert sha256(line).hexdigest() == source["record_sha256"]
    assert json.loads(line)["run_id"] == selected["run_id"]
    assert source["session_id"] == sid and source["kind"] == "user_message"
    peer.source = source
    foreign_run = inspect("foreign-run", {**query, "run_id": foreign["run_id"]})
    assert foreign_run["matches_in_coverage"] == 0 and foreign_run["results"] == []
    for label, invalid in (("null", None), ("malformed", "../../foreign")):
        inspect(label, {**query, "run_id": invalid}, denied=b"canonical UUIDv4")
    inspect("no-grant", {**query, "run_id": selected["run_id"]},
            config=ungranted, denied=b"not granted")
    other_source = inspect("foreign-source", query, session=foreign["session_id"])["results"][0]["source"]
    inspect("refused-read", {"source": other_source, "offset": 0, "max_bytes": 200},
            tool="session_read", denied=b"outside current agent/session scope")

    completed = complete("retrieval", "--session", sid, TASKS[3])
    assert completed["final_text"] == REPLY
    data = journal.read_bytes()
    assert data.startswith(prior) and other_journal.read_bytes() == other_prior
    assert len(peer.requests) == 6 and not peer.errors and not list(work.iterdir()), peer.errors
    rows = [json.loads(line) for line in data.splitlines()]
    attempts = [row for row in rows if row["kind"] == "tool_attempt"]
    assert [row["name"] for row in attempts] == ["session_search", "session_read"]
    assert all(row["run_id"] == completed["run_id"] for row in attempts)
    return {"verified": True, "session": sid, "selected_run": selected["run_id"],
            "foreign_run": foreign["run_id"], "source": source,
            "loopback_requests": len(peer.requests), "upstream_requests": 0,
            "journal_sha256": sha256(data).hexdigest(),
            "binary_sha256": sha256(binary.read_bytes()).hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    root = args.output.resolve()
    root.mkdir(mode=0o700)
    with HTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.requests, peer.errors = [], []
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            result = qualify(args.binary.resolve(strict=True), root, peer)
            (root / "RESULT.json").write_text(json.dumps(result, indent=2) + "\n")
            print(json.dumps(result))
        finally:
            peer.shutdown()
            thread.join(timeout=WAIT)
            assert not thread.is_alive()
            (root / "requests.json").write_text(json.dumps(peer.requests, indent=2) + "\n")


if __name__ == "__main__":
    main()
