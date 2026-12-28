# Local Markdown definitions

The Harness can inspect a selected `AGENT.md` or a complete linear v1 `WORKFLOW.md` route before you configure a model or start a session. The `inspect` commands are read-only: they do not activate a role, run a workflow, launch a verifier, create a session, or grant permissions. Use operator-controlled directories, not definitions supplied by the project you are reviewing.

## Inspect a teammate role

```sh
soulsteads-harness teammates inspect --root ./teammates reviewer
```

The command reads exactly `teammates/reviewer/AGENT.md`. It reports the name, description, version, relative path, and SHA-256 of the file. It doesn't include the private instruction body in the report. A versioned name must match the selected directory exactly. Legacy definitions containing exactly `name` and `description` still work for inspection; a malformed versioned definition is not treated as legacy.

Example `teammates/reviewer/AGENT.md`:

```markdown
---
type: Agent
description: Review one change against its acceptance criteria.
x-soulsteads-agent:
  version: "1"
  name: reviewer
---
Cite the evidence for each finding and report anything you could not verify.
```

## Pin a v1 Agent definition for a worker

After reviewing the whole document, copy the inspection result's `sha256` into
the independent worker's operator TOML. For `[agent] id = "reviewer"`, put the
reviewed file at `teammates/reviewer/AGENT.md` **next to that TOML** (relative to
the current directory if the TOML was given as a bare filename).

```toml
[agent.definition]
sha256 = 'REPLACE_WITH_INSPECTED_SHA256'
```

Replace the placeholder with exactly 64 lowercase hexadecimal characters. There
is no path override or discovery, and an A2A caller cannot select the definition.
Keep the TOML and definitions in an operator-controlled location. When a
worker has file tools, keep its `teammates` directory disjoint from both the
granted and effective workspaces and from command write roots. Without
the pin, `AGENT.md` is ignored.

The worker checks the exact bytes at A2A startup and when building each turn.
It refuses missing, unsafe, malformed, legacy, or digest-mismatched files before
any model request. The prompt gets only the unchanged Markdown body, after the
existing `agent.instructions` and `agent.instructions_files` (in configured
order). Frontmatter and the digest are not model instructions. The definition
does not change provider, workspace, tools, permissions, peer configuration, or
the public agent card.

The session's existing instruction identity also binds the whole reviewed file,
not just the body. To approve any edit, even one that changes only metadata,
review and inspect again, update the pin, and restart the A2A worker. Start a new
context: A2A refuses to resume a context pinned to the prior definition. Legacy
definitions remain inspectable but cannot be used for this runtime binding.

## Give a coordinator routing hints for configured A2A peers

Use `teammates inspect` to review the definition, then pin the whole file in the
coordinator's TOML. For a configured `[a2a_peers.reviewer]`, place it at
`teammates/reviewer/AGENT.md` next to the **coordinator's** TOML. The file must be
a v1 Agent whose name is exactly the peer alias. Copy the inspected digest:

```toml
[a2a_role_definitions.reviewer]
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

## Inspect a workflow route

```sh
soulsteads-harness workflows inspect --root ./workflows/review \
  --known-gate checks_recorded --known-gate decision_recorded
```

The command follows `start` in `WORKFLOW.md`, then each step's `next` relative to the file that declares it. The result gives the ordered step paths, required gate names, and the SHA-256 of each document. Every required gate must appear in the supplied list, including gates on the terminal step. `--known-gate` only checks spelling against names you supplied. It does not bind a verifier, check a result, or admit the workflow for execution. Branches, loops, parallel steps and v2 are not supported by this command.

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

Both commands use bounded UTF-8 Markdown with YAML 1.2 frontmatter and a nonblank body. They reject documents larger than 16 KiB, duplicate keys, tags, anchors, aliases, and merge keys. A workflow must reach `end: true` within 32 distinct steps. Each step names one to eight distinct gates. Use literal relative paths: no traversal, symlinks, hardlinked documents, or path substitutions. Ordinary links and unrelated metadata do not affect the route. `AGENTS.md` and `SKILL.md` are unchanged.

An `inspection_only: true` result describes the bytes read and rechecked during inspection. `route_sha256` pins the entire ordered route, including metadata-only edits. It is SHA-256 of the NUL-terminated ASCII tag `soulsteads-workflow-route-v1`, then the entry's lowercase hex SHA-256, then each step's relative path and lowercase hex SHA-256 in route order, with a NUL after each field. Review and inspect again after any edit. An inspection report is not proof that a worker is available, a gate passed, or a workflow ran.

## Run a pinned linear workflow (experimental)

Use an explicit tool-less worker TOML with non-streaming Chat Completions (`openai-compat`). It may continue to pin its role's `AGENT.md` as above. For a smoke test, replace the example step bodies with instructions to reply with the lowercase name of the first and second Gregorian months, respectively, and nothing else. Review and inspect the revised route, then copy its `route_sha256`:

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
