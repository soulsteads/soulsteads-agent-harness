"""Exercise bounded lexical Rust value lookup on the installed CLI."""

import argparse
from hashlib import sha256
import json
import os
from pathlib import Path

from rust_type_lookup import run_lookup

SOURCE = (
    "// const Target: u8 = 0;",
    "/* outer /* inner */",
    "static mut Target: u8 = 0;",
    "*/",
    'const A: &str = r#"',
    "const Target: u8 = 0;",
    '"#;',
    'const B: &str = "',
    "static Target: u8 = 0;",
    '";',
    "const fn Target() {}",
    "struct Generic<",
    "    const Target: usize,",
    ">;",
    "type GenericAlias<",
    "    const Target: usize = { let n = 1; n }> = [u8; Target];",
    "const TargetExtra: u8 = 0;",
    "const Targeté: u8 = 0;",
    r'const Target: &str = "\x3b"',
    ";",
    "const r# Target: u8 = 0;",
    "const Target: u8 = 0 // ;",
    ";",
    "pub(in crate::a) const Target: ::core::option::Option<u8> = Some(1);",
    "trait Container {",
    "    const Target: fn() -> u8;",
    "}",
    "pub(crate) static mut r#Target: [u8; 2] = [0; 2];",
    'static Target: &str = r#";"#;',
    "const",
    "Target: u8 = 0;",
    "const Target::Wrong = 0;",
)
VALUE = {"rust_value": "Target", "path": "src", "max_hits": 4}
CASES = {
    "value": (VALUE, "ok", [24, 26, 28, 29], None, 6),
    "hit-limit": ({**VALUE, "max_hits": 1}, "ok", [24], "hit_limit", 3),
    "output-limit": (VALUE, "ok", [], "output_limit", 6),
    "missing-authority": (VALUE, "denied", None, "read_file", 1),
    "missing-search": (VALUE, "denied", None, "search_files", 1),
    "traversal": ({**VALUE, "path": "../outside.rs"}, "denied", None, "path traversal", 1),
    "exclusive": ({**VALUE, "rust_type": "Target"}, "error", None, "exactly one", 1),
    "raw-query": ({**VALUE, "rust_value": "r#Target"}, "error", None, "ASCII identifier", 1),
    "literal": ({"pattern": "// const Target:", "path": "src"}, "ok", [1], None, 3),
    "function": ({"rust_function": "Target", "path": "src"}, "ok", [11], None, 3),
    "type": ({"rust_type": "Generic", "path": "src"}, "ok", [12], None, 3),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--baseline", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    binary, root = args.binary.resolve(strict=True), args.output.resolve()
    root.mkdir(mode=0o700)
    cases = CASES
    if args.baseline:
        cases = {case: CASES[case] for case in ("literal", "function", "type")}
        cases["value"] = VALUE, "error", None, "unexpected read_batch argument", 1
    results = {case: run_lookup(binary, root / case, case, spec, SOURCE, args.baseline)
               for case, spec in cases.items()}
    report = {"verified": True, "cases": results, "upstream_requests": 0,
              "loopback_requests": sum(case["provider_requests"] for case in results.values()),
              "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    (root / "RESULT.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report))


if __name__ == "__main__":
    main()
