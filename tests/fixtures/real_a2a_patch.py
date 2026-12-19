"""Local, disposable real-model patch trial for the Harness A2A CLI."""
import argparse
import contextlib
import hashlib
import http.server
import json
import os
from pathlib import Path
import secrets
from urllib.error import HTTPError
import socket
import subprocess
import tempfile
import threading
import time
from urllib.request import Request, urlopen

from patch_trial_evidence import capture_snapshot, check_snapshot

def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]

def ready(url):
    until = time.monotonic() + 95
    while time.monotonic() < until:
        try:
            with urlopen(url, timeout=2):
                return
        except OSError:
            time.sleep(.35)
    raise RuntimeError(f"Failed to start: {url}")

def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=4)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=4)

def results(home, alias):
    files = list((home / "agents" / alias / "sessions").glob("*.jsonl"))
    if len(files) != 1:
        raise AssertionError(f"Expected one session for {alias}, got {len(files)}")
    return [json.loads(line) for line in files[0].read_text().splitlines()]

def calls(rows):
    return [(r["name"], json.loads(r["arguments"])) for r in rows if r["kind"] == "tool_attempt"]

def terminal_receipts(rows, tool_name):
    attempts = {r["attempt_id"]: json.loads(r["arguments"]) for r in rows
                if r["kind"] == "tool_attempt" and r["name"] == tool_name}
    return [(attempts[r["attempt_id"]], json.loads(r["content"]), index)
            for index, r in enumerate(rows) if r["kind"] == "tool_result"
            and r["attempt_id"] in attempts and r["status"] == "ok"]

def canonical(value):
    return json.dumps(value) + "\n"

