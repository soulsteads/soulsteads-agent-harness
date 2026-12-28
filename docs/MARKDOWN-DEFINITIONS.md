# Agent identities and workflows

Use [`AGENT.yaml`](../examples/teammates/reviewer/AGENT.yaml) to define an
agent you can assign work to, `AGENTS.md` for project guidance, and
`WORKFLOW.md` or `WORKFLOW.yaml` for the steps to follow. The Harness can inspect an identity
or a complete linear v1 workflow offline. Inspection never contacts a model,
creates a session, runs a verifier or grants access.

## Define an agent

Save this file as `teammates/reviewer/AGENT.yaml` in an operator-controlled
directory. The entry in `instructions` is a YAML literal block, so you can
write Markdown inside it.

```yaml
version: 1
id: reviewer
display_name: Quinn
role: Release reviewer
description: Check a change against its acceptance criteria and release evidence.
purpose: Help maintainers decide whether a release is ready.
personality: Curious and candid about uncertainty.
communication_style: Lead with the decision and cite the relevant checks.
values: [Independent review, Reproducible evidence]
expertise: [Installation, Restart recovery]
boundaries:
  - Leave publication to the maintainer.
instructions: |
  ## Review checklist

  1. Compare the requested outcome with the recorded test results.
  2. Identify missing checks and explain what remains to be tested.
```

| Fields | Meaning |
| --- | --- |
| `version`, `id` | Required. Version 1, and a stable ID matching the role directory. Use 1–64 lowercase ASCII letters, digits, underscores or hyphens. Keep this ID when the display name changes. |
| `description` | Required. A short routing summary for an explicitly configured coordinator. Omit sensitive details. |
| `instructions` | Required. Nonblank instructions for the worker. |
| `display_name`, `pronouns`, `emoji`, `role` | Optional single-line identity fields. |
| `purpose`, `personality`, `communication_style` | Optional text, including multiline text. |
| `values`, `expertise`, `boundaries` | Optional lists of 1–16 single-line strings each. |

Quote IDs and other strings that YAML would read as numbers, booleans or
null. For a directory named `123`, write `id: "123"`.

The summary, single-line fields and list entries are each limited to 256
UTF-8 bytes. Files are limited to 16 KiB. Unknown fields are rejected.
Credentials, provider settings, permissions and workspace grants belong in
the operator configuration. Boundaries describe how the agent should behave.
Use actual Harness permissions to enforce access limits.

The same ID can identify the Home, the Harness worker and its Skillstore
profile. Each product still requires its own explicit configuration and
authorization. Point both the role directory and `[agent].id` at the same
identity. Changing a display name does not move session state to another ID.

## Review and pin the identity

Read the entire file before authorizing it. Inspect the selected bytes with

```sh
soulsteads-harness teammates inspect --root ./teammates reviewer
```

The JSON reports the ID as `name`, an optional `display_name`, the routing
description, version, relative path and SHA-256. It omits the private
instructions and personality. Put the following settings in a worker TOML
next to the `teammates` directory. Keep the provider and limits from your
[working agent config](START-HERE.md).

```toml
[agent]
id = "reviewer"

[agent.definition]
format = "yaml"
sha256 = "REPLACE_WITH_INSPECTED_SHA256"
```

Replace the placeholder with the reviewed file's 64 lowercase hexadecimal
digits. Keep the TOML outside the agent's writable files. Keep the
`teammates` directory disjoint from granted and effective workspaces and
from command write roots. No identity is loaded without a pin.

Before each new engine or A2A turn, Harness verifies the exact bytes. A
missing, linked, malformed or changed definition prevents inference. The
worker receives its ID, chosen identity fields and instructions after the
other configured instruction sources. The short routing description, file
path and hash stay out of that text. The public A2A card is unchanged.

After any edit, including a metadata-only change, review the document,
inspect it again and update the pin. Restart A2A workers and start a new
context. The session identity includes the complete reviewed document.

## Existing Markdown roles

A versioned `teammates/reviewer/AGENT.md` remains supported.

```markdown
---
type: Agent
description: Review one change against its acceptance criteria.
x-soulsteads-agent:
  version: "1"
  name: reviewer
---
Cite evidence for each finding and report anything you could not verify.
```

Existing pinned workers still receive the original body verbatim. Legacy
two-field Markdown roles with only `name` and `description` can be inspected
but cannot run. The plural `AGENTS.md` is never a role candidate.

