"""Disposable Workboard + real local model + installed Harness process recovery."""
import argparse
import hashlib
import http.server
import json
import os
import pathlib
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--harness", required=True, type=pathlib.Path)
parser.add_argument("--workboard", required=True, type=pathlib.Path)
parser.add_argument("--llama-server", required=True, type=pathlib.Path)
parser.add_argument("--gguf", required=True, type=pathlib.Path)
parser.add_argument("--source-commit", help="Full commit used to build the supplied Harness binary")
args = parser.parse_args()
if args.source_commit and (
    len(args.source_commit) != 40 or any(c not in "0123456789abcdef" for c in args.source_commit)
):
    parser.error("--source-commit must be a full lowercase Git commit SHA")
harness, wb, server_bin, gguf = (
    str(p.resolve(strict=True)) for p in (args.harness, args.workboard, args.llama_server, args.gguf)
)
fixture_env = {k: os.environ[k] for k in ("PATH", "LANG", "LC_ALL") if k in os.environ}
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
expected = "local model wrote once"
expected_digest = hashlib.sha256(expected.encode()).hexdigest()
idle_seconds = 1.0
viewer = "wbv_" + "0" * 64
requests = []
hold_seen = threading.Event()
release_hold = threading.Event()
response_observed = []

def sha256(path):
    with open(path, "rb") as source:
        digest = hashlib.sha256()
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
        return digest.hexdigest()


def reviewer_accepts(path):
    return sha256(path) == expected_digest


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]

def await_url(url, headers=None, seconds=60):
    for _ in range(seconds * 20):
        try:
            req = urllib.request.Request(url, headers=headers or {})
            with opener.open(req, timeout=1) as reply:
                return json.load(reply)
        except (OSError, urllib.error.URLError):
            time.sleep(.05)
    raise RuntimeError("service readiness timed out")

