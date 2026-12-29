"""Exercise lexical Rust type lookup through the installed CLI and loopback."""

import argparse
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import subprocess
from threading import Thread

from scripted_provider import MODEL, ScriptedRequestHandler, response

SOURCE = (
    "// struct Target;",
    "/* outer",
    "/* nested */",
    "enum Target {}",
    "*/",
    'const TEXT: &str = r##"',
    "trait Target {}",
    '"##;',
    'const OTHER: &str = "',
    "type Target = u8;",
    '";',
    'const B: &[u8] = br#"',
    "struct Target(u8);",
    '"#;',
    'const C: &core::ffi::CStr = cr#"',
    "enum Target {}",
    '"#;',
    "struct TargetExtra;",
    "type Targeté = u8;",
    "use crate::Target;",
    "pub(in crate::a) struct Target;",
    "pub(crate) enum Target<T> { Value(T) }",
    "unsafe auto trait Target {}",
    "type r#Target<'a> = &'a str;",
    "pub fn Target() {}",
    "impl Target {}",
    "type Target::Wrong = u8;",
    "type Other: Copy;",
)
TYPE = {"rust_type": "Target", "path": "src", "max_hits": 4}
TOOLS = ["read_batch", "read_file", "search_files"]
CASES = {
    "literal": ({"pattern": "// struct Target;", "path": "src"}, "ok", [1], None, 3),
    "function": ({"rust_function": "Target", "path": "src"}, "ok", [25], None, 3),
    "type": (TYPE, "ok", [21, 22, 23, 24], None, 6),
    "hit-limit": ({**TYPE, "max_hits": 1}, "ok", [21], "hit_limit", 3),
    "output-limit": (TYPE, "ok", [], "output_limit", 6),
    "missing-authority": (TYPE, "denied", None, "read_file", 1),
    "traversal": ({**TYPE, "path": "../outside.rs"}, "denied", None, "path traversal", 1),
    "exclusive": ({**TYPE, "rust_function": "Target"}, "error", None, "exactly one", 1),
    "raw-query": ({**TYPE, "rust_type": "r#Target"}, "error", None, "ASCII identifier", 1),
    "trailing-comment": (TYPE, "ok", [1], None, 3),
    "raw-spacing": (TYPE, "ok", [2], None, 3),
    "raw-unicode-space": (TYPE, "ok", [9], None, 3),
    "shebang": (TYPE, "ok", [5], None, 3),
    "inner-attribute": (TYPE, "ok", [6], None, 3),
    "lifetime-before-string": (TYPE, "ok", [4], None, 3),
    "raw-name-before-string": (TYPE, "ok", [4], None, 3),
    "cooked-literal-suffix": (TYPE, "ok", [4], None, 3),
    "raw-literal-suffix": (TYPE, "ok", [4], None, 3),
    "char-literal-suffix": (TYPE, "ok", [4], None, 3),
}


class Peer(ScriptedRequestHandler):
    def do_POST(self):
        peer = self.server
        try:
            assert self.path == "/v1/chat/completions"
            assert self.headers["Authorization"] == "Bearer fixture-type-key"
            size = int(self.headers["Content-Length"])
            assert 0 < size < 65536
            body = json.loads(self.rfile.read(size))
            peer.requests.append(body)
            assert body["model"] == MODEL
            menu = {t["function"]["name"]: t["function"]["parameters"] for t in body["tools"]}
            assert set(menu) == set(peer.tools)
            if len(peer.requests) == 1:
                schema = menu["read_batch"]
                if peer.require_type_schema:
                    selectors = ("pattern", "rust_function", "rust_type",
                                 "rust_value", "rust_module", "rust_macro")
                    assert all(schema["properties"][key]["maxLength"] == 64 for key in selectors[1:])
                    assert schema["oneOf"] == [
                        *({"required": [key, "path"]} for key in selectors),
                        {"required": ["windows"]},
                    ]
                reply = {"tool_calls": [{"id": "lookup", "type": "function", "function":
                         {"name": "read_batch", "arguments": json.dumps(peer.args)}}]}
            else:
                assert len(peer.requests) == 2
                peer.seen, = [m["content"] for m in body["messages"]
                              if m.get("tool_call_id") == "lookup"]
                reply = {"content": "Lookup complete."}
            status, data = 200, response(reply)
        except Exception as error:
            peer.errors.append(repr(error))
            status, data = 500, {"error": "fixture request mismatch"}
        raw = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def run(binary, root, case, baseline):
    expected = CASES[case]
    if baseline and case == "type":
        expected = TYPE, "error", None, "unexpected read_batch argument", 1
    source = {
        "trailing-comment": ("struct Target /* continuation */", "{ field: u8 }"),
        "raw-spacing": ("struct r# Target;", "type r#Target = u8;"),
        "raw-unicode-space": (
            'const TEXT: &str = \u200er#"',
            '"',
            "struct Target;",
            '"#;',
            'const RAW: &str = \u0085r#"',
            '"',
            "enum Target {}",
            '"#;',
            "struct\u200fTarget;",
        ),
        "shebang": (
            '\ufeff#!/bin/sh "',
            'const TEXT: &str = "',
            "struct Target;",
            '";',
            "struct Target;",
        ),
        "inner-attribute": (
            '#! /* " /* nested comment */',
            "type Target = u8;",
            "*/",
            '[doc = "inner attribute"]',
            "",
            "type Target = u8;",
        ),
        "lifetime-before-string": (
            'const TEXT: &str = stringify!(\'r"escaped \\"',
            "struct Target;",
            '");',
            "struct Target;",
        ),
        "raw-name-before-string": (
            'const TEXT: &str = stringify!(r#r"escaped \\"',
            "struct Target;",
            '");',
            "struct Target;",
        ),
        **{
            case: (
                f'const TEXT: &str = stringify!({literal}r"escaped \\"',
                "struct Target;",
                '");',
                "struct Target;",
            )
            for case, literal in (
                ("cooked-literal-suffix", '"prefix"'),
                ("raw-literal-suffix", 'r#"prefix"#'),
                ("char-literal-suffix", "'x'"),
            )
        },
    }.get(case, SOURCE)
    return run_lookup(binary, root, case, expected, source, baseline)