With just one of the supported files, the format is optional. If both
exist, choose `--format yaml` or `--format markdown` when inspecting and
set the matching `format` in the operator pin. The same rule applies to
coordinators. Harness never substitutes a different file after an error.
To migrate, write the YAML identity, inspect and approve it explicitly,
then retire the old file when all workers have switched.

## Give a coordinator routing hints for configured A2A peers

Use `teammates inspect` to review the definition, then pin the whole file in the
coordinator's TOML. For a configured `[a2a_peers.reviewer]`, place it at
`teammates/reviewer/AGENT.yaml` next to the **coordinator's** TOML. The file must be
a v1 agent whose ID is exactly the peer alias. Copy the inspected digest:

```toml
[a2a_role_definitions.reviewer]
format = "yaml"
sha256 = 'REPLACE_WITH_INSPECTED_SHA256'
```

The map is optional. It accepts only aliases already in `a2a_peers` (at most
eight) and requires a separate `a2a_send` grant in `grants.tools`. It is not
available with `goal.independent_reviewer`. This first routing profile also refuses
operator or client MCP and plugin configurations before starting a connector. No path,
endpoint or credential
override is accepted. Keep the coordinator TOML and role files operator-controlled;
the `teammates` root must be disjoint from both granted and effective workspaces
and from declared command write roots. The loader refuses symlinks and hardlinked
files, and refuses a stale pin before contacting the model.

`a2a_send` exposes only each opted-in alias and its bounded description in the
`peer` parameter description, alongside any existing `a2a_preferences`. Do not
put secrets in descriptions: the coordinator's model sees them. The hint loader
does not send the role body, pin, path, or peer connection settings to the model.
Hints do not select or grant peers, waive send approval, change task readback, or
control the independent worker's instructions. The worker can pin its own role
separately with `[agent.definition]`.

Adding, removing, or reapproving a hint changes the session's existing grant
identity, even if the edit does not change the rendered description. Review the
whole file and update the pin after any edit. Start a new session or use the
existing explicit grant-change acknowledgement where supported; resuming the
old context never silently adopts the change.

## Define a workflow

Choose **one entry file per directory**. Both formats describe the same
ordered work. Use [`WORKFLOW.yaml`](../examples/workflows/review-yaml/WORKFLOW.yaml)
to keep everything in one document, or [`WORKFLOW.md`](../examples/workflows/review-markdown/WORKFLOW.md)
to introduce a set of linked Markdown steps. The Harness refuses a directory
that contains both names, even if one is a broken link.

### One YAML file

```yaml
version: 1
title: Review a release candidate
steps:
  - id: check
    requires: [checks_recorded]
    instructions: |
      The Linux package passed. The macOS job is queued.
      Which platform still needs a result? Reply with just its name.
  - id: decide
    requires: [decision_recorded]
    instructions: |
      Both Linux and macOS results are required. Only Linux has passed.
      Reply HOLD if a result is missing, otherwise reply READY.
```

The list order sets the execution order. The last item ends the workflow.
Each item has exactly three fields. Give it a unique `id`, a list of required
checks in `requires`, and nonblank text in `instructions`. Each step starts
a fresh session. Include the facts that step needs in its own instructions.
An earlier reply does not become the next prompt.

### Markdown with linked steps

Save the following as `WORKFLOW.md`. The text below the front matter is
an overview for readers. A worker receives only the body of its current step.

```markdown
---
version: 1
title: Review a release candidate
start: ./steps/check.md
---
# Release review

Identify missing platform results before making a release decision.
```

The [first step](../examples/workflows/review-markdown/steps/check.md)
uses `requires: [checks_recorded]` and `next: ./decide.md` in its front
matter. The [last step](../examples/workflows/review-markdown/steps/decide.md)
uses `requires: [decision_recorded]` and `end: true`.
Follow each link relative to the file that contains it.

### Shared rules

- Both formats accept `version: 1`, optional `title` and `description`,
  and exactly one of `steps` or `start`. You can also use inline steps in
  Markdown front matter or point a YAML entry at Markdown steps.
- A workflow has 1–32 steps. Each step requires 1–8 distinct gate IDs.
  Use the same ID syntax as for agents. A gate names an operator-supplied
  check. Keep expected replies, artifact pins, credentials and tool grants
  outside the workflow.
- Use UTF-8 files up to 16 KiB each. Use YAML 1.2 with unique string keys.
  Anchors, aliases, tags and merge keys are rejected. Markdown documents
  have front matter between two lines containing `---` and a nonblank body.
- Linked step paths use literal, relative ID components and a `.md` suffix.
  A step must have exactly one of `next` or `end: true`. Absolute paths,
  parent traversal, cycles, symbolic links and hardlinked files are rejected.
  Workflows run sequentially. Branching and parallel steps are unsupported.

