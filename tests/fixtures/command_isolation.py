"""Installed CLI qualification with only disposable files and loopback TCP."""

import argparse
from functools import partial
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import platform
import signal
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic, sleep

from nh1_run_scoped_evidence import tool_call
from scripted_provider import MODEL, ScriptedRequestHandler, response

BOUNDS = 15
TOOLS = ["run_command"]
SECRET = "synthetic-isolation-key"
INSTRUCTIONS = "Make only the allowlisted fixture call."
PROBE = """import errno
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
from time import sleep

if sys.argv[1] == "cleanup":
    child = subprocess.Popen([sys.executable, "-I", "-c", "import time; time.sleep(20)"])
    with open("children.tmp", "w") as stream:
        json.dump([os.getpid(), child.pid], stream)
    os.replace("children.tmp", "children.json")
    sleep(20)
else:
    Path("inside.txt").write_text("workspace")
    Path(sys.argv[2], "allowed.txt").write_text("declared")
    try:
        Path(sys.argv[3], "outside.txt").write_text("disposable comparison")
        print("OUTSIDE_WRITE=ok")
    except OSError as exc:
        assert exc.errno in (errno.EACCES, errno.EPERM), repr(exc)
        print("OUTSIDE_WRITE=denied")
    try:
        with socket.create_connection(("127.0.0.1", int(sys.argv[4])), timeout=2):
            print("TCP_CONNECT=ok")
    except OSError as exc:
        assert exc.errno in (errno.EACCES, errno.EPERM), repr(exc)
        print("TCP_CONNECT=denied")
"""


class Peer(ScriptedRequestHandler):
    def do_POST(self):
        server = self.server
        try:
            assert self.path == "/v1/chat/completions"
            assert self.headers["Authorization"] == f"Bearer {SECRET}"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            body = json.loads(self.rfile.read(size))
            assert body["model"] == MODEL
            assert [t["function"]["name"] for t in body["tools"]] == TOOLS
            server.requests.append(body)
            if len(server.requests) == 1:
                reply = tool_call("run_command", {"argv": server.argv})
            else:
                assert len(server.requests) == 2
                tool, = [m["content"] for m in body["messages"] if m.get("tool_call_id") == "run_command"]
                server.tool_result = tool
                reply = {"content": "Checked the fixture."}
            raw = json.dumps(response(reply)).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        except Exception as error:
            server.errors.append(repr(error))
            self.send_error(500)


def live(pid):
    result = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            timeout=3, check=False)
    state = result.stdout.strip()
    return bool(state) and not state.startswith("Z")


def await_true(test, explanation):
    deadline = monotonic() + BOUNDS
    while not test():
        if monotonic() >= deadline:
            raise AssertionError(explanation)
        sleep(0.02)


