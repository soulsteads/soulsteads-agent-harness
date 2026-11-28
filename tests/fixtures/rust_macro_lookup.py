"""Exercise lexical macro_rules lookup through the installed CLI."""

import argparse
from hashlib import sha256
import json
import os
from pathlib import Path

from rust_type_lookup import run_lookup

SOURCE = (
    "// macro_rules! Target { () => {} }",
    "/* outer /* nested */",
    "macro_rules! Target { () => {} }",
    "*/",
    'const RAW: &str = br##"',
    "macro_rules! Target [ () => {} ];",
    '"##;',
    'const COOKED: &str = "',
    "macro_rules! Target { () => {} }",
    '";',
    "#[tokens(",
    "    macro_rules! Target { () => {} }",
    ")]",
    "Target! {}",
    "macro_rules! { Target }",
    "r#macro_rules! Target {}",
    "crate::macro_rules! Target {}",
    "crate:: /* qualified across lines */",
    "macro_rules! Target {}",
    "pub use crate::Target;",
    "pub macro Target() {}",
    "macro_rules! TargetExtra {}",
    "macro_rules! Targeté {}",
    "macro_rules! r# Target {}",
    "macro_rules! Target",
    "{}",
    "#[macro_export] macro_rules! r#Target { () => {} }",
    "macro_rules /* outer /* inner */ */ ! /* gap */ Target /* last */ ( () => {} );",
    "mod nested { macro_rules! Target [ () => {} ]; }",
    "/* comment spans",
    "*/ macro_rules! Target { () => {} }",
    "fn Target() {}",
    "struct Target;",
    "const Target: u8 = 0;",
    "mod Target;",
)
MACRO = {"rust_macro": "Target", "path": "src", "max_hits": 4}
TOKEN_CONTEXT = (
    "outer!(. macro_rules! Target {});",
    "outer!($ macro_rules! Target {});",
    "outer!(crate::macro_rules! Target {});",
    "outer!(crate:: /* qualifier */",
    "macro_rules! Target {});",
)
CASES = {
    "macro": (MACRO, "ok", [27, 28, 29, 31], None, 6),
    "single-file": ({**MACRO, "path": "src/a.rs"}, "ok", [27, 28, 29, 31], None, 6),
    "token-context": (MACRO, "ok", [1, 2], None, 4),
    "hit-limit": ({**MACRO, "max_hits": 1}, "ok", [27], "hit_limit", 3),
    "output-limit": (MACRO, "ok", [], "output_limit", 6),
    "missing-authority": (MACRO, "denied", None, "read_file", 1),
    "missing-search": (MACRO, "denied", None, "search_files", 1),
    "traversal": ({**MACRO, "path": "../outside.rs"}, "denied", None, "path traversal", 1),
    "exclusive": ({**MACRO, "rust_module": "Target"}, "error", None, "exactly one", 1),
    "raw-query": ({**MACRO, "rust_macro": "r#Target"}, "error", None, "ASCII identifier", 1),
    "literal": ({"pattern": "// macro_rules! Target", "path": "src"}, "ok", [1], None, 3),
    "function": ({"rust_function": "Target", "path": "src"}, "ok", [32], None, 3),
    "type": ({"rust_type": "Target", "path": "src"}, "ok", [33], None, 3),
    "value": ({"rust_value": "Target", "path": "src"}, "ok", [34], None, 3),
    "module": ({"rust_module": "Target", "path": "src"}, "ok", [35], None, 3),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--baseline", action="store_true")
    parser.add_argument("--case", choices=CASES)
    args = parser.parse_args()
    os.umask(0o077)
    binary, root = args.binary.resolve(strict=True), args.output.resolve()
    root.mkdir(mode=0o700)
    cases = CASES
    if args.baseline:
        cases = {case: CASES[case] for case in ("literal", "function", "type", "value", "module")}
        cases["macro"] = MACRO, "error", None, "unexpected read_batch argument", 1
    if args.case:
        cases = {args.case: cases[args.case]}
    results = {case: run_lookup(binary, root / case, case, spec,
                                TOKEN_CONTEXT if case == "token-context" else SOURCE, args.baseline)
               for case, spec in cases.items()}
    report = {"verified": True, "cases": results, "upstream_requests": 0,
              "loopback_requests": sum(case["provider_requests"] for case in results.values()),
              "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    (root / "RESULT.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report))


if __name__ == "__main__":
    main()
