"""Independent v1 lifecycle reader. Reads projected JSON on stdin only."""
import collections
import json
import sys


def main():
    raw = sys.stdin.buffer.read(1024 * 1024 + 1)
    if len(raw) > 1024 * 1024:
        raise SystemExit("unexpected lifecycle page size")
    try:
        page = json.loads(raw)
        if page["version"] != 1 or not isinstance(page["events"], list):
            raise ValueError
        counts = collections.Counter(
            row["kind"] for row in page["events"]
            if row["kind"] in ("tool_result", "run_finished")
        )
    except (KeyError, TypeError, ValueError):
        raise SystemExit("expected a v1 lifecycle page") from None
    print(json.dumps(dict(counts), sort_keys=True))


if __name__ == "__main__":
    main()
