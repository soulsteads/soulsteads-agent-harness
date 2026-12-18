"""Qualify one foreground goal using a disposable Workboard and real local model."""
import argparse
import contextlib
import hashlib
import http.server
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request

parser = argparse.ArgumentParser(description=__doc__)
for name in ("harness", "workboard", "llama-server", "gguf"):
    parser.add_argument(f"--{name}", required=True, type=Path)
args = parser.parse_args()
harness, workboard, llama, gguf = (
    p.resolve(strict=True) for p in (args.harness, args.workboard, args.llama_server, args.gguf)
)
env = {k: os.environ[k] for k in ("PATH", "LANG", "LC_ALL") if k in os.environ}
viewer = "wbv_" + "2" * 64  # Disposable loopback fixture only.
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
expected = b"corrected once"


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_for(predicate, label, timeout=25):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(.05)
    raise RuntimeError(f"timed out waiting for {label}")


def ready(url, headers=None):
    try:
        with opener.open(urllib.request.Request(url, headers=headers or {}), timeout=1) as reply:
            return reply.status == 200
    except (OSError, urllib.error.URLError):
        return False


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


with tempfile.TemporaryDirectory(prefix="harness-foreground-") as temp, contextlib.ExitStack() as cleanup:
    root = Path(temp)
    workspace, home, db = root / "workspace", root / "home", root / "board.sqlite"
    workspace.mkdir()
    artifact = workspace / "correction.txt"

    def board(op, actor="worker", **fields):
        result = subprocess.run(
            [workboard, "--db", db, "--actor", actor, "run", json.dumps(dict(op=op, **fields))],
            env=env, capture_output=True, check=True, timeout=10,
        )
        return json.loads(result.stdout)["result"]

    def issue(key):
        return board("issue_get", key=key)["issue"]

    def transition(key, state, actor="worker"):
        return board("issue_transition", actor=actor, key=key, state=state,
                     expected_revision=issue(key)["revision"])

    def submit(key, summary):
        return board("issue_submit", key=key, expected_revision=issue(key)["revision"], summary=summary,
                     evidence=[{"reference": "test://correction", "summary": summary}])["submission"]["id"]

    def review(key, submission, approved):
        note = "Needs the QA-2 correction"
        if approved:
            actual = artifact.read_bytes()
            assert actual == expected, actual
            note = "Independently verified correction SHA-256 " + hashlib.sha256(actual).hexdigest()
        board("issue_review", actor="reviewer", key=key, expected_revision=issue(key)["revision"],
              submission_id=submission, approved=approved, note=note)

    board("agent_register", id="worker", name="Worker")
    board("agent_register", id="reviewer", name="Reviewer")
    board("project_create", key="QA", name="Foreground qualification")
    epic = board("issue_create", project="QA", kind="epic", title="Fixture goal", assignee="worker")
    board("issue_create", project="QA", parent="QA-1", kind="story", title="Fix local artifact", assignee="worker")
    transition("QA-1", "ready")
    transition("QA-1", "in_progress")
    first_submission = submit("QA-1", "Initial review, correction still pending")

    board_port, model_port = port(), port()
    web = subprocess.Popen(
        [workboard, "--db", db, "web", "--listen", f"127.0.0.1:{board_port}"],
        env={**env, "WORKBOARD_DASHBOARD_VIEWER_KEY_SHA256": hashlib.sha256(viewer.encode()).hexdigest()},
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    cleanup.callback(stop, web)
    model_log = cleanup.enter_context((root / "model.log").open("w"))
    model = subprocess.Popen(
        [llama, "--model", gguf, "--alias", "qwen-fixture", "--host", "127.0.0.1", "--port",
         str(model_port), "--ctx-size", "4096", "--threads", "2", "--parallel", "1", "--jinja"],
        env=env, stdout=model_log, stderr=subprocess.STDOUT,
    )
    cleanup.callback(stop, model)

    release_after_write = threading.Event()
    calls = []

    class Proxy(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            if self.path != "/v1/chat/completions":
                self.send_error(404)
                return
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            calls.append(body)
            # Hold only transport, never fabricate a model response. The actual
            # verifier should subsequently see the freshly submitted review.
            if len(calls) == 3 and not release_after_write.wait(timeout=20):
                self.send_error(504)
                return
            body.update(max_tokens=180, temperature=0)
            req = urllib.request.Request(
                f"http://127.0.0.1:{model_port}/v1/chat/completions",
                data=json.dumps(body).encode(), headers={"Content-Type": "application/json"},
            )
            with opener.open(req, timeout=30) as reply:
                data = reply.read()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    proxy = cleanup.enter_context(http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy))
    threading.Thread(target=proxy.serve_forever, daemon=True).start()
    cleanup.callback(proxy.shutdown)
    cleanup.callback(release_after_write.set)
    wait_for(lambda: ready(f"http://127.0.0.1:{model_port}/health"), "local model")
    wait_for(lambda: ready(f"http://127.0.0.1:{board_port}/api/issues/QA-1",
                           {"Authorization": "Bearer " + viewer}), "Workboard")

    cfg = root / "agent.toml"
    cfg.write_text(f"""[agent]
id="fixture"
instructions="Answer the latest user request. Use the write_file tool when the latest request asks to write correction.txt. After a successful tool result, briefly report it without performing another write."
[provider]
base_url="http://127.0.0.1:{proxy.server_port}/v1"
model="qwen-fixture"
[grants]
workspace="{workspace}"
tools=["write_file"]
[limits]
max_turns=5
max_tool_calls=2
deadline_secs=90
[goal]
url="http://127.0.0.1:{board_port}"
viewer_key_env="H1_BOARD_VIEWER"
project="QA"
epic="QA-1"
created_at={epic["created_at"]}
worker="worker"
""")
    cmd = [harness, "--config", cfg, "--home", home]
    harness_env = {**env, "H1_BOARD_VIEWER": viewer}
    first = subprocess.run(cmd + ["run", "Reply Waiting, with no tools."], env=harness_env,
                           capture_output=True, text=True, timeout=35)
    assert first.returncode != 0 and "goal_awaiting_review" in first.stdout, (first.stdout, first.stderr)
    session = next(row["session_id"] for line in first.stdout.splitlines()
                   if (row := json.loads(line)).get("session_id"))
    assert len(calls) == 1 and not artifact.exists()

    log_path = root / "follow.log"
    log = cleanup.enter_context(log_path.open("w"))
    proc = subprocess.Popen(cmd + ["goal-follow", session, "--wait-seconds", "55", "--task", 'Call write_file now with path "correction.txt" and content "corrected once". Do not just describe it.'], env=harness_env,
                            stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
    cleanup.callback(stop, proc)
    wait_for(lambda: "goal_awaiting_review" in log_path.read_text(), "foreground review wait")
    assert len(calls) == 1 and not artifact.exists()

    review("QA-1", first_submission, approved=False)
    transition("QA-1", "in_progress", actor="reviewer")
    transition("QA-2", "ready", actor="reviewer")
    wait_for(lambda: artifact.exists() or proc.poll() is not None, "model correction")
    assert artifact.exists(), log_path.read_text()
    assert artifact.read_bytes() == expected
    wait_for(lambda: len(calls) >= 3, "post-tool model request")
    transition("QA-2", "in_progress")
    review("QA-2", submit("QA-2", "Corrected artifact"), approved=True)
    transition("QA-2", "done")
    second_submission = submit("QA-1", "Exact correction present")
    before_wait = log_path.read_text().count("goal_awaiting_review")
    release_after_write.set()
    wait_for(lambda: log_path.read_text().count("goal_awaiting_review") > before_wait,
             "fresh post-correction review wait")
    review("QA-1", second_submission, approved=True)
    transition("QA-1", "done")
    assert proc.wait(timeout=20) == 0, log_path.read_text()

    record_path = home / "agents" / "fixture" / "sessions" / f"{session}.jsonl"
    records = [json.loads(line) for line in record_path.read_text().splitlines()]
    assert sum(row.get("kind") == "tool_attempt" and row.get("name") == "write_file" for row in records) == 1
    assert sum(row.get("kind") == "goal_disposition" and row.get("disposition") == "verified" for row in records) == 1
    assert artifact.read_bytes() == expected and len(calls) == 3
    assert issue("QA-1")["state"] == "done"
    print(json.dumps({"foreground_session_verified": True, "provider_requests": len(calls),
                      "additional_prompt_inputs": 0, "tool_writes": 1,
                      "artifact_sha256": hashlib.sha256(expected).hexdigest()}))