with tempfile.TemporaryDirectory(prefix="hroad-real-recovery-") as temp:
    d = pathlib.Path(temp)
    home = d / "home"
    workdir = d / "ws"
    workdir.mkdir()
    db = d/"fixture.sqlite3"

    def work(op, actor="worker", expected_error=None, **args):
        p = subprocess.run([wb, "--db", str(db), "--actor", actor, "run", json.dumps(dict(op=op, **args))],
                           capture_output=True, check=False, env=fixture_env, timeout=15)
        if expected_error is not None:
            result = json.loads(p.stdout)
            assert p.returncode != 0 and result["error"]["code"] == expected_error, result
            return result["error"]
        p.check_returncode()
        return json.loads(p.stdout)["result"]

    def issue():
        return work("issue_get", key="QA-1")["issue"]

    def advance(state):
        return work("issue_transition", key="QA-1", state=state, expected_revision=issue()["revision"])

    work("agent_register", id="worker", name="Worker")
    work("agent_register", id="reviewer", name="Reviewer")
    work("project_create", key="QA", name="Local qualification")
    epic = work("issue_create", project="QA", kind="epic", title="Disposable QA epic", assignee="worker")
    advance("ready"); advance("in_progress")
    pre_submission_revision = issue()["revision"]
    proposal = work("issue_submit", key="QA-1", expected_revision=pre_submission_revision,
                    summary="Independent reviewer verifies disposable fixture",
                    evidence=[{"reference":"test://local", "summary":"Expected local test artifact"}])
    assert issue()["state"] == "in_review"
    board_port, model_port = free_port(), free_port()
    board = subprocess.Popen([wb, "--db", str(db), "web", "--listen", f"127.0.0.1:{board_port}"],
                             env={**fixture_env, "WORKBOARD_DASHBOARD_VIEWER_KEY_SHA256": hashlib.sha256(viewer.encode()).hexdigest()},
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    model_log = open(d/"model.log", "w")
    model = subprocess.Popen([server_bin, "--model", gguf, "--alias", "qwen-fixture", "--host", "127.0.0.1",
                             "--port", str(model_port), "--ctx-size", "4096", "--threads", "2", "--parallel", "1", "--jinja"],
                             stdout=model_log, stderr=subprocess.STDOUT, env=fixture_env)

    class LocalProxy(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_): pass
        def do_POST(self):
            assert self.path == "/v1/chat/completions"
            data = self.rfile.read(int(self.headers["Content-Length"]))
            body = json.loads(data)
            requests.append(body)
            if len(requests) == 2:
                hold_seen.set()
                release_hold.wait(timeout=45)
                return
            body["max_tokens"] = 250
            body["temperature"] = 0
            req = urllib.request.Request(f"http://127.0.0.1:{model_port}/v1/chat/completions",
                                         data=json.dumps(body).encode(), headers={"Content-Type":"application/json"})
            try:
                with opener.open(req, timeout=45) as reply:
                    out = reply.read()
                response_observed.append(json.loads(out))
                self.send_response(200)
            except urllib.error.HTTPError as exc:
                self.send_response(exc.code)
                out = exc.read()
                response_observed.append(json.loads(out))
            self.send_header("Content-Type","application/json")
            self.send_header("Content-Length",str(len(out)))
            self.end_headers(); self.wfile.write(out)

    proxy = http.server.ThreadingHTTPServer(("127.0.0.1", 0), LocalProxy)
    threading.Thread(target=proxy.serve_forever, daemon=True).start()
    cli = None
    try:
        await_url(f"http://127.0.0.1:{model_port}/health")
        await_url(f"http://127.0.0.1:{board_port}/api/issues/QA-1", {"Authorization":"Bearer "+viewer})
        cfg = d/"agent.toml"
        cfg.write_text(f"""[agent]
id="qa"
instructions="You are a deterministic test agent. Use the provided tool exactly as requested. No explanation before a tool call."
[provider]
base_url="http://127.0.0.1:{proxy.server_port}/v1"
model="qwen-fixture"
[grants]
workspace="{workdir}"
tools=["write_file"]
[limits]
max_turns=4
max_tool_calls=2
deadline_secs=90
[goal]
url="http://127.0.0.1:{board_port}"
viewer_key_env="HROAD_BOARD_VIEWER"
project="QA"
epic="QA-1"
created_at={epic["created_at"]}
worker="worker"
""")
        cmd = [harness,"--config",str(cfg),"--home",str(home)]
        env = {**fixture_env, "HROAD_BOARD_VIEWER":viewer}
        with (d/"first.log").open("w") as out:
            cli = subprocess.Popen(cmd+["run", f'Call write_file now with path "result.txt" and content "{expected}". Do not just describe it.'], env=env, stdout=out, stderr=out)
            if not hold_seen.wait(timeout=55):
                raise RuntimeError(f"worker did not reach post-tool boundary: {cli.poll()} {response_observed!r} {(d/'first.log').read_text()[-1500:]}")
            assert (workdir/"result.txt").read_text() == expected
            file = next((home/"agents/qa/sessions").glob("*.jsonl"))
            sid = file.stem
            cli.kill(); cli.wait(timeout=5); cli = None
        def run(args):
            proc = subprocess.run(cmd + args, env=env, text=True, capture_output=True, timeout=20)
            return proc, [json.loads(row) for row in proc.stdout.splitlines()]
        replay, events = run(["run","--session",sid,"Check review"])
        assert replay.returncode != 0 and any(e.get("type") == "goal_status" and e.get("disposition") == "waiting" for e in events), (replay.returncode, events)
        assert len(requests)==2 and len(response_observed)==1
        # The fixture's independent reviewer checks bytes, not the model's claim
        # or a filename. Never send approval for the plausible wrong artifact.
        wrong = d / "wrong" / "result.txt"
        wrong.parent.mkdir()
        wrong.write_text(expected + "\n")
        assert not reviewer_accepts(wrong)
        artifact = workdir / "result.txt"
        assert reviewer_accepts(artifact)

        # Same issue and submission, stale board revision: a real Workboard
        # conflict must leave the review state and revision untouched.
        pending = issue()
        submission_id = proposal["submission"]["id"]
        stale = work("issue_review", actor="reviewer", key="QA-1", expected_error="conflict",
                     expected_revision=pre_submission_revision, submission_id=submission_id,
                     approved=True, note="Stale review control")
        assert stale["message"].startswith("revision mismatch:"), stale
        assert issue()["state"] == "in_review" and issue()["revision"] == pending["revision"]
        work("issue_review", actor="reviewer", key="QA-1", expected_revision=pending["revision"],
             submission_id=submission_id, approved=True,
             note=f"Independently verified fixture artifact SHA-256 {expected_digest}")
        advance("done")
        assert issue()["state"] == "done"

        # Baseline missing case: after the external condition changes, no
        # human sends another prompt. Offline status must not wake the run.
        journal_before_idle = sha256(file)
        time.sleep(idle_seconds)
        idle_status, idle_events = run(["goal-status", sid])
        assert idle_status.returncode == 0 and idle_events[0]["disposition"] == "waiting", idle_events
        assert sha256(file) == journal_before_idle and reviewer_accepts(artifact)
        assert len(requests) == 2 and len(response_observed) == 1
        final, events = run(["run","--session",sid,"Verify review now"])
        assert final.returncode == 0 and any(e.get("disposition") == "verified" for e in events), (final.returncode, events)
        status, event = run(["goal-status",sid])
        assert status.returncode == 0 and event[0]["tools_reserved"]==1 and event[0]["requests_reserved"]==2 and event[0]["disposition"]=="verified", event
        rows = [json.loads(line) for line in file.read_text().splitlines()]
        assert sum(r.get("kind")=="tool_attempt" and r.get("name")=="write_file" for r in rows)==1
        assert sum(r.get("kind")=="goal_disposition" and r.get("disposition")=="verified" for r in rows)==1
        assert len(requests)==2 and len(response_observed)==1
        assert reviewer_accepts(artifact)
        print(json.dumps({
            "source_commit": args.source_commit,
            "input_sha256": {
                "harness": sha256(harness), "workboard": sha256(wb),
                "llama_server": sha256(server_bin), "gguf": sha256(gguf),
                "fixture": sha256(__file__),
            },
            "workspace_grants": ["write_file"],
            "limits": {"max_turns": 4, "max_tool_calls": 2, "deadline_secs": 90},
            "artifact_sha256": expected_digest,
            "controls": {"wrong_artifact_rejected_by_fixture_reviewer": True,
                         "stale_revision_rejected_by_workboard": True},
            "no_prompt_observation_seconds": idle_seconds,
            "disposition_without_prompt": idle_events[0]["disposition"],
            "operator_interventions": ["initial_run", "kill_coordinator",
                                       "manual_waiting_check", "manual_completion_check"],
            "writes": 1, "provider_requests": len(requests),
            "real_model_responses": len(response_observed),
            "additional_requests_while_waiting_or_verified": 0,
            "owner": "worker", "reviewer": "reviewer",
            "goal_status": event[0]["disposition"], "coordinator_restarted": True,
        }))
    finally:
        release_hold.set()
        proxy.shutdown()
        if cli is not None and cli.poll() is None:
            cli.kill(); cli.wait(timeout=5)
        for process in (board,model):
            if process.poll() is None:
                process.terminate()
                try: process.wait(timeout=5)
                except subprocess.TimeoutExpired: process.kill(); process.wait()
