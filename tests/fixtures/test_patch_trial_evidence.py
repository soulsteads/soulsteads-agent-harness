"""Regression tests for the independent local patch-trial artifact check."""

from dataclasses import replace
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from patch_trial_evidence import Snapshot, capture_snapshot, check_snapshot


class ReviewEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.good = Snapshot(
            b"fixture-head\n",
            b" M defaults.json\n",
            b'{"max_items": 12, "mode": "standard"}\n',
            b"- old\n+ requested\n",
        )

    def check(self, snapshot):
        return check_snapshot(snapshot, self.good.head, self.good.candidate)

    def test_accepts_exact_original_when_rechecked(self):
        receipt = self.check(self.good)
        self.assertEqual(receipt.reasons, ())
        self.assertTrue(receipt.accepts(replace(self.good)))
        self.assertTrue(receipt.record()["passed"])

    def test_smoke_pass_is_not_enough_to_approve_an_unrelated_edit(self):
        wrong = replace(self.good, candidate=self.good.candidate.replace(b"standard", b"compact"))
        receipt = self.check(wrong)
        self.assertEqual(receipt.reasons, ("candidate_bytes_differ",))
        self.assertFalse(receipt.accepts(wrong))
        self.assertFalse(receipt.accepts(self.good))

    def test_positive_receipt_does_not_apply_to_later_artifact(self):
        receipt = self.check(self.good)
        for fields in (
            {"candidate": b"later bytes"},
            {"diff": b"other diff"},
            {"head": b"other head"},
            {"status": self.good.status + b"?? extra\n"},
        ):
            with self.subTest(fields=fields):
                self.assertFalse(receipt.accepts(replace(self.good, **fields)))

    def test_scope_blocks_any_other_file_or_commit(self):
        changed = replace(self.good, head=b"other head", status=b" M other.json\n")
        self.assertEqual(
            self.check(changed).reasons, ("git_head_changed", "expected_one_unstaged_change")
        )

    def test_empty_or_cosmetic_diff_cannot_pass(self):
        self.assertFalse(self.check(replace(self.good, diff=b"")).record()["passed"])
        reflowed = replace(self.good, candidate=self.good.candidate.replace(b": ", b":"))
        self.assertFalse(self.check(reflowed).record()["passed"])


class RealGitEvidenceTests(unittest.TestCase):
    def test_same_intent_but_different_diff_and_later_change_are_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            area = Path(tmp)
            work = area / "work"
            work.mkdir()
            meta = area / "test.git"
            env = {
                "HOME": tmp, "PATH": os.defpath, "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_CONFIG_GLOBAL": "/dev/null",
            }
            subprocess.check_call(["git", "init", "--bare", "-q", str(meta)], env=env)

            def git(*args):
                return subprocess.check_output(
                    ["git", "--git-dir", str(meta), "--work-tree", str(work),
                     "-c", "core.hooksPath=/dev/null", *args], env=env,
                )

            candidate = work / "defaults.json"
            candidate.write_bytes(b'{"max_items": 5, "mode": "standard"}\n')
            git("add", "defaults.json")
            git("-c", "user.name=Local Test", "-c", "user.email=test@example.invalid",
                "commit", "-qm", "Seed test configuration")
            head = git("rev-parse", "HEAD")
            expected = b'{"max_items": 12, "mode": "standard"}\n'
            candidate.write_bytes(expected)
            good = capture_snapshot(git, candidate)
            receipt = check_snapshot(good, head, expected)
            self.assertTrue(receipt.accepts(capture_snapshot(git, candidate)))
            candidate.write_bytes(expected.replace(b"standard", b"compact"))
            wrong = capture_snapshot(git, candidate)
            self.assertIn(b'"mode": "compact"', wrong.diff)
            self.assertFalse(check_snapshot(wrong, head, expected).accepts(wrong))
            self.assertFalse(receipt.accepts(wrong))
            candidate.write_bytes(expected)
            (work / "extra.txt").write_text("different work tree")
            extra = capture_snapshot(git, candidate)
            self.assertFalse(check_snapshot(extra, head, expected).accepts(extra))
            self.assertFalse(receipt.accepts(extra))


if __name__ == "__main__":
    unittest.main()
