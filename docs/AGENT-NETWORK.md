# Check a delegated task

Use a source build of Harness to follow a handoff from the coordinator’s
session to its recorded evidence. Opening the report reads local state.
It needs no model request, MCP startup or peer connection.

## Follow one handoff

1. Run `soulsteads-harness chat --tui` with your coordinator profile.
   Reopen the conversation with `/sessions` if needed.
2. While idle, press **F10** or enter **/agents**. Use ↑ and ↓ to select a
   row. A configured peer shows its transport and routing hints even before
   your first turn. Its reachability is unknown.
3. Select an A2A handoff. **At send** comes from the saved receipt.
   Press **r** to ask that peer for its current task state once. Compare
   **Last check** with the receipt. Esc during the request stops waiting.
   A peer can report completion even when its output was truncated.
4. Press **Enter** to cycle through related rows from the same coordinator
   run. Check the worker’s tool outcomes, any completion checker citations
   and the current state of reviewed files. Use Page Up and Page Down to
   scroll details. Esc returns to chat.

To start a new handoff, select a configured [peer](PROTOCOLS.md#independent-a2a-peers)
and press **d** when offered. Harness fills an empty composer with an editable
request. Finish the task description, submit it and review the actual peer
and brief if the model requests a send. Existing drafts stay intact.

## Inspect the same evidence from a shell

Run these commands with the same profile and Harness home. Replace
`SESSION` with the coordinator session ID from `/session`. If the session
used a narrower project, supply its absolute path with `--workspace`.

```bash
soulsteads-harness agents
soulsteads-harness agents SESSION
soulsteads-harness agents SESSION --json
```

To contact one peer, use the **Attempt** ID from a handoff with a receipt.
This is a local identifier assigned by Harness. A peer task ID won’t work.

```bash
soulsteads-harness agents SESSION --refresh ATTEMPT --json
```

A successful check leaves the original `state` intact and sets
`refreshed_state` for this report only. The version 1 JSON report omits
prompts, tool arguments and outputs, peer prose, credentials and endpoints.
It includes local file paths and identifiers. Treat it as project data.

## Interpret the evidence

- **A2A** shows a peer’s claim. The check revalidates the selected receipt,
  original peer, task, context and current project under the session lock. It requires both A2A grants, read approval
  set to allow and an available session lock. An unknown dispatch has no
  refresh action. Harness never retries the send or advances a goal here.
- **Child** shows an owned worker’s role, session, recorded status and
  uncertainty under the current delegation policy. A writer observation
  describes the snapshot and can go stale.
- **Run** counts recorded tool outcomes. A successful command may have
  performed any allowed operation. Inspect the last stop decision and its
  cited attempts to see which evidence came from the worker, a checker
  investigation or the final answer. A checker can share the worker’s model.
- **File** compares the current file against a confirmed, applied
  `edit_files` change. `matches_edit` means the reviewed content or removal
  still matches. `original` means it matches the pre-edit state. `changed`
  flags drift and `unavailable` means the comparison could not be made.
  This does not test correctness, authorize an undo or cover shell writes.
  The session must be closed with resolved effects, edit authority must
  still be granted and `read_file` must be allowed without prompting.

When the stopped session lock is unavailable, only the initial bounded
coordinator snapshot is shown; separately read handoff, child and file
evidence is omitted. Reopen after the session becomes idle.

Review warnings before drawing conclusions. The report shows up to 32
handoffs, 24 runs and 24 edit turns with at most 64 edit batches. Missing
or partial evidence leaves work unverified. Reopen the view to check local
files again. For a goal that requires independent review before completion,
see [Workboard goals](WORKBOARD-GOALS.md).