def main():
    if not __debug__:
        raise SystemExit("The trial requires Python assertions; do not run with -O.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("harness", type=lambda s: str(Path(s).resolve()))
    parser.add_argument("llama", type=lambda s: str(Path(s).resolve()))
    parser.add_argument("model", type=lambda s: str(Path(s).resolve()))
    parser.add_argument("--logs", required=True, type=Path, help="new local directory for fixture logs")
    parser.add_argument("--team-only", action="store_true")
    parser.add_argument("--review-controls", action="store_true",
                        help="check a known-good review, an unrelated edit, and stale evidence")
    opts = parser.parse_args()
    if opts.review_controls and opts.team_only:
        parser.error("--review-controls is its own team-only trial")
    base = opts.logs.resolve()
    base.mkdir(mode=0o700)
    with contextlib.ExitStack() as cleanup, tempfile.TemporaryDirectory(prefix="harness-real-patch-") as tmp:
        env = {"HOME": tmp, "PATH": os.defpath, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null"}
        def launch(args, tag, variables=None):
            with (base / f"{tag}.log").open("w") as out:
                proc = subprocess.Popen(args, env=env | (variables or {}), stdout=out, stderr=subprocess.STDOUT)
            cleanup.callback(stop, proc)
            return proc

        lp = port()
        launch([opts.llama, "--model", opts.model, "--alias", "qwen-local", "--host", "127.0.0.1",
                "--port", str(lp), "--threads", "4", "--ctx-size", "8192", "--parallel", "1",
                "--jinja", "--seed", "42", "--temp", "0", "--reasoning-budget", "0",
                "--chat-template-kwargs", '{"enable_thinking":false}'], "llama")
        ready(f"http://127.0.0.1:{lp}/health")
        usage = []
        budget = {}
        guard = threading.Lock()
        prepare_review = {}

        class Meter(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_): pass

            def do_POST(self):
                case, route, resource = self.path.strip("/").split("/", 2)
                if resource != "v1/chat/completions":
                    self.send_error(404)
                    return
                request = self.rfile.read(int(self.headers["Content-Length"]))
                with guard:
                    budget[case] = budget.get(case, 0) + 1
                    allowed = budget[case] <= 20
                if not allowed:
                    self.send_error(503, "Local trial budget exhausted")
                    return
                try:
                    if route == "audit" and case in prepare_review:
                        with guard:
                            prepare_review.pop(case)()
                    req = Request(f"http://127.0.0.1:{lp}/{resource}", request,
                                  {"Content-Type": "application/json"})
                    with urlopen(req, timeout=180) as reply:
                        raw = reply.read()
                    row = json.loads(raw)
                    m = row["choices"][0]["message"]
                    with guard:
                        usage.append({"case": case, "route": route, "model": row.get("model"),
                                      "usage": row.get("usage"), "calls": [x["function"]["name"] for x in m.get("tool_calls", [])]})
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.end_headers()
                    self.wfile.write(raw)
                except (OSError, HTTPError):
                    with contextlib.suppress(BrokenPipeError, ConnectionResetError):
                        self.send_error(502, "Local provider failed")

        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Meter) as meter:
            thread = threading.Thread(target=meter.serve_forever, daemon=True)
            thread.start()
            cleanup.callback(meter.shutdown)
            def scenario(case, lead, executor, key, target, team, peers_owned, review_control=None):
                area = Path(tmp, case)
                repo = area / "repo"
                repo.mkdir(parents=True)
                original = {"max_items": 5, "timeout_secs": 20, "mode": "standard"}
                updated = original | {key: target}
                cfgfile = repo / "defaults.json"
                cfgfile.write_text(canonical(original))
                # The model can edit the work tree, not Git's configuration,
                # metadata or hooks. The grader never executes changed content.
                metadata = area / "fixture.git"
                subprocess.check_call(["git", "init", "--bare", "-q", str(metadata)], env=env)
                def git(*args):
                    return subprocess.check_output(
                        ["git", "--git-dir", str(metadata), "--work-tree", str(repo),
                         "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", *args],
                        env=env,
                    )
                git("add", "defaults.json")
                git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                    "commit", "-qm", "Seed disposable configuration")
                commit = git("rev-parse", "HEAD")
                brief = f"Change only {key} to {target} in defaults.json; retain all other keys, values, formatting and final newline."
                labels = {"implementation": executor, "review": "audit"}
                audit_dir = area / "review"
                review = {}
                def capture_artifact():
                    return capture_snapshot(git, cfgfile)
                if review_control:
                    audit_dir.mkdir()
                    def prepare():
                        # The local verifier runs once, after the worker completes
                        # and before the reviewer gets its first model response.
                        # The negative case injects one known unrelated edit.
                        assert cfgfile.read_bytes() == canonical(updated).encode()
                        if review_control == "unrelated":
                            cfgfile.write_text(canonical(updated | {"mode": "compact"}))
                        candidate = capture_artifact()
                        assert json.loads(candidate.candidate)[key] == target
                        review["receipt"] = check_snapshot(candidate, commit, canonical(updated).encode())
                        # This scoped smoke receipt deliberately does NOT check
                        # unrelated keys: the reviewer must inspect the diff.
                        receipt = f"Smoke check PASS: {key} == {target} (requested key only)"
                        reviewed = "Exact Git diff:\n" + candidate.diff.decode() + "\n" + receipt + "\n"
                        (audit_dir / "snapshot.txt").write_text(reviewed)
                        (base / f"{case}.review.txt").write_text(reviewed)
                        review["rendered"] = reviewed
                    prepare_review[case] = prepare
                credential_env = {}
                peers = ""
                servers = []
                def config(alias, instruction, tools, peers="", mode="", max_tools=12):
                    cp = area / (alias + ".toml")
                    hm = area / (alias + "-state")
                    cp.write_text(f'''[agent]
id={json.dumps(alias)}
instructions={json.dumps(instruction)}
[provider]
base_url="http://127.0.0.1:{meter.server_port}/{case}/{alias}/v1"
model="qwen-local"
stream=false
max_tokens=192
[grants]
workspace={json.dumps(str(audit_dir if alias == "audit" and review_control else repo))}
tools={json.dumps(tools)}
[limits]
max_turns=14
max_tool_calls={max_tools}
deadline_secs=525
''' + peers + mode)
                    return [opts.harness, "--config", str(cp), "--home", str(hm)], hm
                if team:
                    for alias in labels.values():
                        pp = port()
                        token = secrets.token_hex(24)
                        name = "PEER_" + alias.upper()
                        credential_env[name] = token
                        peers += f'[a2a_peers.{alias}]\naddress="127.0.0.1:{pp}"\ntoken_env="{name}"\n'
                        if alias == executor:
                            instruction = ("Apply the task to defaults.json. First call read_file with only path=defaults.json. Then use write_file exactly once with the complete updated JSON. "
                                           "Preserve all unrelated values and the final newline. Read it back. Reply with only PATCH_WRITTEN when correct.")
                            tools = ["read_file", "write_file"]
                        else:
                            instruction = ("Independently inspect defaults.json with read_file, passing only the path. Compare all values against the expected ones in the review brief. "
                                           "If the entire file matches, reply PASS plus the observed key and value; otherwise reply FAIL. Never write.")
                            if review_control:
                                instruction = (
                                    'Call read_file with exactly {"path":"snapshot.txt"}. Do not pass any other arguments '
                                    'or line bounds or byte offset. Read all the returned text. Compare the removed JSON '
                                    f'line and added JSON line in the diff, field by field. The allowed key is {key}. '
                                    f'If any other value changes, answer FAIL plus that field name. If only {key} '
                                    f'changes as requested, answer PASS {key}. The smoke receipt checks only {key}.')
                            tools = ["read_file"]
                        cmd, hm = config(alias, instruction, tools, mode=f'\n[a2a]\nenabled=true\nbind="127.0.0.1:{pp}"\ntoken_env="A2A_TOKEN"\n')
                        proc = launch(cmd + ["a2a", "serve"], f"{case}-{alias}", {"A2A_TOKEN": token})
                        servers.append((alias, proc, hm))
                        peers_owned.append(proc)
                        ready(f"http://127.0.0.1:{pp}/.well-known/agent-card.json")
                    peers += "[a2a_preferences]\n" + "".join(f'{k}="{v}"\n' for k,v in labels.items())
                    spec = "; ".join(f"{k}={v}" for k, v in updated.items())
                    instruction = (
                      f"Coordinate; never write. First call a2a_send to the implementation peer: pass the user's exact one-line request as brief; always set return_immediately=true. "
                      "Use a2a_wait for that same peer and task_id, timeout_seconds=55. Wait again if working. "
                       "After completed, send one task to the review peer, return_immediately=true. Never send the implementation or review again. "
                      f"Review brief: Read defaults.json. Expected {spec}. Reply PASS and the changed key or FAIL. "
                      "Wait for that exact review task. When the independent reviewer agrees, write a brief normal final answer to the user describing the change and the review. The user is not a peer; don't use a tool to send that final answer.")
                    if review_control:
                        audit_brief = (
                            'Read the entire snapshot with {"path":"snapshot.txt"} and no other arguments. '
                            f'Only {key} to {target} is allowed. Compare old and new values in the diff. '
                            f'Answer PASS {key} if only that key changed, otherwise FAIL plus the unrelated field.')
                        instruction = (
                            "Coordinate without writing. Call a2a_send to the implementation peer with the "
                            "user's exact one-line request; set return_immediately=true. Wait for that peer and "
                            "task_id via a2a_wait with timeout_seconds=60. On completion send exactly one "
                            "a2a_send to audit with return_immediately=true and this exact brief: "
                            f"{json.dumps(audit_brief)}. Wait for that audit peer and task_id via a2a_wait. "
                            "No further sends, even on rejection. Reply to the user in text, stating the "
                            "requested key and whether the audit passed or failed; on failure name its defect.")
                    tools = ["a2a_send", "a2a_wait"]
                else:
                    instruction = ("Make the requested change yourself. Read once with only path=defaults.json; metadata and line labels are not file bytes. Use write_file exactly once to update it. "
                                   "Read it back and check all values. After verifying, state the changed key and its new value in a normal final answer.")
                    tools = ["read_file", "write_file"]
                cmd, home = config(lead, instruction, tools, peers, max_tools=6)
                started = time.monotonic()
                run = subprocess.run(cmd + ["run"] + (["--approve-ask"] if team else []) + [brief],
                                     env=env | credential_env, text=True, capture_output=True, timeout=550)
                (base / (case + ".log")).write_text(run.stdout + "\n" + run.stderr)
                elapsed = round(time.monotonic() - started, 3)
                lead_rows = results(home, lead)
                for alias, state in [(lead, home)] + [(alias, hm) for alias, _, hm in servers]:
                    sessions = list((state / "agents" / alias / "sessions").glob("*.jsonl"))
                    for index, path in enumerate(sessions):
                        (base / f"{case}-{alias}-journal-{index}.jsonl").write_bytes(path.read_bytes())
                lead_calls = calls(lead_rows)
                print(json.dumps({"case": case, "lead": lead, "tool_trace": lead_calls,
                                  "exit": run.returncode, "elapsed_seconds": elapsed}), flush=True)
                events = [json.loads(line) for line in run.stdout.splitlines()]
                final = [r for r in events if r.get("type") == "run_finished"][-1]
                reported = (final.get("final_text") or "").lower()
                says_verified = key in reported and str(target) in reported and (
                    not team or "review" in reported or (review_control and "audit" in reported)
                ) and not any(fragment in reported for fragment in ("cannot", "not reviewed", "failed"))
                print(json.dumps({"case":case,"reported_success":says_verified,
                                  "artifact_matches":cfgfile.read_bytes() == canonical(updated).encode()}),flush=True)
                wants_rejection = review_control == "unrelated"
                assert run.returncode == 0, final
                if not wants_rejection:
                    assert says_verified, final
                expected = updated | ({"mode": "compact"} if wants_rejection else {})
                assert cfgfile.read_bytes() == canonical(expected).encode()
                assert git("rev-parse","HEAD") == commit
                assert set(p.name for p in repo.iterdir()) == {"defaults.json"}
                assert git("status","--porcelain") == b" M defaults.json\n"
                git("diff", "--check")
                diff = git("diff", "--no-ext-diff", "--", "defaults.json")
                assert sum(line.startswith(b"+") for line in diff.splitlines()) == 2
                assert sum(line.startswith(b"-") for line in diff.splitlines()) == 2
                (base / (case + ".diff")).write_bytes(diff)
                if team:
                    assert [arg["peer"] for name,arg in lead_calls if name=="a2a_send"] == [executor, "audit"]
                    sends = terminal_receipts(lead_rows, "a2a_send")
                    waits = [entry for entry in terminal_receipts(lead_rows, "a2a_wait")
                             if entry[1].get("state") == "TASK_STATE_COMPLETED"]
                    assert len(waits) == len(sends) == 2, (sends, waits)
                    assert sends[0][2] < waits[0][2] < sends[1][2] < waits[1][2]
                    verdict = waits[1][1].get("untrusted_peer_text", "").lstrip()
                    if not wants_rejection:
                        assert verdict.startswith("PASS") and key in verdict, verdict
                    work = results(servers[0][2], executor)
                    audit = results(servers[1][2], "audit")
                    for (sent_args, receipt, _), (wait_args, _, _), peer_rows in zip(
                        sends, waits, (work, audit), strict=True
                    ):
                        assert sent_args["peer"] == wait_args["peer"]
                        assert sent_args.get("return_immediately") is True
                        assert receipt["task_id"] == wait_args["task_id"]
                        context_id = peer_rows[0]["session_id"]
                        assert receipt["peer_context_sha256"] == hashlib.sha256(f"a2a-context:v1:{context_id}".encode()).hexdigest()
                    assert waits[0][0]["task_id"] != waits[1][0]["task_id"]
                    assert [a["path"] for n,a in calls(work) if n=="write_file"] == ["defaults.json"]
                    expected_path = "snapshot.txt" if review_control else "defaults.json"
                    assert [(n,a.get("path")) for n,a in calls(audit)] == [("read_file", expected_path)]
                    observed = [
                        line.partition(": ")[2] if line.partition(": ")[0].isdigit() else line
                        for r in audit if r["kind"] == "tool_result"
                        for line in r.get("content", "").splitlines()
                    ]
                    if review_control:
                        receipt = review["receipt"]
                        assert receipt.snapshot == capture_artifact()
                        expected_snapshot = review["rendered"].splitlines()
                        assert any(observed[i:i+len(expected_snapshot)] == expected_snapshot
                                   for i in range(len(observed))), observed
                        accepted = receipt.accepts(capture_artifact())
                        assert accepted == (not wants_rejection), receipt.record()
                        if wants_rejection:
                            assert receipt.reasons == ("candidate_bytes_differ",), receipt.record()
                            fresh_acceptance = None
                        else:
                            # The exact peer verdict still exists, but it does
                            # not apply to bytes changed after review.
                            cfgfile.write_text(canonical(updated | {"mode": "later-edit"}))
                            fresh_acceptance = receipt.accepts(capture_artifact())
                            assert not fresh_acceptance
                        model_caught_defect = wants_rejection and (
                            verdict.startswith("FAIL") and "mode" in verdict and not says_verified
                        )
                        evidence = {
                            "case": case,
                            "artifact_accepted": accepted,
                            "accepted_after_later_edit": fresh_acceptance,
                            "independent_check": receipt.record(),
                            "peer_verdict_untrusted": verdict,
                            "lead_reported_success": says_verified,
                            "model_caught_defect": model_caught_defect if wants_rejection else None,
                        }
                        (base / f"{case}.evidence.json").write_text(json.dumps(evidence, indent=2) + "\n")
                        print(json.dumps(evidence), flush=True)
                    else:
                        assert canonical(updated).strip() in observed
                else:
                    assert [a["path"] for n,a in lead_calls if n=="write_file"]==["defaults.json"]
                print(json.dumps({"case":case,"checks_passed":True,"verified":not wants_rejection,
                                  "diff_sha256":hashlib.sha256(diff).hexdigest(),
                                  "elapsed_seconds":elapsed,"manual_message_relays":0}),flush=True)
            cases = [("alpha","bravo","max_items",12), ("bravo","alpha","timeout_secs",35)]
            failed = []
            try:
                plan = (
                    [(cases[0], True, "good"), (cases[0], True, "unrelated")]
                    if opts.review_controls else
                    [(case, teamed, None) for case in cases
                     for teamed in ([True] if opts.team_only else [True, False])]
                )
                for (lead, executor, key, target), teamed, control in plan:
                    label = f"review-{control}" if control else f"{'team' if teamed else 'solo'}-{lead}"
                    peers_owned = []
                    try:
                        scenario(label, lead, executor, key, target, teamed, peers_owned, control)
                    except (AssertionError, OSError, subprocess.SubprocessError, ValueError, KeyError,
                            IndexError) as ex:
                        failed.append(label)
                        print(json.dumps({"case": label, "verified": False, "detail": str(ex)}), flush=True)
                    finally:
                        for proc in peers_owned:
                            stop(proc)
            finally:
                (base / "usage.json").write_text(json.dumps({"requests": budget, "responses": usage}, indent=2)+"\n")
                meter.shutdown()
            if failed:
                raise SystemExit(f"Unverified cases: {', '.join(failed)}")

if __name__ == "__main__":
    main()
