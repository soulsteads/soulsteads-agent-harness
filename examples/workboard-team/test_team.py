import json
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import Mock, patch

import team


class TeamExample(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        values = json.loads(Path(__file__).with_name("plan.example.json").read_text())
        self.plan_file = self.root / "plan.json"
        self.plan_file.write_text(json.dumps(values))
        self.plan = team.Plan(self.plan_file)
        self.board = Mock()
        self.board.origin = self.plan.origin
        for role in team.ROLES:
            (self.root / role).mkdir()
        (self.root / "lead").mkdir()
        self.plan.board = Mock(return_value=self.board)
        self.posted = []

    def claimed(self):
        worker = self.plan.workers["implementation"]
        return {
            "key": worker["key"], "created_at": worker["created_at"], "assignee": worker["actor"],
            "parent": self.plan.epic["key"], "state": "in_progress", "revision": 3,
            "lease": {"token": "test-only-in-memory", "expires_at": int(time.time()) + 100},
        }

    def stored(self, source, *, role="implementation"):
        worker = self.plan.workers[role]
        return self.claimed() | {
            "key": worker["key"], "assignee": worker["actor"], "created_at": worker["created_at"],
            "state": "in_review", "revision": 4, "lease": None,
            "submission": {
                "id": "18070569-1b41-4421-a99a-92ebd0f0090" + ("1" if role == "implementation" else "2"),
                "revision": 4, "actor": worker["actor"],
                "evidence": [{"reference": team.artifact_name(worker), "summary": source.decode()}],
                "artifact": {"version": 1, "files": [{"path": team.artifact_name(worker), "sha256": team.digest(source)}]},
            },
        }

    def receipt_and_closed_child(self, role, source):
        issue = self.stored(source, role=role)
        receipt = team.publication_receipt(self.board, issue, self.plan.workers[role], 3, source)
        issue["state"] = "done"
        issue["review"] = {"approved": True, "actor": "reviewer", "submission_id": receipt["submission"]}
        return receipt, issue

    def board_state(self, candidate=None):
        receipts = {}
        children = []
        for role, source in (("implementation", b"draft with no final LF"), ("testing", b"[1,2]\r\n\n")):
            receipt, issue = self.receipt_and_closed_child(role, source)
            receipts[role] = receipt
            children.append(issue)
        epic = self.plan.epic
        parent = {
            "key": epic["key"], "created_at": epic["created_at"], "assignee": epic["actor"],
            "state": "in_progress", "kind": "epic", "revision": 3,
        }
        if candidate is not None:
            parent.update(state="in_review", revision=4, submission={
                "id": "18f18bc0-26b1-478b-8f43-2dd307b76ae8", "revision": 4, "actor": epic["actor"],
                "evidence": [{"reference": item["issue"], "summary": f"submission {item['submission']} sha256 {item['sha256']}"}
                             for item in receipts.values()],
                "artifact": {"version": 1, "files": [{"path": "invoice.py", "sha256": team.digest(candidate)}]},
            })
        data = {"issue": parent, "children": children}
        self.board.issue.return_value = data
        return receipts, data

    def test_publish_uses_one_mutation_and_same_buffer_even_if_response_lost(self):
        raw = "café without a final newline".encode()
        (self.root / "implementation/draft.py").write_bytes(raw)
        self.board.issue.return_value = {"issue": self.stored(raw)}

        def command(op, **fields):
            if op == "issue_get":
                return {"issue": self.claimed()}
            self.posted.append(fields)
            raise TimeoutError

        self.board.command.side_effect = command
        receipt = team.publish(self.plan, "implementation", 3, False)
        self.assertEqual(receipt["status"], "published_pending_review")
        sent, = self.posted
        self.assertEqual(sent["evidence"][0]["summary"].encode(), raw)
        self.assertEqual(sent["artifact"]["files"][0]["sha256"], team.digest(raw))
        self.assertEqual(team.publish(self.plan, "implementation", 3, True), receipt)
        self.assertEqual(len(self.posted), 1)

    def test_readback_with_added_lf_never_emits_a_receipt(self):
        (self.root / "implementation/draft.py").write_bytes(b"source")
        self.board.issue.return_value = {"issue": self.stored(b"source\n")}
        with self.assertRaisesRegex(team.Stop, "publication unconfirmed"):
            team.publish(self.plan, "implementation", 3, True)
        self.board.command.assert_not_called()

    def test_changed_revision_blocks_mutation(self):
        (self.root / "implementation/draft.py").write_bytes(b"source")
        self.board.command.return_value = {"issue": self.claimed() | {"revision": 4}}
        with self.assertRaisesRegex(team.Stop, "exact current revision"):
            team.publish(self.plan, "implementation", 3, False)
        self.board.command.assert_called_once_with("issue_get", key="TEAM-2")

    def test_stage_writes_exact_bytes_once(self):
        receipts, _ = self.board_state()
        self.assertEqual(team.stage(self.plan, receipts)["status"], "staged")
        self.assertEqual((self.root / "lead/invoice.py").read_bytes(), b"draft with no final LF")
        with self.assertRaises(FileExistsError):
            team.stage(self.plan, receipts)
        self.board.command.assert_not_called()

    def test_changed_child_stops_stage_before_writing(self):
        receipts, data = self.board_state()
        data["children"][1]["submission"]["evidence"][0]["summary"] += "\n"
        with self.assertRaisesRegex(team.Stop, "manifest digest differ"):
            team.stage(self.plan, receipts)
        self.assertFalse((self.root / "lead/invoice.py").exists())

    def test_reassigned_or_missing_child_stops_stage(self):
        receipts, data = self.board_state()
        data["children"][1]["assignee"] = "implementation"
        with self.assertRaisesRegex(team.Stop, "assignment changed"):
            team.stage(self.plan, receipts)
        data["children"].pop()
        with self.assertRaisesRegex(team.Stop, "required child is missing"):
            team.stage(self.plan, receipts)
        self.assertFalse((self.root / "lead/invoice.py").exists())

    def test_check_review_checks_pending_parent_and_never_posts(self):
        source = b"final source"
        receipts, data = self.board_state(source)
        file = self.root / "lead/invoice.py"
        file.write_bytes(source)
        parent = data["issue"]["submission"]["id"]
        self.assertEqual(team.check_review(self.plan, receipts, parent, 4)["status"], "checked_review_pending")
        with self.assertRaisesRegex(team.Stop, "exact parent review"):
            team.check_review(self.plan, receipts, parent, 5)
        data["issue"]["submission"]["evidence"][0]["summary"] += " changed"
        with self.assertRaisesRegex(team.Stop, "exact current child submissions"):
            team.check_review(self.plan, receipts, parent, 4)
        self.board.command.assert_not_called()

    def test_origin_and_role_boundaries(self):
        for rejected in ("http://example.org", "https://user@example.org", "http://127.0.0.1/path", "https://example.org?other"):
            with self.assertRaises(team.Stop):
                team.origin(rejected)
        self.assertEqual(team.origin("http://[::1]:7878/"), "http://[::1]:7878")
        with patch.dict("os.environ", {"TEAM_TESTING_KEY": "synthetic"}):
            with patch.object(team.Board, "read", return_value={"agent": {"id": "wrong", "active": True}}):
                with self.assertRaisesRegex(team.Stop, "configured active actor"):
                    team.Board(self.plan.origin, "testing", "TEAM_TESTING_KEY")


if __name__ == "__main__":
    unittest.main()
