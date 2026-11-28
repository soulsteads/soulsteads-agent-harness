"""Exercise lexical Rust module declaration lookup through the installed CLI."""

import argparse
from hashlib import sha256
import json
import os
from pathlib import Path

from rust_type_lookup import run_lookup

SOURCE = (
    "use crate::Target;",
    "// mod Target;",
    "/* outer /* nested */",
    "mod Target;",
    "*/",
    'const RAW: &str = r##"',
    "mod Target {}",
    '"##;',
    'const COOKED: &str = "',
    "mod Target;",
    '";',
    "#[tokens(",
    "    mod Target;",
    ")]",
    "mod TargetExtra;",
    "mod Targeté;",
    "mod Target::Nested;",
    "mod r# Target;",
    "mod Target",
    "{ }",
    '#[path = "../../outside.rs"] pub(crate) mod r#Target;',
    '#[cfg(test)] # /* gap */ [doc = r#"]"#] pub(in crate::api) mod Target {',
    "}",
    "#[cfg(unix)]",
    "mod Target;",
    '#[doc = "[brackets]"]',
    "pub mod Target {}",
    "fn Target() {}",
    "struct Target;",
    "const Target: u8 = 0;",
)
MODULE = {"rust_module": "Target", "path": "src", "max_hits": 4}
BOUNDARIES = (
    "/* leading comment spans",
    "*/ mod Target;",
    "mod Other; mod Target;",
    "mod Outer { #[cfg(test)] pub mod r#Target {} }",
    "mod Outer {} pub(crate) mod Target;",
    "mod Other; use crate::Target;",
    'const TEXT: &str = "; mod Target;";',
)
VISIBILITY = (
    "pub(in crate",
    ") mod Target;",
    "pub(",
    "    crate) mod r#Target {}",
    "use crate::r#mod as Target;",
    "r#mod Target;",
)
CASES = {
    "module": (MODULE, "ok", [21, 22, 25, 27], None, 6),
    "single-file": ({**MODULE, "path": "src/a.rs"}, "ok", [21, 22, 25, 27], None, 6),
    "boundaries": (MODULE, "ok", [2, 3, 4, 5], None, 6),
    "visibility": (MODULE, "ok", [2, 4], None, 4),
    "hit-limit": ({**MODULE, "max_hits": 1}, "ok", [21], "hit_limit", 3),
    "output-limit": (MODULE, "ok", [], "output_limit", 6),
    "missing-authority": (MODULE, "denied", None, "read_file", 1),
    "missing-search": (MODULE, "denied", None, "search_files", 1),
    "traversal": ({**MODULE, "path": "../outside.rs"}, "denied", None, "path traversal", 1),
    "exclusive": ({**MODULE, "rust_value": "Target"}, "error", None, "exactly one", 1),
    "raw-query": ({**MODULE, "rust_module": "r#Target"}, "error", None, "ASCII identifier", 1),
    "literal": ({"pattern": "// mod Target;", "path": "src"}, "ok", [2], None, 3),
    "function": ({"rust_function": "Target", "path": "src"}, "ok", [28], None, 3),
    "type": ({"rust_type": "Target", "path": "src"}, "ok", [29], None, 3),
    "value": ({"rust_value": "Target", "path": "src"}, "ok", [30], None, 3),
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
        cases = {case: CASES[case] for case in ("literal", "function", "type", "value")}
        cases["module"] = MODULE, "error", None, "unexpected read_batch argument", 1
    if args.case:
        cases = {args.case: cases[args.case]}
    sources = {"boundaries": BOUNDARIES, "visibility": VISIBILITY}
    results = {case: run_lookup(binary, root / case, case, spec,
                                sources.get(case, SOURCE), args.baseline)
               for case, spec in cases.items()}
    report = {"verified": True, "cases": results, "upstream_requests": 0,
              "loopback_requests": sum(case["provider_requests"] for case in results.values()),
              "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    (root / "RESULT.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report))


if __name__ == "__main__":
    main()
