# Run a task after closing the terminal

Use `background` with the source build on Linux or macOS. The native
Harness worker makes the model requests, handles tools, checks permissions
and records the same session journal as `run`. Closing the launcher or a
status viewer leaves the worker running. You can come back from another
terminal under the same OS account to inspect progress, steer the run or
review a tool request.

A worker runs once. If a logout policy, host shutdown or container stop kills
it, inspect the journal before continuing. There is no automatic restart
or replay. In containers, use a long-lived service and persistent private
storage. A one-shot container that exits with the launcher also stops its
worker. See the [container walkthrough](container-image.md#run-a-background-task)
for running the launch and controls with `docker exec` or `podman exec`.
For an independently verified objective use the separate
[Workboard](WORKBOARD-GOALS.md) or [local artifact](LOCAL-GOALS.md) workflow.

## Prepare a profile

Use an existing configuration or save this example as `agent.toml` outside
the workspace. Substitute an existing absolute workspace directory and the
model ID offered by your server. Keep the session home outside that directory.
Start with a disposable workspace.

```toml
[agent]
id = "research"
instructions = "Check the assigned files. Report what you verified and what remains uncertain."

[provider]
kind = "openai-compat"
base_url_env = "HARNESS_BASE_URL"
model = "your-served-model"
# api_key_env = "HARNESS_API_KEY"
read_timeout_secs = 180

[grants]
workspace = "/absolute/path/to/project"
tools = ["read_file", "list_dir", "write_file"]
approval = { write_file = "ask" }

[limits]
deadline_secs = 7200
max_turns = 80
max_tool_calls = 100
max_context_bytes = 60000
auto_compact_bytes = 36000
compaction_max_output_tokens = 4096
max_session_tokens = 400000
```

For local inference, set `HARNESS_BASE_URL` to your Chat Completions base URL,
for example `http://127.0.0.1:8000/v1`. For a hosted model, use the provider's
HTTPS base URL, uncomment `api_key_env` and supply that variable through the
launch environment. A provider that uses the supported Responses protocol
requires `kind = "openai-responses"` and a key. Check the
[provider limits](PROTOCOLS.md) for the chosen model. The endpoint receives
the conversation and any approved tool results. Check the intended
destination offline before sharing project data.

```sh
export SOULSTEADS_HARNESS_CONFIG="$PWD/agent.toml"
export HARNESS_BASE_URL=http://127.0.0.1:8000/v1
soulsteads-harness context preview --destination --format json "Read a test file"
soulsteads-harness capabilities
```

These are example ceilings. The default run deadline is 300 seconds. A
pending approval also consumes that time. A provider read timeout applies
while waiting for data. Automatic checkpoints use additional paid requests
on supported histories. Set ceilings to match the model and your budget.
A session token ceiling checks reported usage before the next request and
may stop the run when usage is missing. See
[context and budgeting](OPERATIONS.md#context-checkpoints-and-usage).
Background mode uses the profile as written. It grants no extra tools or
automatic permission to write. Keep OAuth MCP slots and trusted launches
in their supported foreground workflows.

## Start and return later

```sh
printf '%s\n' 'Read notes.txt and draft report.txt with the main findings.' |
  soulsteads-harness background start --label 'Review notes' -
soulsteads-harness background list --limit 10
soulsteads-harness background wait TASK_ID --follow --seconds 300
soulsteads-harness background status TASK_ID
```

Replace `TASK_ID` with the returned `id`. Use the same profile, account and
`--home` selection for every command. A label is optional and visible in
the list. Leave private information out of it. Use `-` to keep the task or
correction out of shell history and process arguments. The worker receives
a private pipe handoff and checks the profile digest before accepting it.

- `accepted` confirms that a detached worker claimed its lease. Check its
  status for startup failures, provider errors and the final outcome.
- The launcher gives the private handoff and acknowledgement up to five
  seconds total. If `start` returns `unconfirmed`, keep the returned ID
  and run `background status TASK_ID` before launching anything again.
  A worker that received the complete handoff can claim its lease and run
  after the launcher returns. If the first lookup finds no receipt, check
  again. An absent receipt can mean the worker is still starting. `start`
  reports both launch outcomes as JSON. Check `status` when scripting it.
- `wait` returns at pending operator input, completion or the viewer's
  time limit. `wait_expired: true` leaves the task active. With `--follow`,
  each progress update and the final observation are separate JSON lines.
- `progress` shows the session and run IDs, phase, timestamp, working model
  requests and replies, tool attempts, results, denials and checkpoints.
  Token totals include only working replies with both usage fields. Compare
  `usage_reports` to `model_responses`. Check `show SESSION_ID` for session
  accounting including summaries and other actors.
- List and ordinary status omit prompts, decision details and replies.
  Keep `--review` and `--result` output private. The worker stores owner-only
  receipts beneath the Harness home in `agents/AGENT/background/TASK_ID`.
  The journal remains authoritative for effects.

Use [`work`](LIFECYCLE.md#inspect-current-project-work) to find live,
waiting, or interrupted work in one project and see the relevant inspection
command.

## Review or steer the active task

```sh
soulsteads-harness background status TASK_ID --review
soulsteads-harness background steer TASK_ID 'Include a section on unanswered questions.'
soulsteads-harness background steer-status TASK_ID FOLLOWUP_ID
soulsteads-harness background approve TASK_ID REQUEST
soulsteads-harness background wait TASK_ID --seconds 90 --result
```

Read the entire pending action and substitute its `review.request` for
`REQUEST`. To reject it use `background deny TASK_ID REQUEST`. Each code
is tied to the task, run, attempt and displayed operation. One decision
can win. A later request needs a new review. If a proposal cannot be
displayed in full, Harness refuses it. Denying one operation lets the
model respond to the refusal. To stop the whole task, use
`background cancel TASK_ID` and check status again.

Steering queues up to 8 KiB of correction text for the exact live run.
A queued correction takes effect at an eligible model boundary. It does
not change a tool request already awaiting a decision. Deny that request
if the correction changes what should happen. Check the returned
`followup_id` with `steer-status`. An injected correction is part of model
input. An interrupted run can leave a correction undelivered. A completed
run refuses new corrections even if a later run reuses its session.

## Answer an operator question

To let a detached task ask for clarification, add `ask_operator` to the
profile's `grants.tools`. For example, a read-only task can use:

```toml
[grants]
workspace = "/absolute/path/to/project"
tools = ["read_file", "ask_operator"]
```

Keep the Harness home and profile outside the tool workspace. The same grant
can enable [interactive terminal questions](START-HERE.md#answer-an-agent-question).
ACP additionally requires [form negotiation](PROTOCOLS.md#answer-a-numbered-operator-question).
Each detached task can ask
up to four single-line questions, each with two to four numbered choices.
As with file approvals, waiting uses the original task deadline.

When `status` or `wait` reports `needs_input`, use `question` in a private
terminal to see the exact active question and choices. Use its `request`
and one displayed number to answer.

```sh
soulsteads-harness background question TASK_ID
soulsteads-harness background answer TASK_ID REQUEST 2
soulsteads-harness background wait TASK_ID --seconds 90
```

Only a numbered selection reaches the model. Use questions for task
clarification and keep secrets out of prompts and choices. An answer
applies once to the exact task, profile, run and attempt. A subsequent
file action still follows the existing tool grant and approval policy.
`answer_submitted` confirms the choice was queued. Inspect the journal to
see whether the worker used it. Ordinary status, list and wait omit question
text and choices.

To stop while a question is pending, use `background cancel TASK_ID` and
check the terminal status. A cancelled or timed-out question delivers no
choice. If the worker is killed, inspect the interrupted journal before
starting any continuation. An old question remains tied to its original run.

## Inspect and continue

```sh
soulsteads-harness background status TASK_ID --result
soulsteads-harness show --human SESSION_ID
soulsteads-harness background start --session SESSION_ID 'Verify report.txt against notes.txt.'
```

The commands report JSON. A successful status lookup does not imply that
the agent succeeded. Check `terminal` and `status`. A completed task can
still report tool denials. Verify the actual files or checks. The optional
reply is terminal-safe and limited to 32 KiB. `result_truncated` indicates
that the original journal has more.

For `failed`, `limit_exceeded`, `timed_out`, `blocked` or `cancelled`, inspect
the last phase, error code and journal. Cancellation is cooperative and
does not undo an effect. For `interrupted` (worker lost its lease) or
`uncertain`, reconcile any open or unknown effect in the foreground
before proceeding. Never assume a missing reply means a write did not
happen. [Operator recovery](OPERATIONS.md) describes how to inspect
an attempt and acknowledge interrupted work. An explicit continuation
gets a new task ID and run ID. Existing session history, grant checks and
recorded usage still apply.

## Repeat the continuity test

From a source checkout, select an authorized Chat Completions endpoint and
a model that reports usage and supports tool calls. This test sends real
requests. It can incur provider charges. Use the installed source build.

```sh
export HARNESS_BASE_URL=http://127.0.0.1:8000/v1
python3 tests/fixtures/background_continuity.py \
  --binary /absolute/path/to/soulsteads-harness \
  --model your-served-model --summary-tokens 4096
```

For an authorized HTTPS endpoint requiring a key, set `HARNESS_API_KEY`
privately and add `--use-key`. The test does not send that key by default.
It creates nine linked files with random names and a disposable home.
The test driver approves each exact expected read, queues a correction
during the first review, checks at least two automatic checkpoints and
approves one exact corrected write. It reopens the session, requires the
exact answer with no new tools and verifies that the original history
remains intact. The temporary state is then removed. No file from your
current project is supplied to the model.

In one Linux run with that allowance, qwen4, qwen38 and
halogen-qwen3.8-flash-next each completed three checkpoints and all ten
tool operations, then recalled the 21-character result exactly. This is a
bounded local continuity test. Model behavior varies. Earlier trials with
a lower allowance included missing checkpoints and an unexpected next
filename. The driver rejects a wrong proposal before approving it. The
test does not cover a host reboot or certify any hosted provider.
