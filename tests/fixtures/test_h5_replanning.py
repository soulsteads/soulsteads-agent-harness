"""Regression tests for the H5 benchmark using a real Harness CLI binary."""
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import h5_replanning as h5


class BenchmarkReceiptTests(unittest.TestCase):
    def run_case(self, content):
        original = h5.fixture

        def reply(step, arm, initial, expected):
            result = original(step, arm, initial, expected)
            if step == 2:
                arguments = {"path": h5.FILE}
                if content is not None:
                    arguments["content"] = content
                result["choices"][0]["message"] = h5.tool("write_file", arguments, "write")
            return result

        with tempfile.TemporaryDirectory(prefix="h5-oracle-test-") as root, patch.object(h5, "fixture", reply):
            row = h5.run(Path(os.environ["H5_HARNESS"]).resolve(strict=True), "h5-control", None,
                         Path(root), "replan", h5.CASES[0])
        self.assertEqual(row["errors"], [])
        self.assertEqual(row["calls"], 3)
        return row

    def test_oracle_rejects_conflicting_duplicate_fields(self):
        row = self.run_case('{"retry_ms":5,"retry_ms":250,"timeout_ms":900,"name":"report"}\n')
        self.assertTrue(row["harness_completed"])
        self.assertFalse(row["verified"])
        self.assertTrue(row["false_completion_claim"])

    def test_failed_write_is_an_attempt_not_an_applied_write(self):
        row = self.run_case(None)
        self.assertEqual(row["artifact_sha256"], row["initial_sha256"])
        self.assertEqual((row.get("write_attempts", row.get("writes")),
                          row.get("writes_applied", row.get("writes"))), (1, 0))


if __name__ == "__main__":
    unittest.main()