## Inspect a workflow route

```sh
soulsteads-harness workflows inspect --root ./workflows/review \
  --known-gate checks_recorded --known-gate decision_recorded
```

For the examples in this repository, substitute
`./examples/workflows/review-yaml` or `./examples/workflows/review-markdown`
for `./workflows/review`. Supply every required gate, including those on the
last step. `--known-gate` only checks names. The command prints step
locations, required gates and digests without disclosing the prompts.

The entry digest covers the exact bytes of the chosen file. A linked
step digest covers the entire step file. For an inline step, the location
is a fragment such as `WORKFLOW.yaml#check` and its digest covers the
UTF-8 instructions decoded from YAML. The entry digest also covers every
ID, gate list, comment and formatting choice. Review and inspect again
after editing a file or switching formats.

The route digest uses the NUL-terminated ASCII tag
`soulsteads-workflow-route-v1` for Markdown or
`soulsteads-workflow-yaml-route-v1` for YAML. Append the entry digest,
then each location and step digest in order, with a NUL after each field.
Use lowercase hexadecimal digests and hash the result with SHA-256.
Existing Markdown routes retain their original pins.

### Existing namespaced Markdown definitions

Harness still reads the original extension blocks shown below. Keep
`version` quoted in the `x-soulsteads-workflow` block.

Example `workflows/review/WORKFLOW.md`:

```markdown
---
type: Workflow
title: Review one change
x-soulsteads-workflow:
  version: "1"
  start: ./steps/check.md
---
Review one pinned change and report the disposition.
```

Example `workflows/review/steps/check.md`:

```markdown
---
type: Workflow Step
x-soulsteads-step:
  requires: [checks_recorded]
  next: ./decide.md
---
Record which checks ran and their outcomes.
```

Example `workflows/review/steps/decide.md`:

```markdown
---
type: Workflow Step
x-soulsteads-step:
  requires: [decision_recorded]
  end: true
---
Explain the disposition and cite the evidence.
```

## Run a pinned linear workflow (experimental)

Use an explicit tool-less worker TOML with non-streaming Chat Completions (`openai-compat`). It may continue to pin its `AGENT.yaml` identity as above. For a smoke test, replace the example step bodies with instructions to reply with the lowercase name of the first and second Gregorian months, respectively, and nothing else. Review and inspect the revised route, then copy its `route_sha256`:

```sh
soulsteads-harness --config ./reviewer.toml --home ./pilot-state \
  workflows run --root ./workflows/review --route-sha256 "$reviewed_route_sha256" \
  --expect 'checks_recorded=january' --expect 'decision_recorded=february'
```

`--expect` binds one exact, nonblank, single-line UTF-8 reply of at most 256 bytes to each distinct required gate. It splits at the first `=`; spaces and any further `=` characters are literal. One binding can cover a gate name reused on several steps, but every occurrence is checked against that step’s fresh reply. Missing, duplicate, malformed, and unused bindings are refused. Do not use secrets as literals: command-line arguments are visible to the shell and can be visible to local process inspection.

Some providers include leading line breaks in their final text. For example,
if the recorded reply is two newlines followed by the word `january`, pass
`--expect-json 'checks_recorded="\n\njanuary"'`. The value after the first
`=` must be a JSON string. Use JSON escapes for newlines, carriage returns
and tabs. The decoded string must be nonblank and at most 256 UTF-8 bytes.
Choose one binding per gate. Both forms compare the original answer exactly,
including every space and line break. Changing the expected bytes on resume
invalidates the previous approval.

The Harness checks the entire 1–32-step route and pin before opening worker state or contacting the provider. Each step gets a fresh ordinary session. Its only task input is its own admitted Markdown body; the entry body, later step, prior reply, and CLI expectations are not inserted. The role's normal system instructions still apply. The command refuses configurations with tools, workspace, MCP/plugins, skills, goals, delegation, an enabled `before_stop` hook, trusted launch, A2A or other effect-bearing options. It never strips a grant to make a config fit. All turns share one `[limits].deadline_secs` budget. SIGINT and SIGTERM cancel through the engine; the command waits for the active turn's normal cleanup. No steering, retries, scheduling, or A2A dispatch are provided. Resumption is opt-in as described below.

A reply gate compares the finished tool-free reply byte for byte, without trimming. Every step still needs one complete, nonblank model reply, even if all its gates verify artifacts. Every gate on a step must pass before the next step starts.

### Check a local artifact independently of the reply

