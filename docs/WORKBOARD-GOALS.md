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
without the peer's message. This does not restart or reattach parent-owned
child processes.

## Follow one goal in the foreground

After a run stops waiting for review or authorized work, an operator can keep
that same pinned session open without typing another prompt:

```bash
soulsteads-harness --config agent.toml goal-follow SESSION_ID --wait-seconds 30
```

This opt-in command accepts one existing waiting Workboard goal and scoped
local file tools only. If the effective tool set includes skill tools, use
ordinary `run --session` instead. An optional `--task` supplies an instruction
when you start waiting, not after a review. The command does not start a
background service, connect MCP servers, switch models, allow command tools or
override tool approvals. A poll checks current Workboard evidence under the
ordinary session lock; polls
that still find waiting work do not call the model. Only newly actionable
work can start a model turn, without automatic compaction. The shorter of
the foreground time limit and the saved goal deadline applies, and prior
requests and tools remain charged to the same goal.

A revoked viewer key, changed configuration, unavailable evidence, unknown
effect or changed goal state stops following rather than guessing or
retrying an uncertain write. Ctrl-C or SIGTERM before a turn is admitted
(including during the Workboard read) stops following and leaves the goal
waiting for an operator. A signal during an admitted turn cancels the goal.
After completion, a new foreground follow of that terminal goal is refused.

See [foreground qualification](FOREGROUND-GOAL-QUALIFICATION.md) to reproduce
the CLI and live local-model checks.

## Opt in to a local goal worker

The worker is off until you enroll an existing **waiting Workboard goal** and
explicitly run this command. It holds one exact session, not a queue, and
never enrolls or discovers other sessions:

```sh
soulsteads-harness --config agent.toml goal-worker enroll SESSION
soulsteads-harness --config agent.toml goal-worker run SESSION --wait-seconds 300
```

Log and process supervision are up to the operator. These commands do not
install a service, launch a background process, or install a scheduler. Use
the same `--home` and configuration for worker control and the original
session. Keep them outside the granted tool workspace. The initial worker
permits scoped local file tools only, with their existing approvals; no
commands, MCP, peer sends, checker hooks, provider-body overrides, or
compaction. An ask approval is never automatically granted.

- **status** reads just the private enrollment; no model or Workboard calls.
- **pause** stops new admissions and waits offline; an admitted turn can finish.
  **resume** rearms that enrollment and does not launch a process.
- **drain** lets the admitted turn finish, stops admitting new turns, and exits.
  Rearm it after it exits if you want another worker.
- **cancel** permanently revokes the enrollment and cooperatively interrupts
  the active worker. It does not pretend to mark the authoritative goal Done
  or reconcile a tool's effect. Explicit manual recovery is still available.

The engine still checks the original goal, provider, instructions, grants,
cumulative budgets, and current Workboard evidence before an admitted turn.
A restart reads the existing session journal without migration. A cleanly
recorded result isn't replayed. An unknown tool effect, torn tail, changed
authority or blocked goal stops the worker and requires manual recovery
instead of guessing. A supervisor may explicitly rerun a cleanly enrolled
worker with the same command; it cannot reset its budget or deadline. Enrollment pins
the workspace directory, not just its name: a replacement at the same path
is refused before the worker starts a turn. Earlier experimental enrollments
without a directory pin can still be inspected or cancelled, but cannot
start or rearm a worker. Start and enroll a new waiting goal to opt in again.
A ready revision checked before a drain can still be admitted after rearming
if it remains ready and no previous turn was admitted for it.

To verify the restart path against a disposable Workboard and real local
model, use the included fixture with trusted local executables and model
weights:

```sh
python3 -B tests/fixtures/real_goal_worker.py \
  --harness /path/to/soulsteads-harness \
  --workboard /path/to/soulsteads-workboard \
  --llama-server /path/to/llama-server \
  --gguf /path/to/local-model.gguf
```

It checks that paused enrollment does not act, then kills the explicit
worker after the fixture write is recorded and before the held transport
response. A fresh process verifies the current independent review without
replaying the file write or taking another model turn. The fixture uses
loopback, a temporary workspace/database and no installed service.

### Inspect a restored worker home without dispatching

A backup is not a process restart. Stop the worker and any other process
that writes the session before copying its private home. A restored copy at
a new canonical home can be inspected, but the original worker enrollment
is bound to its original home and cannot run there.

A copy restored to the original path can contain an older, armed enrollment.
Keep any supervisor stopped. Before launching anything that could dispatch,
cancel that restored enrollment using the same configured agent and home:

```sh
soulsteads-harness --config agent.toml --home RESTORED_HOME goal-worker cancel SESSION
soulsteads-harness --config agent.toml --home RESTORED_HOME goal-worker status SESSION
soulsteads-harness --config agent.toml --home RESTORED_HOME show SESSION
```

Cancellation changes the restored worker's private control state without
running the model, reading Workboard or replaying a tool. An old journal is
not proof that later workspace, peer or remote effects never happened.
Compare the actual workspace and external evidence with the recorded
attempts before deciding on any manual recovery. Do not run or rearm an
archived worker as a shortcut.
