import copy
from hashlib import sha256
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import verify_pinned_citations as citations


class CitationTests(unittest.TestCase):
    def setUp(self):
        self.text = "Provides functionality to topologically sort a graph of :term:`hashable` nodes.\n"
        self.url = "https://docs.example.test/graphlib.rst"
        self.catalog = {"graphlib": self.url}
        self.source = {"source_id": "graphlib", "url": self.url,
                       "excerpt_sha256": sha256(self.text.encode()).hexdigest()}
        self.payload = {**self.source, "text": self.text, "truncated": True}
        self.events = [
            self.event(1, "tool_attempt", arguments={"source_id": "graphlib"}),
            self.event(2, "tool_result", status="ok", truncated=False,
                       output=citations.PREAMBLE + json.dumps(self.payload)),
            {"seq": 3, "type": "run_finished", "status": "completed", "session_id": "session", "run_id": "run"},
        ]

    def event(self, seq, kind, **fields):
        return {"seq": seq, "type": kind, "name": "mcp__docs__read_source",
                "session_id": "session", "run_id": "run", "attempt_id": "attempt",
                "call_id": "call", **fields}

    def verify(self, **fields):
        return citations.verify(self.events, self.catalog, {"citations": [{**self.source, **fields}]})[0]

    def test_exact_literal_quote_from_bounded_excerpt(self):
        result = self.verify(quote=self.text.rstrip("\n"))
        self.assertEqual(result["classification"], "exact_quote")
        self.assertEqual(result["attempt_id"], "attempt")
        self.assertEqual(result["excerpt_sha256"], self.source["excerpt_sha256"])

    def test_fabricated_altered_or_empty_quote_is_refused(self):
        for text in (self.text.replace(":term:`hashable`", "hashable").strip(),
                     self.text.replace(" to ", "  to "), "Graphlib sorts by relevance.", "", " "):
            with self.subTest(text=text), self.assertRaises(citations.VerificationError):
                self.verify(quote=text)

    def test_paraphrase_has_label_and_exact_support_only(self):
        result = self.verify(paraphrase="Graphlib can topologically sort hashable nodes.",
                             support="topologically sort a graph of :term:`hashable` nodes")
        self.assertEqual(result["classification"], "paraphrase_bound")
        self.assertEqual(result["semantic_support"], "not_assessed")
        for fields in ({"paraphrase": "Restated"},
                       {"paraphrase": "Restated", "support": "not in source"},
                       {"quote": "hashable", "paraphrase": "Restated", "support": "hashable"},
                       {"quote": "hashable", "support": "hashable"}):
            with self.subTest(fields=fields), self.assertRaises(citations.VerificationError):
                self.verify(**fields)

    def test_cross_wired_identity_is_refused(self):
        for fields in ({"source_id": "other"}, {"url": "https://docs.example.test/other"},
                       {"excerpt_sha256": "a" * 64}):
            with self.subTest(fields=fields), self.assertRaises(citations.VerificationError):
                self.verify(quote="hashable", **fields)
        self.catalog["graphlib"] += "?other"
        with self.assertRaises(citations.VerificationError):
            self.verify(quote="hashable")

    def test_only_matching_successful_worker_result_in_same_run_counts(self):
        good = copy.deepcopy(self.events)
        for edits in (
            {"status": "error"}, {"truncated": True}, {"call_id": "other"}, {"attempt_id": "other"},
            {"run_id": "other"}, {"session_id": "other"}, {"seq": 0}, {"check_id": "checker"},
            {"name": "read_file"}, {"output": citations.PREAMBLE + json.dumps({**self.payload, "text": "hashable"})},
        ):
            with self.subTest(edits=edits), self.assertRaises(citations.VerificationError):
                self.events = copy.deepcopy(good)
                self.events[1].update(edits)
                self.verify(quote="hashable")
        self.events = good[1:]
        with self.assertRaises(citations.VerificationError):
            self.verify(quote="hashable")

    def test_attempt_arguments_and_result_uniqueness_are_checked(self):
        good = copy.deepcopy(self.events)
        self.events[0]["arguments"] = {"source_id": "other"}
        with self.assertRaises(citations.VerificationError):
            self.verify(quote="hashable")
        self.events = [*good[:2], {**good[1], "seq": 3}, {**good[-1], "seq": 4}]
        with self.assertRaises(citations.VerificationError):
            self.verify(quote="hashable")

    def test_incomplete_run_and_duplicate_keys_are_refused(self):
        self.events[-1]["status"] = "cancelled"
        with self.assertRaises(citations.VerificationError):
            self.verify(quote="hashable")
        with self.assertRaises(citations.VerificationError):
            citations.parse_json('{"quote":"old","quote":"new"}')

    def test_cli_accepts_packet_and_refuses_changed_quote(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            events, catalog, packet = (path / name for name in ("events.jsonl", "sources.json", "citations.json"))
            events.write_text("".join(json.dumps(e) + "\n" for e in self.events))
            catalog.write_text(json.dumps(self.catalog))
            cmd = [sys.executable, str(Path(citations.__file__)), str(events), str(catalog), str(packet)]
            for quote, status in (("hashable", 0), ("not present", 1)):
                packet.write_text(json.dumps({"citations": [{**self.source, "quote": quote}]}))
                result = subprocess.run(cmd, capture_output=True, timeout=4)
                self.assertEqual(result.returncode, status, result.stderr)
                if status:
                    self.assertIn(b"exact quote not found", result.stderr)
                else:
                    self.assertEqual(json.loads(result.stdout)["citations"][0]["classification"], "exact_quote")
            packet.write_text(json.dumps({"citations": [{**self.source, "quote": "hashable"}]}))
            self.events[1]["type"] = []
            events.write_text("".join(json.dumps(e) + "\n" for e in self.events))
            result = subprocess.run(cmd, capture_output=True, timeout=4)
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(result.stderr, b"citation verification failed: invalid pinned-web event type\n")
            self.assertEqual(result.stdout, b"")


if __name__ == "__main__":
    unittest.main()
