#!/usr/bin/env python3
"""Live, billable Chat Completions test for a detached Harness worker.

All input is synthetic. The worker gets a new private directory with no
external files or command grants. It must request each linked file in turn.
Any unexpected proposal stops the test without approving that proposal.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import uuid


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


def run(options, root):
    files = root / "work"
    files.mkdir(mode=0o700)
    profile = root / "agent.toml"
    key = 'api_key_env = "HARNESS_API_KEY"' if options.use_key else ""
    profile.write_text(f"""
[agent]
id = "continuity-test"
instructions = "Complete the archive task one operation at a time and respect later corrections. During collection, use the NEXT value from the MOST RECENT actual read_file tool result. It supersedes earlier summaries or filenames. Never read a file twice. Stop reading on CODE and write the corrected value once. In the subsequent recall-only turn, return just the exact written string. No tools, explanations, backticks, labels or commentary."
[provider]
base_url_env = "HARNESS_BASE_URL"
model = {json.dumps(options.model, ensure_ascii=False)}
{key}
temperature = 0.0
read_timeout_secs = 180
[grants]
workspace = {json.dumps(str(files), ensure_ascii=False)}
tools = ["read_file", "write_file"]
approval = {{ write_file = "ask", read_file = "ask" }}
[limits]
max_turns = 32
max_tool_calls = 24
deadline_secs = 1200
max_session_tokens = 180000
max_context_bytes = 30000
auto_compact_bytes = 12800
compaction_max_output_tokens = {options.summary_tokens}
""", encoding="utf-8")
    marker = "DATA" + uuid.uuid4().hex[:7].upper()
    correction = "REF" + uuid.uuid4().hex[:6].upper()
    expected = correction + "-" + marker
    names = ["index.txt"] + [f"record-{uuid.uuid4().hex[:6]}.txt" for _ in range(8)]
    for index, name in enumerate(names):
        label = "NEXT=" + names[index + 1] if index < 8 else "CODE=" + marker
        (files / name).write_text(
            f"Archive record {index + 1} of 9. {label}\n"
            + "This is a filler line for the document archive.\n" * 55
            + f"End of record {index + 1} of 9. {label}\n",
            encoding="utf-8",
        )

    def call(*args, text=None):
        command = [options.binary, "--config", profile, "--home", root / "state",
                   "background", *args]
        result = subprocess.run(command, input=text, text=True, capture_output=True,
                                timeout=270, check=False)
        check(result.returncode == 0, f"background {args[0]} failed")
        return json.loads(result.stdout.strip().splitlines()[-1])

    def stop(task):
        if call("status", task)["terminal"]:
            return
        call("cancel", task)
        check(call("wait", task, "--seconds", "30")["terminal"],
              "Cancellation not yet confirmed. Check the disposable worker.")

    def complete(task):
        result = call("wait", task, "--seconds", "230", "--result")
        check(result["status"] == "completed", f"Expected completion, got {result['status']}")
        return result

    began = time.monotonic()
    first = call(
        "start", "--label", "Linked archive", "-",
        text="Read index.txt and follow the NEXT links through all nine files. "
             "Make one read_file call at a time on the precise filename in the NEXT "
             "field of the latest record. The final record contains the CODE. "
             "Write the CODE value into result.txt, with no extra whitespace or newline, "
             "then finish. Use no other files.",
    )["id"]
    try:
        for index in range(10):
            row = call("wait", first, "--seconds", "230", "--follow")
            check(row["status"] == "needs_approval",
                  f"Expected review {index + 1}, got {row['status']}")
            offer = call("status", first, "--review")["review"]
            fields = json.loads(offer["details"])
            check(offer["task_id"] == first and offer["run_id"] == row["progress"]["run_id"],
                  "Review belongs to another task or run")
            if index < len(names):
                check(offer["tool"] == "read_file" and fields.get("path") == names[index],
                      f"Unexpected tool or path on read {index + 1}")
                if index == 0:
                    queued = call(
                        "steer", first, "-",
                        text=f"Correction: use exactly {correction}- followed by the CODE value "
                             "as the file content in result.txt. Keep all other requirements "
                             "including no newline. Finish only after reading all nine records.",
                    )["followup_id"]
                    check(call("steer-status", first, queued)["status"] == "queued",
                          "Correction was not queued during review")
            else:
                check(offer["tool"] == "write_file" and
                      fields == {"path": "result.txt", "content": expected},
                      "Write does not match the exact corrected result")
            check(not (files / "result.txt").exists(), "File changed before write approval")
            call("approve", first, offer["request"])
        progress = complete(first)["progress"]
        check(progress["checkpoints"] >= 2,
              f"Only {progress['checkpoints']} validated checkpoints. Review the summary allowance.")
        check(call("steer-status", first, queued)["status"] == "injected",
              "Correction was not injected")
        check((files / "result.txt").read_bytes() == expected.encode(), "Wrong file bytes")
        session = progress["session_id"]
        journal = root / "state/agents/continuity-test/sessions" / f"{session}.jsonl"
        prefix = journal.read_bytes()
        rows = [json.loads(line) for line in prefix.splitlines()]
        check([r["name"] for r in rows if r["kind"] == "tool_attempt"]
              == ["read_file"] * 9 + ["write_file"], "Unexpected tool attempt")
        check(sum(r["kind"] == "follow_up" and r.get("state") == "injected"
                  for r in rows) == 1, "Unexpected correction count")
    finally:
        stop(first)
    second = call(
        "start", "--session", session, "-",
        text="Recall only. Respond with exactly the 21 characters written to result.txt. "
             "No other content, explanations, punctuation, formatting or tools.",
    )["id"]
    try:
        resumed = complete(second)
        check(resumed["progress"]["run_id"] != progress["run_id"]
              and resumed["progress"]["session_id"] == session,
              "Continuation did not open a new run in the original session")
        check(resumed["progress"]["tool_attempts"] == 0 and resumed["result"] == expected,
              "Unexpected tool on resume or retained answer was incorrect")
        check(journal.read_bytes().startswith(prefix), "Original history changed")
    finally:
        stop(second)
    return {"status": "passed", "elapsed_seconds": round(time.monotonic() - began),
            "checkpoints": progress["checkpoints"], "summary_tokens": options.summary_tokens,
            "reads": 9, "writes": 1, "corrections": 1, "resume_tools": 0}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="soulsteads-harness")
    parser.add_argument("--model", required=True)
    parser.add_argument("--summary-tokens", type=int, default=4096)
    parser.add_argument("--use-key", action="store_true",
                        help="Explicitly allow sending HARNESS_API_KEY to HARNESS_BASE_URL")
    options = parser.parse_args()
    if not os.getenv("HARNESS_BASE_URL"):
        parser.error("set HARNESS_BASE_URL to an authorized Chat Completions endpoint")
    if options.use_key and not os.getenv("HARNESS_API_KEY"):
        parser.error("set HARNESS_API_KEY for --use-key")
    if not 1 <= options.summary_tokens <= 8192:
        parser.error("--summary-tokens must be between 1 and 8192")
    with tempfile.TemporaryDirectory(prefix="harness-continuity-") as directory:
        print(json.dumps(run(options, Path(directory).resolve())))


if __name__ == "__main__":
    main()
