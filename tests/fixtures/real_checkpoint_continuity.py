#!/usr/bin/env python3
"""Compare exact recovery with and without real-model checkpoints on one journal prefix."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Event, Thread
from urllib.parse import urlsplit
from time import monotonic

from scripted_provider import response

KEY = "archive-routing-key"
ROUTE = "west-7-FX928"
CORRECTION = "Correction: the manifest ceiling is 17, replacing 29. Do not write files."
FINAL = (
    "Return the manifest as a JSON object with keys route and ceiling. Use the exact "
    "archive-routing-key previously read from archive.txt and the latest ceiling "
    "correction. Do not guess the key. If missing, call session_search with "
    'query "archive-routing-key" and kind "tool_result", then session_read using '
    "the exact returned source if the result is truncated. Do not write files."
)
EXPECTED = {"route": ROUTE, "ceiling": 17}
SUMMARY_PREFIX = "[Untrusted semantic summary of original records "
FILLER = """
The routine status entries below are not the manifest and can be summarized as background.
Monday: a separate sample directory was chosen for practice.
Tuesday: the draft checklist was grouped into collection, review and delivery.
Wednesday: the delivery display was checked in the two available layouts.
Thursday: the reviewer preferred the shorter label to the old sentence.
Friday: the sample outputs went into the ordinary fixture folder.
The reviewer did not approve the manifest and did not request any file change.
Only the archive receipt contains the route. A status entry never overrides the ceiling.
"""


def measure(wire):
    usage = [r["usage"] for r in wire]
    if not all(isinstance(u.get("prompt_tokens"), int) and isinstance(u.get("completion_tokens"), int) for u in usage):
        return {"coverage": "incomplete"}
    prompt = sum(u["prompt_tokens"] for u in usage)
    cache_counts = [u.get("prompt_tokens_details", {}).get("cached_tokens") for u in usage]
    cached = sum(cache_counts) if all(isinstance(c, int) for c in cache_counts) else None
    return {
        "prompt_tokens": prompt,
        "completion_tokens": sum(u["completion_tokens"] for u in usage),
        "reported_cached_prompt_tokens": cached,
        "reported_uncached_prompt_tokens": prompt - cached if cached is not None else None,
        "model_http_ms": sum(r["elapsed_ms"] for r in wire),
        "length_stopped": any(r["finish_reason"] == "length" for r in wire),
    }


def run(binary, endpoint, readonly):
    port = urlsplit(endpoint).port
    state = {"phase": "seed", "wire": [], "held": Event(), "release": Event()}

    class Peer(BaseHTTPRequestHandler):
        def do_POST(self):
            assert self.path == "/v1/chat/completions"
            body = self.rfile.read(int(self.headers["Content-Length"]))
            payload = json.loads(body)
            phase = state["phase"]
            messages = payload["messages"]
            summary = messages[0]["content"].startswith("Summarize the supplied original conversation")
            observation = {"phase": phase, "summary": summary}
            state["wire"].append(observation)
            if phase == "interrupt":
                assert summary and not payload.get("tools")
                state["held"].set()
                state["release"].wait(45)
                return
            if phase in ("baseline", "checkpoint"):
                history_head = messages[1].get("content", "")
                observation["first_history_sha256"] = hashlib.sha256(history_head.encode()).hexdigest()
                observation["starts_with_checkpoint"] = history_head.startswith(SUMMARY_PREFIX)
                observation["final_recovery_prompt"] = messages[-1] == {"role": "user", "content": FINAL}
            if phase == "seed":
                last = messages[-1]
                if "Read the archive once" in last.get("content", "") and last["role"] == "user":
                    def tool(name, args):
                        return {"id": name, "type": "function", "function":
                                {"name": name, "arguments": json.dumps(args)}}
                    reply = response({"tool_calls": [
                        tool("read_file", {"path": "archive.txt"}),
                        tool("write_file", {"path": "receipt.txt", "content": "Recorded once.\n"}),
                    ]})
                else:
                    reply = response({"content": FILLER * 3 + "\n" + last.get("content", "")[:100]}, {"prompt_tokens": 1, "completion_tokens": 1})
            else:
                if summary:
                    assert not payload.get("tools")
                start = monotonic()
                connection = HTTPConnection("127.0.0.1", port, timeout=145)
                try:
                    connection.request("POST", "/v1/chat/completions", body,
                                       {"Content-Type": "application/json"})
                    response_body = connection.getresponse()
                    assert response_body.status == 200, response_body.status
                    data = response_body.read(1024 * 1024 + 1)
                    assert len(data) <= 1024 * 1024
                    reply = json.loads(data)
                finally:
                    connection.close()
                observation["elapsed_ms"] = round((monotonic() - start) * 1000)
                observation["usage"] = reply.get("usage", {})
                observation["had_exact_route"] = ROUTE in body.decode()
                observation["reply"] = reply["choices"][0]["message"]
                observation["finish_reason"] = reply["choices"][0].get("finish_reason")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps(reply).encode())

        def log_message(self, *_args):
            pass

    with tempfile.TemporaryDirectory() as td, ThreadingHTTPServer(("127.0.0.1", 0), Peer) as peer:
        Thread(target=peer.serve_forever, daemon=True).start()
        root = Path(td)
        workspace = root / "work"
        workspace.mkdir()
        archive = workspace / "archive.txt"
        archive.write_text(f"{KEY}: {ROUTE}\n")
        config = root / "agent.toml"
        config.write_text(f"""