def run_lookup(binary, root, case, expected, source, baseline):
    args, status, lines, reason, charges = expected
    root.mkdir()
    work = root / "workspace"
    src = work / "src"
    src.mkdir(parents=True)
    (src / "a.rs").write_text("\n".join(source) + "\n")
    (src / "copy.txt").write_text(
        "enum Target {}\nconst Target: u8 = 0;\nmod Target;\nmacro_rules! Target {}\n"
    )
    (root / "outside.rs").write_text(
        "struct Target { outside_marker: u8 }\nconst Target: u8 = 0; // outside_marker\n"
        "mod Target; // outside_marker\n"
        "macro_rules! Target {} // outside_marker\n"
    )
    (src / "foreign.rs").symlink_to(root / "outside.rs")
    cfg = root / "agent.toml"
    cap = 128 if case == "output-limit" else 4096
    with HTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.requests, peer.errors = [], []
        omitted = {"missing-authority": "read_file", "missing-search": "search_files"}.get(case)
        peer.tools = [tool for tool in TOOLS if tool != omitted]
        peer.args, peer.require_type_schema = args, not baseline
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            cfg.write_text(f"""
[agent]
id = "rust-type-lookup"
instructions = "Locate source in the fixture workspace."
[provider]
model = "{MODEL}"
base_url = "http://127.0.0.1:{peer.server_port}/v1"
api_key_env = "FIXTURE_TYPE_KEY"
[grants]
workspace = {json.dumps(str(work))}
tools = {json.dumps(peer.tools)}
[limits]
max_turns = 3
max_tool_calls = 8
deadline_secs = 6
tool_output_max_bytes = {cap}
""")
            proc = subprocess.run(
                [binary, "--config", cfg, "--home", root / "data", "run", "Locate Target."],
                env={"PATH": os.defpath, "HOME": str(root), "FIXTURE_TYPE_KEY": "fixture-type-key"},
                stdin=subprocess.DEVNULL, capture_output=True, timeout=8,
            )
        finally:
            peer.shutdown()
            thread.join(timeout=8)
            assert not thread.is_alive()
            (root / "requests.json").write_text(json.dumps(peer.requests, indent=2) + "\n")
            (root / "errors.json").write_text(json.dumps(peer.errors, indent=2) + "\n")
    (root / "CLI.jsonl").write_bytes(proc.stdout)
    (root / "CLI.stderr").write_bytes(proc.stderr)
    assert proc.returncode == 0 and not peer.errors, (case, proc.stdout, proc.stderr, peer.errors)
    events = [json.loads(line) for line in proc.stdout.splitlines()]
    result, = [e for e in events if e["type"] == "tool_result"]
    assert result["status"] == status, (case, status, result)
    assert events[-1]["status"] == "completed" and events[-1]["tool_calls"] == charges
    assert len(peer.requests) == 2 and result["output"] == peer.seen and not result["truncated"]
    attempts = [e for e in events if e["type"] == "tool_attempt"]
    assert "outside_marker" not in result["output"]
    if status == "ok":
        attempt, = attempts
        assert result["attempt_id"] == attempt["attempt_id"]
        data = json.loads(result["output"])
        assert len(result["output"].encode()) <= cap and data["stop"] == reason
        assert [r["hit_line"] for r in data["rows"]] == lines, (case, data)
        for row in data["rows"]:
            assert row["path"] == "src/a.rs" and row["status"] == "ok"
            assert f'{row["hit_line"]}: {source[row["hit_line"] - 1]}' in row["excerpt"].splitlines()
        assert data["output_limited"] is (case == "output-limit")
        assert data["omitted_windows"] == {"hit-limit": 1, "output-limit": 4}.get(case, 0)
    else:
        assert reason in result["output"] and not attempts
    return {"status": status, "hit_lines": lines, "stop_or_diagnostic": reason,
            "tool_charges": charges, "provider_requests": len(peer.requests)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--baseline", action="store_true", help="prove initial lack of the selector")
    parser.add_argument("--case", choices=CASES)
    args = parser.parse_args()
    binary, root = args.binary.resolve(strict=True), args.output.resolve()
    os.umask(0o077)
    root.mkdir(mode=0o700)
    cases = ("literal", "function", "type") if args.baseline else (
        (args.case,) if args.case else CASES
    )
    results = {case: run(binary, root / case, case, args.baseline) for case in cases}
    report = {"verified": True, "cases": results,
              "loopback_requests": sum(case["provider_requests"] for case in results.values()),
              "upstream_requests": 0, "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    (root / "RESULT.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report))


if __name__ == "__main__":
    main()
