# Operator guide

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

This is the day-to-day reference for the person who owns a Harness
installation. Use the [first-run walkthrough](START-HERE.md) if you have not
yet installed the CLI or completed a first task. Each procedure below keeps
the selected configuration, workspace, session and tool authority explicit.

| When you need to... | Read |
| --- | --- |
| Review effective grants or approval behavior | [Configuration and approval](#configuration-and-approval) |
| Select a trusted workspace and command boundary | [Workspace and commands](#workspace-and-commands) |
| Continue after a cancellation, crash or uncertain effect | [Recovery](#recovery) |
| Leave one task running and respond to approval requests later | [Background tasks](BACKGROUND.md) |
| Understand checkpointing, model limits and usage | [Context, checkpoints and usage](#context-checkpoints-and-usage) |
| Review model usage and tool outcomes across sessions | [Review local usage statistics](#review-local-usage-statistics) |
| Connect an authenticated ACP client | [Serve ACP over WebSocket or HTTP](#serve-acp-over-websocket) |
| Inspect a goal without starting work | [Inspect a durable goal](#inspect-a-durable-goal) |
| Watch recorded status or an approval wait | [Reconnect to one run's recorded status](#reconnect-to-one-runs-recorded-status) · [Observe approval waits without taking control](#observe-approval-waits-without-taking-control) |
| Cancel an interactive turn | [Stop an interactive turn](#stop-an-interactive-turn) |
| Verify builds or package an authorized release | [Verify on Linux without credentials](#verify-on-linux-without-credentials) · [Distribution](#distribution) |
| Inspect a pinned MCP server's OAuth metadata | [Check a pinned MCP server's OAuth metadata](#check-a-pinned-mcp-servers-oauth-metadata) |

Keep the full session journal private. Read-only status and evidence are
observations; they are not permission to replay a mutating action. Examples
that require a particular platform, opt-in policy or qualification build
retain those conditions in their own sections.

## Configuration and approval

Use one TOML config per agent. Select it with `--config` or
`SOULSTEADS_HARNESS_CONFIG`. Use absolute paths for the workspace and data home. Instruction files and
skill roots may be relative to the config directory. The [annotated sample](../examples/agent.example.toml) lists common
keys. Unknown keys are errors. Use `capabilities` with your config to see
effective tools and limits. Keep the config, instruction files, state home and
skill/MCP packages outside the agent's writable roots.

Grant tools individually. Approval values are `allow`, `ask` and `deny`.
`chat` and `run --ask-tty` ask at the controlling terminal. ACP delegates the
decision to the editor. An `ask` call without an approver is denied.
`run --approve-ask` approves every ask for that invocation, so use it only
when you intend to authorize the entire set of possible calls. Command and
background job starts default to `ask`. Independent A2A send requires
`ask` or `deny`. `[hooks.before_tool]` can raise approval floors by effect
(`read_only`, `mutating`, `unknown`) across workers and checkers. The floor
does not prevent MCP process startup or discovery.

### Approval shadow evaluation (opt in)

Shadow evaluation is off unless you add `[hooks.approval_shadow]`. Even with
the table present, `run`, `chat`, ACP, and A2A do not call the decision model.
Run the evaluator explicitly on a finished text-only run to compare a model's
recommendations with recorded approval decisions, without executing tools,
changing approvals, or writing to the session journal.

```toml
[hooks.approval_shadow]
mode = "shadow"
base_url = "http://127.0.0.1:8080/v1"
model = "local-decision-model"
tools = ["read_file", "list_dir"]
policy = "Recommend approval only for workspace reads directly needed by the task. Flag credential and private-data paths as high risk."
```

```sh
soulsteads-harness --config agent.toml --home /path/to/harness-state \
  approval-shadow SESSION_ID --run RUN_ID
```

Use the session and exact run ID from `show`. Only recorded approval requests
for selected built-in reads that still require `ask` under the current config
are eligible. Unconditionally allowed tools, hard denies, and checker calls
are excluded. The command reviews at most the first eight eligible requests;
`eligible` reports the total before that cap. Only calls with one relative
`path` argument are sent. The judge receives the policy text, the run's user
task, and the proposed tool name and path. It does not receive file contents,
tool results, attachments, or conversation history. Runs with images or
injected follow-ups are not supported. Use only a trusted local model endpoint
that does not relay private inputs. The evaluator requires a numeric loopback
HTTP address and does not use proxies, redirects, or the working model as a
fallback. Use a separate local judge service on its own port. The evaluator
rejects the configured working provider's loopback port (including localhost
aliases) and an exact match to the provider endpoint recorded in the session.
These checks do not identify network aliases, shared processes, or the
judge's upstream behavior. The operator is responsible for using a separate
trusted local service that will not relay or retain private input.

The JSON report contains the original approval source and decision alongside
`would_approve`, `uncertain`, `high_risk`, or a bounded skip/failure status.
It omits task text, paths, model prose, and provider error bodies. Headless
denials (`no_approver` or `no_tty`) and blanket CLI approvals are not human
labels. `tty_always` includes both the first terminal “Always” choice and later
uses of that session rule, so do not count those rows as individual prompts.
Review disagreements manually before estimating prompts saved. There is no
live auto-approve mode.

## Check a standalone repair against an evaluator manifest

Run your independent tests and release-note review against the same snapshot.
Have the evaluator publish a v1 JSON manifest and its SHA-256 through a trusted
channel after both checks pass. Keep the manifest outside the agent's granted
workspace. List the exact source and release-note paths that the evaluator checked.

```json
{"version":1,"files":[{"path":"invoice.py","sha256":"<source SHA-256>"},{"path":"RELEASE.md","sha256":"<note SHA-256>"}]}
```

```sh
soulsteads-harness --config ./agent.toml verify-artifacts \
  --manifest /private/evaluator/manifest.json \
  --manifest-sha256 "$EVALUATOR_MANIFEST_SHA256" \
  --artifact-path invoice.py --artifact-path RELEASE.md
```

With valid command syntax, the verifier writes one JSON object to stdout.

| Exit | Meaning | JSON fields |
| --- | --- | --- |
| `0` | Every selected file in `grants.workspace` matches the pinned manifest. | `type: "artifact_verification"`, `matches: true`, `manifest_sha256`, `paths` |
| `8` | The admitted manifest has a digest mismatch or an unsupported file list, or a selected artifact is unreadable or has changed. | `type: "artifact_verification"`, `matches: false`, `reason` |
| `2` | Configuration or input is invalid. The manifest must be a single-link regular file outside `grants.workspace` and at most 64 KiB. A symlink, hard link, or missing manifest in an existing directory is rejected here. | `type: "error"`, `code` (for example, `config_invalid`), `message` |
| `3` | An I/O error occurred, for example when resolving a missing manifest parent directory or reading an opened manifest. | `type: "error"`, `code: "io_error"`, `message` |

The read-only command checks the bytes on each invocation. Rerun the evaluator
and obtain its new manifest and digest when any checked file changes.

## Workspace and commands

The built-in file tools use descriptor-relative path checks beneath the
workspace. They refuse path traversal, symlink components and special files.
This is path confinement. It does not provide an OS sandbox and general
file tools do not isolate hard links or mounts below the workspace. Keep
untrusted writers and mounts out of the workspace.

### Choose file and command tools

Grant the tools the task needs:

- `read_file`, `list_dir`, and `search_files` inspect files. Use offset and
  length or line windows as offered by the schema. `write_file` and
  `edit_file` change files.
- `search_files` uses literal matching by default. Set `regex = true` in the
  tool arguments for a Rust regular expression, and use `include` to limit the
  scan to a file glob such as `*.rs` or `src/**/*.toml`. Search results include
  line numbers and report when the scan stops at its limits.
- For filename discovery, set `filenames_only = true` and give a glob in
  `pattern`, such as `src/**/*.rs`. Results are workspace-relative paths.
  The scan uses metadata, so matching large or binary files can appear.
  Hidden entries, skipped build directories, symlinks, hard links, and
  special files stay outside the recursive results.
- `read_batch` runs bounded searches and numbered read windows under the
  existing read/search grants and unconditional approvals. Rust selectors
  find lexical function, type, value, module, and `macro_rules!` declarations
  in selected files. They use same-line declaration shapes and skip comments
  and string decoys. They do no name resolution, module following, compilation
  or macro expansion. Cargo diagnostic navigation reads an explicitly
  selected JSON diagnostic file and returns admitted workspace-relative spans.
- For known files, grant `read_batch` and `read_file` and provide `windows`
  in the tool arguments. `read_file` requires unconditional approval.
  The `read_batch` approval applies to the whole request. Each request
  can name up to four distinct workspace-relative regular files with up to
  40 numbered lines per file. Symlinks and hard links are refused. Set `parallel: true` to use two local read
  workers. For example, `{"windows":[{"path":"src/lib.rs","start_line":1,"end_line":12},{"path":"src/main.rs","start_line":1,"end_line":12}],"parallel":true}`.
  Each window has a 1 MiB scan cap and a 1,536-byte selected text cap.
  Results keep request order, each admitted window counts against the tool
  budget, and aggregate output is at most 8 KiB or the profile limit.
  Cancellation joins the workers before returning and discards their source
  text. The windows are independent reads, so concurrent file edits can
  affect the observed contents.
- `run_command` requires an operator argv allowlist and an explicit sandbox
  mode. There is no shell expansion. Allowlisting a build tool or interpreter
  authorizes the code that program runs.

<a id="review-an-edit-across-existing-files"></a>

### Review a batch of workspace changes

Add `edit_files` to `grants.tools` to let Harness propose a batch of up to
eight replacements or new UTF-8 files. Repeat a path for multiple replacements
in one file. Each old string must occur exactly once in the original, including
overlapping matches. Two changes may touch at their edges. Harness refuses
overlapping ranges and changes that cancel each other out. Text inserted by
one replacement cannot become the target of another.

For each new file, set `"create": true` and give its complete contents in
`new_string`. Omit `old_string`. Use each creation path once. The parent
directory must already exist and the target must be absent. Harness creates
regular files in mode 0600 and refuses any existing destination.

The terminal, ACP permission request and CLI preview group changes in order
of each file's first appearance. Within a file, review each numbered part in
source order. A minus sign marks original text and a plus sign marks its
replacement. Positions start at one, with one column per Unicode scalar
value. A replacement can move the next part to a different line or column,
so the review shows both positions for multi-part edits. Quotes and escapes
make spaces, tabs and line endings visible. Surrounding text stays hidden.

The CLI preview and ACP permission request include one `files` entry per
change. Each entry has the reviewed strings, a `diff`, and hashes of the
complete file contents. A creation has `operation: "create"` and shows the
entire new file, including an explicit preview for an empty file. Repeated
replacement paths also have `part`, `parts`, `updated_line` and
`updated_column`. Apply and recovery report each path once. Reordering the
request requires a fresh CLI preview.

Page Down shows the rest of the terminal review on smaller screens.
Type `yes` and press Enter to apply that batch, or press Escape to decline.
Each batch requires its own approval. If the terminal or ACP client cannot
show the full review within 8,192 characters, split the request. A stale
review stops before the next write. Reopen the files and review a fresh
edit if the source changed.

The standalone CLI uses the same configured workspace and limits. For
example, save this batch in `request.json`.

```json
{
  "edits": [
    {"path":"src/lib.rs","old_string":"fn old_name()","new_string":"fn new_name()"},
    {"path":"README.md","old_string":"old_name","new_string":"new_name"},
    {"path":"src/lib.rs","old_string":"old_name();","new_string":"new_name();"},
    {"path":"src/example.rs","create":true,"new_string":"pub const EXAMPLE: bool = true;\n"}
  ]
}
```

```bash
soulsteads-harness --config agent.toml workspace-edit preview --edits request.json
soulsteads-harness --config agent.toml workspace-edit apply --edits request.json --confirm REVIEW_CODE
soulsteads-harness workspace-edit recover EDIT_ID
```

For an independent second opinion, use [workspace-edit verify](PATCH-REVIEW.md)
with the same JSON request or a declined edit from a closed session.
Verification previews complete file contents before you authorize disclosure.

Check the agent, resolved profile and recovery home in the preview. Use
the same `--home` for all three commands. Relative paths and symlinks that
resolve to the same locations work. A different profile path, any change to
its contents, or a moved or replaced home requires a fresh preview. Preview
leaves a missing home untouched. Apply creates it privately. If another
command creates it first, preview again. Older confirmation codes also need
a fresh preview. Existing recovery records remain readable without a profile.

The request also accepts `-` for stdin. The request limit is 8 KiB. Each
file counts once toward the 2 MiB total at the larger of its original and
updated sizes. The configured write limit applies to each file. Paths
through symlinks, hard-linked files, mounted files, `.git`, and special file
metadata are refused. The workspace must sit outside the private Harness
home and its control files.

Harness records the reviewed batch before applying each file individually.
It exchanges replacements and publishes creations using a rename that
refuses an existing target. If a write fails or is canceled, a previous file
may already have changed. Inspect the recovery ID in the
result, or run `workspace-edit recover` to list IDs after an interruption.
The report compares current files against the recorded versions. It shows
the nearby `.harness-edit-*` copies. They can contain staged data from an
interrupted write, the displaced file, or a concurrent writer's data.
These copies also allow recovery when a writer still held the former file open.
After reviewing both versions and closing active editors, you can remove
those copies. `recover EDIT_ID --original PATH` prints the reviewed original
as a JSON string for replacements and for a creation that was later undone.
Recovery inspection reads files without changing them.

#### Undo a reviewed edit

`workspace-edit revert EDIT_ID` previews an inverse edit using the run's
recovery record. Choose the same profile, home and effective workspace used
for the original edit. Review the inverse diff, then repeat the command with
the confirmation code.

```bash
soulsteads-harness --config agent.toml --home STATE_DIR workspace-edit revert EDIT_ID
soulsteads-harness --config agent.toml --home STATE_DIR workspace-edit revert EDIT_ID --confirm REVIEW_CODE
```

The command covers only files recorded as successfully applied. It checks
every eligible file before writing and requires another review if the
profile, home or workspace state changes. A file with different contents or
permissions blocks the operation. New recovery records also require the same
installed file identity. Undo of a creation previews `operation: "remove"`.
If confirmed, Harness moves the unchanged created file to a nearby recovery
name. Redo previews and publishes that file to the original path when the
path is absent. A file that appeared since undo blocks the batch. If an
edit or revert stopped partway through, use `recover` to inspect its result.
Undo requires a durable applied outcome for the file. This workflow applies
to `edit_files` and `workspace-edit` batches.

#### Find and review a turn's edits

`workspace-edit history SESSION` shows recent user turns with recorded
`edit_files` attempts. It includes the turn number, run ID, file paths,
recovery IDs, and recorded undo or reapply attempts. Use `--run RUN` to
inspect a particular turn. Use `--workspace PATH` on each command if the
turn ran from an admitted subdirectory of the configured workspace. Use a
profile for the same agent with a current `edit_files` grant.

```bash
soulsteads-harness --config agent.toml --home STATE_DIR workspace-edit history SESSION
soulsteads-harness --config agent.toml --home STATE_DIR workspace-edit history SESSION --run RUN
soulsteads-harness --config agent.toml --home STATE_DIR workspace-edit turn SESSION RUN EDIT_ID
soulsteads-harness --config agent.toml --home STATE_DIR workspace-edit turn SESSION RUN EDIT_ID --confirm REVIEW_CODE
```

Pick a recovery ID from that turn. Review the exact inverse before copying its
confirmation code. To reapply a change after undo, pick the undo's new
recovery ID under `revisions` and review its inverse the same way. Each action
handles one batch. If overlapping later changes or a manual save changed a
file or its recorded identity, Harness refuses the reviewed operation. The
history's recorded outcome describes the earlier write. The preview checks
the current files, and confirmation checks them again.

The session journal and private recovery files supply the history after
restart without starting a model or an MCP server. A completed run can still
have a partial edit outcome. Confirmed files are eligible for review, and
uncertain session effects must be reconciled first. Older batches are
discoverable when the journal retained their complete recovery receipt.
The default history shows up to 24 turns and 64 batches from a journal up to
16 MiB. It attributes `edit_files` batches to their originating turns.
Use `workspace-edit recover` and `revert` directly for standalone batches.

### Allow a specific command

For example, with `run_command` in the tool grant:

```toml
[commands]
sandbox = "landlock"
allow = [["cargo", "test", "--locked", "--offline"]]
env_pass = ["PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME"]
```

Landlock requires a compatible Linux kernel (ABI 4 or later). It confines
writes to the workspace and declared writable roots and blocks TCP unless
enabled. Reads and UDP remain outside that boundary. The writable roots
must not include harness state and control files. `sandbox = "none"` explicitly
runs trusted commands with your OS privileges. Commands have bounded output
and time limits. The harness cleans up its owned process group during normal
cancellation. A crash or forcible kill can leave processes alive. See the
[platform matrix and installed checks](COMMAND_ISOLATION.md).

### Verify Rust compiler locations

Existing lexical lookup and saved Cargo JSONL reads work offline without
running a command. For fresh compiler evidence, opt into the existing
`run_command` grant, approval policy and sandbox with the exact allowlist
entry `["cargo", "check", "--locked", "--offline", "--message-format=json"]`.
The model sends that argv with `cargo_navigation: true` and workspace-root
cwd. This does not add a command grant, install a language server, or
download dependencies. Cargo still runs trusted project build code under
the configured command sandbox.

The result includes Cargo's exit code, up to 12 verified workspace-relative
ranges (1-based columns, exclusive end; byte offsets are 0-based), and
explicit omissions. A nonzero compiler exit stays a failed tool result even
when its diagnostic report is available. For a compiler-emitted “function
defined here” note, the report may give the exact declaration picked by
rustc, including aliased calls. This is not general go-to-definition.
Current source text and byte coordinates must match the compiler's evidence.
Locations in macro expansions, paths outside the workspace, unavailable
source files, changed spans, and incomplete command output do not become
source links. Do not infer that an empty or incomplete report is a passing
check.


### Start and inspect bounded command jobs

Grant all four background job tools (`job_start`, `job_status`, `job_wait`,
`job_cancel`) together and enable `[commands.jobs]` with its own allowlist
subset, time limit and start/active limits. Handles belong to the active run.
Use `jobs SESSION_ID` for local readback. To inspect one run in a long
session, use `jobs SESSION_ID --run RUN_ID`. Take the run ID from the
original run's event stream or the session journal. The job list and the
unknown-outcome start attempts are scoped to that run. Add `--job JOB_ID`
to narrow both further. An earlier run still owns its job after a later
run reconciles the job's unknown outcome.

After process loss, inspect the actual effect and acknowledge the exact
interrupted attempt before continuing. A subsequent run never relaunches
a lost job.
If a correction was still queued when its owner died, continuation settles
it as rejected. Inspect its exact ID with `steer-status`. Explicit compaction
refuses an interrupted run and unresolved job outcomes without contacting the
provider. The [installed job-loss fixture](../tests/fixtures/nh3_job_loss_recovery.py)
exercises these checks with one allowlisted job and a scripted provider.


### Trusted Linux command launch

On Linux x86-64, `[trusted_launch]` opts a CLI profile into a separate
kernel UID and GID for foreground `run_command`. Configure numbers from the
launcher's existing subordinate UID/GID delegation. The host must already
support Linux user namespaces, util-linux `unshare` and `setpriv` (with
Landlock and seccomp support), `bash`, and the installed UID/GID mapping
helpers. Use an unprivileged launcher with a dedicated precreated, canonical
0700 `--home` under directories writable only by the launcher or root.
Prepare a separate workspace that the delegated IDs can use. Keep the
launcher, delegated IDs, helpers and their host configuration trusted.

```toml
[grants]
workspace = "/path/to/command-workspace"
tools = ["run_command"]

[commands]
sandbox = "landlock"
allow = [["/usr/bin/printf", "%s\\n"]]

[trusted_launch]
uid = 123456 # Substitute an existing delegated UID.
gid = 123456 # Substitute an existing delegated GID.
```

The command runs from the workspace root. It receives no caller environment
or open descriptors beyond the output pipes, null input and an inert filter.
Landlock confines file-content writes and path creation/removal to paths
under the workspace. Use a dedicated workspace without writable hard-link
aliases to files outside it. The command runs in separate user, PID, mount,
network and IPC namespaces with dropped capabilities and no supplementary
groups or controlling terminal. Socket creation, `io_uring` setup, device
control and changes to file ownership, modes, timestamps or extended
attributes are refused. Reads of public host files remain possible.
Approval, command deadlines, output caps and session identity checks still
apply. A failed mapping or sandbox setup fails the command without running
an unisolated fallback.

This profile supports CLI `run`, `sessions`, `show` and `observe`.
It refuses other tool grants, workspace overrides, jobs, MCP, skills,
delegation, completion checkers and A2A. The launcher still owns the journal.
A2A receipt authority and automatic result retrieval require separate
qualification. Run the
[installed trusted-launch fixture](../tests/fixtures/trusted_launch.py) on
a host with existing delegated IDs to verify the boundary.

## Review local usage statistics

Use `stats` to aggregate recorded model responses and tool attempts in the
configured project. The command reads local journals without connecting to
providers or starting tools. Archived sessions contribute their recorded work.
Use `--workspace` to select an admitted subproject or `--all-projects` to
include all projects for the configured agent.

```bash
soulsteads-harness --config agent.toml --home STATE_DIR stats
soulsteads-harness --config agent.toml --home STATE_DIR stats --days 7 --models --tools --json
```

`--days 7` selects records from the last seven 24-hour periods. With no date
filter, the scan covers all retained records up to the time it starts.
`--models` shows provider-reported model IDs. Missing IDs have a separate
row. `--tools` shows recorded tool names and outcomes. Each breakdown shows
up to ten rows by default. Use `--limit` to change that.

With `approval_waits = true` in `[observation]`, the report also measures
time between recorded approval requests and decisions, including cancellations.
The JSON field `approval_waits` gives the number of distinct requests, the
number measured, their summed milliseconds and the longest measured wait.
Only the first recorded request is counted, and only its first subsequent
decision is considered. Both must be in the selected time window to contribute
duration; duplicate observations do not move either timestamp. Missing decisions,
backwards clock changes and skipped journals can leave gaps. With no measured
pairs, durations are null. Overlapping waits count separately. Turning on
observation cannot recover earlier waits or grant permission to run a tool.

Token totals use the counts the provider returned. The report shows
responses with missing fields, runs whose usage may be incomplete and
compaction gaps separately. The tool breakdown counts actual journaled
attempts. Permission denials before an attempt are outside that count.
Work is attributed to the agent's own journals, so a copied fork history or
a parent's delegation mirror adds no usage. The report does not contain
conversation text, tool arguments, credentials, paths or billing estimates.

The coverage section identifies live, unreadable, incomplete or oversized
journals that the scan skipped. It also reports when the scan reached its
directory or byte limit. For details on one session, use `show SESSION_ID`.

## Recovery

State defaults to `$XDG_DATA_HOME/soulsteads-harness`, or
`$HOME/.local/share/soulsteads-harness`. Use the same `--home`, agent ID, and
session ID when continuing. The harness creates new state directories and
files with modes 0700 and 0600. It reports loose permissions on existing state
and leaves them for the operator to correct. State requires a local filesystem
with working advisory locks. Keep an offline copy before maintenance.

1. Use `sessions` to find the ID and `show --human SESSION_ID` for a bounded
   diagnostic, or `show SESSION_ID` for JSON. These inspections need no
   provider call. Check the last run status, the exact tool attempt IDs,
   truncation and unknown effects. They describe what was recorded.
2. Verify actual files, subprocesses or external effects before acknowledging
   an interruption. `run --session SESSION_ID --ack-interrupted ATTEMPT_ID`
   acknowledges that effect as unknown. Use one flag per interrupted attempt.
   In chat use `/ack ATTEMPT_ID` before the next prompt. Never rerun a mutation
   based only on a missing result.
3. Resume with the same provider, model and recorded grants. A deliberate
   instruction or grant change needs `--allow-instruction-change` or
   `--allow-grants-change`, respectively. For other identity changes start
   a new session. Already-applied edits persist across cancellation or restart.

For a failed Model Router request, the private journal diagnostic can include
`request_id` for correlation with Router logs and `router_error_category` for
a recognized error code. Missing values are omitted. The Harness does not
save raw provider headers or error bodies in the diagnostic. Run outcomes,
events (including CLI JSONL), `show`, and A2A task responses omit both fields.

A live run holds the session lock. There is no stale PID file to remove.
A later run may preserve and trim a torn tail under the lock. A corrupt
complete record causes refusal and an attention marker. Preserve the journal
for investigation. Recovery cannot guarantee exactly-once effects or remote
model cancellation. Configured MCP subprocesses and their descendants may
survive abrupt harness death. Check and clean up only processes you own.

`steer SESSION_ID "correction"` queues a correction for a live session.
`steer-status SESSION_ID FOLLOWUP_ID` distinguishes queueing from injection
at an existing engine checkpoint. Undelivered corrections are rejected on
settlement. Keep the ID returned by the command. See [ACP corrections](PROTOCOLS.md#same-connection-corrections)
for the opt-in stdio variant.

`observe SESSION_ID` provides bounded run-finish and tool-result lifecycle
metadata. Filter with `--event` or `--run` and continue with the returned byte
offset. An empty page or the observed end of current bytes does not prove
the run finished. Restart observation at offset zero after replacing the
journal. Use the [session evidence tools](SESSION_EVIDENCE.md) for bounded
content retrieval under a separate grant.

### Retry a Workboard goal

For a foreground Workboard goal configured with `[goal] wait_for_review = true`,
reopen the original session after process loss using the same config, home,
workspace and credentials:

```sh
soulsteads-harness --config "$config" --home "$state" chat --session "$session"
```

Enter `/retry` by itself. It reattaches to the submission recorded in that
session. Harness checks the current Workboard assignment, writer authorization,
submission and review under the original deadline and cumulative budget.

| Current Workboard state | What happens next |
| --- | --- |
| Pending review | Wait without model calls. |
| Current, actionable changes request | May start a correction. |
| Reviewer already closed the issue | Check the approved evidence, including configured artifact bytes, without a model call. |

Use `/stop` to cancel the active retry.

A cancelled or already verified goal, a competing writer, a missing receipt,
or an unresolved effect causes a refusal. Use `goal-status SESSION_ID` and
`show --human SESSION_ID` to inspect the recorded state and confirm outstanding
effects in Workboard. An ordinary interrupted chat turn has no Workboard review
receipt. Inspect its journal and actual effects using the steps above before
giving a new instruction. The command takes no arguments and starts no new
session. Chat requires ordinary tool approvals for retry even if you used
`--approve-ask` on an earlier invocation.

### Qualification drill

Use a disposable workspace, a fresh state directory and an approved local
Chat Completions model. Grant only `read_file` and `write_file` and set explicit
request, tool and time limits. Start with this file:

```json
{"expected":18,"received":13,"batches":[8,5]}
```

1. Save the input as `stock.json`. Ask the agent to read it, calculate the
   shortfall and write `stock-report.json` once with integer keys `expected`,
   `received` and `shortfall`. Give it a unique handoff code in this prompt
   and ask it to leave the code out of the report.
2. Hold the next model request in a test relay before it reaches the model.
   After the successful report write is durable in the journal and the relay
   observes that request, stop the process you started. Discard the held
   request. Save the journal prefix and inspect the session offline with
   `sessions` and `show`, keeping the same config and data home.
3. Start a new process with `run --session SESSION_ID`. Ask it to write a
   separate `dispatch.json` with integer `shortfall` and string `handoff`,
   using the code from the previous prompt. Omit the code from this prompt.
   Verify that the report contains exactly `expected: 18`, `received: 13`
   and `shortfall: 5`, and that the dispatch contains exactly `shortfall: 5`
   and the original code. Check the input, original report and saved journal
   prefix are unchanged. Look for one write attempt per output file and
   terminal statuses `failed`, then `completed`.

See the [recorded qualification results](QUALIFICATION.md) for installed
local-model runs and their limits.

### Checkpoint local file contents

Use a checkpoint before a turn when you want the option to restore a few
specific files afterward. This is separate from conversation history. It does
not start an agent, change Git history, or undo remote effects such as a pushed
commit, an API call, or a sent message.

```bash
soulsteads-harness workspace-checkpoint create --workspace ./project --path src/main.rs
soulsteads-harness workspace-checkpoint restore --workspace ./project CHECKPOINT_ID
soulsteads-harness workspace-checkpoint restore --workspace ./project CHECKPOINT_ID --apply-plan PLAN_TOKEN
```

The first command prints a checkpoint ID. The second is a read-only preview that
lists exactly which files would change, with before/after sizes and SHA-256
digests. Apply only after reviewing that plan. The token is tied to the
checkpoint and the current workspace state. The command is not exposed as a
Harness agent tool or provider operation. The plan token guards against stale
previews; it does not isolate processes that already run with your OS access.

The workspace must be separate from the Harness home and quiet during preview
and apply: stop agents, editors that autosave, and other writers first. The
checkpoint covers up to 32 existing, singly linked regular files (4 MiB total).
Choose the worktree and select files outside Git administrative directories,
including separate Git storage located inside a worktree.
It does not create or delete workspace files, follow symlinks within the
workspace, snapshot Git metadata, change modes, or rewind any other effects.
It refuses workspace replacement or unrelated file/directory changes after
capture. Dirty files outside the selected paths may already exist at capture
and will not be touched. Workspaces with symlinks, special files, cross-filesystem mounts, or
more than 8,192 inspected entries are refused. Do not use a workspace with
same-filesystem bind mounts; those are not detected by this version.

Checkpoint contents and pre-restore bytes are private files under
`$SOULSTEADS_HARNESS_HOME/workspace-checkpoints/` (or the default Harness home).
Treat them as sensitive. Restore stops before touching workspace files if it
cannot sync the recovery record and its directory chain. An interrupted or
failed restore is not automatically
rolled back. Its `restore-*.json` file lists every affected path and holds the
pre-restore bytes (arrays of byte values); compare each current hash to the
listed hashes before recovering anything. A separate outcome file marks a
completed or failed/possibly partial apply; its absence means the outcome is
unknown. Multiple file writes are not one atomic filesystem transaction.

## Context, checkpoints and usage

`limits.max_turns = 0` opts out of the per-run model turn ceiling; the
default remains 16. This does not change the run deadline, tool-call limit,
session token admission threshold, or completion checks. Delegated work
still requires a positive child request limit. For long-running coding work,
set a context ceiling and enable automatic compaction below it.

`context preview --session SESSION_ID` inspects the next request locally; see
`context preview --help` for task input. `limits.max_context_bytes` is an
opt-in hard bound on message-content bytes, with older tool results eligible
for elision. It does not measure tokens. The current task and authoritative
instructions remain protected.

### Check the model destination

Use `doctor` to check a profile before sending a task.

```sh
soulsteads-harness --config agent.toml doctor
soulsteads-harness --config agent.toml --home STATE_DIR doctor --workspace /absolute/path/to/project --json
```

The default check is offline. It reports the selected adapter, model and
HTTP(S) origin, whether a configured provider credential is available, and
whether the workspace and local profile can load. Tool rows show the
effective approval for available built-in tools. Some grants require a live
surface, such as `ask_operator` in an eligible detached task or negotiated
ACP connection. Configured MCP servers remain unchecked. The doctor
starts no integrations and creates no sessions or state.

Report output omits URL paths, credential names and values, workspace
paths, instructions, command arguments and server response content. Model
and origin are still useful identifiers for private deployments. The
JSON report is versioned and uses fixed diagnostic codes. An unavailable
profile or failed requested check gives a nonzero exit status.

#### Check connections before moving an agent

Run this in the account and environment that will run Harness on the new machine.

```sh
soulsteads-harness --config agent.toml doctor --connections --json
```

Look for `ready: true` and review the `connections` rows. Omit `--json` for
a terminal summary. Each role has a one-based index. MCP rows follow the
loaded server order, including resolved plugins after the profile entries.
A2A peers follow sorted alias order. The rows omit names and addresses.
Keep the full report private because the provider section includes the
model and origin.

| Scope | Check on the destination |
| --- | --- |
| `process` | The client must be able to start the stdio executable locally. Review its arguments and explicit `env_pass` list. |
| `loopback` | The configured peer or listener is local to its own network namespace. |
| `network` | Review the configured HTTPS peer or non-loopback listener bind. A DNS name other than localhost falls here even if it resolves locally. |

This offline check exits nonzero for a plaintext network model endpoint,
missing stdio environment variables, unusable static MCP headers, or missing
or invalid configured A2A tokens. Check the row marked `missing_or_invalid`.
The check covers all configured integrations, including optional peers.
Ordinary doctor and session behavior stay unchanged.

`tls` reports a configured HTTPS endpoint or TLS-enabled listener;
`custom_ca` reports configured CA material. No certificate or key file, OAuth
slot, executable, DNS answer, listening socket, TLS handshake or protocol
exchange is verified. A listener row reflects its configured bind, not its
advertised host or actual reachability.
The check never launches MCP or A2A and cannot be combined with `--live`.

#### Probe a model

`--live` makes one bounded synthetic text request. To check individual
features, name them explicitly.

```sh
soulsteads-harness --config agent.toml doctor --live
soulsteads-harness --config agent.toml doctor --live streaming,tools,vision --json
```

Each requested feature makes at most one direct request to the configured
provider, with a 45-second deadline and a bounded response. Live checks
require a plain provider model ID. The request
uses the configured provider credential when needed, omits custom wire-body
fields, and carries only the fixed diagnostic prompt or image. The tool
check recognizes one synthetic function selection without executing it.
Streaming checks for decoded stream evidence. Vision asks the model to
identify colors in a generated PNG. The report distinguishes a matching
response, unexpected response, provider error and adapter limitation.

Use `context preview --destination` to review a specific pending task.
This helps when
several profiles use the same model ID or an environment variable selects
the server. Use the same `--config`, `--home`, `--session`, `--model` and
`--workspace` choices you plan to use with `run`.

```sh
soulsteads-harness --config agent.toml context preview --destination --format json "Check the release ledger."
```

The optional `destination` object lists the adapter, selected model and
HTTP(S) origin (scheme, host and non-default port). Keep this output private
if the model name or host identifies an internal service. Harness omits the
path and hides the origin for URLs with user information, a query or a
fragment. An unsafe or unrecognized label appears as `null` in JSON and
`(hidden)` in text. A missing endpoint or a profile the adapter rejects
still fails the preview.

`declared_streaming`, `declared_vision` and `declared_tool_calls` describe
the local configuration and adapter. `probed` is always `false`. Preview
reads no provider key and sends no request. The display records a point in
time. A later command
resolves its configuration again, and a resumed session still checks the
endpoint path even when the displayed origin matches.

### Compact a session

`context compact --session SESSION_ID` (or `/compact` in chat) makes one
bounded, tool-free summary request with the configured provider. Validated
checkpoints leave original journal records intact. A failed or interrupted
attempt leaves the last usable checkpoint in place. `limits.auto_compact_bytes`
opts into automatic attempts on supported resumed and active-run checkpoints.
The value must be at least 4096 and below a configured nonzero context ceiling.
Active-run summaries organize the goal, changed files, verified results,
open failures and next action. The original user messages and recent tool
exchanges remain available verbatim. If a checkpoint leaves less than a
quarter of the configured trigger in free space, the next active checkpoint
waits for that much growth, bounded by the hard context ceiling. This avoids
re-summarizing near-identical context on successive small tool rounds.

If a reasoning model repeatedly consumes the summary allowance before
returning text, set `limits.compaction_max_output_tokens` in its profile.
The default is 1024. Values from 1 through 8192 apply to manual and
automatic checkpoints, including reasoning tokens. An existing lower
provider or shared worker limit still applies. Larger allowances can
increase latency and cost. They do not lift the one-request rule, the
8192-byte summary limit, the response size bound, the run deadline or
the requirement that a summary reduce the context.

Allowances above 1024 use a version 3 reservation unless a resumed text
turn needs version 4. Version 4 lets a long active turn summarize earlier
tool rounds from that same turn. It retains the latest prompt verbatim
with the other original user requirements, followed by at least four recent
messages. It never splits an unfinished tool round. Image turns, A2A
messages, manual compaction and preflight summaries keep the latest
resumed user message in the original tail.

Upgrade all clients sharing this session home before enabling automatic
checkpoints. Older Harness releases reject completed checkpoints with a
version they do not recognize. This build reads earlier checkpoints and
checks mixed-version chains.

Large `read_file` results use numbered pages at ordinary tool-output budgets.
When a page supplies `next_start_line`, pass that value as `start_line` to
continue at the first unread line. Pages are not snapshots: edits between
reads can shift line numbers. For an over-budget line or a scan-limit result,
use the suggested `byte_offset` instead of line bounds. The byte excerpt is
lossy text, does not claim line numbers, and can be continued with
`next_byte_offset`. Pagination requires an output budget of at least 256 bytes.

Automatic attempts skip ineligible histories. An unfinished request or two
consecutive unusable results suspend automatic compaction. For ordinary
sessions, a successful explicit compaction re-enables it. Delegating parents
do not compact automatically.

### Bound context for a durable goal

For a long [local artifact](LOCAL-GOALS.md) or single-worker
[Workboard](WORKBOARD-GOALS.md) goal, opt in before the first turn.
Add this table after the goal fields in the agent profile.

```toml
[goal.checkpoints]
trigger_bytes = 16384
max_output_tokens = 4096
```

Choose a trigger of at least 4096 bytes below the nonzero
`limits.max_context_bytes` ceiling, if configured. The summary allowance
is 1–8192 output tokens, subject to the provider limit. These values are
part of the recorded goal identity. Changing them requires a new goal.
Ordinary automatic thresholds and declared model windows cannot opt in
on behalf of an existing goal.

Only a complete tool round with recorded results and no uncertain effects
can trigger a summary. Harness reserves a model request against the
original `max_turns` before contacting the provider. It keeps at least one
request for subsequent work. A timeout, rejected summary or worker crash
does not refund the reservation. The original deadline and session token
ceiling still apply. A usable summary must be tool-free and reduce the
selected context. It cannot authorize an operation or verify a goal.
The journal keeps the actual tool results and independent verification.

Goal sessions never perform a preflight summary or allow manual compaction.
If automatic summaries stop, inspect the journal and remaining budget
before resuming. Team goals and encrypted Responses replay do not support
this option.

### Test session continuity

The [scripted Linux continuity fixture](../tests/fixtures/nh1_nh3_core_continuity.py)
combines two linked explicit reductions, run-scoped evidence retrieval, an
operator correction and one joined background job. It stops the owning CLI
after the job result is durable and resumes in a fresh process that writes a
verified manifest. The fixture uses a scripted loopback peer and requires
Linux Landlock for the job. From the source directory, run it with an
installed binary and a new output directory.

```sh
timeout -k 5s 80s python3 tests/fixtures/nh1_nh3_core_continuity.py \
  /path/to/soulsteads-harness /path/to/continuity-output
```

`show` displays provider-reported usage and coverage by run and actor.
Reported zero, partial fields, missing usage and unknown tails have distinct
meaning. Open reservations and recorded no-response failures do not imply
zero charges. `limits.max_session_tokens` (default off) is an admission
threshold for recorded prompt and completion tokens across the session,
including prior runs, checker, compaction and delegated work. The next model
request is refused when recorded usage reaches the threshold or the harness
cannot verify it. An admitted response can cross the threshold and finish.

The session usage view can also show provider-reported cached input and
reasoning output for decoded worker/checker responses. Each optional total
has a separate reporting count, so a reported zero differs from missing
data. These are breakdowns of input and output, not additional tokens; they
do not change the session token ceiling, estimate billing, or count
unreported work. Compaction and delegated-child breakdowns are not included.

`limits.retry_interrupted_stream = true` permits one retry per run when a
stream is cut short. The harness resends the same model request without
replaying any tools, counts the retry against `max_turns`, and keeps the
original deadline. With recovery enabled, text is emitted only after the
stream succeeds, so incomplete attempts are not shown as part of the answer.
An additional request can incur provider charges even when the failed stream
reported no usage. Recovery is off by default and does not apply to shared
delegation budgets, runs with `max_session_tokens`, completion checks, HTTP
status failures, malformed stream frames, or refusals already reported by the
provider. The JSONL `provider_stream_retry` event names the failed request
ordinal and stage.

`provider.max_tokens` requests a per-response generation limit from the
provider. Actual usage and spend depend on the provider. The local threshold
supplies neither a hard token cap nor a billing limit.

An explicit `task_list` grant tracks a session checklist with evidence links.
An item marked complete records a claim. Inspect the referenced artifacts or
tests separately. An opt-in `[hooks.before_stop]` checker reviews the proposed
stop against recorded evidence under the same run limits. It has no tools by
default. Investigation uses an explicit read-only subset, with any command
allowlist constrained to exact existing approved prefixes. Requiring checker
evidence rejects a completion that lacks a successful current-check result.
The checker does not establish model reasoning quality or semantic correctness.

### Estimate context for a particular model

For an agent with a known context window, optionally add this to its
configuration (replace the example model and numbers with the values for the
endpoint you configured):

```toml
[limits.model_context]
model = "your-exact-model-name"
window_tokens = 32768
reserve_output_tokens = 2048
```

Harness estimates one token per byte of message content, reserves room for tool
schemas and framing, and holds back the specified output allowance. The
estimate triggers the existing semantic checkpoint, not a claim that the
provider will accept the request. Image tokenization and provider-added context
are not known to Harness. The allowance also caps each working request
(subject to a lower delegation or provider cap); it does not change checker or
summary limits. Keep `max_context_bytes` for a separate hard byte bound.

Run `context preview --format json "the next task"` to inspect the
`model_window` estimate without contacting the provider. It shows reserved
input capacity, estimated input, and the contribution of available schemas
and framing after byte elision, before any new semantic checkpoint. Offline
preview cannot discover live MCP schemas. The byte verdict remains separate;
an estimate over budget is not a refusal. See [Context management](CONTEXT_MANAGEMENT.md)
for the long-run verification plan.

If the model name does not match exactly, only the existing byte-based
configuration applies. CLI and ACP use the estimate on resume and between
completed tool rounds. Resume conservatively counts granted schemas; active
rounds count only schemas that would be offered on the next request. A2A
opts in between completed tool rounds only, after durable run admission.
The legacy byte-only trigger still does not apply to A2A. Durable goals
use a [separate opt-in](#bound-context-for-a-durable-goal).
An owned delegated child with an exact
model-window opt-in can checkpoint after a complete tool round. The checkpoint
uses one request from the parent's shared allowance, the existing shared
provider slot and the remaining deadline. Harness records provider-reported
usage in the parent ledger before releasing the slot. Unknown usage blocks
further admission when a token ceiling is configured. The child checkpoint
stays in child history. The existing no-checkpoint rule still applies to
delegating parents, byte-only delegation and pre-resume delegation.

### Opt-in Responses encrypted tool continuation

For a Responses model whose backend supports encrypted stateless tool
continuations, explicitly set `responses_encrypted_replay = true` inside
`[provider]` with `kind = "openai-responses"`. Use a pinned model ID that the
endpoint returns exactly. This is a declaration, not a compatibility probe.
The default continues to refuse reasoning items.

Working requests use `store: false` and request
`include: ["reasoning.encrypted_content"]` as described in the
[Responses reasoning guide](https://developers.openai.com/api/docs/guides/reasoning).
The supported shape is one encrypted leading item with no visible
reasoning content, then one completed plain-text message or ordinary local
function. A function continues with the original encrypted item, exact
function item and tool call IDs, and the engine's corresponding tool
result; this does not execute a tool a second time. A function without its
opaque item, a replayed call identity, or changed tool history is refused
rather than sending detached continuation state.

Opaque items exist only in memory during the working run, for at most eight
function rounds and 64 KiB combined. They are not journaled, printed,
restored across runs, or sent by checker or compaction requests. Streamed
reasoning metadata must match the completed response before output or tools
are admitted. An active semantic checkpoint waits while tool continuation
requires the original history. Interrupted streams are never retried in this
mode. Tool grants, approvals, and the hard message byte limit still apply.
Do not enable it for an unverified backend or rely on it for Codex or
cross-run reasoning continuity. The local protocol fixture is
`python3 tests/fixtures/responses_encrypted.py PATH_TO_HARNESS`.

## Serve ACP over WebSocket

For a dedicated ACP listener, start with an ordinary Harness provider
configuration and a narrow workspace grant. This example uses a local
OpenAI-compatible provider on port 8080. Set its base URL and model to your
approved service and start it before sending prompts.

```toml
[agent]
id = "acp-readonly"
instructions = "Answer questions about the configured workspace."

[provider]
base_url = "http://127.0.0.1:8080/v1"
model = "your-configured-model"

[grants]
workspace = "/absolute/path/to/project"
tools = ["list_dir", "read_file"]
```

Save the config outside the workspace as `acp-agent.toml`. From that directory,
create a private token and start the listener.

```sh
umask 077
mkdir -p acp-private
(set -C; openssl rand -hex 32 > acp-private/bearer)
soulsteads-harness --config acp-agent.toml --home "$PWD/acp-private/state" \
  acp --listen 127.0.0.1:7413 --token-file "$PWD/acp-private/bearer"
```

The listener prints two URLs on stderr. Connect a native ACP client to
`ws://127.0.0.1:7413/acp` for WebSocket or `http://127.0.0.1:7413/acp` for
[Streamable HTTP](PROTOCOLS.md#acp-over-streamable-http) with HTTP/2 prior
knowledge. Use the bearer from that file for either transport. Set the
client’s session `cwd` to the output of
`realpath /absolute/path/to/project`. For a remote
connection, provide a TLS certificate chain and its private key with
`--tls-cert` and `--tls-key`, and set `--listen` to the operator-selected
interface. Connect via `wss://HOST:7413/acp` or `https://HOST:7413/acp`
using a hostname or IP in the server certificate and a CA trusted by the client.

Use a private state directory dedicated to this listener's trust boundary.
The config, token, private key and state must be outside the workspace. The
state directory is owner-only. The token and key must be regular files owned
by the service account, with mode `0600` or `0400` and a single link. Restart
the listener after token rotation. Treat every holder of its token as the
same operator, including authority to read the listener's journals and answer
tool approval requests. Use a separate service account, token and state for
a different trust boundary.

Workspace filesystem tools and explicitly configured operator MCP tools use
their ordinary grants and approval policies. A read-only config such as the
example can run on all three ACP transports. The listener refuses foreground
`run_command`, background command jobs, delegation and `[trusted_launch]`
profiles at startup. The [trusted launch](#trusted-linux-command-launch)
profile remains available through CLI run and session inspection.
Client-supplied MCP is available only through the separate stdio opt-in.
When serving Workboard goals, configure the same operator-pinned Workboard
credentials and tool policies as for stdio. The [protocol guide](PROTOCOLS.md#acp-over-websocket)
describes connection setup, session recovery and supported clients.

## Verify on Linux without credentials

Use an unprivileged Linux x86-64 account with user and network namespaces,
Landlock, the Rust toolchain with rustfmt, a C compiler/linker, Python 3.10+
with pidfd support, OpenSSL, util-linux (`unshare` and `setpriv`), iproute2,
and GNU coreutils. Put the actual toolchain executables on `PATH`. The example
selects an installed stable toolchain from rustup.

Populate a trusted Cargo registry cache separately with `cargo fetch --locked`
if needed. From a source export, pass that Cargo home and a new output
directory outside the source tree. Choose source and output paths without
`.cargo/config` or `.cargo/config.toml` in their ancestry. The verifier
refuses those files before building so a host Cargo configuration cannot
supply environment variables or build hooks.

```sh
toolchain_bin=$(dirname -- "$(rustup which --toolchain stable cargo)")
PATH="$toolchain_bin:$PATH" ./scripts/verify-linux.sh \
  "${CARGO_HOME:-$HOME/.cargo}" /tmp/harness-proof
```

The verifier copies only the registry index and crate archives. It runs
formatting, the locked Rust suite and a debug install with an empty inherited
environment apart from the explicit toolchain path and test settings. A
disposable network namespace allows loopback, and the checks run after dropping
its capabilities. The installed cases cover continuity, interrupted delegation,
ACP approval-wait EOF recovery and scoped MCP. They use scripted responses.
Logs, network setup and the installed binary hash stay in the output directory.
Namespace setup or any check failure fails the command.

## Distribution

The source is licensed under [Apache-2.0](../LICENSE). Third-party dependencies
retain their own terms and notices. Inspect the locked dependency closure and
its license files before distributing binaries or vendored dependencies.
`Cargo.toml` disables registry publication. This source archive contains no
vendored crates. A binary hash identifies that build; bit-for-bit
reproducibility has not been established.

The exercised preparation platform is Linux x86_64. Other platforms,
network-mounted state, hosted providers and editor versions need separate
qualification. A scripted loopback smoke test exercises installation and
local control flow. It gives no evidence of real-model task quality or of
compatibility with your provider.

### Attach packages to a draft release

Follow the [native release verification and draft handoff](native-releases.md).
The release build checks the reviewed third-party notice fingerprint and
qualifies Linux amd64 and ARM64 and macOS Intel and Apple Silicon. The
workflow produces the byte-verified bundle for the maintainer who stages the
matching draft. It has read-only GitHub permissions.

## Inspect a durable goal

Use the original agent configuration, private Harness home and exact session
ID. These reads work while the owning process is running and after it exits.
The view is available without Messaging.

```sh
soulsteads-harness --config "$config" --home "$state" goal-status "$session" --format text
```

To follow the same rich text report while the owner works, add
`--watch-secs 15`. The watcher polls only local journal metadata, emits a
new snapshot when the visible recorded state changes, and exits after the
bounded wait or when a complete terminal snapshot is observed. It does not
start, resume, approve or cancel a run. HTML exports remain single static
snapshots.

For a local browser report, create a private directory once and rerun the
export block when you want a new snapshot.

```sh
umask 077
report_dir=$(mktemp -d)

snapshot=$(mktemp "$report_dir/report.XXXXXX")
if soulsteads-harness --config "$config" --home "$state" \
    goal-status "$session" --format html >"$snapshot"; then
  mv -f -- "$snapshot" "$report_dir/goal.html"
  printf '%s\n' "$report_dir/goal.html"
else
  rm -f -- "$snapshot"
fi
```

Open `goal.html` as a local file. After exporting again for the same session,
reload the file. The Generated timestamp identifies which export the browser
is showing. Closing the page leaves the owning session alone. The file
has no scripts or external resources and contains private goal metadata.
Keep it in the private directory. The same command without `--format` still
returns the v1 JSON status.
When the owning client cancels during an empty-task readback, v1 reports that
cancellation and its operator action for the same goal. The earlier run
remains in the session history. A goal blocked by a recorded Workboard
cancellation tells the operator to review that cancellation.

### Read the goal report

| Field | How to interpret it |
| --- | --- |
| Generated time, verifier evidence time | When the report was generated, and when Harness last recorded the evidence. The writer-lock sample describes only the capture moment. |
| Timeline and current reason | Visible activity from available records, with coverage notices for omitted records and older activity. The current reason follows the recorded disposition; earlier waits remain in the timeline. |
| Request and tool totals | Durable reservations and unreserved units under the original caps. With incomplete coverage, only available-record reservations are shown; remaining budget and execution eligibility are unavailable. |
| Workboard issue, revision, stage | The latest recorded verifier readback. A correction label applies to the listed revision; older corrections stay in the timeline. Live submission details and reviewer identity are unavailable in the local record. |
| Incomplete snapshot | Last recorded goal disposition and verification are labeled as evidence from available records. Check a fresh export for current status. |
| Child outcome | Local child results are shown separately from independent goal verification. Durable goal admission excludes embedded delegation. |

For a configured file scope, verified file evidence refers to the recorded
check, not necessarily the current bytes. To inspect current files, run the
explicit [`verify-artifacts` command](#check-a-standalone-repair-against-an-evaluator-manifest)
against an independently obtained manifest. For verified goals with no
configured files, read the independently approved Workboard report.

## Reconnect to one run's recorded status

For a terminal view of one exact run, use `watch SESSION --run RUN`.
Add `--wait-secs 15` to poll for new recorded tool results or a terminal
record. This is a bounded local reader, not a second runner. It displays
recorded status, timestamps, attempt IDs and whether a tool result was
truncated; it never shows task text, tool arguments, tool output, or a model's
reasoning. An empty or caught-up view does not mean the selected run is still
active, waiting for approval, or stopped. Durable goal waiting and child
progress are not shown by this view.

To reconnect, pass the last printed JSON to `--cursor 'JSON'` for the same
agent, session and run. A replaced journal expires it. On a terminal record
the watch stops without advancing the last reconnect cursor past that record,
so a disconnected reader can see it again. Ctrl-C or closing the watcher
only stops observation. Return to the run's owning CLI or authenticated
editor/peer client for cancellation or approvals; the reconnect cursor
cannot grant either. Use the existing `steer` flow separately for active
session corrections after you verify the intended session is still current.

Use `observe SESSION --run RUN --reconnectable` for metadata-only pages.
Pass the returned `next_cursor` JSON back unchanged as `--cursor` on the
same command. After reaching the end, the same cursor can be polled while
the writer is active. A partial final record is not emitted or skipped.
Scope is the configured agent, exact session, exact run and installation;
replaced journals or invalid cursors require starting from a fresh page.

The local operator already needs access to the private agent state. A cursor
is not an authorization token. Pages never contain commands, tool output,
prompts or provider credentials, and they do not execute work, grant an
approval or signal a process. This is a local polling contract, not a hosted
status service or a cancellation endpoint.

To let a second local terminal request cancellation, the execution owner
must opt in by setting `limits.local_run_control = true` before starting the
run. A client under the same OS account and configured agent can then run
`cancel-run SESSION RUN`. This queues cancellation for that exact live run
only. Check the reconnectable status for the eventual result; a request
can race with completion and cannot undo an effect that already happened.
There is no PID signaling, remote permission, or approval shortcut.

See [Scoped local memory](SCOPED_LOCAL_MEMORY.md) for opt-in, read-only note recall.

For a third-party local reader, see the [explicit lifecycle consumer contract](LIFECYCLE.md).

## Observe approval waits without taking control

To record approval waits, opt in on the **owning** agent process before the
run starts:

```toml
[observation]
approval_waits = true
```

Use `watch SESSION --run RUN --include-approvals` for a terminal view, or
`observe SESSION --run RUN --reconnectable --include-approvals` for pages.
Keep the approval flag unchanged when resuming from its cursor. Enabling
wait recording adds a journal record that older binaries do not understand;
leave it off if the journal must remain readable by those binaries.

A request records that effective policy reached the existing approver, not
that there is a live human prompt now. A decision and a run finish are
separate metadata events. Exact run and attempt IDs let a reader correlate
them; arguments, tool names, decision reasons, provider call IDs and outputs
are not included. Pages report an `unknown` writer sample; these readers never
take the execution lock to test for liveness. An unanswered request is
historical metadata, never proof of a live prompt or permission.

A watcher disconnect does not end or approve anything. Only the existing
owning terminal/editor or configured approver can answer; these flags and
cursors cannot send a decision or mutate the run.

## Stop an interactive turn

In `soulsteads-harness chat`, type `/stop` and press Enter to cancel the active
turn or manual compaction. This returns to the chat instead of exiting. At a
tool approval question, `/stop` cancels the turn without granting approval.
At an idle prompt it reports that there is no active turn. It is a local
command: the text is not sent to the model or saved as a user message.

While work is active, chat keeps up to eight follow-up lines in order. If you
type more, it warns you and ignores the extra lines rather than blocking
`/stop`. Resubmit any ignored lines when the chat is ready.

Cancellation does not undo completed effects. An interrupted tool may still
have an unknown result; inspect it before acknowledging or retrying it.
ACP clients can continue to use the existing `session/cancel` notification.

## Check a pinned MCP server's OAuth metadata

Use `soulsteads-harness mcp-oauth-qualify --pins ./mcp-oauth-pins.toml` to
check whether a server advertises OAuth endpoints that match URLs you already
trust. The default check does not sign in, acquire or revoke tokens, check an
account, or enable tools. Existing stdio and static-header authentication are unchanged.

Fill in the exact URLs supplied by your server operator, not values copied
blindly from an HTTP redirect or returned by an unknown server:

```toml
resource = "https://mcp.example.com/mcp"
resource_metadata = "https://mcp.example.com/.well-known/oauth-protected-resource/mcp"
issuer = "https://login.example.com/"
issuer_metadata = "https://login.example.com/.well-known/oauth-authorization-server"
authorization_endpoint = "https://login.example.com/authorize"
token_endpoint = "https://login.example.com/token"
revocation_endpoint = "https://login.example.com/revoke"
scopes = ["files:read"]
```

The check uses HTTPS GET for the two pinned metadata URLs only. It verifies
the exact resource, issuer, and explicitly advertised scopes, and requires authorization code with
S256 PKCE and refresh, and refuses changed origins or endpoints, redirects,
and invalid TLS. For an internal CA, pass `--ca-file` with the CA PEM trusted
for both origins. This is a narrow operator preflight, not general MCP OAuth
discovery or conformance. Credential handling below is explicitly opt-in and
does not change authentication for ordinary model sessions.

### Check the binding of an already-issued token

For issuers that let your client use a dedicated OAuth token introspection
credential, the same preflight can verify one existing access token. Add pins
for the exact issuer endpoint, OAuth client ID, and the account's stable
issuer-assigned subject (not a username):

```toml
[introspection]
endpoint = "https://login.example.com/introspect"
client_id = "your-pre-registered-client-id"
subject = "the-issuer-assigned-account-subject"
```

Pass `--access-token-file ./access-token --introspection-bearer-file ./checker-token`
along with `--pins`. Use separate owner-only files containing one raw token
each; do not put credential values in the TOML or on the command line. The
only request in this mode that carries credentials is a POST to the exact introspection
endpoint already advertised by the pinned issuer. It refuses redirects and
requires an active Bearer token with exact issuer, single audience, client,
account subject, scope set, and a valid expiry. The report contains booleans,
not claims or token values. It checks current binding only, does not store
credentials or enable any MCP tools, and cannot sign in, exchange authorization
codes, refresh, or revoke credentials.

### Qualify one operator-authorized public-client exchange

With the same pins and a dedicated introspection credential, run
`mcp-oauth-qualify --pins ./mcp-oauth-pins.toml --authorize --introspection-bearer-file ./checker-token`.
Open the pinned issuer link shown by the command yourself. The issuer must
support pre-registered public clients, a [loopback redirect](https://www.rfc-editor.org/rfc/rfc8252.html#section-7.3)
with a dynamic port and path `/oauth/callback`, and [issuer identification](https://www.rfc-editor.org/rfc/rfc9207.html)
in the callback.
Do not share screenshots or logs of the in-progress authorization link.

The command reserves a local IPv4 loopback port for one callback. It requires
the exact callback host, path, state and issuer, sends an S256 authorization
code exchange to the pinned HTTPS token endpoint without redirects, and
introspects the result for the exact pinned account, client, resource and
scopes. Result JSON reports only verification flags; it does not print the
authorization code or any access or refresh token. The tokens are not saved
or installed into MCP. This remains a one-shot qualification; normal MCP
connections still use the existing credentials and grant model.

### Use one encrypted credential slot

The operator CLI can explicitly enroll, refresh, revoke, or check one pinned
MCP resource. It does not install OAuth into model sessions, start automatic
refresh, or change which tools normal runs can use.

- Create a separate owner-only file containing 32 raw random bytes, for example
  `(umask 077; set -C; openssl rand 32 > ./vault.key)`. Keep the key separate from
  the Harness home. Losing it means the slot cannot be decrypted.
- Add an optional top-level `probe_tool = "fixture_read"` next to `resource`
  only if you intentionally grant this exact empty-input tool for a probe.
  The server must annotate it as read-only and closed-world. The annotation
  is a claim by the server, not a sandbox; use only a trusted fixture.
- Pass the same `--pins`, `--ca-file`, `--introspection-bearer-file`,
  `--credential-slot NAME` and `--vault-key-file ./vault.key` on each invocation.
  Use `--credential-action enroll` for one manually mediated sign-in, then
  `refresh`, `revoke`, or `probe --probe-tool fixture_read` as needed.

The slot is authenticated and encrypted under the Harness home. Its binding
includes the exact pins and CA bundle bytes and the slot name. An encrypted
record never appears in session history or exports. Treat the key, separate
issuer credential, and authorized user account as sensitive; processes with
your privileges are not isolated by the vault. The probe rechecks attestation
after tool discovery and before sending an empty-argument call, does not
record tool output, and is never retried automatically.

Refresh and revocation remove the local active slot before sending a request.
An uncertain response, failed verification, or interruption does not restore
the previous credential; review issuer account state and re-enroll if needed.
Successful refresh requires both tokens to rotate and verifies the new access
token's complete binding. Revocation requests both token revocations and
reports success only if the pinned endpoint accepts both. If the key or local
state is lost, use the issuer's own controls to revoke credentials.

### Use the pinned read-only tool in a normal agent session

A standalone agent can opt into one OAuth-backed MCP server; this does not
turn OAuth credentials into permission to use tools. Independently list the
one pinned tool with `allow` or `ask`, and leave the default as `deny`:

```toml
[[mcp_servers]]
name = "protected"
transport = "http"
url = "https://mcp.example.com/mcp"
ca_file = "./service-ca.pem"
default_approval = "deny"
tools = { fixture_read = "ask" }

[mcp_servers.oauth_slot]
home = "./harness-home"
pins = "./mcp-oauth-pins.toml"
key_file = "./vault.key"
issuer_credential = "./checker-token"
slot = "test"
tool = "fixture_read"
```

This narrow mode permits one operator server and no local workspace, file or
shell tools, client-supplied MCP servers, or skills. The resource and tool must
match the encrypted pins. The tool must declare a closed-world, read-only
schema that allows no arguments. The pinned tool uses the same default
[on-demand discovery](PROTOCOLS.md#on-demand-tool-schemas) as other MCP tools. Before
dispatch, Harness rechecks the exact tool schema and re-attests the same token
under the slot lock. The SDK
transport sends credentials only while that authorization is live. It does
not open an authenticated background stream or send remote session teardown.

After a refresh, reconnect to resume. The existing session pins issuer,
resource, client, account, scopes, and trust rather than the token, so
ordinary rotation preserves the grant. Re-enrolling the same slot under a
different authority is a grant change, not ordinary rotation. Authorization
never widens tool grants. Credential values
are not added to prompts or tool arguments; a direct credential reflection in
the server response is refused rather than replayed to the model.
