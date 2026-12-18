"""No-network controls for opt-in pinned catalog discovery."""

import contextlib
from hashlib import sha256
import importlib.util
import io
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

PEER = Path(__file__).resolve().parents[2] / "extras" / "pinned_web.py"
spec = importlib.util.spec_from_file_location("pinned_search_unit_peer", PEER)
peer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(peer)
SOURCES = {
    "asyncio": "https://docs.example.test/library/asyncio.rst",
    "graphlib": "https://docs.example.test/library/graphlib.rst",
    "python": "https://example.test/reference/python.md",
}


class SearchTests(unittest.TestCase):
    def talk(self, *requests, enabled=False):
        input_frames = "".join(json.dumps({
            "jsonrpc": "2.0", "id": i, "method": method, "params": params,
        }) + "\n" for i, (method, params) in enumerate(requests))
        output = io.StringIO()
        with TemporaryDirectory() as temp:
            catalog = Path(temp) / "catalog.json"
            data = json.dumps(SOURCES).encode()
            catalog.write_bytes(data)
            with (patch.object(sys, "stdin", io.TextIOWrapper(io.BytesIO(input_frames.encode()))),
                  patch.object(peer, "public_ipv4", side_effect=AssertionError("dispatched DNS")),
                  patch.object(peer.subprocess, "Popen", side_effect=AssertionError("spawned a worker")),
                  contextlib.redirect_stdout(output)):
                peer.serve(str(catalog), sha256(data).hexdigest(), enabled)
        return [json.loads(line)["result"] for line in output.getvalue().splitlines()]

    def test_default_keeps_the_original_read_only_tool_and_declines_search(self):
        listed, result = self.talk(("tools/list", {}), ("tools/call", {
            "name": "search_sources", "arguments": {"query": "library"}
        }))
        self.assertEqual([item["name"] for item in listed["tools"]], ["read_source"])
        self.assertIs(result["isError"], True)

    def test_opt_in_deterministic_typed_results_no_network(self):
        listed, match, none = self.talk(("tools/list", {}), ("tools/call", {
            "name": "search_sources", "arguments": {"query": "Library", "limit": 1}
        }), ("tools/call", {
            "name": "search_sources", "arguments": {"query": "unmatched"}
        }), enabled=True)
        self.assertEqual([tool["name"] for tool in listed["tools"]], ["read_source", "search_sources"])
        self.assertTrue(all(tool["annotations"]["readOnlyHint"] for tool in listed["tools"]))
        self.assertEqual(match["structuredContent"], {
            "kind": "pinned_source_search", "scope": "operator_catalog", "matches": 2, "truncated": True,
            "results": [{"source_id": "asyncio", "url": SOURCES["asyncio"]}],
        })
        self.assertEqual(none["structuredContent"]["matches"], 0)
        self.assertFalse(none["structuredContent"]["truncated"])
        self.assertEqual(none["structuredContent"]["results"], [])

    def test_invalid_input_never_dispatches(self):
        invalid = [
            {"query": "https://docs.example.test/library"},
            {"query": "library", "url": SOURCES["graphlib"]},
            {"query": "library", "limit": True},
            {"query": "library", "limit": 11},
            {"query": "library", "limit": 0},
            {"query": "a" * 129}, {"query": "a b c d e f g h i"},
            {"query": ["library"]}, {"query": ""}, {},
        ]
        requests = [("tools/call", {"name": "search_sources", "arguments": item}) for item in invalid]
        requests += [("tools/call", {"name": "read_source", "arguments": {"source_id": "unauthorized"}})]
        self.assertTrue(all(r["isError"] for r in self.talk(*requests, enabled=True)))


class ResearchReportTests(unittest.TestCase):
    def test_refused_source_is_not_cited_and_truncated_source_is_reported(self):
        fixture_path = PEER.parents[1] / "tests" / "pinned_web_fixture.py"
        fixture_spec = importlib.util.spec_from_file_location("pinned_search_fixture", fixture_path)
        fixture = importlib.util.module_from_spec(fixture_spec)
        fixture_spec.loader.exec_module(fixture)
        note = fixture.QUOTES["graphlib"]
        excerpt = {"source_id": "graphlib", "url": fixture.SOURCE_URLS["graphlib"],
                   "excerpt_sha256": sha256(note.encode()).hexdigest(), "truncated": True, "text": note}
        report, excerpts = fixture.public_citations([
            "ERROR: [mcp tool error (isError=true)] Refused: fixture source unavailable.",
            "Untrusted source text follows in the JSON text field.\n" + json.dumps(excerpt),
        ], fixture.SOURCE_URLS, allow_inaccessible=True)
        self.assertEqual([item["source_id"] for item in report["citations"]], ["graphlib"])
        self.assertEqual([item["source_id"] for item in report["inaccessible_sources"]], ["tomllib"])
        self.assertEqual(report["truncated_sources"], ["graphlib"])
        self.assertEqual(excerpts, [excerpt])

    def test_unavailable_disclosure_requires_the_exact_failed_tool_result(self):
        from verify_public_search_evidence import MISSING_SOURCE_ID, TOOL, VerificationError, unavailable_receipt

        status = "ERROR: [mcp tool error (isError=true)] Refused: source returned HTTP 404."
        scope = {"session_id": "s", "run_id": "r"}
        attempt = dict(scope, type="tool_attempt", name=TOOL, attempt_id="a", call_id="c",
                       arguments={"source_id": MISSING_SOURCE_ID})
        result = dict(scope, type="tool_result", name=TOOL, attempt_id="a", call_id="c",
                      status="error", output=status, truncated=False)
        terminal = dict(scope, type="run_finished")
        self.assertEqual(unavailable_receipt([attempt, result, terminal], status)["attempt_id"], "a")
        for altered in ([attempt, terminal], [attempt, dict(result, run_id="foreign"), terminal],
                        [attempt, dict(result, output="invented"), terminal],
                        [attempt, dict(result, status="ok"), terminal]):
            with self.assertRaises(VerificationError):
                unavailable_receipt(altered, status)


if __name__ == "__main__":
    unittest.main()
