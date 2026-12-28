# Fork a conversation

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

Choose a fork to try a different conversational approach from an existing
record while retaining the parent session. This creates another session ID;
it does not undo prior tool effects or rewind the worktree.

### Pick a completed turn in the terminal

Use `/timeline` or `/fork` in `chat --tui`. The picker lists the most recent
256 completed user turns in this session, newest first. Type part of a
prompt or a record number to filter, move with the arrow keys, and press
Enter to review the selected prompt excerpt and journal position. Press
`y` to open a new session through that record or Escape to cancel.
If the parent changes during review, open the timeline again.

The new chat inherits context through that turn. Its own timeline starts
empty. Shared workspace files keep their current contents.

### Fork from the command line

Use the same agent configuration and workspace selection as the original
session. A fork gets a new session ID. Continue it as you would any session:

```sh
soulsteads-harness --config agent.toml fork PARENT_SESSION_ID
soulsteads-harness --config agent.toml run --session NEW_SESSION_ID 'Try a different approach'
```

By default, fork at the end. For an earlier position, pass `--at-record N`:
`N` is the one-based record number in that parent's JSONL journal, including
its header. The record must end admitted conversation work (a user message,
assistant answer, completed tool group, run end, or completed checkpoint).
To branch before a tool round, select the preceding admitted message, not the
tool attempt record. A validated completed checkpoint contributes its marked
untrusted summary, retained user anchors, and tail to the new session.

For a fork bound to an approved A2A receipt, see [Keep working during an independent review](parallel-review.md). You can keep working, resume the original conversation on delivery and join the two answers.

## What carries over

The fork does not run a model, replay tools, restore files, or carry historical
approvals, job handles, usage charges, or workboard state into the new session.
Both sessions still see the **current** workspace. Use a separate workspace
or version-control operation for file snapshots.

Inspect the new session with `show NEW_SESSION_ID`. Its lineage records the
source session, record number and hash of the exact source prefix; the source
journal is not modified. Provider, instructions, workspace and tool grants
must match both the selected point and the parent's current identity. Forking
does not acknowledge unknown effects, repair a torn source journal, or bypass
a running session's exclusive lock. Delegated sessions and sources above
16 MiB are refused; the inherited serialized context is separately limited
to 4 MiB, with up to 16 MiB of distinct retained images.
