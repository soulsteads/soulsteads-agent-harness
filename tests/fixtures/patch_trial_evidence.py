"""Independent artifact verifier for the disposable Git patch trial."""

from dataclasses import dataclass
from hashlib import sha256


@dataclass(frozen=True)
class Snapshot:
    head: bytes
    status: bytes
    candidate: bytes
    diff: bytes


def capture_snapshot(git, candidate_file) -> Snapshot:
    return Snapshot(
        git("rev-parse", "HEAD"),
        git("status", "--porcelain", "--untracked-files=all"),
        candidate_file.read_bytes(),
        git("diff", "--no-ext-diff", "--", "defaults.json"),
    )


@dataclass(frozen=True)
class Receipt:
    snapshot: Snapshot
    reasons: tuple[str, ...]

    def accepts(self, fresh: Snapshot) -> bool:
        """Accept only the exact checked snapshot, never a model verdict."""
        return not self.reasons and self.snapshot == fresh

    def record(self) -> dict:
        return {
            "passed": not self.reasons,
            "reasons": self.reasons,
            "git_head": self.snapshot.head.decode("ascii").strip(),
            "file_sha256": sha256(self.snapshot.candidate).hexdigest(),
            "diff_sha256": sha256(self.snapshot.diff).hexdigest(),
        }


def check_snapshot(snapshot: Snapshot, expected_head: bytes, expected_bytes: bytes) -> Receipt:
    """Enforce this trial's one-file contract without running candidate code."""
    reasons = []
    if snapshot.head != expected_head:
        reasons.append("git_head_changed")
    if snapshot.status != b" M defaults.json\n" or not snapshot.diff:
        reasons.append("expected_one_unstaged_change")
    if snapshot.candidate != expected_bytes:
        reasons.append("candidate_bytes_differ")
    return Receipt(snapshot, tuple(reasons))
