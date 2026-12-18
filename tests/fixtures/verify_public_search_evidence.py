"""Verify the manual public research fixture against independent immutable Git bytes."""

import argparse
import json
from pathlib import Path
import sys

from verify_pinned_citations import TOOL, VerificationError, parse_json, read_input, require, verify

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


MISSING_SOURCE_ID = "qualification-missing"
MISSING_SOURCE_URL = f"https://raw.githubusercontent.com/python/cpython/{CPYTHON_REF}/Doc/library/soulsteads-qualification-missing.rst"


def unavailable_receipt(events, reason):
    terminal = events[-1]
    context = (terminal["session_id"], terminal["run_id"])
    relevant = [row for row in events[:-1]
                if (row.get("session_id"), row.get("run_id")) == context
                and row.get("check_id") is None and row.get("name") == TOOL]
    attempts = [row for row in relevant if row.get("type") == "tool_attempt"
                and row.get("arguments") == {"source_id": MISSING_SOURCE_ID}]
    require(len(attempts) == 1, "expected one journaled read of the unavailable source")
    attempt = attempts[0]
    results = [row for row in relevant if row.get("type") == "tool_result"
               and row.get("attempt_id") == attempt["attempt_id"]
               and row.get("call_id") == attempt["call_id"]]
    require(len(results) == 1 and results[0].get("status") == "error"
            and results[0].get("truncated") is False and results[0].get("output") == reason,
            "unavailable report does not match the journaled failed read")
    return {"source_id": MISSING_SOURCE_ID, "url": MISSING_SOURCE_URL,
            "attempt_id": attempt["attempt_id"], "http_status": 404}


def qualify(events, catalog, packet, report, result):
    expected_catalog = {
        name: f"https://raw.githubusercontent.com/python/cpython/{CPYTHON_REF}/Doc/library/{name}.rst"
        for name in EXPECTED
    }
    expected_catalog[MISSING_SOURCE_ID] = MISSING_SOURCE_URL
    require(catalog == expected_catalog, "research catalog is not exactly the independently pinned set")
    require(isinstance(result, dict) and result.get("passed") is True
            and result.get("case") == "public-search" and result.get("exit") == 0,
            "the installed public search fixture did not qualify")
    receipts = verify(events, catalog, packet)
    require(len(receipts) == len(EXPECTED)
            and {receipt["source_id"] for receipt in receipts} == EXPECTED.keys(),
            "expected one recorded, verified citation per pinned source")
    require(isinstance(report, dict) and report.get("citations") == packet["citations"]
            and report.get("truncated_sources") == ["graphlib"],
            "research report must disclose the truncated source")
    unavailable = report.get("inaccessible_sources")
    require(isinstance(unavailable, list) and len(unavailable) == 1
            and isinstance(unavailable[0], dict) and unavailable[0].get("source_id") == MISSING_SOURCE_ID
            and unavailable[0].get("url") == MISSING_SOURCE_URL
            and isinstance(unavailable[0].get("reason"), str)
            and "source returned HTTP 404" in unavailable[0]["reason"],
            "research report must disclose the fixed unavailable source without fabricating a citation")
    for receipt in receipts:
        expected = EXPECTED[receipt["source_id"]]
        require(receipt["classification"] == "exact_quote"
                and receipt["excerpt_sha256"] == expected["excerpt_sha256"]
                and receipt["excerpt_truncated"] is expected["excerpt_truncated"],
                "verified citation does not match the independently pinned public excerpt")
        receipt["independent_git_blob"] = expected["git_blob"]
    return {"reference_commit": CPYTHON_REF, "citations": receipts,
            "unavailable": unavailable_receipt(events, unavailable[0]["reason"])}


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
