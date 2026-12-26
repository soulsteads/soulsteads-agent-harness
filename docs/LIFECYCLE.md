# Read-only lifecycle consumers

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

Use this guide when a separate dashboard or program needs to display the
progress of one particular run. The operator supplies the exact run
declaration and routes the exported page. The consumer cannot start work,
answer an approval, attach to the live engine or read the unrestricted journal.

Use this interface to show recorded tool and run status in an external
program, without giving that program access to the Harness journal,
engine, or credentials. Harness does not install, discover, start, or
load a consumer. It exports a page to stdout for the operator to route.

## Approve one exact run

In a directory only you can edit, create a declaration file with mode
`0600` (use `umask 077` before creating it). Use IDs from your own run:

```toml
contract = "soulsteads-harness/lifecycle"
version = 1
agent_id = "my-agent"
session_id = "SESSION_ID"
run_id = "RUN_ID"
```

The declaration must be an operator-owned, private regular file, not a
symlink. There are no wildcards, implicit defaults, or permitted session/run
overrides. A missing file, unknown version or key, or mismatched configured
agent is rejected. To stop exporting, stop the pipeline and remove the
declaration. This cannot retract pages you already shared.

After reviewing the example consumer, launch both explicitly:

```bash
set -o pipefail
soulsteads-harness --config agent.toml observe-consumer \
  --declaration lifecycle.toml | python3 examples/lifecycle_consumer.py
```

The example reads stdin and prints status counts. Only give a third-party
consumer copies of the projected pages, not your config, declaration or raw
journal. If you don't trust the program with your OS account, run it as a
separate unprivileged user or sandbox; the declaration is not an OS access
control. File paths and delivery are controlled by the local operator.

## v1 page format

On success Harness prints one JSON object per invocation. `version` is
`1`; `agent_id` and `session_id` identify the authorized address. Each
item in `events` has `kind` (`tool_result` or `run_finished`),
`record_offset`, `ts_ms`, the exact `run_id` and `recorded_status`.
Tool rows may additionally have `attempt_id`, `checker` and `truncated`.
No tool inputs, output, commands, prompts or final answer text are exported.

Keep `next_cursor` with the operator and pass it as compact JSON to
`--cursor` on the same declaration to get another page or poll the end.
This value is opaque, not proof of approval. `next_offset` and
`journal_bytes_at_open` describe the journal snapshot; do not substitute
raw offsets for the cursor. `stop` describes the current page boundary,
not task completion. When a cursor expires, start from the beginning and
deduplicate already-seen events by source and record offset. A fresh journal
is a new source. Consumers should tolerate additional metadata keys and reject
unknown contract versions. Nonzero exit status is an error, not a page or
an instruction to fall back to a less specific address.

This surface cannot inject approvals, grant tools, publish completion
evidence, take control of a run, or widen a resumed session. Recorded status
is observation, not proof of an external effect.
