"""Qualify read-only ACP inventory pagination through the installed stdio CLI."""

import argparse
from contextlib import contextmanager
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
from threading import Thread

from acp_approval_recovery import Client

PAGE = 50
WAIT = 5


def save(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def seed(home, agent, session, workspace, *, recorded_agent=None):
    path = home / "agents" / agent / "sessions" / f"{session}.jsonl"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({
        "kind": "session_started", "ts_ms": 1, "session_id": session,
        "agent_id": recorded_agent or agent, "provider": "openai-compat",
        "model": "fixture-only", "instructions": [], "workspace": str(workspace), "tools": [],
    }) + "\n")
    return path


def snapshot(paths):
    return {
        str(p): ["symlink", os.readlink(p)] if p.is_symlink()
        else ["file", sha256(p.read_bytes()).hexdigest()] if p.is_file()
        else ["directory"]
        for root in paths for p in (root, *root.rglob("*"))
    }


class NoModel(BaseHTTPRequestHandler):
    def do_POST(self):
        self.server.calls.append(self.path)
        self.send_error(500, "inventory must not call a provider")

    def log_message(self, *_args):
        pass


def run(binary, root, port, transcript, receipt):
    home, other_home, ws = (root / n for n in ("home", "foreign-home", "workspace"))
    sub = ws / "other"
    sub.mkdir(parents=True)
    alias = root / "cwd-alias"
    alias.symlink_to(ws, target_is_directory=True)
    home_alias = root / "home-alias"
    home_alias.symlink_to(home, target_is_directory=True)
    # Both foreign scopes contain the anchor ID, so absence alone cannot
    # explain a cross-scope refusal. Create names in reverse order.
    names = [f"inventory-{2 * i:04}" for i in range(2 * PAGE + 1)]
    for sid in reversed(names):
        seed(home, "inventory", sid, ws)
    for target, agent in [(home, "other-agent"), (other_home, "inventory")]:
        seed(target, agent, names[PAGE - 1], ws)
        seed(target, agent, names[PAGE], ws)
    sub_id = "inventory-0099"
    seed(home, "inventory", sub_id, sub)
    seed(home, "inventory", "inventory-0097", ws, recorded_agent="other-agent")
    seed(home, "inventory", "inventory-0101", root)
    seed(home, "inventory", "inventory-0103", ws).write_bytes(b"incomplete journal")
    before = snapshot((home, other_home, ws))

    env = {"PATH": os.defpath, "HOME": str(root)}
    cfgs = {}
    for agent in ("inventory", "other-agent"):
        cfg = root / f"{agent}.toml"
        cfg.write_text(f"""
[agent]
id = "{agent}"
instructions = "Fixture inventory."
[provider]
base_url = "http://127.0.0.1:{port}/v1"
model = "fixture-only"
[grants]
workspace = {json.dumps(str(ws))}
""")
        cfgs[agent] = cfg

    def call(client, label, method, params):
        rpc_id = len(transcript) + 1
        frames = client.exchange(label, method, params, lambda frame: frame.get("id") == rpc_id,
                                 rpc_id, timeout=WAIT)
        assert len(frames) == 1 and frames[0]["jsonrpc"] == "2.0", (label, frames)
        return frames[0]

    @contextmanager
    def process(label, *, agent="inventory", data_home=home):
        client = Client(label, [binary, "--config", cfgs[agent], "--home", data_home],
                        root / f"{label}.stderr", transcript, env=env)
        try:
            init = call(client, "initialize", "initialize", {"protocolVersion": 1})
            assert init["result"]["agentCapabilities"]["sessionCapabilities"]["list"] == {}
            yield client
            receipt["shutdown"][label] = client.close(timeout=WAIT)
        finally:
            receipt["cleanup"][label] = client.cleanup()

    def listing(client, label, **params):
        return call(client, label, "session/list", params)

    def page(frame, expected, cwd=ws):
        result = frame["result"]
        wanted = [{"sessionId": sid, "cwd": str(cwd)} for sid in expected]
        assert result["sessions"] == wanted, (
            f"expected {len(wanted)} ordered rows; got {len(result['sessions'])}", result["sessions"][:2]
        )
        return result

    def refused(client, label, **params):
        reply = listing(client, label, **params)
        assert reply["error"]["code"] == -32602 and "result" not in reply, (label, reply)
        receipt["refusals"].append(label)

    def next_cursor(result):
        cursor = result["nextCursor"]
        assert isinstance(cursor, str) and 0 < len(cursor) <= 128
        assert all(sid not in cursor for sid in names) and str(home) not in cursor
        return cursor

    with process("first") as client:
        first = page(listing(client, "first page", cwd=str(ws)), names[:PAGE])
        cursor = next_cursor(first)
        assert listing(client, "repeat page", cwd=str(ws), cursor=None)["result"] == first
        assert page(listing(client, "small inventory", cwd=str(sub)), [sub_id], sub) == {
            "sessions": [{"sessionId": sub_id, "cwd": str(sub)}]
        }
        unfiltered = next_cursor(page(listing(client, "unfiltered page"), names[:PAGE]))
        assert unfiltered != cursor

    with process("fresh", data_home=home_alias) as client:
        second = page(listing(client, "canonical alias continuation", cwd=str(alias), cursor=cursor),
                      names[PAGE:2 * PAGE])
        third = page(listing(client, "final page", cwd=str(ws), cursor=next_cursor(second)),
                     names[2 * PAGE:])
        assert "nextCursor" not in third
        resumed = listing(client, "unfiltered continuation", cursor=unfiltered)["result"]
        assert [entry["sessionId"] for entry in resumed["sessions"]] == [sub_id, *names[PAGE:-2]]
        for label, bad in [
            ("empty", ""), ("oversize", "x" * 4096), ("invalid characters", "!" * len(cursor)),
            ("altered", ("a" if cursor[0] != "a" else "b") + cursor[1:]), ("wrong type", 1),
        ]:
            refused(client, label, cwd=str(ws), cursor=bad)
        refused(client, "other cwd", cwd=str(sub), cursor=cursor)
        refused(client, "omitted cwd", cursor=cursor)
        refused(client, "added cwd", cwd=str(ws), cursor=unfiltered)
        refused(client, "forbidden cwd", cwd=str(root), cursor=cursor)

    for label, options in [("other-home", {"data_home": other_home}),
                           ("other-agent", {"agent": "other-agent"})]:
        with process(label, **options) as client:
            assert "nextCursor" not in page(listing(client, "foreign scope control", cwd=str(ws)),
                                             names[PAGE - 1:PAGE + 1])
            refused(client, label, cwd=str(ws), cursor=cursor)

    assert snapshot((home, other_home, ws)) == before, "listing changed fixture state"
    # Change only fixture-owned state before a new process continues the old page.
    anchor_path = home / "agents" / "inventory" / "sessions" / f"{names[PAGE - 1]}.jsonl"
    anchor_path.unlink()
    seed(home, "inventory", "inventory-0001", ws)
    changed = snapshot((home, other_home, ws))
    with process("after-inventory-change") as client:
        continued = page(listing(client, "removed anchor", cwd=str(ws), cursor=cursor),
                         names[PAGE:2 * PAGE])
        assert next_cursor(continued) == next_cursor(second)
    assert snapshot((home, other_home, ws)) == changed, "continuation changed fixture state"
    receipt.update(page_lengths=[len(p["sessions"]) for p in (first, second, third)],
                   cursor_bytes=len(cursor.encode()), state_unchanged=True, removed_anchor_resumed=True)


def qualify(binary, root):
    root.mkdir(mode=0o700)
    transcript = []
    receipt = {"passed": False, "binary_sha256": sha256(binary.read_bytes()).hexdigest(),
               "refusals": [], "shutdown": {}, "cleanup": {}}
    with HTTPServer(("127.0.0.1", 0), NoModel) as peer:
        peer.calls = []
        listener = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        listener.start()
        try:
            run(binary, root, peer.server_port, transcript, receipt)
            assert not peer.calls, peer.calls
            receipt["passed"] = True
        finally:
            peer.shutdown()
            listener.join(timeout=WAIT)
            assert not listener.is_alive()
            receipt["loopback_requests"] = len(peer.calls)
            save(root / "ACP.json", transcript)
            save(root / "RESULT.json", receipt)
    print(json.dumps(receipt))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("binary", type=Path)
    cli.add_argument("output", type=Path)
    args = cli.parse_args()
    qualify(args.binary.resolve(strict=True), args.output.resolve())