An operator can bind a named gate to the exact bytes of an existing local artifact instead of a model reply. For example, use the first gate in the route above to check a reviewed receipt prepared outside the workflow:

```sh
soulsteads-harness --config ./reviewer.toml --home ./pilot-state \
  workflows run --root ./workflows/review --route-sha256 "$reviewed_route_sha256" \
  --artifact-root ./reviewed-evidence \
  --expect-artifact "checks_recorded=receipts/checks.json=$reviewed_receipt_sha256" \
  --expect 'decision_recorded=february'
```

Use `--expect-artifact GATE=PATH=SHA256` once per artifact gate, and set one explicit local `--artifact-root` for those bindings. Each gate gets exactly one binding, either reply or artifact. A path must be relative, at most 256 ASCII bytes and eight components, with no empty or dot-leading components. Components may contain letters, digits, `.`, `_`, or `-`. Use a reviewed lowercase 64-character hex digest of the raw file bytes. The workflow and model never pick the path or expected digest.

The Harness reads and rechecks the file when its gate is evaluated, after the step's model turn. It requires a regular, single-link file of at most 16 KiB, with no symlinks in its path. Missing, unsafe, changed-during-read, or different bytes fail the gate, even if the model says it passed. Reusing an artifact gate on another step causes another check. An artifact match proves only that the named local file had the pinned bytes when checked. It does not prove who produced it, how fresh it was, what its contents mean, or that a reported operation succeeded.

The JSON report includes the attempted step/session/run IDs and gate statuses. `verification` distinguishes `reply_contract_only`, `local_artifact_contract_only`, and `reply_and_local_artifact_contracts`. Artifact bytes, paths, and expected digests are not sent to the model or included in the report. A run without `--run-id` has no workflow journal.

### Start, inspect, and resume a durable run

On Linux, pass a new lowercase UUIDv4 as `--run-id` to opt in. Set `--stop-after N` (1–32) to return cleanly after up to N verified steps; omit it to run until completion or failure. For example, to pause the two-step reply workflow above after its first step:

```sh
# Generate a fresh lowercase UUIDv4 once and retain it as run_id.
run_id=$(uuidgen --random)
soulsteads-harness --home ./pilot-state --config ./reviewer.toml \
  workflows run --root ./workflows/review --route-sha256 "$reviewed_route_sha256" \
  --run-id "$run_id" --stop-after 1 \
  --expect 'checks_recorded=january' --expect 'decision_recorded=february'

soulsteads-harness --home ./pilot-state \
  workflows status --agent reviewer --run-id "$run_id"

soulsteads-harness --home ./pilot-state --config ./reviewer.toml \
  workflows resume --root ./workflows/review --route-sha256 "$reviewed_route_sha256" \
  --run-id "$run_id" \
  --expect 'checks_recorded=january' --expect 'decision_recorded=february'
```

Use the configured agent ID with `status`. A checkpoint reports `ready` with the next step index (zero-based). On resume supply the same route, provider/worker policy, and gate bindings, including the same artifact root for artifact gates. Durable runs use a direct HTTP(S) provider URL with no user info, query, or fragment and ignore ambient HTTP proxy settings. A checkpoint does not reset the original deadline: elapsed time while the process is stopped or the host is suspended counts. The v1 clock survives process restarts on the same Linux boot; it refuses continuation across a host reboot or when the clock identity cannot be established. No config or provider call is needed for status. Exit zero from `status` means the journal was readable, not that the workflow passed; check `status` in the JSON.

The Harness reserves each attempt in the workflow owner journal before dispatch. After reading back the linked child and checking its gates, it syncs the proposed decision and rechecks the deadline before recording a separate confirmation. The confirmation attests that the decision was already synced and admitted; an unconfirmed proposal cannot advance the workflow. A failed decision sync or a deadline before confirmation leaves the reservation unresolved, not complete. A crash after a durable decision leaves that step verified. A reservation with no durable decision reports `reconciling` when no writer holds the run; it never causes a retry or skips the step, even if the ordinary child journal says it completed. An incomplete or unsupported owner journal is refused without repair. There is no reconciliation command or automatic retry in v1. A passed final decision completes the workflow; a failed decision is terminal. Repeating resume of a completed run with the same authority returns its recorded result without inference.

The owner journal lives alongside ordinary journals but starts with a different header; ordinary run, load, observation, receipt, and compaction paths cannot use it. Existing sessions are not migrated. It records reservation IDs and gate decisions, not operator reply literals or artifact inputs; the usual child journals still contain model prompts and replies. Artifact matches are historical checks of bytes at the gate, not proof of authorship, freshness, or an external action.