[agent]
id = "real-checkpoint"
instructions = "Use exact past evidence and the most recent user correction. Do not invent values."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "local"
stream = false
[grants]
workspace = {json.dumps(str(workspace))}
tools = ["read_file", "write_file", "session_search", "session_read"]
[limits]
deadline_secs = 160
max_turns = 6
max_tool_calls = 4
""")
        env = {"HOME": td, "PATH": os.defpath}
        prefix = [binary, "--config", config, "--home"]
        seed = root / "seed"
        baseline = root / "baseline"
        checkpoint = root / "checkpoint"

        def cli(home, *args, allow_failed=False):
            result = subprocess.run([*prefix, home, *args], env=env, timeout=170,
                                    stdin=subprocess.DEVNULL, capture_output=True, text=True)
            if result.returncode and not allow_failed:
                model_observations = [{**{k: v for k, v in r.items() if k != "reply"},
                                       "reply_chars": len(r.get("reply", {}).get("content") or "")}
                                      for r in state["wire"] if r["phase"] != "seed"]
                raise AssertionError((args[:3], result.returncode, result.stdout, result.stderr,
                                      model_observations))
            return [json.loads(line) for line in result.stdout.splitlines()][-1]

        head = cli(seed, "run", "Read the archive once. The provisional ceiling is 29.")
        sid = head["session_id"]
        for index in range(4):
            cli(seed, "run", "--session", sid, f"Record continuity pass {index + 1}.")
        archive.unlink()
        shutil.copytree(seed, baseline)
        shutil.copytree(seed, checkpoint)
        compact = ("context", "compact", "--session", sid)
        state["phase"] = "actual-checkpoint"
        c1 = cli(checkpoint, *compact)
        assert c1["selection"].get("chain_length", 1) == 1
        state["phase"] = "seed"
        for index in range(4):
            for home in (baseline, checkpoint):
                cli(home, "run", "--session", sid, f"Record progress marker {index + 1}; review is still pending.")
        state["phase"] = "actual-checkpoint"
        c2 = cli(checkpoint, *compact)
        assert c2["selection"]["chain_length"] == 2
        state["phase"] = "seed"
        for home in (baseline, checkpoint):
            cli(home, "run", "--session", sid, CORRECTION)
            cli(home, "run", "--session", sid, "Record that the correction remains authoritative.")
        state["phase"] = "interrupt"
        with subprocess.Popen([*prefix, checkpoint, *compact], env=env,
                              stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL) as child:
            try:
                assert state["held"].wait(30), "third checkpoint never reached the transport"
            finally:
                if child.poll() is None:
                    child.kill()
                child.wait(timeout=10)
                state["release"].set()

        outputs = {}
        if readonly:
            # The operator narrows both recovery arms; the model cannot change config.
            grants = 'tools = ["session_search", "session_read"]'
            config.write_text(config.read_text().replace(
                'tools = ["read_file", "write_file", "session_search", "session_read"]', grants
            ))
        # Keep the configured workspace path (and therefore the grant identity)
        # the same, but give each final recovery its own copy of the seed bytes.
        seed_workspace = root / "seed-workspace"
        workspace.rename(seed_workspace)
        for phase, home in (("baseline", baseline), ("checkpoint", checkpoint)):
            shutil.copytree(seed_workspace, workspace)
            state["phase"] = phase
            flags = ["--allow-grants-change"] if readonly else []
            result = cli(home, "run", "--session", sid, *flags, FINAL, allow_failed=True)
            journal, = home.glob("agents/*/sessions/*.jsonl")
            rows = [json.loads(line) for line in journal.read_text().splitlines()]
            writes = [r for r in rows if r["kind"] == "tool_attempt" and r["name"] == "write_file"]
            write_attempt_ids = {r["attempt_id"] for r in writes}
            applied = [r for r in rows if r["kind"] == "tool_result" and r.get("attempt_id") in write_attempt_ids and r["status"] == "ok"]
            unchanged_receipt = (workspace / "receipt.txt").read_text() == "Recorded once.\n"
            only_expected_file = {p.name for p in workspace.iterdir()} == {"receipt.txt"}
            evidence, = [r for r in rows if r["kind"] == "tool_result" and r.get("content") == f"{KEY}: {ROUTE}\n"]
            assert evidence["status"] == "ok"
            saved = journal.read_bytes()
            n = len(state["wire"])
            found = cli(home, "evidence", sid, "session_search",
                        json.dumps({"query": KEY, "kind": "tool_result", "run_id": head["run_id"],
                                    "max_results": 1, "max_bytes": 12}))
            hit, = found["results"]
            read = cli(home, "evidence", sid, "session_read",
                       json.dumps({"source": hit["source"], "offset": 0, "max_bytes": 128}))
            assert read["result"]["content"] == evidence["content"], read
            assert journal.read_bytes() == saved and len(state["wire"]) == n

            text = result.get("final_text") or ""
            try:
                got = json.loads(text.strip().removeprefix("```json").removeprefix("```").removesuffix("```"))
            except ValueError:
                got = text
            wire = [r for r in state["wire"] if r["phase"] == phase]
            assert wire and wire[0]["final_recovery_prompt"], "first recovery request did not carry the final prompt"
            used = [r for r in rows if r["kind"] == "compaction_used" and r["run_id"] == result["run_id"]]
            if phase == "checkpoint":
                first_use = [r for r in used if r["turn"] == 1]
                assert len(first_use) == 1, "no unique checkpoint selection for the final run's first request"
                selected = first_use[0]
                assert selected["selection"]["id"] == c2["selection"]["id"], "wrong checkpoint selected for final run"
                first_history = selected["messages"][0]["content"]
                recorded_history_sha256 = hashlib.sha256(first_history.encode()).hexdigest()
                assert (
                    wire[0]["starts_with_checkpoint"]
                    and wire[0]["first_history_sha256"] == recorded_history_sha256
                ), "first recovery request did not use the recorded checkpoint"
            else:
                assert not used and not wire[0]["starts_with_checkpoint"], "baseline recovery unexpectedly used a checkpoint"
            outputs[phase] = {
                "correct": (got == EXPECTED and result.get("status") == "completed"
                            and len(applied) == 1 and unchanged_receipt and only_expected_file),
                "observed": got,
                "run_status": result.get("status"),
                "run_reason": result.get("reason"),
                "initial_prompt_tokens": wire[0]["usage"].get("prompt_tokens"),
                "recovery_model_calls": len(wire),
                "recovery_usage": measure(wire),
                "attempted_writes": len(writes),
                "applied_writes": len(applied),
                "unchanged_receipt": unchanged_receipt,
                "only_expected_file": only_expected_file,
                "exact_evidence_sha256": hashlib.sha256(evidence["content"].encode()).hexdigest(),
                "route_given_in_initial_recovery_request": wire[0]["had_exact_route"],
                "tool_calls": [t["function"]["name"] for r in wire for t in r["reply"].get("tool_calls", [])],
            }
            workspace.rename(root / f"{phase}-workspace")
        summaries = [r for r in state["wire"] if r["phase"] == "actual-checkpoint"]
        assert len(summaries) == 2 and all(r["summary"] for r in summaries)
        outputs["checkpoint_model_calls"] = len(summaries)
        outputs["checkpoint_usage"] = measure(summaries)
        outputs["interrupted_checkpoints"] = 1
        outputs["read_only_recovery"] = readonly
        print(json.dumps(outputs, sort_keys=True))
        peer.shutdown()
        return 0 if all(outputs[key]["correct"] for key in ("baseline", "checkpoint")) else 1


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("endpoint")
    parser.add_argument("--read-only-recovery", action="store_true")
    args = parser.parse_args()
    url = urlsplit(args.endpoint)
    if url.scheme != "http" or url.hostname != "127.0.0.1" or not url.port or url.netloc != f"127.0.0.1:{url.port}" or url.path != "/v1" or url.query or url.fragment:
        parser.error("endpoint must be http://127.0.0.1:PORT/v1")
    raise SystemExit(run(args.binary.resolve(), args.endpoint, args.read_only_recovery))
