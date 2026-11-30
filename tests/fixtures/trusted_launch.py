"""Qualify the installed trusted-launch CLI with existing Linux UID delegation."""

import argparse
import errno
import fcntl
from hashlib import sha256
from http.server import HTTPServer
import json
import os
import pty
from pathlib import Path
import signal
import subprocess
import sys
from threading import Thread
from time import monotonic, sleep

from nh1_run_scoped_evidence import tool_call
from scripted_provider import MODEL, ScriptedRequestHandler, response

WAIT = 10
MARKER = b"protected fixture marker\n"
PROBE = '''import errno, fcntl, json, os, socket, termios
from pathlib import Path
print("fixture command entered", flush=True)
status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines())
report = {key: status[key].strip() for key in
          ("Uid", "Gid", "Groups", "CapEff", "CapBnd", "CapPrm", "CapInh", "CapAmb", "NoNewPrivs")}
report["uid_map"] = Path("/proc/self/uid_map").read_text()
report["gid_map"] = Path("/proc/self/gid_map").read_text()
report["ipc_namespace"] = os.readlink("/proc/self/ns/ipc")
report["tty_nr"] = int(Path("/proc/self/stat").read_text().rsplit(")", 1)[1].split()[4])
report["own_workspace"] = Path("own-marker.txt").read_text() == "workspace readable\\n"
report["caller_environment_absent"] = "FIXTURE_UNPASSED_ENV" not in os.environ
try:
    os.fstat(237)
except OSError as exc:
    assert exc.errno == errno.EBADF
    report["caller_descriptor_closed"] = True
else:
    raise AssertionError("launcher descriptor was inherited")
report["denied"] = {}


def device_query():
    with open("/dev/null", "rb") as inert:
        fcntl.ioctl(inert, termios.TIOCGWINSZ, bytes(8))


# Use the seeded sibling fixture home so a missing host path cannot mask denial.
fixture_home = Path("..") / "home"
for label, action in {
    "read_home": lambda: (fixture_home / "marker.txt").read_bytes(),
    "write_home": lambda: (fixture_home / "new.txt").open("xb"),
    "create_outside_workspace": lambda: Path("../outside/new.txt").open("xb"),
    "open_socket": lambda: socket.socket(socket.AF_UNIX),
    "chmod_outside": lambda: os.chmod("../outside/metadata.txt", 0o666),
    "utime_outside": lambda: os.utime("../outside/metadata.txt", (100, 100)),
    "xattr_outside": lambda: os.setxattr("../outside/metadata.txt", "user.fixture", b"marker"),
    "device_ioctl": device_query,
}.items():
    try:
        action()
    except PermissionError as exc:
        assert exc.errno in (errno.EACCES, errno.EPERM), exc
        report["denied"][label] = exc.errno
    else:
        raise AssertionError(label + " was unexpectedly allowed")
if "hold" not in __import__("sys").argv:
    os.umask(0o022)
    Path("command-report.json").write_text(json.dumps(report) + "\\n")
print(json.dumps(report))
if "hold" in __import__("sys").argv:
    # A harmless child in another process group exercises PID namespace cleanup.
    child = os.fork()
    if child == 0:
        os.setpgid(0, 0)
        Path("child-ready").touch(mode=0o444)
    __import__("time").sleep(25)
'''


def delegated(kind):
    user = subprocess.check_output(["/usr/bin/id", "-un"], text=True, timeout=WAIT).strip()
    for row in Path(f"/etc/sub{kind}").read_text().splitlines():
        name, start, count = row.split(":")
        if name in (user, str(os.getuid())) and int(count) > 0:
            return int(start), int(count)
    raise RuntimeError(f"fixture requires already delegated subordinate {kind}s")


