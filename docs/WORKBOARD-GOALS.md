# Work toward a Workboard epic

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

Use a Workboard goal when you want Harness to continue a defined piece of
work until a current, independently reviewed Workboard result proves it is
done. This is different from asking for another ordinary chat answer.

| Stage | Guide |
| --- | --- |
| Create a goal and bind the worker | Follow the initial setup below |
| Keep a session waiting for review while it is still running | [Wait for review in the foreground](#wait-for-review-in-the-foreground) |
| Reopen the original goal after an interruption | [Resume the same goal](#resume-the-same-goal) |
| Confirm one artifact independently | [Verify approved artifact bytes](#verify-approved-artifact-bytes) |
| Recover a known Linux owner loss or peer review | [Recover one foreground owner loss on Linux](#recover-one-foreground-owner-loss-on-linux) · [Resume an independent A2A reviewer](#resume-an-independent-a2a-reviewer) |
| Observe or explicitly opt into a local goal worker | [Follow one goal in the foreground](#follow-one-goal-in-the-foreground) · [Opt in to a local goal worker](#opt-in-to-a-local-goal-worker) |

The original session and current Workboard records are the evidence. Do not
resend the goal to recover an uncertain attempt. Read the applicable
qualification and trust boundaries before enabling a worker or service.

A normal Harness run stops when the assistant answers without calling a tool.
Add a `[goal]` to check a specific Workboard epic at that point instead.
Harness continues only when Workboard shows a next item the configured worker
can pick up, pauses for review, permissions or missing evidence, and succeeds
only when a fresh Workboard read shows the selected epic is done with an
independent review.

## Set up one goal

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

### Interpret goal evidence

The check uses live Workboard state rather than an assistant's claim that
it is done.

- **Success:** the selected epic is done with independent review and fresh
  qualifying readback.
- **Not success:** denied tool, missing permission, unavailable or stale
  response, blocked or canceled epic, or inconclusive model reply.
- **Bounds:** existing turn, usage, deadline, approval and tool-effect limits
  still apply. Each read sequence is bounded; repeated unchanged actionable
  work pauses rather than provoking the model indefinitely.

`[goal]` and an enabled `[hooks.before_stop]` are mutually exclusive.

## Wait for review in the foreground

Set `wait_for_review = true` in `[goal]` to keep the owning `run` open
while its selected epic is in review. The Harness checks Workboard at most
once per second after each read and respects the existing goal deadline.
Unchanged review state uses no model turns. Use `goal-status SESSION`
from a separate process to inspect the saved waiting state.

### Bind a writer for a correction

A matching rejection from an independent reviewer can start one correction
turn for that observed revision. The configured worker needs its own existing
authorized Workboard tool to recheck, reopen, and resubmit the work. In
`[goal]`, set `writer_mcp_server` to the name of that operator-configured
stdio MCP server and `writer_origin` to the exact Workboard origin explicitly
authorized to receive its existing `WORKBOARD_API_KEY`. Configure that MCP
server with `env_pass = ["WORKBOARD_API_KEY"]` and
`tools = {workboard_execute = "allow"}`. Keep the viewer key separate.

The current 35,930-byte Workboard schema requires two settings. Set
`mcp_max_schema_bytes = 65536` under `[limits]` for schema admission.
Set `defer_tools = false` on this `[[mcp_servers]]` entry because the
schema also exceeds the separate 32 KiB on-demand budget. Leave
`default_approval = "deny"` for other tools. Restart Harness with the
reviewed profile. Each new or resumed run then offers the approved
Workboard tool from the first model request. See the
[server settings](PROTOCOLS.md#workboard-backed-delivery).

Before correction inference, the Harness asks the bound origin for the
writer's active identity using the existing session endpoint. It also reads
the same current issue and review from the bound MCP server before allowing
correction inference. The worker
can then wait for fresh review of the revised submission. Completion still
requires independent approval of the current submission and Workboard closure.
Cancel the live run with the normal interrupt.

## One native team in one ACP prompt

To admit one native `delegate_group` within a foreground Workboard goal,
configure both grants explicitly. Start the agent through ACP and send one
text prompt to a newly allocated session. The bound epic must already be in
progress, assigned to the configured worker, and have no lease or prior
submission. Keep the normal independent Workboard review and closure.

Add `delegate_group = true` to the existing `[goal]` settings alongside
`wait_for_review = true`, `writer_mcp_server`, `writer_origin` and the exact
`artifact_paths`. Add `delegate_group` to the existing `[grants].tools` list
and configure one native group using the [delegation policy](DELEGATION.md).
Choose the two contributions in the prompt or operator instructions. Only
the scoped file tools from the parent grant are available to each worker.
The advisory reviewer has an empty tool set. A complete, nonblank advisory
reply is required before submitting. An incomplete reply stops the team
for operator reconciliation and retains the worker snapshots and charges.
Advisory dissent can accompany a submission for independent review.
Start with a positive parent turn limit. The group limits must fit within the parent limits and cover both
workers, the advisory reviewer and the lead's correction.

Configure one operator-owned stdio MCP server with the absolute path to the
native `soulsteads-workboard` executable, arguments `["--db", "/absolute/path/to/board.sqlite3", "mcp"]`,
and `env_pass = ["WORKBOARD_API_KEY"]`. Allow `workboard_execute` on that server
and keep its default approval at `deny`. The project's workspace, child root,
and the control files and state must be disjoint. ACP client-supplied MCP,
steering, model overrides, command tools, skills, and peer tools are disabled
for this mode. Use the separately authenticated dashboard viewer and worker
specified by the goal.

The lead can read only the selected epic, submit from the initial assigned
revision, reopen only its independently rejected submission, and submit one
replacement. Include `key`, `expected_revision`, `summary`, and `evidence: []`
in an `issue_submit` proposal. Harness captures the configured file hashes and
attaches the two native group receipts to both submissions. Each receipt
references `harness-group:<group UUID>/<role>` and contains the child session
and SHA-256 of its ordered JSON array of `[path, sha256]` pairs. The parent
journal preserves those pairs and the corresponding bounded snapshot bytes.
Inspect them with the existing `children` command and check the lead's exact
bytes as the independent Workboard reviewer before approving. A native
advisory review has no Workboard authority.

The lead and all three native roles share one cumulative deadline and one
request/tool ledger. Each attempt remains charged, including cancellation or
an unconfirmed effect. A browser may close while its owning ACP connection
continues. If that connection or the process is lost, inspect the original
goal and Workboard records. `/retry`, another prompt on that session, and
`--recover-once` are unavailable for this mode. Start other work only after
the operator reconciles the original effects. Earlier Harness releases refuse
the combined journal record. Existing single-worker goals and standalone
groups retain their original configuration and records.

## Resume the same goal

For foreground review goals, a manual restart can use a complete, attributed
submission receipt already recorded by the configured Workboard writer.
The receipt anchors the selected issue, worker, and report during a fresh
Workboard check. A changed assignment, missing receipt, or replaced report
requires reconciliation. If an interrupted write has an unknown outcome,
inspect Workboard before retrying. A deliberate cancellation still stops
the goal, and the existing deadline and cumulative reservations carry over.
This is the recovery path for an explicit CLI resume.

A rejection observed before its first request reservation can be checked
again on resume. Once a request is reserved, it stays charged. The status
asks for reconciliation if provider delivery is unconfirmed, if the exact
reopen proposal was never attempted, or if Workboard acknowledged the
reopen and the correction remains in progress. Resume makes no new model
request or Workboard write in those cases.


Use `run --session SESSION "Check the goal"` to recover the same goal.
Harness checks Workboard first. While review is pending it returns a status
without another model call. Each session records the verifier identity,
observed revisions, deadline, and cumulative model and tool allowances. It
does not replay recorded effects. Unknown effects or an incomplete journal
block inference instead of silently allowing a new attempt.

After an interruption, an operator or a one-shot launcher can reattach the
foreground review wait before the reviewer acts:

```sh
soulsteads-harness run --session SESSION --wait-for-review ''
```

Use the original Harness config and home. The config must already have
`[goal] wait_for_review = true`. This invocation holds the original session
writer lock and requires a recorded Workboard submission receipt. It checks
the current issue through the viewer and the bound writer while review is
pending. It uses the original deadline and cumulative allowances and makes
zero model requests while waiting. An authorized rejection can start the
usual correction. A lost assignment, revoked permission or unresolved effect
stops the invocation with the observed reason. A deliberate interrupt,
including SIGTERM from a service stop, cancels the goal. Inspect the same
session with `goal-status SESSION` while the owner waits. A service manager can
invoke the command with the same session ID after an unexpected process loss.
The service action confirms process state. Use Harness and Workboard to
confirm the job outcome.

A goal is bound to the first session configured for it. Changes to the
verifier or numeric budgets require a new goal. Restart checks do not create
a second scheduler. This path currently excludes automatic context
summaries, parent-owned delegation and background command jobs so their
requests and effects cannot bypass the goal's envelope.

Use `goal-status SESSION` to inspect the saved state without contacting
Workboard or a model. The last readback time is not a new independent
verification and does not itself authorize another run.
An independently approved report verifies Workboard review and closure.
External effects require separate verification.

## Verify approved artifact bytes

For a foreground goal with a bound Workboard writer and a granted workspace,
set `artifact_paths` to the exact workspace-relative regular files to verify.
For example, set `artifact_paths = ["pricing.py"]` in `[goal]`. Before each
submission, attach a version 1 `artifact` manifest to `issue_submit`. Its
`files` array contains one `{"path":"pricing.py","sha256":"<lowercase SHA-256>"}`
entry per configured file. Review in Workboard applies to the exact submission
and its manifest.

Before completing the goal, Harness checks the approved Workboard submission
through its viewer and bound writer, and compares only the configured files in
the granted workspace with that manifest. Missing evidence, an unsupported
manifest, an unsafe file, or a digest mismatch blocks completion. Reviewers
can inspect the resulting blocker and submit changed bytes for fresh review.
Goals without `artifact_paths` keep report-only review.

`goal-status` displays the historical disposition. For an explicit readback
of a completed goal, Harness requires the original approved Done revision
and checks the current files again without running the model. A changed
revision or artifact produces a blocker while preserving the historical
completion record.

A durable goal session cannot be forked as a conversation. Start a new goal
instead; a fork must not copy evidence without the original goal ownership
and cumulative budgets.

The JSON status includes `disposition_reason`, a bounded reason such as
`independent_review`, the last recorded readback time, and known usage coverage.
Use `--human` for plain-language status, remaining request and tool budgets,
and advisory cancellation eligibility. The human view's last recorded check
may be later than completion and may not have reached Workboard. It cannot
verify an outcome, probe the current owner, grant approval or predict a
wake time. The JSON, text and HTML formats retain their existing meaning.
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

## Recover one foreground owner loss on Linux

To start a new Workboard goal with one automatic recovery attempt, use:

```sh
soulsteads-harness --config ./agent.toml --home ./agent-state \
  run --recover-once "Prepare the initial report and wait for independent review"
```

The command stays in the foreground and prints its session ID. Stop the
**supervisor** with Ctrl-C, SIGTERM or SIGHUP. A hard kill of its child owner
counts as process loss, so send a deliberate stop to the supervisor. The
replacement can start only after the original owner and its descendants
have exited and the original session has a clean recorded submission and
review wait. A graceful exit or cancellation ends the invocation. The
supervisor never relaunches itself. A second owner loss, supervisor exit or
reboot requires the existing operator recovery procedure.

Use the existing foreground review configuration with one bound stdio
Workboard server. Set its command to the absolute path to the native
`soulsteads-workboard` executable and its arguments to
`["--db", "/absolute/path/to/workboard.sqlite3", "mcp"]`. Pass only
`WORKBOARD_API_KEY` and allow only `workboard_execute` on that server. The
database, agent configuration and Harness state must be outside the granted
workspace. The supported local tools are the scoped file tools. This mode uses
independent Workboard reviewers and does not require any approval override.

Recovery retains the original absolute deadline, reservations, exact
submission and grant checks. If the journal or tool effects are uncertain,
the worker's authority changed, or the current review evidence disagrees,
inspect the original session with `goal-status SESSION` and reconcile with
Workboard before trying `/retry`. The replacement uses live Workboard evidence
and can verify an already-approved report without another model request.

See the [Workboard team example](../examples/workboard-team/README.md) for an
operator-run workflow that publishes exact small artifacts from separately
assigned workers and checks their current receipts before independent review.

For goals without Workboard, see [Verify one local artifact](LOCAL-GOALS.md).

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
pending Workboard review and reports the exact reviewer attempt's recorded
state and observation time. Workboard approval still requires its own live
read. The status command reads the journal without restarting parent-owned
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
work can start a model turn. No summary runs before admission. The shorter of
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
commands, MCP, peer sends, checker hooks, or provider-body overrides.
An ask approval is never automatically granted.

- **status** reads just the private enrollment; no model or Workboard calls.
- **pause** stops new admissions and waits offline; an admitted turn can finish.
  **resume** rearms that enrollment and does not launch a process.
- **drain** lets the admitted turn finish, stops admitting new turns, and exits.
  Rearm it after it exits if you want another worker.
- **cancel** permanently revokes the enrollment and cooperatively interrupts
  the active worker. It does not pretend to mark the authoritative goal Done
  or reconcile a tool's effect. Explicit manual recovery is still available.

### Bound context during a goal

Long-running goals can opt in to tool-free in-run checkpoints in the goal
profile before the goal is first recorded:

```toml
[goal.checkpoints]
trigger_bytes = 16384
max_output_tokens = 4096
```

The trigger is at least 4096 bytes and, if `limits.max_context_bytes` is set,
below that limit. The output allowance must be 1–8192 tokens and remains subject
to any lower provider limit. Each summary consumes a request under the original
deadline and token ceiling. A policy change requires a new goal and enrollment.
Only an active single worker can spend these requests, after a complete tool
round. Preflight and manual compaction remain disabled. See
[goal checkpoint limits and recovery](OPERATIONS.md#bound-context-for-a-durable-goal).

### Review a worker's file requests

To review individually scoped `ask` operations from another private terminal,
start the explicitly enrolled worker with `goal-worker run SESSION --review`.
A profile whose only usable file tools require review requires
`--review` to run. Without this flag, the worker denies each `ask` request.
The reviewed worker still has only the enrolled file-tool grants.

```sh
soulsteads-harness --config agent.toml --home "$state" goal-worker run SESSION --review
soulsteads-harness --config agent.toml --home "$state" goal-worker review SESSION
soulsteads-harness --config agent.toml --home "$state" goal-worker approve SESSION REQUEST
# Or: soulsteads-harness --config agent.toml --home "$state" goal-worker deny SESSION REQUEST
```

If `review` reports `no pending review` during startup, the worker has no
published request yet. Checking again leaves worker admission undisturbed.
Use `goal-worker status SESSION` to inspect enrollment separately.

Use the `request` from the current private review output after inspecting the
complete tool operation and arguments. A decision is submitted once for that
exact goal, run and attempt. Oversized or unsafe previews are denied. The worker records the actual
decision through the ordinary journal before an effect. A submitted decision
needs confirmation from the journal and the actual file.
A different request, changed offer, replaced workspace, changed policy or
stopped worker cannot use the decision. Pause and drain do not cancel an
already admitted review. Cancel interrupts it. If the worker stops during a
request, inspect the journal and actual effects before explicit recovery. Keep
the review output private because it can include proposed file contents.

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

To exercise a longer reviewed job against a trusted, running Chat Completions
server, use the local server's URL and exact served model. The fixture sends
synthetic content, uses no model credential, and checks `GET /v1/models`
for readiness. Only the private Workboard receives its temporary viewer key.

```sh
python3 -B tests/fixtures/real_goal_worker.py \
  --harness /path/to/soulsteads-harness \
  --workboard /path/to/soulsteads-workboard \
  --base-url http://127.0.0.1:8000/v1 --model MODEL_ID \
  --reviewed-checkpoints
```

The fixture approves only the six expected linked file reads, in order,
and one exact write of the random final code. It requires at least one
completed and reused checkpoint. Each observed request, including the
last one held locally after the write, must have a durable reservation.
After the worker is killed, a second Workboard identity checks the file
and approves the submission. A fresh worker must verify it with zero new
model requests and leave the artifact and its modification time unchanged.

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