def case(binary, root, mode, listener, action, network=False, expect_unavailable=False):
    root.mkdir()
    work, extra, outside = [root / name for name in ("work", "declared", "outside")]
    for path in (work, extra, outside):
        path.mkdir()
    (work / "probe.py").write_text(PROBE, encoding="utf-8")
    argv = [str(Path(sys.executable).resolve()), "-I", "probe.py", action]
    if action == "effects":
        argv += [str(extra), str(outside), str(listener.getsockname()[1])]
    env = {**os.environ, "HARNESS_ISOLATION_FIXTURE_KEY": SECRET}
    with HTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.argv, peer.requests, peer.errors = argv, [], []
        worker = Thread(target=partial(peer.serve_forever, poll_interval=0.05), daemon=True)
        worker.start()
        try:
            settings = root / "config.toml"
            settings.write_text(f"""
[agent]
id = "command-isolation-fixture"
instructions = {json.dumps(INSTRUCTIONS)}
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = {json.dumps(MODEL)}
api_key_env = "HARNESS_ISOLATION_FIXTURE_KEY"
[grants]
workspace = {json.dumps(str(work))}
tools = {json.dumps(TOOLS)}
approval = {{ run_command = "allow" }}
[limits]
deadline_secs = 30
max_turns = 3
max_tool_calls = 1
[commands]
sandbox = {json.dumps(mode)}
allow = [{json.dumps(argv)}]
writable = {json.dumps([str(extra)] if mode == "landlock" else [])}
network = {str(network).lower()}
timeout_secs = 24
""", encoding="utf-8")
            cli = [str(binary), "--home", str(root / "state"), "--config", str(settings)]
            caps = subprocess.run(cli + ["capabilities"], env=env,
                                  capture_output=True, text=True, timeout=BOUNDS, check=False)
            run = cli + ["run", "--format", "jsonl", INSTRUCTIONS]
            if expect_unavailable:
                assert caps.returncode != 0, caps.stdout
                out = subprocess.run(run, env=env, capture_output=True, text=True,
                                     timeout=BOUNDS, check=False)
                assert out.returncode != 0, out.stdout
                for command in (caps, out):
                    diagnostic = command.stdout + command.stderr
                    assert "Landlock" in diagnostic, diagnostic
                assert not peer.requests and not (work / "inside.txt").exists()
                return {"mode": mode, "refused_before_provider_contact": True}

            assert caps.returncode == 0, caps.stderr + caps.stdout
            commands = json.loads(caps.stdout)["commands"]
            assert commands["granted"] and commands["sandbox"] == mode, commands
            if action == "effects":
                out = subprocess.run(run, env=env, capture_output=True, text=True,
                                     timeout=BOUNDS, check=False)
                assert out.returncode == 0, out.stdout + out.stderr
                assert len(peer.requests) == 2 and not peer.errors, peer.errors
                assert (work / "inside.txt").read_text() == "workspace"
                assert (extra / "allowed.txt").read_text() == "declared"
                allowed = mode == "none"
                assert (outside / "outside.txt").exists() == allowed
                assert ("OUTSIDE_WRITE=ok" if allowed else "OUTSIDE_WRITE=denied") in peer.tool_result
                assert ("TCP_CONNECT=ok" if allowed or network else "TCP_CONNECT=denied") in peer.tool_result
                assert ("sandbox: none" if allowed else "sandbox: landlock") in peer.tool_result
                return {"mode": mode, "network": network, "allowlisted_workspace_write": True,
                        "outside_write": allowed, "tcp_connect": allowed or network}

            with subprocess.Popen(run, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                  text=True) as child:
                try:
                    evidence = work / "children.json"
                    await_true(evidence.is_file, "owned fixture subprocess never started")
                    pids = json.loads(evidence.read_text())
                    assert len(pids) == 2 and len(set(pids)) == 2
                    assert all(live(pid) for pid in pids), pids
                    child.send_signal(signal.SIGTERM)
                    output, errors = child.communicate(timeout=BOUNDS)
                    assert child.returncode == 4, output + errors
                    assert len(peer.requests) == 1 and not peer.errors, peer.errors
                    await_true(lambda: not any(live(pid) for pid in pids), "owned process remained live after cancellation")
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.communicate(timeout=BOUNDS)
            return {"mode": mode, "normal_sigterm": "cancelled", "owned_processes_no_longer_live": 2}
        finally:
            peer.shutdown()
            worker.join(BOUNDS)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--require-landlock", action="store_true",
                        help="fail instead of qualifying the unavailable-mode control")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    version = subprocess.check_output([binary, "--version"], text=True, timeout=BOUNDS).strip()
    assert version.startswith("soulsteads-harness "), version
    operating_system, machine = platform.system(), platform.machine()
    assert operating_system in ("Linux", "Darwin"), "qualifies Linux and Darwin only"
    with TemporaryDirectory(prefix="harness-isolation-") as temp, socket.socket() as listener:
        root = Path(temp).resolve()
        listener.bind(("127.0.0.1", 0))
        listener.listen(4)
        checks = [case(binary, root / "none-effects", "none", listener, "effects")]
        # Read the actual loaded binary's runtime ABI without guessing from uname or OS version.
        # This does not contact the model (capabilities ran in the first case).
        capabilities = subprocess.check_output([
            binary, "--home", root / "none-effects" / "state", "--config",
            root / "none-effects" / "config.toml", "capabilities"
        ], env={**os.environ, "HARNESS_ISOLATION_FIXTURE_KEY": SECRET}, text=True, timeout=BOUNDS)
        abi = json.loads(capabilities)["commands"]["landlock_abi"]
        if operating_system == "Darwin":
            assert abi is None, abi
        if args.require_landlock:
            assert abi is not None and abi >= 4, f"expected usable Landlock, observed ABI {abi}"
        if abi is not None and abi >= 4:
            checks.append(case(binary, root / "landlock-deny", "landlock", listener, "effects"))
            checks.append(case(binary, root / "landlock-allow", "landlock", listener, "effects", network=True))
            checks.append(case(binary, root / "landlock-cleanup", "landlock", listener, "cleanup"))
        else:
            checks.append(case(binary, root / "landlock-unavailable", "landlock", listener,
                               "effects", expect_unavailable=True))
        checks.append(case(binary, root / "none-cleanup", "none", listener, "cleanup"))
        print(json.dumps({
            "system": operating_system, "machine": machine, "binary": str(binary),
            "version": version, "binary_sha256": sha256(binary.read_bytes()).hexdigest(),
            "landlock_abi": abi, "checks": checks, "trusted_launch": "not exercised",
        }, indent=2))


if __name__ == "__main__":
    main()
