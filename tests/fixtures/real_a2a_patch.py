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
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("harness", type=lambda s: str(Path(s).resolve()))
    parser.add_argument("llama", type=lambda s: str(Path(s).resolve()))
    parser.add_argument("model", type=lambda s: str(Path(s).resolve()))
    parser.add_argument("--logs", required=True, type=Path, help="new local directory for fixture logs")
    parser.add_argument("--team-only", action="store_true")
    opts = parser.parse_args()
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
            def scenario(case, lead, executor, key, target, team, peers_owned):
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
workspace={json.dumps(str(repo))}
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
                    not team or "review" in reported
                ) and not any(fragment in reported for fragment in ("cannot", "not reviewed", "failed"))
                print(json.dumps({"case":case,"reported_success":says_verified,
                                  "artifact_matches":cfgfile.read_bytes() == canonical(updated).encode()}),flush=True)
                assert run.returncode == 0 and says_verified, final
                assert cfgfile.read_bytes() == canonical(updated).encode()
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
                    assert waits[1][1].get("untrusted_peer_text", "").lstrip().startswith("PASS")
                    assert key in waits[1][1].get("untrusted_peer_text", "")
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
                    assert [(n,a.get("path")) for n,a in calls(audit)] == [("read_file", "defaults.json")]
                    assert any(
                        r["kind"] == "tool_result"
                        and canonical(updated).strip() in [
                            line.removeprefix("1: ") for line in r.get("content", "").strip().splitlines()
                        ]
                        for r in audit
                    )
                else:
                    assert [a["path"] for n,a in lead_calls if n=="write_file"]==["defaults.json"]
                print(json.dumps({"case":case,"verified":True,"diff_sha256":hashlib.sha256(diff).hexdigest(),
                                  "elapsed_seconds":elapsed,"manual_message_relays":0}),flush=True)
            cases = [("alpha","bravo","max_items",12), ("bravo","alpha","timeout_secs",35)]
            failed = []
            try:
                for lead, executor, key, target in cases:
                    for teamed in ([True] if opts.team_only else [True, False]):
                        label = f"{'team' if teamed else 'solo'}-{lead}"
                        peers_owned = []
                        try:
                            scenario(label, lead, executor, key, target, teamed, peers_owned)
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
