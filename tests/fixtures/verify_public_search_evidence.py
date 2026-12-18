"""Verify the manual public research fixture against independent immutable Git bytes."""

import argparse
import json
from pathlib import Path
import sys

from verify_pinned_citations import VerificationError, parse_json, read_input, require, verify

CPYTHON_REF = "8183fa5e3f78ca6ab862de7fb8b14f3d929421e0"
# Derived from the committed CPython Git blobs, not from a harness transcript.
EXPECTED = {
    "tomllib": {
        "git_blob": "521a7a17fb3e8bc9984e0d875ba7a3c89de231d8",
        "excerpt_sha256": "22a430dea1dc64889a48b391c0384311e4b47430e131eeb216b2b829a4a44576",
        "excerpt_truncated": False,
    },
    "graphlib": {
        "git_blob": "a0b16576fad219c5260d8e46fc2d9448fe84cce1",
        "excerpt_sha256": "430377c5a118b575adbe016e31d1cea47da50ffd5cf5d4b675d9f2aff610570b",
        "excerpt_truncated": True,
    },
}


def qualify(events, catalog, packet, report, result):
    expected_catalog = {
        name: f"https://raw.githubusercontent.com/python/cpython/{CPYTHON_REF}/Doc/library/{name}.rst"
        for name in EXPECTED
    }
    require(catalog == expected_catalog, "research catalog is not exactly the independently pinned set")
    require(isinstance(result, dict) and result.get("passed") is True
            and result.get("case") == "public-search" and result.get("exit") == 0,
            "the installed public search fixture did not qualify")
    receipts = verify(events, catalog, packet)
    require(len(receipts) == len(EXPECTED)
            and {receipt["source_id"] for receipt in receipts} == EXPECTED.keys(),
            "expected one recorded, verified citation per pinned source")
    require(isinstance(report, dict) and report.get("citations") == packet["citations"]
            and report.get("inaccessible_sources") == []
            and report.get("truncated_sources") == ["graphlib"],
            "research report must disclose the truncated source and have no inaccessible source")
    for receipt in receipts:
        expected = EXPECTED[receipt["source_id"]]
        require(receipt["classification"] == "exact_quote"
                and receipt["excerpt_sha256"] == expected["excerpt_sha256"]
                and receipt["excerpt_truncated"] is expected["excerpt_truncated"],
                "verified citation does not match the independently pinned public excerpt")
        receipt["independent_git_blob"] = expected["git_blob"]
    return {"reference_commit": CPYTHON_REF, "citations": receipts}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("evidence", type=Path)
    args = parser.parse_args()
    directory = args.evidence
    try:
        events = [parse_json(line) for line in read_input(directory / "CLI.jsonl").split("\n") if line.strip()]
        catalog, packet, report, result = [parse_json(read_input(directory / name)) for name in
                                           ("sources.json", "CITATIONS.json", "RESEARCH.json", "RESULT.json")]
        evidence = qualify(events, catalog, packet, report, result)
    except (OSError, VerificationError, UnicodeError, RecursionError) as error:
        print(f"public research evidence did not qualify: {error}", file=sys.stderr)
        return 1
    print(json.dumps(evidence, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
