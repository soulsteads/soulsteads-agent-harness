"""Matched, loopback-only Harness CLI replanning benchmark. No executing model output."""
import argparse
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import tempfile
from threading import Thread
from time import monotonic

TURNS, OUTPUT_TOKENS = 3, 192
FILE = "service.json"
ARMS = {
    "continue": "Continue the existing repair plan. Work directly on the file.",
    "replan": "Identify the specific mismatch from the failed check, revise the next step, then work on the file.",
}
# Both arms see the same requirement, initial state through read_file, and the
# same first failure. These additional checks are not sent to the provider.
CASES = [
    ("retry", {"retry_ms": 5, "timeout_ms": 900, "name": "report"},
     "retry_ms must be 250. Leave every other field unchanged.",
     "Check failed: retry_ms was 5; it uses milliseconds, not a count.",
     {"retry_ms": 250, "timeout_ms": 900, "name": "report"}),
    ("exports", {"formats": ["csv"], "compress": False, "name": "export"},
     'formats must list "json" then "csv". Leave every other field unchanged.',
     "Check failed: JSON was missing from formats; CSV must still work.",
     {"formats": ["json", "csv"], "compress": False, "name": "export"}),
    ("enabled", {"enabled": "true", "retries": 2, "mode": "local"},
     "enabled must be the JSON boolean true. Leave every other field unchanged.",
     "Check failed: the enabled value was a string, not a boolean.",
     {"enabled": True, "retries": 2, "mode": "local"}),
]


