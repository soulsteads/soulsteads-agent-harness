"""Recover local send receipts from installed coordinator journals."""

import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import subprocess

from independent_a2a import (
    BRIEF, REVIEW, SENDER_ROLE, TASK, TOKEN, WAIT, WRONG_TOKEN, exercise, model, write_json,
)


def state_snapshot(root):
    return {str(path.relative_to(root)): sha256(path.read_bytes()).hexdigest()
            if path.is_file() else None for path in root.rglob("*")}


def receipts(binary, root, journal, *, agent="coordinator", expected=0):
    config = root / f"offline-{agent}.toml"
    if not config.exists():
        config.write_text(f'[agent]\nid = "{agent}"\n')
    home = root / "coordinator-home"
    before = state_snapshot(home)
    child = subprocess.run(
        [binary, "--home", home, "--config", config, "a2a", "receipts", journal.stem],
        env={"HOME": str(root), "PATH": os.defpath}, stdin=subprocess.DEVNULL,
        capture_output=True, timeout=WAIT,
    )
    (root / f"receipts-{agent}.out").write_bytes(child.stdout)
    (root / f"receipts-{agent}.err").write_bytes(child.stderr)
    assert state_snapshot(home) == before, "receipt inspection changed coordinator state"
    assert child.returncode == expected, f"receipt CLI unavailable or failed: {child.stderr!r}"
    for secret in (BRIEF, REVIEW, TASK, TOKEN, WRONG_TOKEN, SENDER_ROLE, "FIXTURE_SENDER_TOKEN"):
        assert secret.encode() not in child.stdout + child.stderr, "receipt exposed private data"
    if expected != 0:
        assert not child.stdout and b"io_error" in child.stderr
        return None
    assert not child.stderr
    return json.loads(child.stdout)


def recorded(journal):
    offset = 0
    records = {}
    for line in journal.read_bytes().splitlines(keepends=True):
        assert line.endswith(b"\n")
        row = json.loads(line)
        if row["kind"] in ("tool_attempt", "tool_result", "approval_decision"):
            records[row["kind"]] = row, {
                "record_offset": offset,
                "record_sha256": sha256(line[:-1]).hexdigest(),
            }
        offset += len(line)
    return records


def qualify(binary, root):
    root.mkdir(mode=0o700)
    report = {"binary_sha256": sha256(binary.read_bytes()).hexdigest(), "cases": {}}
    for case in ("allowed", "lost", "wrong-bearer", "no-approval"):
        case_root = root / case
        case_root.mkdir()
        with model(case_root, "coordinator", case) as send, model(case_root, "reviewer", case) as receive:
            prior = exercise(binary, case_root, case, send, receive)
            journal, = (case_root / "coordinator-home").glob("agents/coordinator/sessions/*.jsonl")
            model_counts = [len(send.requests), len(receive.requests)]
            remote_before = state_snapshot(case_root / "reviewer-home")
            report["cases"][case] = prior
        # The installed reviewer and both scripted model listeners are stopped.
        # Inspection uses only the selected local agent, with no peer/credential config.
        view = receipts(binary, case_root, journal)
        assert view["session_id"] == journal.stem
        assert view["omitted_tail_bytes"] == view["omitted_attempts"] == 0
        records = recorded(journal)
        if case == "no-approval":
            assert "tool_attempt" not in records and view["attempts"] == []
        else:
            attempt, attempt_ref = records["tool_attempt"]
            _, approval_ref = records["approval_decision"]
            row, = view["attempts"]
            expected = {"peer": "reviewer", "run_id": attempt["run_id"],
                        "attempt_id": attempt["attempt_id"], "attempt": attempt_ref,
                        "approval": approval_ref, "outcome": "unknown"}
            if "tool_result" in records:
                result, result_ref = records["tool_result"]
                expected["result"] = result_ref
                if case == "allowed":
                    projected = json.loads(result["content"])
                    expected.update(outcome="receipt", task_id=projected["task_id"],
                                    state=projected["state"])
                    (remote,) = (case_root / "reviewer-home").glob("agents/reviewer/sessions/*.jsonl")
                    start, = [r for r in map(json.loads, remote.read_bytes().splitlines())
                              if r["kind"] == "run_started"]
                    assert expected["task_id"] == start["run_id"]
            assert row == expected
        assert state_snapshot(case_root / "reviewer-home") == remote_before
        assert [len(send.requests), len(receive.requests)] == model_counts
        if case == "allowed":
            receipts(binary, case_root, journal, agent="foreign-agent", expected=3)
        report["cases"][case].update(receipts=view["attempts"], journal_unchanged=True,
                                     model_requests_during_inspection=0, peer_stopped=True)
    report["passed"] = True
    write_json(root / "RESULT.json", report)
    print(json.dumps(report))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("binary", type=Path)
    cli.add_argument("output", type=Path)
    args = cli.parse_args()
    os.umask(0o077)
    qualify(args.binary.resolve(strict=True), args.output.resolve())
