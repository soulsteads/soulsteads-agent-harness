# Work toward a Workboard epic

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

A normal Harness run stops when the assistant answers without calling a tool.
Add a `[goal]` to check a specific Workboard epic at that point instead.
Harness continues only when Workboard shows a next item the configured worker
can pick up, pauses for review, permissions or missing evidence, and succeeds
only when a fresh Workboard read shows the selected epic is done with an
independent review.

1. In Workboard, create or select an epic and copy its project key, epic key,
   and numeric `issue.created_at` from the authenticated issue detail
   (`GET /api/issues/<epic>`).
2. Set up a Workboard **dashboard viewer key** (prefix `wbv_`) and provide it as
   an environment variable to the Harness process. Do not use an agent or
   admin key for goal verification.
3. Add this table to your Harness TOML, then use the normal `run` command with
   your existing tool grants and task:

```toml
[goal]
url = "http://127.0.0.1:7878"
viewer_key_env = "WORKBOARD_VIEWER_KEY"
project = "DEMO"
epic = "DEMO-1"
created_at = 1780000000 # replace with issue.created_at
worker = "my-workboard-agent"
```

The origin must use HTTPS except for local loopback IPs. The goal verifier
makes only authenticated GETs and sends no credentials on redirects. It does
not grant Workboard access to the model, claim or change issues, approve work,
or verify what happened outside Workboard. If you want the agent to update
issues, configure its separate Workboard tools and worker credentials as
before. An unassigned ready item or an item assigned to the configured worker
may be suggested; Workboard still decides whether that worker can claim it.

The check uses the live Workboard state rather than an assistant's claim that
it is done. A denied tool, missing permission, unavailable/stale response,
blocked or canceled epic, or inconclusive model reply is not success. Existing
turn, usage, deadline, approval and tool-effect limits still apply. Each read
sequence is bounded; repeated unchanged actionable work pauses instead of
provoking the model indefinitely. `[goal]` and an enabled `[hooks.before_stop]`
are mutually exclusive.

## Resume the same goal

Use `run --session SESSION "Check the goal"` to recover the same goal.
Harness checks Workboard first. While review is pending it returns a status
without another model call. Each session records the verifier identity,
observed revisions, deadline, and cumulative model and tool allowances. It
does not replay recorded effects. Unknown effects or an incomplete journal
block inference instead of silently allowing a new attempt.

A goal is bound to the first session configured for it. Changes to the
verifier or numeric budgets require a new goal. Restart checks do not create
a second scheduler. This path currently excludes automatic context
summaries, parent-owned delegation and background command jobs so their
requests and effects cannot bypass the goal's envelope.

Use `goal-status SESSION` to inspect the saved state without contacting
Workboard or a model. The last readback time is not a new independent
verification and does not itself authorize another run.

A durable goal session cannot be forked as a conversation. Start a new goal
instead; a fork must not copy evidence without the original goal ownership
and cumulative budgets.

The status includes a bounded reason such as `independent_review`, the
last recorded readback time, and known usage coverage. Add `--human` for a
plain-language explanation, remaining request and tool budgets, and whether
cancellation might be available. It checks no lock or owner liveness, cannot
grant approval, and does not predict a next wake. The default JSON is unchanged.
Add
`--watch-secs 15` to poll only changed local snapshots and stop on a
terminal state. The open-run ID is recorded history, not proof of a live
owner. In v1, `owner_live` is null: this view never takes the execution lock
to test for liveness. It
doesn't publish raw journal messages, request a new verification, or
grant approval. Use the run observer to replay exact lifecycle events.

To abandon an inactive goal, take its exact ID from `goal-status` and
run `cancel-goal SESSION GOAL_ID`. This records durable cancellation
without contacting Workboard or a model, replaying tools, clearing
uncertain effects, or affecting any other run. A live owner is refused:
cancel that exact run through its existing operator control.

## Resume an independent A2A reviewer

To enable one independent reviewer for a new goal, add
`independent_reviewer = "reviewer"` under `[goal]` and configure that alias as
described in [A2A](PROTOCOLS.md#independent-a2a-peers). Keep `a2a_send` and
`a2a_get_task` granted, with task reads allowed. The original send still
requires approval and must request `return_immediately = true`. The goal
cannot send to another peer or replace an already-dispatched review.

An explicit goal resume uses the original approved attempt and receipt to
read the exact reviewer task once, within the existing deadline and durable
tool budget. It does not resend a lost acknowledgement. If the reviewer is
still working, the goal waits; another explicit resume may check again.
A peer claiming it completed its task is not Workboard proof and adds no
instructions to the model. Only a live Workboard read of the independently
approved epic can complete the goal. `goal-status` shows reviewer metadata
without the peer's message. It distinguishes a pending A2A reviewer from a
pending Workboard review and reports when the exact reviewer attempt was
last observed. That observation is not Workboard approval. This does not
restart or reattach parent-owned child processes.