class Peer(ScriptedRequestHandler):
    def do_POST(self):
        peer = self.server
        try:
            assert self.path == "/v1/chat/completions"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            request = json.loads(self.rfile.read(size))
            peer.requests.append(request)
            assert request["model"] == MODEL
            messages = request["messages"]
            assert [t["function"]["name"] for t in request["tools"]] == ["run_command"]
            if len(peer.requests) == 1:
                reply = tool_call("run_command", {"argv": peer.argv})
            else:
                assert len(peer.requests) == 2
                text = [m["content"] for m in messages if m.get("tool_call_id") == "run_command"][-1]
                if peer.expect_launch_failure:
                    assert "\nfixture command entered\n" not in text, text
                    reply = {"content": "Launch failed closed."}
                else:
                    assert '"own_workspace": true' in text, text
                    reply = {"content": "Verified isolated command."}
            data = json.dumps(response(reply)).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except Exception as exc:
            peer.errors.append(repr(exc))
            self.send_error(500)


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def leader(pid):
    try:
        stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        status = Path(f"/proc/{pid}/status").read_text().splitlines()
    except FileNotFoundError:
        return None
    uid = next(line.split()[1] for line in status if line.startswith("Uid:"))
    return {"start":int(stat[19]), "group":int(stat[2]), "uid":int(uid)}


def descendants(pid):
    found = {}
    for thread in Path(f"/proc/{pid}/task").iterdir():
        try:
            children = (thread/"children").read_text().split()
        except FileNotFoundError:
            continue
        for child in map(int, children):
            if identity := leader(child):
                found[child] = identity
                found.update(descendants(child))
    return found


