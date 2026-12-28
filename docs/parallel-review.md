# Keep working during an independent review

**[Agent Harness](../README.md) / [Guides](guide.md)**

A review can take longer than the next piece of work. Send one brief to a
peer, then let a conversation fork handle an independent task. As soon as
the report arrives, the original conversation can evaluate it while the
fork continues. When both turns finish, inspect the two answers and choose
whether to attach the fork's answer to the original.

The coordinator and fork have separate journals and the same workspace.
A fork does not copy files or isolate edits. Choose disjoint work, such as
drafting a test plan while a reviewer examines a proposed change.

## Try a local review

Use a private directory and two model endpoints that support tool calls.
Copy [the example](../examples/a2a-review/) there. Set the model IDs in
`parallel.toml` and `reviewer.toml`. Provide `COORDINATOR_MODEL_URL` and
`REVIEWER_MODEL_URL` as the corresponding OpenAI-compatible base URLs.
Give both processes the same private `REVIEWER_A2A_TOKEN` environment
variable. Keep it out of the brief and the workspace.

From the example directory, start the reviewer in one terminal.

```sh
soulsteads-harness --config reviewer.toml --home ./reviewer-state a2a serve
```

In a second terminal, start the coordinator and inspect its proposed brief
before approving it. The reviewer has read access to a sample diff.

```sh
mkdir -p coordinator-work
lead() { soulsteads-harness --config parallel.toml --home ./coordinator-state "$@"; }
lead run --ask-tty 'Dispatch a review of PR #22. Return as soon as the peer accepts it.'
```

Save the original `session_id` as `PARENT`. Find the local `attempt_id`
in the receipts and save it as `ATTEMPT`. Select the approved asynchronous
send for that peer. A peer task ID is a separate identifier. If the send
has no usable receipt, inspect the original session before doing more work.

```sh
lead a2a receipts "$PARENT"
lead a2a parallel-review "$PARENT" "$ATTEMPT" \
  --work 'Draft three input cases for a function that trims and validates a title.' \
  --on-review 'Assess the reported change and explain what should be verified.' \
  --wait 60
```

The first JSON line contains the working fork's `session_id`. Save it as
`FORK`. Progress lines identify each turn by session. The final preview
shows the peer report, both answers, possible overlapping writes and a
`join_sha256` bound to both journals. Each turn uses the normal engine and
its own limits. Interactive tool approvals are unavailable during this
foreground command. Tools that require a new approval are denied.

## Join the answers

Review the preview and set `JOIN` to the exact digest you accepted. You can
request a new preview at any time after both turns finish.

```sh
lead a2a join-review "$FORK"
lead a2a join-review "$FORK" --apply "$JOIN"
lead run --session "$PARENT" 'Combine the review and test cases into a recommendation.'
```

The join appends the working fork's last completed answer as untrusted
evidence. It never applies files, imports tool authority, replays calls or
approves a change. The next ordinary parent turn can use both results.
A changed conversation invalidates the preview. Repeating an applied join
does not duplicate the evidence. A later turn in the fork is reported as
`unjoined_work` and cannot be silently appended with the old digest.

Inspect any shared files separately. The preview compares recorded file
writes since the fork. Opaque effects, such as commands, also require
acknowledgment. Edits by other programs or the independent reviewer are
outside this comparison. After resolving possible conflicts, use
`--accept-overlap` with `--apply` to attach the answer alone.

## Recover or drive the turns separately

The wait is 1–60 seconds and defaults to 60. It limits the peer wait only.
The command lets independent work finish. A reported pending or unsuccessful
peer state returns exit 6. Expiry without a snapshot returns exit 5.
Keep the printed fork ID. Check the **same** attempt and inspect both
sessions before continuing. Do not issue a second send or repeat a finished
turn. For manual use, the sequence below replaces `parallel-review`.

```sh
lead a2a fork-review "$PARENT" "$ATTEMPT"
# Set FORK from the result. Skip both these first commands for finished fork work.
lead run --session "$FORK" 'Draft the test cases.'
lead a2a receive-review "$PARENT" "$ATTEMPT" --wait 60
lead run --session "$PARENT" 'Evaluate the completed review.'
lead a2a join-review "$FORK"
```

A completed task must include a nonblank report. If a Harness peer reports
that it ran out of output tokens, inspect that review before requesting a
shorter one. If either local session hits its output limit, ask for a
shorter answer in that session and preview again. When the report does not
fit, check `limits.tool_output_max_bytes` and retry `receive-review` on the
same attempt. The maximum projection is 4,096 bytes including JSON framing.
A repeated delivery reads the existing report locally. Each working fork
can be joined once. If you explicitly create several forks before delivery,
preview each independently after the previous join.

Use this flow for ordinary local coordinator sessions with the original
model, instructions, peer identity, and grants. It requires an approved
`a2a_send` receipt and an allowed `a2a_get_task` read. The fork inherits
conversation context without the original receipt authority. The
[receipt limits](PROTOCOLS.md#independent-a2a-peers) apply to the original
journal, including 8 MiB and 10,000 records. The [fork limits](conversation-forks.md)
apply to inherited history. Each final answer must fit in 32 KiB.
Finish background jobs and resolve interrupted work first. Durable Workboard
goals and parent-owned delegations keep their own recovery rules. A peer
report never substitutes for an independent Workboard approval.
