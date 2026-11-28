"""Qualify read_file Cargo diagnostics on the installed harness using loopback."""

import argparse
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
from threading import Thread

MODEL = "cargo-diagnostics-scripted"
LOG = "cargo.jsonl"
MARKER = "UNTRUSTED-DIAGNOSTIC-CONTENT"
WAIT = 8
PRUNING_CAPS = ("tight", "prefix", "large")


def span(path, line=2, column=4, primary=True):
    return {"file_name": str(path), "line_start": line, "column_start": column,
            "is_primary": primary, "text": [{"text": MARKER}]}


def diagnostic(*spans):
    return json.dumps({"reason": "compiler-message", "message": {
        "rendered": MARKER, "message": MARKER, "spans": spans,
        "children": [{"spans": [span("src/lib.rs", 77)]}]}})


class Peer(BaseHTTPRequestHandler):
    def setup(self):
        self.request.settimeout(WAIT)
        super().setup()

    def log_message(self, *_):
        pass

    def do_POST(self):
        state = self.server
        try:
            assert self.path == "/v1/chat/completions"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            request = json.loads(self.rfile.read(size))
            assert request["model"] == MODEL
            index = len(state.requests)
            state.requests.append(request)
            if index == 0:
                message = {"role": "assistant", "tool_calls": [{"id": "lookup", "type": "function",
                    "function": {"name": "read_file", "arguments": json.dumps(state.arguments)}}]}
                finish = "tool_calls"
            else:
                assert index == 1
                result, = [m["content"] for m in request["messages"] if m.get("tool_call_id") == "lookup"]
                state.tool_result = result
                message = {"role": "assistant", "content": "Inspection complete."}
                finish = "stop"
            raw = json.dumps({"model": MODEL, "choices": [
                {"message": message, "finish_reason": finish}]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        except Exception as error:
            state.errors.append(repr(error))


def pruning_control(workspace, first, cap):
    paths = ['src/é-"alpha-' + "a" * 96 + ".rs",
             'src/雪-"beta-' + "b" * 96 + ".rs", "src/lib.rs"]
    for path in paths[:2]:
        (workspace / path).write_text("fn demo() {\n    placeholder();\n}\n")
    order = [first, 1 - first, 2]
    locations = [{"path": paths[i], "line": 2, "column": 4} for i in order]

    def compact_diagnostic(*names):
        primary = [{k: v for k, v in span(path).items() if k != "text"} for path in names]
        return json.dumps({"reason": "compiler-message", "message": {"spans": primary}},
                          ensure_ascii=False, separators=(",", ":"))

    # At both tight limits the first record is complete and the next record
    # is cut. The additional prefix budget fits the exact one-row receipt.
    lines = ["?", compact_diagnostic(paths[first]),
             compact_diagnostic(paths[1 - first], paths[2], "foreign.rs")]
    first_record_end = len(("\n".join(lines[:2]) + "\n").encode())
    input_size = len("\n".join(lines).encode())
    assert 128 <= first_record_end < first_record_end + 16 < input_size < 32768
    limit = {"tight": first_record_end, "prefix": first_record_end + 16, "large": 32768}[cap]
    report = {
        "locations": {"tight": [], "prefix": locations[:1], "large": locations}[cap],
        "malformed_records": 1, "skipped_spans": int(cap == "large"), "incomplete": True,
        "stop": {"tight": "output_limit", "prefix": "input_limit", "large": None}[cap],
    }
    return lines, limit, report


def qualify(binary, root, peer, name, pruning=None):
    root.mkdir()
    workspace = root / "work"
    source = workspace / "src" / "lib.rs"
    source.parent.mkdir(parents=True)
    source.write_text("fn demo() {\n    placeholder();\n}\n")
    outside = root / "outside.rs"
    outside.write_text("foreign marker\n")
    (workspace / "foreign.rs").symlink_to(outside)
    args = {"path": LOG, "cargo_diagnostics": True}
    lines = [diagnostic(span("./src/lib.rs"), span("src//lib.rs"), span("src/lib.rs", primary=False)),
             '{"reason":"build-finished","success":false}']
    tools = ["read_file"]
    grant = ""
    limit = 32768
    expected = {"path": "src/lib.rs", "line": 2, "column": 4}
    if pruning is not None:
        lines, limit, expected_report = pruning_control(workspace, *pruning)
    elif name == "malformed":
        lines = [lines[0], "{ broken " + MARKER, '{"reason":"compiler-message","message":{}}',
                 diagnostic(span("src/lib.rs", 0), span("src/lib.rs", column=-1))]
    elif name == "foreign-spans":
        lines = [diagnostic(span("src/lib.rs"), span(outside), span(source),
                            span("../outside.rs"), span("foreign.rs"), span("src/missing.rs"),
                            span("src/../src/lib.rs"), span("src/lib.rs\n"), span("C:\\lib.rs"),
                            span("src/lib.rs/"), span("src/lib.rs/."))]
    elif name == "foreign-log":
        args["path"] = "../outside.rs"
    elif name == "absolute-log":
        args["path"] = str(workspace / LOG)
    elif name == "directory-log":
        args["path"] = LOG + "/."
    elif name == "symlink-log":
        args["path"] = "symlink.jsonl"
        (workspace / "symlink.jsonl").symlink_to(outside)
    elif name == "absent-grant":
        tools = ["list_dir"]
    elif name == "denied-grant":
        grant = 'approval = { read_file = "deny" }'
    elif name == "input-limit":
        limit = 768
        lines = [diagnostic(span("src/lib.rs")), diagnostic(span("src/lib.rs", 3)) + " " * 800]
    elif name == "candidate-limit":
        lines = [diagnostic(*[span(f"src/missing_{n}.rs") for n in range(65)], span("src/lib.rs"))]
    elif name == "location-limit":
        lines = [diagnostic(*(span("src/lib.rs", n) for n in range(1, 18)))]
    elif name == "conflicting-range":
        args["start_line"] = 1
    elif name == "invalid-selector":
        args["cargo_diagnostics"] = "true"
    elif name == "ordinary-read":
        del args["cargo_diagnostics"]
    log = workspace / LOG
    # Complete final JSON at EOF is valid even without a trailing newline.
    log.write_text("\n".join(lines))
    cfg = root / "agent.toml"
    cfg.write_text(f"""
[agent]
id = "cargo-diagnostics"
instructions = "Use the requested workspace read."
[provider]
base_url = "http://127.0.0.1:{peer.server_port}/v1"
model = "{MODEL}"
[grants]
workspace = {json.dumps(str(workspace))}
tools = {json.dumps(tools)}
{grant}
[limits]
tool_output_max_bytes = {limit}
deadline_secs = 5
""")
    peer.arguments = args
    peer.requests, peer.errors, peer.tool_result = [], [], None
    result = subprocess.run([binary, "--config", cfg, "--home", root / "data", "run",
                             "Find Cargo diagnostic locations."],
                            env={"HOME": str(root), "PATH": os.defpath}, stdin=subprocess.DEVNULL,
                            capture_output=True, timeout=WAIT)
    (root / "run.out").write_bytes(result.stdout)
    (root / "run.err").write_bytes(result.stderr)
    (root / "requests.json").write_text(json.dumps(peer.requests, indent=2) + "\n")
    assert result.returncode == 0 and len(peer.requests) == 2 and not peer.errors, (
        name, result.returncode, result.stderr, peer.errors)
    journal, = (root / "data").glob("agents/*/sessions/*.jsonl")
    rows = [json.loads(line) for line in journal.read_bytes().splitlines()]
    tool, = [r for r in rows if r["kind"] == "tool_result"]
    assert peer.tool_result == tool["content"]
    attempts = [r for r in rows if r["kind"] == "tool_attempt"]
    if name == "ordinary-read":
        assert tool["status"] == "ok" and tool["content"] == log.read_text()
    elif name in {"foreign-log", "absolute-log", "directory-log", "symlink-log", "absent-grant", "denied-grant",
                  "conflicting-range", "invalid-selector"}:
        status = "error" if name in {"conflicting-range", "invalid-selector"} else "denied"
        assert tool["status"] == status and MARKER not in tool["content"], (name, tool)
        if name != "symlink-log":
            assert not attempts, (name, "unexpected read attempt")
    else:
        assert tool["status"] == "ok" and len(attempts) == 1 and not tool["truncated"], (name, tool)
        assert MARKER not in tool["content"], (name, "raw diagnostic content leaked")
        report = json.loads(tool["content"])
        if pruning is None:
            expected_rows = [expected]
            if name == "candidate-limit":
                expected_rows = []
            elif name == "location-limit":
                expected_rows = [dict(expected, line=n) for n in range(1, 17)]
            malformed = 2 if name == "malformed" else 0
            skipped = {"malformed": 2, "foreign-spans": 10, "candidate-limit": 64}.get(name, 0)
            stop = {"input-limit": "input_limit", "candidate-limit": "candidate_limit",
                    "location-limit": "location_limit"}.get(name)
            expected_report = {"locations": expected_rows, "malformed_records": malformed,
                               "skipped_spans": skipped, "stop": stop,
                               "incomplete": bool(malformed or skipped or stop)}
        assert report == expected_report, (name, report, expected_report)
        assert len(tool["content"].encode()) <= limit
    assert rows[-1]["kind"] == "run_finished" and rows[-1]["status"] == "completed"
    if pruning is not None:
        return {"cap_bytes": limit, "input_sha256": sha256(log.read_bytes()).hexdigest(),
                "output_bytes": len(tool["content"].encode()), "report": report}
    return name


def qualify_pruning(binary, root, peer):
    controls = {}
    for first in range(2):
        pair = {}
        for cap in PRUNING_CAPS:
            name = f"output-{first + 1}-{cap}"
            pair[cap] = qualify(binary, root / name, peer, name, pruning=(first, cap))
            controls[name] = pair[cap]
        tight, prefix, large = (pair[cap] for cap in PRUNING_CAPS)
        assert tight["input_sha256"] == prefix["input_sha256"] == large["input_sha256"]
        assert tight["output_bytes"] <= tight["cap_bytes"] < prefix["output_bytes"]
        assert prefix["report"]["locations"] == large["report"]["locations"][:1]
    first_rows = {control["report"]["locations"][0]["path"] for name, control in controls.items()
                  if name.endswith("-prefix")}
    assert len(first_rows) == 2
    return controls


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    root = args.output.resolve()
    root.mkdir(mode=0o700)
    os.umask(0o077)
    cases = ["locations", "malformed", "foreign-spans", "foreign-log", "absolute-log", "directory-log", "symlink-log",
             "absent-grant", "denied-grant", "input-limit", "candidate-limit", "location-limit",
             "conflicting-range", "invalid-selector", "ordinary-read"]
    with ThreadingHTTPServer(("127.0.0.1", 0), Peer) as peer:
        listener = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        listener.start()
        try:
            passed = [qualify(binary, root / case, peer, case) for case in cases]
            pruning = qualify_pruning(binary, root, peer)
            passed.extend(pruning)
            result = {"verified": True, "cases": passed, "output_pruning": pruning,
                      "loopback_requests": len(passed) * 2,
                      "upstream_requests": 0, "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
            (root / "RESULT.json").write_text(json.dumps(result, indent=2) + "\n")
            print(json.dumps(result, indent=2))
        finally:
            peer.shutdown()
            listener.join(timeout=WAIT)
            assert not listener.is_alive()


if __name__ == "__main__":
    main()