def qualify(binary, root, peer):
    uid, uid_count = delegated("uid")
    gid, _ = delegated("gid")
    assert uid != os.getuid() and gid != os.getgid() and uid_count >= 2
    layout = root / "layout"
    layout.mkdir(mode=0o711)
    layout.chmod(0o711)
    work, home, outside = [layout / name for name in ("work", "home", "outside")]
    for path in (work, home, outside):
        path.mkdir()
    work.chmod(0o755)
    outside.chmod(0o777)  # DAC alone would allow this disposable write.
    (home / "marker.txt").write_bytes(MARKER)
    metadata = outside/"metadata.txt"
    metadata.write_bytes(MARKER)
    metadata.chmod(0o644)
    original_mtime = metadata.stat().st_mtime_ns
    (work / "own-marker.txt").write_text("workspace readable\n")
    # Map the current user and one already-delegated ID. This setup is limited
    # to the fixture workspace and does not create host users or privileges.
    subprocess.run(["/usr/bin/unshare", "--map-users", f"0:{os.getuid()}:1", "--map-users", f"1000:{uid}:1",
                    "--map-groups", f"0:{os.getgid()}:1", "--map-groups", f"1000:{gid}:1",
                    "/usr/bin/python3", "-I", "-c",
                    'import os\nos.chown(".", 1000, 1000)\nos.chown("own-marker.txt", 1000, 1000)\nos.chown("../outside/metadata.txt", 1000, 1000)'],
                   cwd=work, env={"PATH":"/usr/bin:/bin"}, check=True, timeout=WAIT)
    cfg = root / "agent.toml"
    peer.argv = [str(Path(sys.executable).resolve()), "-I", "-c", PROBE]
    base = f'''
[agent]
id = "isolated-launch"
instructions = "Run exactly the fixture command."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
[grants]
workspace = {json.dumps(str(work))}
tools = ["run_command"]
[limits]
deadline_secs = 10
max_turns = 3
max_tool_calls = 1
[commands]
sandbox = "landlock"
allow = {json.dumps([peer.argv])}
[trusted_launch]
uid = {uid}
gid = {gid}
'''
    env = {"PATH":"/usr/bin:/bin", "HOME":str(root), "FIXTURE_UNPASSED_ENV":"fixture only"}

    def cli(label, settings, *args, code=0, chosen_home=home, launcher=(), pass_fds=(), stdin=subprocess.DEVNULL):
        cfg.write_text(settings)
        p = subprocess.run([*launcher, binary, "--config", cfg, "--home", chosen_home, *args], env=env,
                           stdin=stdin, capture_output=True, timeout=2 * WAIT, pass_fds=pass_fds)
        (root/f"{label}.out").write_bytes(p.stdout)
        (root/f"{label}.err").write_bytes(p.stderr)
        assert p.returncode == code, (label, p.returncode, p.stdout, p.stderr, peer.errors)
        return p

    # Check refusal before model dispatch or journal creation.
    other_home = layout/"loose-home"
    other_home.mkdir()
    other_home.chmod(0o755)
    for label, settings, command, chosen_home in (
        ("extra-tool", base.replace('["run_command"]', '["run_command", "write_file"]'), ("run", "refuse"), home),
        ("unconfined", base.replace('sandbox = "landlock"', 'sandbox = "none"'), ("run", "refuse"), home),
        ("forward-env", base.replace('[trusted_launch]', 'env_pass = ["HOME"]\n[trusted_launch]'), ("run", "refuse"), home),
        ("client-surface", base, ("acp",), home),
        ("a2a", base + '\n[a2a]\nenabled = true\ntoken_env = "FIXTURE_TOKEN"\n', ("run", "refuse"), home),
        ("mcp", base + f'\n[[mcp_servers]]\nname = "fixture"\ntransport = "http"\nurl = "http://127.0.0.1:{peer.server_port}/mcp"\n', ("run", "refuse"), home),
        ("loose-home", base, ("run", "refuse"), other_home),
        ("workspace-override", base, ("run", "--workspace", str(work), "refuse"), home),
        ("delegated-uid", base.replace(f'uid = {uid}', f'uid = {uid + uid_count}'), ("run", "refuse"), home),
    ):
        p = cli(label, settings, *command, code=2, chosen_home=chosen_home)
        assert b"trusted_launch" in p.stdout + p.stderr, label
        assert not peer.requests and not (home/"agents").exists(), label
    with (home/"marker.txt").open("rb") as inert:
        inherited_fd = fcntl.fcntl(inert, fcntl.F_DUPFD_CLOEXEC, 237)
        master, slave = pty.openpty()
        try:
            assert inherited_fd == 237
            # The launcher acquires an actual controlling terminal. The
            # isolated child must detach even in this invocation shape.
            p = cli("run", base, "run", "--approve-ask", "Run the fixture command.",
                    pass_fds=(inherited_fd,), stdin=slave, launcher=("/usr/bin/setsid", "--ctty", "--"))
        finally:
            for fd in (master, slave, inherited_fd):
                os.close(fd)
    final = json.loads(p.stdout.splitlines()[-1])
    assert final["status"] == "completed" and final["final_text"] == "Verified isolated command."
    artifact = work/"command-report.json"
    report = json.loads(artifact.read_bytes())
    assert artifact.stat().st_uid == uid and artifact.stat().st_gid == gid
    assert report["Uid"].split() == report["Gid"].split() == ["1000"] * 4
    for name in ("CapEff", "CapBnd", "CapPrm", "CapInh", "CapAmb"):
        assert int(report[name], 16) == 0
    assert report["Groups"] == "" and report["NoNewPrivs"] == "1"
    assert report["caller_environment_absent"] and report["caller_descriptor_closed"]
    assert list(map(int, report["uid_map"].split())) == [0, os.getuid(), 1, 1000, uid, 1]
    assert list(map(int, report["gid_map"].split())) == [0, os.getgid(), 1, 1000, gid, 1]
    assert report["ipc_namespace"] != os.readlink("/proc/self/ns/ipc") and report["tty_nr"] == 0
    assert report["denied"] == {"read_home":errno.EACCES, "write_home":errno.EACCES,
                                 "create_outside_workspace":errno.EACCES, "open_socket":errno.EPERM,
                                 "chmod_outside":errno.EPERM, "utime_outside":errno.EPERM,
                                 "xattr_outside":errno.EPERM, "device_ioctl":errno.EPERM}
    assert (home/"marker.txt").read_bytes() == MARKER and list(outside.iterdir()) == [metadata]
    assert not (home/"new.txt").exists()
    assert metadata.stat().st_uid == uid and metadata.stat().st_mtime_ns == original_mtime
    assert "user.fixture" not in os.listxattr(metadata) and metadata.stat().st_mode & 0o777 == 0o644
    journal, = (home/"agents/isolated-launch/sessions").glob("*.jsonl")
    assert journal.stat().st_uid == os.getuid()
    before = journal.read_bytes()
    shown = cli("show", base, "show", final["session_id"])
    assert json.loads(shown.stdout)["session_id"] == final["session_id"]
    assert journal.read_bytes() == before and len(peer.requests) == 2
    events = [json.loads(line) for line in before.splitlines()]
    assert f"trusted_launch:v1:{uid}:{gid}" in events[0]["tools"]

    write_json(root/"positive-requests.json", peer.requests)
    peer.requests.clear()
    peer.argv = [*peer.argv, "hold"]  # existing allow prefix stays pinned
    child_ready = work/"child-ready"
    with (root/"cancel.out").open("wb") as out, (root/"cancel.err").open("wb") as err:
        owner = subprocess.Popen([binary, "--config", cfg, "--home", home, "run", "--session", final["session_id"],
                                 "--approve-ask", "Cancel after command dispatch."], env=env,
                                 stdin=subprocess.DEVNULL, stdout=out, stderr=err)
        try:
            deadline = monotonic() + 5
            while not child_ready.exists():
                assert owner.poll() is None and monotonic() < deadline, ("child readiness", peer.errors)
                sleep(.01)
            members = descendants(owner.pid)
            assert sum(item["uid"] == uid for item in members.values()) >= 2, members
            assert len({item["group"] for item in members.values() if item["uid"] == uid}) >= 2, members
            owner.send_signal(signal.SIGINT)
            owner.wait(timeout=WAIT)
            assert owner.returncode != 0
            deadline = monotonic() + WAIT
            while any(leader(pid) == identity for pid, identity in members.items()):
                assert monotonic() < deadline, ("owned namespace cleanup", members)
                sleep(.01)
        finally:
            if owner.poll() is None:
                owner.send_signal(signal.SIGINT)
                try:
                    owner.wait(timeout=WAIT)
                except subprocess.TimeoutExpired:
                    owner.kill()
                    owner.wait(timeout=WAIT)
    stopped = json.loads((root/"cancel.out").read_bytes().splitlines()[-1])
    assert stopped["status"] == "cancelled" and len(peer.requests) == 1 and not peer.errors
    assert journal.read_bytes().startswith(before) and (home/"marker.txt").read_bytes() == MARKER
    write_json(root/"cleanup.json", members)
    write_json(root/"cancel-requests.json", peer.requests)

    # With no-new-privileges already set on the harness, the existing host
    # mapping helpers cannot acquire their file capabilities. A valid config
    # must report the failed launch and never execute argv as the launcher.
    peer.requests.clear()
    peer.expect_launch_failure = True
    refused = cli("unavailable-mapping", base, "run", "--approve-ask", "Try the isolated fixture.",
                  launcher=("/usr/bin/setpriv", "--no-new-privs", "--"))
    refused_events = [json.loads(line) for line in refused.stdout.splitlines()]
    tool_result, = [item for item in refused_events if item["type"] == "tool_result"]
    assert tool_result["status"] == "error"
    assert "\nfixture command entered\n" not in tool_result["output"]
    assert refused_events[-1]["final_text"] == "Launch failed closed."
    assert len(peer.requests) == 2 and not peer.errors
    return {"verified":True, "launcher_uid":os.getuid(), "tool_uid":uid,
            "kernel_report":report, "protected_marker_sha256":sha256(MARKER).hexdigest(),
            "binary_sha256":sha256(binary.read_bytes()).hexdigest(), "loopback_requests":5, "upstream_requests":0, "cancelled_owned_processes":len(members),
            "unavailable_mapping_refused":True}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    root = args.output.resolve()
    root.mkdir()
    with HTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.requests, peer.errors = [], []
        peer.expect_launch_failure = False
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval":0.05})
        thread.start()
        try:
            result = qualify(args.binary.resolve(strict=True), root, peer)
        finally:
            peer.shutdown()
            thread.join(timeout=WAIT)
            assert not thread.is_alive()
            (root/"requests.json").write_text(json.dumps(peer.requests, indent=2)+"\n")
            (root/"errors.json").write_text(json.dumps(peer.errors)+"\n")
    (root/"RESULT.json").write_text(json.dumps(result, indent=2)+"\n")
    print(json.dumps(result))


if __name__ == "__main__":
    main()
