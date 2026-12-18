"""Compare bounded long-session evidence via the built CLI, without a real model."""

import argparse
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import subprocess
from threading import Thread
from time import monotonic

from nh1_evidence_kind_filter import FILES, Peer, qualify
from nh1_run_scoped_evidence import WAIT


def compare(candidate, baseline, root, expect_gap_read):
    with HTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.requests, peer.errors = [], []
        thread = Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            seed = qualify(candidate, root, peer)
        finally:
            peer.shutdown()
            thread.join(timeout=WAIT)
            assert not thread.is_alive()

    sid, run = seed["session"], seed["selected_run"]
    path = root / "home" / "agents" / "evidence-kind" / "sessions" / f"{sid}.jsonl"
    # Put valid synthetic user-message records between two genuine tool-bearing
    # runs. Leave both real runs intact. This creates a middle gap without
    # making thousands of model calls or pretending to benchmark model quality.
    rows = (root / "before.jsonl").read_bytes().splitlines(keepends=True)
    split = next(i for i, row in enumerate(rows) if json.loads(row).get("run_id") == run)

    def line(text):
        return (json.dumps({"ts_ms": 1, "kind": "user_message", "run_id": run,
                            "content": text}) + "\n").encode()

    history = (b"".join(rows[:split]) + line("unrelated filler") * 10000
               + line("comparison middle marker") + line("unrelated filler") * 1100
               + b"".join(rows[split:]))
    path.write_bytes(history)
    env = {"PATH": os.defpath, "HOME": str(root)}

    def run_cli(binary, tool, args):
        started = monotonic()
        result = subprocess.run([binary, "--config", root / "agent.toml", "--home",
                                 root / "home", "evidence", sid, tool, json.dumps(args)],
                                env=env, capture_output=True, stdin=subprocess.DEVNULL,
                                timeout=WAIT)
        elapsed_ms = round((monotonic() - started) * 1000, 2)
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert path.read_bytes() == history, "offline lookup modified the journal"
        return json.loads(result.stdout), elapsed_ms

    def search(binary, query):
        return run_cli(binary, "session_search",
                       {"query": query, "max_results": 2, "max_bytes": 128})

    report = {"journal_bytes": len(history), "journal_sha256": sha256(history).hexdigest(),
              "kind": "deterministic CLI comparison, not a model-quality benchmark"}
    for label, binary in [("baseline", baseline), ("candidate", candidate)]:
        if binary is None:
            continue
        early, _ = search(binary, FILES["old.txt"].strip())
        assert early["matches_in_coverage"] == 1
        late, elapsed = search(binary, FILES["selected.txt"].strip())
        middle, _ = search(binary, "comparison middle marker")
        assert middle["matches_in_coverage"] == 0 and middle["outcome"] == "inconclusive"
        if label == "candidate":
            assert late["outcome"] == "matches_found"
            assert late["coverage"]["recent"]["records"] <= 1000
            assert late["coverage"]["recent"]["scanned_bytes"] <= 1024 * 1024
            hit, = late["results"]
            exact, _ = run_cli(binary, "session_read",
                               {"source": hit["source"], "offset": 0, "max_bytes": 128})
            assert exact["result"]["content"].encode() == FILES["selected.txt"].encode()
            if expect_gap_read:
                cursor = middle["next_gap_offset"]
                seen = set()
                for _ in range(4):
                    assert cursor not in seen, "gap cursor did not advance"
                    seen.add(cursor)
                    page, _ = run_cli(binary, "session_search", {
                        "query": "comparison middle marker", "max_results": 2,
                        "max_bytes": 128, "gap_offset": cursor,
                    })
                    if page["outcome"] == "matches_found":
                        middle_hit, = page["results"]
                        exact, _ = run_cli(binary, "session_read", {
                            "source": middle_hit["source"], "offset": 0, "max_bytes": 128,
                        })
                        assert exact["result"]["content"] == "comparison middle marker"
                        break
                    cursor = page["next_gap_offset"]
                else:
                    raise AssertionError("failed to find known middle evidence")
        else:
            assert late["matches_in_coverage"] == 0 and late["outcome"] == "inconclusive"
        report[label] = {"recent": late["outcome"], "middle": middle["outcome"],
                         "recent_cli_ms": elapsed, "binary_sha256": sha256(binary.read_bytes()).hexdigest()}
    if expect_gap_read:
        report["paged_middle_exact_readback"] = True
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("output", type=Path, help="new directory for fixture evidence")
    parser.add_argument("--baseline", type=Path, help="optional binary built from PR #135")
    parser.add_argument("--expect-gap-read", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    root = args.output.resolve()
    root.mkdir(mode=0o700)
    result = compare(args.candidate.resolve(strict=True),
                     args.baseline.resolve(strict=True) if args.baseline else None, root, args.expect_gap_read)
    (root / "COMPARISON.json").write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result))
