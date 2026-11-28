"""Qualify evidence-kind filtering through installed CLI and model tools."""

import argparse
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import subprocess
from threading import Thread

from nh1_run_scoped_evidence import WAIT, tool_call, tool_result
from scripted_provider import MODEL, ScriptedRequestHandler, response

OLDER = "needle older user correction"
SELECTED = "needle selected user correction"
ASSISTANT = "needle selected assistant reply"
TASK = "Find the earlier tool evidence for the selected run."
REPLY = "Verified the selected file evidence."
FILES = {"old.txt": "needle older tool result\n",
         "selected.txt": "needle selected café\n",
         "second.txt": "needle second selected result\n"}
KINDS = {"user_message", "assistant_message", "tool_result"}


def read_calls(*files):
    return {"tool_calls": [
        {"id": path, "type": "function", "function":
         {"name": "read_file", "arguments": json.dumps({"path": path})}}
        for path in files
    ]}


class Peer(ScriptedRequestHandler):
    def do_POST(self):
        peer = self.server
        try:
            assert self.path == "/v1/chat/completions"
            assert self.headers["Authorization"] == "Bearer synthetic-kind-key"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            body = json.loads(self.rfile.read(size))
            index = len(peer.requests)
            peer.requests.append(body)
            assert index < 7 and body["model"] == MODEL
            tools = {t["function"]["name"]: t["function"]["parameters"] for t in body["tools"]}
            assert set(tools) == {"session_search", "session_read", "read_file"}
            messages = body["messages"]
            latest = [m["content"] for m in messages if m["role"] == "user"][-1]
            assert latest == (OLDER if index < 2 else SELECTED if index < 4 else TASK)
            if index == 0:
                reply = read_calls("old.txt")
            elif index in (1, 3):
                paths = ["old.txt"] if index == 1 else ["selected.txt", "second.txt"]
                for path in paths:
                    content, = [m["content"] for m in messages if m.get("tool_call_id") == path]
                    assert content == FILES[path]
                reply = {"content": "Older turn complete." if index == 1 else ASSISTANT}
            elif index == 2:
                reply = read_calls("selected.txt", "second.txt")
            elif index == 4:
                search = tools["session_search"]
                assert set(search["properties"]["kind"]["enum"]) == KINDS
                assert "kind" not in search["required"]
                reply = tool_call("session_search", peer.arguments)
            elif index == 5:
                found = tool_result(messages, "session_search")
                assert found["coverage"]["covered_end"] == peer.prior_bytes
                assert found["matches_in_coverage"] == 2 and found["omitted_matches"] == 1
                hit, = found["results"]
                assert hit["source"] == peer.source and hit["content"] == "needle s"
                reply = tool_call("session_read", {"source": hit["source"], "offset": 0,
                                                   "max_bytes": 128})
            else:
                read = tool_result(messages, "session_read")["result"]
                assert read["source"] == peer.source and read["content"] == FILES["selected.txt"]
                assert not read["excerpt_truncated"] and not read["original_truncated"]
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
    for path, content in FILES.items():
        (work / path).write_text(content)
    home, cfg = root / "home", root / "agent.toml"
    cfg.write_text(f"""
[agent]
id = "evidence-kind"
instructions = "Retrieve earlier granted evidence when asked."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
api_key_env = "FIXTURE_KIND_KEY"
[grants]
workspace = {json.dumps(str(work))}
tools = ["session_search", "session_read", "read_file"]
[limits]
deadline_secs = 6
max_turns = 5
max_tool_calls = 2
""")
    offline = {"PATH": os.defpath, "HOME": str(root)}
    online = {**offline, "FIXTURE_KIND_KEY": "synthetic-kind-key"}

    def cli(phase, *args, env=offline):
        out = subprocess.run([binary, "--config", cfg, "--home", home, *args],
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

    sid = complete("older", OLDER)["session_id"]
    selected = complete("selected", "--session", sid, SELECTED)
    run_id = selected["run_id"]
    journal = home / "agents" / "evidence-kind" / "sessions" / f"{sid}.jsonl"
    prior = journal.read_bytes()
    (root / "before.jsonl").write_bytes(prior)
    query = {"query": "needle", "max_results": 1, "max_bytes": 8}

    def search(phase, args, *, denied=False):
        out = cli(phase, "evidence", sid, "session_search", json.dumps(args))
        assert len(peer.requests) == 4 and journal.read_bytes() == prior
        if denied:
            assert out.returncode == 2 and b"kind must be one of" in out.stdout + out.stderr
            return None
        assert out.returncode == 0, (phase, out.stdout, out.stderr)
        return json.loads(out.stdout)

    default = search("default", query)
    assert (default["matches_in_coverage"], default["omitted_matches"]) == (6, 5)
    assert default["results"][0]["content"] == "needle o"
    assert default["results"][0]["source"]["kind"] == "user_message"
    run_only = search("run-only", {**query, "run_id": run_id})
    assert (run_only["matches_in_coverage"], run_only["omitted_matches"]) == (4, 3)
    assert run_only["results"][0]["source"]["kind"] == "user_message"

    just_kind = search("tool-kind", {**query, "kind": "tool_result"})
    assert (just_kind["matches_in_coverage"], just_kind["omitted_matches"]) == (3, 2)
    assert just_kind["results"][0]["content"] == "needle o"
    combined = {**query, "run_id": run_id, "kind": "tool_result"}
    selected_tools = search("combined-result-cap", {**combined, "max_bytes": 128})
    selected_bytes = search("combined-byte-cap", {**combined, "max_results": 8})
    for result in (selected_tools, selected_bytes):
        assert (result["matches_in_coverage"], result["omitted_matches"]) == (2, 1)
    hit, = selected_bytes["results"]
    assert hit["excerpt_truncated"] and hit["content"] == "needle s"
    assert selected_tools["results"][0]["content"] == FILES["selected.txt"]
    source = hit["source"]
    assert source == selected_tools["results"][0]["source"] and source["kind"] == "tool_result"
    line = prior[source["record_offset"]:].split(b"\n", 1)[0]
    assert sha256(line).hexdigest() == source["record_sha256"]
    original = json.loads(line)
    assert original["kind"] == "tool_result" and original["run_id"] == run_id
    assert original["content"] == FILES["selected.txt"]

    for kind, text in [("user_message", SELECTED), ("assistant_message", ASSISTANT)]:
        result = search(kind, {**combined, "kind": kind, "max_bytes": 128})
        assert (result["matches_in_coverage"], result["omitted_matches"]) == (1, 0)
        item, = result["results"]
        assert item["source"]["kind"] == kind and item["content"] == text
    for label, invalid in [("null", None), ("excluded", "run_finished"), ("case", "Tool_Result"),
                           ("collection", ["tool_result"])]:
        search(label, {**combined, "kind": invalid}, denied=True)

    peer.source, peer.arguments, peer.prior_bytes = source, combined, len(prior)
    finished = complete("retrieval", "--session", sid, TASK)
    assert finished["final_text"] == REPLY and not peer.errors, peer.errors
    assert len(peer.requests) == 7
    final = journal.read_bytes()
    assert final.startswith(prior)
    rows = [json.loads(line) for line in final[len(prior):].splitlines()]
    assert [row["name"] for row in rows if row["kind"] == "tool_attempt"] == [
        "session_search", "session_read",
    ]
    assert {path.name: path.read_text() for path in work.iterdir()} == FILES
    return {"verified": True, "session": sid, "selected_run": run_id, "source": source,
            "loopback_requests": len(peer.requests), "upstream_requests": 0,
            "journal_sha256": sha256(final).hexdigest(),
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