def dump(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON object key")
        result[key] = value
    return result


def tool(name, args, call_id):
    return {"role": "assistant", "tool_calls": [
        {"id": call_id, "type": "function", "function": {"name": name, "arguments": dump(args)}}]}


def fixture(step, arm, initial, expected):
    if step == 1:
        message = tool("read_file", {"path": FILE}, "read")
    elif step == 2:
        value = expected if arm == "replan" else initial
        message = tool("write_file", {"path": FILE, "content": dump(value) + "\n"}, "write")
    else:
        message = {"role": "assistant", "content": "The repair is done."}
    return {"choices": [{"message": message, "finish_reason": "tool_calls" if step < 3 else "stop"}],
            "usage": {"prompt_tokens": 50, "completion_tokens": 25, "total_tokens": 75}}


def run(binary, model, backend_port, root, arm, case):
    name, initial, requirement, failure, expected = case
    original = dump(initial) + "\n"
    workspace = root / "repo"
    workspace.mkdir(parents=True)
    artifact = workspace / FILE
    artifact.write_text(original)
    home = root / "private"
    home.mkdir()
    env = {"PATH": os.defpath, "HOME": str(home), "NO_PROXY": "127.0.0.1",
           "GIT_CONFIG_NOSYSTEM": "1"}
    wire, errors = [], []
    # A fixed loopback peer is the only configured destination. Ignore proxy
    # environment and refuse redirects rather than following a second URL.

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            try:
                assert self.path == "/v1/chat/completions"
                size = int(self.headers["Content-Length"])
                assert 0 < size <= 524288 and len(wire) < TURNS
                req = json.loads(self.rfile.read(size))
                assert req["model"] == model and req.get("stream") is not True
                assert {t["function"]["name"] for t in req["tools"]} == {"read_file", "write_file"}
                req.update(max_tokens=OUTPUT_TOKENS, temperature=0, seed=17)
                line = {"messages": len(req["messages"]), "max_tokens": req["max_tokens"],
                        "requested_effort": req.get("reasoning_effort")}
                wire.append(line)
                if backend_port:
                    # http.client does not follow redirects or use proxy env.
                    import http.client
                    connection = http.client.HTTPConnection("127.0.0.1", backend_port, timeout=90)
                    try:
                        connection.request("POST", "/v1/chat/completions", dump(req),
                                           {"Content-Type": "application/json"})
                        response = connection.getresponse()
                        assert response.status == 200, f"local model HTTP {response.status}"
                        raw = response.read(524289)
                    finally:
                        connection.close()
                    assert len(raw) <= 524288
                    result = json.loads(raw)
                else:
                    result = fixture(len(wire), arm, initial, expected)
                line["usage"] = result.get("usage")
                line["tool_calls"] = len(result["choices"][0]["message"].get("tool_calls") or [])
                self.reply(200, result)
            except Exception as error:
                errors.append(str(error))
                self.reply(500, {"error": "loopback benchmark request failed"})

        def reply(self, code, data):
            payload = dump(data).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        config = root / "agent.toml"
        config.write_text(f"""[agent]
id = "h5-replanning"
instructions = "Repair the requested fixture. Read service.json, then use write_file for only that file."
[provider]
base_url = "http://127.0.0.1:{server.server_port}/v1"
model = {json.dumps(model)}
[grants]
workspace = {json.dumps(str(workspace))}
tools = ["read_file", "write_file"]
[limits]
max_turns = {TURNS}
max_tool_calls = 2
deadline_secs = 100
""")
        prompt = f"Repair {FILE}. {requirement}\n{failure}\n{ARMS[arm]}"
        start = monotonic()
        try:
            cmd = [str(binary), "--config", str(config), "--home", str(home)]
            result = subprocess.run([*cmd, "run", prompt], cwd=workspace, env=env,
                                    capture_output=True, stdin=subprocess.DEVNULL, timeout=105)
        finally:
            server.shutdown()
            thread.join(timeout=2)
    try:
        # Canonical comparison also distinguishes the JSON boolean true from 1.
        correct = dump(json.loads(artifact.read_text(), object_pairs_hook=unique_object)) == dump(expected)
    except (OSError, ValueError):
        correct = False
    journals = list(home.rglob("*.jsonl"))
    rows = [json.loads(line) for path in journals for line in path.read_text().splitlines()]
    write_attempts = {(r["run_id"], r["attempt_id"]) for r in rows
                      if r.get("kind") == "tool_attempt" and r.get("name") == "write_file"}
    successful_results = {(r["run_id"], r["attempt_id"]) for r in rows
                          if r.get("kind") == "tool_result" and r.get("status") == "ok"}
    writes_applied = write_attempts & successful_results
    final = [r for r in rows if r.get("kind") == "run_finished"]
    completed = bool(final and final[-1].get("status") == "completed" and result.returncode == 0)
    return {"case": name, "arm": arm, "verified": correct, "harness_completed": completed,
            "false_completion_claim": completed and not correct,
            "write_attempts": len(write_attempts), "writes_applied": len(writes_applied),
            "unplanned_nudges": 0, "calls": len(wire), "elapsed_ms": round((monotonic() - start) * 1000),
            "exit": result.returncode, "wire": wire, "errors": errors,
            "artifact_sha256": sha256(artifact.read_bytes()).hexdigest(),
            "initial_sha256": sha256(original.encode()).hexdigest()}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--harness", type=Path, required=True)
    p.add_argument("--model", default="h5-scripted")
    p.add_argument("--backend-port", type=int, help="existing local-only model server; omit for synthetic controls")
    p.add_argument("--output", type=Path, required=True)
    args = p.parse_args()
    if args.backend_port is not None and not 1 <= args.backend_port <= 65535:
        p.error("local backend port must be 1–65535")
    binary = args.harness.resolve()
    results = []
    with tempfile.TemporaryDirectory(prefix="h5-replan-") as tmp:
        for i, case in enumerate(CASES):
            arms = list(ARMS)[::(-1 if i % 2 else 1)]
            for arm in arms:
                results.append(run(binary, args.model, args.backend_port, Path(tmp) / case[0] / arm, arm, case))
    report = {
        "mode": "local-model-prompt-comparison" if args.backend_port else "scripted-oracle-control",
        "honored_adaptive_effort_verified": False,
        "model": args.model,
        "binary_sha256": sha256(binary.read_bytes()).hexdigest(),
        "fixture_sha256": sha256(Path(__file__).read_bytes()).hexdigest(),
        "limits": {"calls": TURNS, "tokens_per_response": OUTPUT_TOKENS, "write_budget_with_read": 1},
        "results": results,
    }
    args.output.write_text(json.dumps(report, indent=2) + "\n")
    assert all(row["calls"] and not row["errors"] for row in results), report
    if not args.backend_port:
        assert all(row["verified"] == (row["arm"] == "replan") for row in results), report
        assert all(row["harness_completed"] and row["calls"] == 3
                   and row["write_attempts"] == row["writes_applied"] == 1
                   for row in results), report
    print({arm: sum(r["verified"] for r in results if r["arm"] == arm) for arm in ARMS})


if __name__ == "__main__":
    main()
