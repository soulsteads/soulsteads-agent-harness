#!/usr/bin/env python3
"""Exercise a real Harness and Workboard over A2A and stdio MCP in temp state."""
import argparse
import http.server
import json
import os
from pathlib import Path
import secrets
import select
import subprocess
import tempfile
import threading
import urllib.error
import urllib.request


def check(harness: Path, workboard: Path, root: Path) -> None:
    db = root / "board.sqlite3"
    env = {"PATH": os.defpath, "HOME": str(root), "TMPDIR": str(root)}

    def board(actor: str, op: str, **fields):
        run = subprocess.run(
            [str(workboard), "run", "--db", str(db), "--actor", actor, "-"],
            env=env, input=json.dumps({"op": op, **fields}), text=True,
            capture_output=True, timeout=5,
        )
        if run.returncode != 0:
            raise RuntimeError(f"fixture Workboard operation failed: {op}")
        return json.loads(run.stdout)["result"]

    for actor in ("worker", "reviewer"):
        board(actor, "agent_register", id=actor, name=actor.capitalize())
    board("worker", "project_create", key="DEMO", name="Smoke test")
    for number in (1, 2):
        issue = board("worker", "issue_create", project="DEMO", kind="task",
                      title="Synthetic fixture", assignee="worker")
        assert issue["key"] == f"DEMO-{number}"
        board("worker", "issue_transition", key=issue["key"],
              expected_revision=issue["revision"], state="ready")

    done = "Return a status without submitting."
    submit = "Complete the second fixture and submit evidence."
    steps = []
    generated_lease = []
    failures = []

    def model(request):
        msgs = request["messages"]
        last = msgs[-1]
        if last["role"] == "user" and last["content"] == done:
            steps.append("no submission")
            return {"role": "assistant", "content": "Completed."}
        offered = {entry["function"]["name"] for entry in request.get("tools", [])}
        if last["role"] == "user" and last["content"] == submit:
            selector = next(name for name in offered if name.startswith("mcp_discover"))
            steps.append("discover")
            return {"role": "assistant", "content": None, "tool_calls": [{
                "id": "discover", "type": "function", "function": {
                    "name": selector, "arguments": json.dumps({"tool": "mcp__board__workboard_execute"}),
                },
            }]}
        if last["role"] == "tool" and last["tool_call_id"] == "discover":
            assert "mcp__board__workboard_execute" in offered
            steps.append("claim")
            op, fields = "issue_claim", {"project": "DEMO", "key": "DEMO-2"}
        elif last["role"] == "tool" and last["tool_call_id"] == "issue_claim":
            steps.append("submit")
            claim = json.JSONDecoder().raw_decode(last["content"])[0]["claimed"]
            assert claim["key"] == "DEMO-2"
            generated_lease.append(claim["lease"]["token"])
            op, fields = "issue_submit", {
                "key": "DEMO-2", "expected_revision": claim["revision"],
                "lease_token": generated_lease[0], "summary": "Completed fixture",
                "evidence": [{"reference": "test://result", "summary": "Smoke test finished"}],
            }
        elif last["role"] == "tool" and last["tool_call_id"] == "issue_submit":
            issue = json.JSONDecoder().raw_decode(last["content"])[0]
            assert issue["key"] == "DEMO-2" and issue["state"] == "in_review"
            board("reviewer", "issue_review", key="DEMO-2", expected_revision=issue["revision"],
                  submission_id=issue["submission"]["id"], approved=True, note="Verified fixture")
            steps.append("review")
            return {"role": "assistant", "content": "Submitted; lease " + generated_lease[0]}
        else:
            raise ValueError("unexpected model request step")
        return {"role": "assistant", "content": None, "tool_calls": [{
            "id": op, "type": "function", "function": {"name": "mcp__board__workboard_execute",
                                                       "arguments": json.dumps({"op": op, **fields})},
        }]}

    class Provider(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            try:
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                message = model(request)
                response = {"model": "fixture", "choices": [{
                    "index": 0, "finish_reason": "tool_calls" if "tool_calls" in message else "stop",
                    "message": message,
                }]}
                status = 200
            except Exception as error:
                failures.append(type(error).__name__)
                response, status = {"error": {"message": "Fixture failed"}}, 500
            data = json.dumps(response).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    q = json.dumps
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider) as provider:
        threading.Thread(target=provider.serve_forever, daemon=True).start()
        token = secrets.token_hex(24)
        config = root / "worker.toml"
        config.write_text(f"""
[agent]
id = "worker"
instructions = "Run the requested fixture."
[provider]
base_url = "http://127.0.0.1:{provider.server_port}/v1"
model = "fixture"
[limits]
# Workboard publishes the command variants in one combined schema.
mcp_max_schema_bytes = 65536
[a2a]
enabled = true
bind = "127.0.0.1:0"
token_env = "FIXTURE_A2A"
request_timeout_secs = 8
[a2a.workboard]
server = "board"
project = "DEMO"
require_approval = true
[[mcp_servers]]
name = "board"
transport = "stdio"
command = {q(str(workboard))}
args = {q(["mcp", "--db", str(db), "--actor", "worker"])}
[mcp_servers.tools]
workboard_execute = "allow"
""")
        proc = subprocess.Popen([str(harness), "a2a", "serve", "--config", str(config),
                                 "--home", str(root / "harness")], env={**env, "FIXTURE_A2A": token},
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            if not select.select([proc.stdout], [], [], 10)[0]:
                raise RuntimeError("fixture Harness did not announce readiness")
            line = proc.stdout.readline()
            if not line:
                raise RuntimeError("fixture Harness stopped before listening")
            announcement = json.loads(line)
            assert announcement["type"] == "a2a_listening"
            url = "http://" + announcement["addr"] + "/a2a"
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

            def rpc(method: str, params: dict):
                wire = q({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
                req = urllib.request.Request(url, wire, headers={
                    "Authorization": "Bearer " + token, "a2a-version": "1.0",
                    "Content-Type": "application/json",
                })
                try:
                    with opener.open(req, timeout=12) as result:
                        payload = json.load(result)
                except urllib.error.HTTPError as error:
                    raise RuntimeError(f"fixture Harness HTTP error: {error.code}") from None
                if "error" in payload:
                    raise RuntimeError(f"fixture Harness RPC error: {payload['error'].get('code')}")
                return payload["result"]

            for number, brief, state in ((1, done, "TASK_STATE_FAILED"),
                                         (2, submit, "TASK_STATE_COMPLETED")):
                key = f"DEMO-{number}"
                baseline = board("worker", "issue_get", key=key)["issue"]["revision"]
                message = {"messageId": f"fixture-{number}", "role": "ROLE_USER",
                           "parts": [{"text": brief}], "metadata": {"soulsteads": {
                               "workboard": {"issueKey": key, "afterRevision": baseline},
                           }}}
                task = rpc("SendMessage", {"message": message})["task"]
                snapshot = rpc("GetTask", {"id": task["id"]})
                for view in (task, snapshot):
                    assert view["status"]["state"] == state, (number, view["status"]["state"], failures)
                    verified = view["metadata"]["soulsteads"]["workboardDeliveryVerified"]
                    assert verified == (number == 2)
                    assert ("artifacts" in view) == verified
                    if verified:
                        assert generated_lease[0] not in q(view), "fixture lease in exported task"
                        assert "[redacted Workboard lease]" in q(view["artifacts"])
                current = board("reviewer", "issue_get", key=key)["issue"]
                if number == 1:
                    assert current["revision"] == baseline and current["submission"] is None
                else:
                    assert current["submission"]["revision"] > baseline
                    assert current["review"]["submission_id"] == current["submission"]["id"]
                    assert current["review"]["approved"] is True
                    assert current["review"]["actor"] != current["submission"]["actor"]
            assert not failures and steps == ["no submission", "discover", "claim", "submit", "review"]
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=7)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
            finally:
                provider.shutdown()
    print("PASS: real Workboard MCP claim and submission, independent approval, A2A completion gate and lease redaction")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("harness", type=Path)
    parser.add_argument("workboard", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="workboard-a2a-") as temp:
        check(args.harness.resolve(strict=True), args.workboard.resolve(strict=True), Path(temp))
