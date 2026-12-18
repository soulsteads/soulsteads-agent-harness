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

## Follow one goal in the foreground

After a run stops waiting for review or authorized work, an operator can keep
that same pinned session open without typing another prompt:

```bash
soulsteads-harness --config agent.toml goal-follow SESSION_ID --wait-seconds 30
```

This opt-in command accepts one existing waiting Workboard goal and scoped
local file tools only. An optional `--task` supplies an instruction when you
start waiting, not after a review. It does not start a background service, connect MCP
servers, switch models, allow command tools or override tool approvals. A
poll checks current Workboard evidence under the ordinary session lock; polls
that still find waiting work do not call the model. Only newly actionable
work can start a model turn, without automatic compaction. The shorter of
the foreground time limit and the saved goal deadline applies, and prior
requests and tools remain charged to the same goal.

A revoked viewer key, changed configuration, unavailable evidence, unknown
effect or changed goal state stops following rather than guessing or
retrying an uncertain write. Ctrl-C or SIGTERM stops the foreground process;
if the process was only waiting, the goal remains available to an operator.
After completion, a new foreground follow of that terminal goal is refused.

See [foreground qualification](FOREGROUND-GOAL-QUALIFICATION.md) to reproduce
the CLI and live local-model checks.
