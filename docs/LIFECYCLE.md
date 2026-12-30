# Read-only lifecycle consumers

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

## Inspect current project work

```sh
soulsteads-harness work
soulsteads-harness work --workspace /absolute/path/to/project --limit 10 --json
```

`work` scans local records for the selected agent and Harness home. It uses
the configured workspace or conversation project by default. With a workspace
grant, `--workspace` selects that directory or an existing subdirectory.
Each displayed session has an exact recorded project match.

The report shows IDs, status, the last recorded lifecycle action, and an
inspection command. It omits prompts, titles, paths, arguments, tool results,
and credentials. The JSON form has `version: 1`, `limited`, and an array
of `work` items. When a writer was observed around the snapshot,
`active_tools` lists the open run’s outstanding attempts. Names outside the
configured grants or known built-in labels appear as `other`.
`last_prompt_tokens` is the latest recorded input count for that run's
working model, or null when unknown. This sample cannot predict the
next request. Older releases may omit both fields.

`next_action` holds CLI arguments. Run the suggested
command with the same Harness config and home. A deliberate
`background question` or `background status --review` can display private
details about that specific request.

| Evidence | What was observed |
| --- | --- |
| `live_worker_and_journal` | A detached worker held a lease and its receipt matched the journal's open run. A question also matched a pending tool attempt. An approval wait came from the run's active review receipt. |
| `live_writer_and_journal` | A journal writer held a lease around the snapshot of an open run. |
| `stopped_worker_and_journal` | A detached task stopped and its corresponding journal still shows unresolved work. |
| `stale_worker_receipt` | The worker receipt's state could not be corroborated by the corresponding journal and lease observations. Inspect the session. |
| `journal` | The journal records an interruption, unknown effects, an incomplete tail, or a waiting or blocked goal. |

These are local observations taken while work may be changing. The latest
run in each journal determines which detached receipt is relevant.
`limited: true` indicates bounded output or incomplete scan coverage.
The default output limit is 20 and `--limit` accepts 1 through 100. The
scan considers up to 128 recent session journals, up to 64 MiB of journal
data, and up to 512 background directory entries. Archived sessions are
outside the inventory. Inspection makes no provider requests and writes no
session or worker records.

## Export progress from an exact run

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
