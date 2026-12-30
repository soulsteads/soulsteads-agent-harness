# What Soulsteads Agent Harness still needs compared with OpenCode

## 29 December 2026 follow-up

We reviewed installed OpenCode v2.0.23 and the sibling `dev` checkout at
`66c84e018b` against Harness main at `03148c8`. The existing assessment below
records earlier comparisons. This pass prioritized the gaps where a local
coding workflow can continue through existing tool grants and approval.

| Priority | OpenCode workflow | Harness addition and acceptance check |
| --- | --- | --- |
| 1 | ACP execution modes and model effort | Start `acp` with granted `read_file` and `write_file` in a disposable workspace. Create a session and set `configId: "mode"`, `value: "plan"`. Verify a read and the absence of write attempts. Set `modeId: "build"` with `session/set_mode`; the same session can request one approved write. With a model-specific `provider.reasoning` declaration, use `configId: "effort"` to choose a supported level. The fixture verifies wire values, unsupported levels, alternate models and active-turn exclusion. [Protocol and limits](PROTOCOLS.md#choose-an-editor-mode-or-reasoning-effort) · [Fixture](../tests/acp/controls.rs) · [OpenCode controls][oc-options] |
| 2 | Undo and redo after a code change | Use the recovery ID from an approved `edit_files` batch with `workspace-edit revert EDIT_ID`. Review the inverse diff and repeat with `--confirm REVIEW_CODE`. Revert the resulting recovery ID to reapply. Verify exact file bytes at each stage and refusal after replacing a reviewed file. [Commands and limits](OPERATIONS.md#undo-a-reviewed-edit) · [Fixture](../tests/workspace_edit_cli.rs) · [OpenCode revert][oc-revert] |
| 3 | Project and model usage statistics | Run `stats --days 7 --models --tools --json` against the same private state after several tool-using turns. Check recorded response counts, token sums and tool outcomes against the journal. A session fork adds no inherited usage. Confirm the default project filter and ensure the report omits prompts, arguments, paths and IDs. [Commands and limits](OPERATIONS.md#review-local-usage-statistics) · [Fixture](../tests/stats.rs) · [OpenCode statistics][oc-stats] |

On Linux, **qwen4**, **qwen38**, and **halogen-qwen3.8-flash-next** each read
a random marker with one read attempt in Plan, wrote its exact bytes once
after Build permission, and reopened the session. Each model also proposed
one two-fragment edit in a separate workspace. One approval displayed both
fragments, and CLI undo and redo reproduced the expected bytes. Reusing the
earlier recovery ID after redo was refused. All three models also completed
turns with ACP effort set to High and then Profile default. A loopback relay
recorded `reasoning_effort: "high"` and then `"low"` at the actual provider
request boundary. This verifies the requests and successful responses.

We ran `stats --days 7 --models --tools --json` on all six live journals.
For each model, the Plan/Build journal reported four model responses and two
tool attempts. The separate edit journal reported three model responses and
two tool attempts. Input and output token totals matched the corresponding
provider usage rows in each journal. The stats command preserved the journal
bytes and omitted the workspace paths and fixture prompt markers.

| OpenCode workflow | Harness addition |
| --- | --- |
| [Stashed drafts][oc-stash] and [external editing][oc-editor] | [F9 draft actions](START-HERE.md#stash-or-edit-an-unsent-draft) provide one private stash per agent and project, explicit deletion, and foreground editing with a local executable. Restoring or editing populates the composer for review. [Terminal fixture](../tests/tty_approval.rs) |

In a disposable Linux terminal, we stashed a draft, restarted the chat, and
restored it. Neovim cancellation kept the original draft. Saving in Neovim
returned the edited text to the composer. The first provider request followed
a fresh Enter, and qwen38 returned the exact requested marker. We also verified
owner-only permissions, temporary-file cleanup, and confirmed stash deletion.

For [ACP session commands](PROTOCOLS.md#inspect-usage-and-compact-a-session),
the same three local models each completed a file read and two subsequent
turns. `/usage` left the journal unchanged. `/compact` covered four older
messages and retained four recent messages in each trial. After closing
and resuming, each model recalled the requested detail without another
tool call. The [protocol fixtures](../tests/acp/commands.rs) also check
partial usage, command discovery after a fork, cancellation, insufficient
history and rejection of a summary that would expand context.

For turn edit history, qwen4, qwen38, and halogen-qwen3.8-flash-next each made
one approved two-fragment change. After the ACP process closed, separate
offline CLI invocations found the edit by run, undid and reapplied it, and
refused both a stale receipt and a manual file change. The session journals
were byte-identical across those operations. The [CLI fixture](../tests/workspace_edit_cli.rs)
also covers truncated tool output and older complete receipts.

The same [reviewed batch](OPERATIONS.md#review-a-batch-of-workspace-changes)
can now replace existing text and create absent UTF-8 files in existing
directories. A live qwen38 ACP turn read one file and submitted one mixed
batch. Its single permission prompt showed the replacement and the complete
new file before either path changed. Offline CLI undo restored the existing
file and moved the created file to its recovery name. Redo refused an
occupied destination, then reproduced both reviewed byte sequences when the
path was free. The journal stayed byte-identical during undo and redo.
[CLI fixture](../tests/workspace_edit_cli.rs)

[Detached runs](BACKGROUND.md) let an operator leave an ordinary native
task running, inspect it, send a correction and review each tool request
from another terminal. The [live continuity test](BACKGROUND.md#repeat-the-continuity-test)
checks a multi-step task across repeated summaries and explicit session
continuation. The worker remains tied to the host and its process lifetime.
An optional [operator question](BACKGROUND.md#answer-an-operator-question)
offers two to four numbered choices during a detached turn. A local qwen38
run prompted for a choice, received the second option and used it in the
next reply. The native run recorded two model requests and one question
attempt. Separate fixtures exercised stale replies, privacy, cancellation
and a file write that still required its own approval. The standalone image
has documented exec controls. The suite's `background start --questions`
uses a separate profile and keeps the original profile and saved receipts.
These container paths have separate qualification cases. [Native fixtures](../tests/background.rs) · [Standalone instructions](container-image.md#enable-operator-questions-for-a-task) · [Suite instructions](https://github.com/soulsteads/soulsteads/blob/feat/integrated-runtime-20261229/docs/CONTAINER.md#opt-into-operator-questions)

[ACP operator questions](PROTOCOLS.md#answer-a-numbered-operator-question)
now use standard form elicitation on opted-in local stdio connections. In a
live qwen38 turn, the client selected the second option, and the model used
that choice to propose a file write. The client denied the separate write
permission and the destination stayed absent. The [ACP fixtures](../tests/acp/questions.rs)
exercise negotiation, Plan and Build, resume, malformed input, and stale
responses after cancellation.

In [full-screen chat](START-HERE.md#answer-an-agent-question), qwen38,
qwen4 and halogen-qwen3.8-flash-next each prompted for a choice and proposed
writing exactly the selected label. Declining the separate file approval
left the destination absent in all three runs. The [terminal tests](../tests/tty/questions.rs)
cover narrow displays, input isolation, cancellation, draft retention and
expiry during both questions and approvals.

The [local work view](LIFECYCLE.md#inspect-current-project-work) lists known
work for one project and suggests exact inspection commands. Its fixtures
check that live detached waits have supporting receipts and journal records,
and that stopped, stale, and journal-only entries have different evidence.
Inspection preserved the journals and issued no model requests.
[Work inventory fixtures](../tests/background.rs)

For [Workboard goals](WORKBOARD-GOALS.md#review-a-workers-file-requests),
qwen38, qwen4 and halogen-qwen3.8-flash-next each finished a reviewed
correction with six linked reads, one exact file write and three successful
checkpoints. An initial run exposed a problem in resumed tasks where the
summary could cover only the short conversation before the resume. The
new [active checkpoint](OPERATIONS.md#compact-a-session) keeps the latest
text instruction verbatim and can summarize completed tool rounds from
that turn. We killed each worker after the recorded write and held the
following request locally. After an independent review, a fresh process
verified the completed goal without another model call or write. The
operator explicitly restarted each worker.

Native Responses now accepts model-pinned reasoning effort on working
requests with bounded encrypted continuation. Loopback tests exercised
JSON and SSE, tool follow-ups, a restart and plain manual compaction.
Checker and compaction calls require the supported plain JSON result.
Hosted compatibility still needs qualification for the exact model and
endpoint. [Effort configuration](reasoning-effort.md#responses) · [Fixture](../tests/fixtures/responses_encrypted.py)

## Earlier investigation

**Investigation date** 28 December 2026 · **Scope** Native Rust client, terminal, editor protocol and coding workflows

The [earlier assessment](OPENCODE-PARITY.md) covered six workflows. It established useful overlap, but it did not exercise OpenCode’s Rust client directly. This investigation adds a build of that client, side-by-side terminal and editor runs, and a source review of the features behind them. It does not certify identical behavior across every provider, editor, operating system or plugin.

**Updated after the initial comparison.** The current Harness source supports project-scoped conversations, terminal search and branching, inline editor selections, reviewed file excerpts, model profile comparison and [reviewed local handoffs](session-handoffs.md). [Edit review](OPERATIONS.md#review-a-batch-of-workspace-changes) covers up to eight changes, including exact replacements and creation of absent UTF-8 files. [ACP session controls](PROTOCOLS.md#choose-an-editor-mode-or-reasoning-effort) expose eligible Plan/Build modes and model-specific reasoning effort. General file moves and deletions, directory creation in a batch, and broader provider support remain open.

| Result | Verification |
| --- | --- |
| [Fixed project association][h-cwd] | Repeated the original editor failure. A new no-tool session could be titled and listed. It reopened and forked in the correct project and rejected all three attempts to load, resume or fork in a different subdirectory. |
| [Added terminal search and improved help][h-find] | In a real terminal, Ctrl-F found a word in a prompt and a reply. Both directions worked across resize. Escape restored the draft. `/find fixture` worked from the empty composer. Search and help made zero extra provider requests. The [workspace label follow-up][h-label] clarified tool-free chats and brought the passing terminal suite to 31 tests. |
| [Accepted inline selections][h-selection] | All three local models read a unique code in an unsaved excerpt and recalled it after the ACP process restarted. No tools were granted. The source URI appeared in neither the journal nor replay. [Limits and example](PROTOCOLS.md#send-selected-text-from-an-editor) |

[What we ran](#what-we-ran) · [Terminal](#terminal-and-session-history) · [Editors](#editors-and-acp) · [Coding](#editing-and-running-code) · [Models](#models-and-context) · [Extensions](#delegation-and-integrations) · [Next steps](#recommended-order) · [Repeat the checks](#repeat-the-checks)

### Follow-up with installed clients on Linux

We compared OpenCode 2.0.23 and Harness through [the mixed library change](https://github.com/soulsteads/soulsteads-agent-harness/pull/239), then repeated handoff checks with the current source build. These tests used isolated homes and a local qwen38 model.

- **Project skills.** Both clients used the same two Git checkouts and `AGENTS.md` files. Each called a receipt skill and returned the correct project-specific code. OpenCode located `.opencode/skills` automatically. Harness used an explicit portable root and [Hermes project](AGENT-CONTEXT.md#find-a-local-conversation). Its separate [mixed library test](../tests/mixed_skills.rs) covers ordered OpenClaw, Hermes and portable roots. A live handoff used the original Hermes meeting skill and the OpenClaw dashboard reference across a restart.
- **OpenCode transfer.** `session export --sanitize` excluded the test prompt, receipt and original path. The private export included all three. We imported each file into an empty home and another checkout. The private import recalled the code without calling tools even after the source skill was removed from that checkout. With tools disabled, the provider refused an empty `tools` list. Enabling the read tool allowed the request.
- **Harness transfer.** The [reviewed transfer](../tests/session_handoff.rs) defaults to metadata. With visible chat selected, a warehouse profile read a private ledger and a tool-free dispatch profile recalled the parcel code twice across restarts. The file omitted the ledger comment, grants and source title. A fresh terminal reopened an imported chat through the picker. ACP loaded the text as one untrusted reference and resumed it in another process. Changing the project directory after review required a new confirmation. Harness accepts its own bounded local format. It does not import OpenCode JSON or fetch shared conversations from URLs.

- **Harness edit review.** In the terminal and ACP, qwen38 proposed two replacements in one file. The first inserted a line. Both clients showed the second part moving from line 3 to line 4 before approval. The CLI recovered one original for that file. A separate test with a locked second file reported which file changed and which stayed untouched.

## Which implementation we compared

| Component | Role in the comparison |
| --- | --- |
| [Harness at `ef3f12c4d9`][h-base] | Linux build reporting 0.3.0. The [Rust engine](../src/engine.rs), model adapters, policy, tools, journal and terminal run in one product. The commit identifies the build more precisely than the version string. |
| [OpenCode `dev` at `67ce63eacc`][oc-cli] | Built and ran `opencode-native` (`vlocal`) from `packages/cli-rs`. This is the Rust CLI, OpenTUI frontend and Agent Client Protocol (ACP) adapter. The upstream README describes it as unshipped at this revision. |
| [OpenCode service][oc-architecture] | The Rust client speaks HTTP to a TypeScript service. Live runs used an installed **OpenCode 2.0.23** companion selected by `OPENCODE_TS_BIN`. References to `packages/core` describe the pinned checkout. The installed companion may differ from that source. |
| [OpenCode Rust AI SDK][oc-sdk] | Separate provider library in `packages/ai-rs`. Its advertised 38 providers include opt-in features. The library’s feature list does not establish what the running terminal can use. |

The comparison follows what a user can do. A capability exposed only by a command or editor still counts, with its interface called out. **Ran** means observed in this investigation. **Source** means the implementation was traced without claiming a live result. Earlier live runs are identified separately. Recommendations are proposed acceptance tests, not commitments to copy every OpenCode surface.

## What we ran

These results describe the compared baselines unless a follow-up is marked. The fixes above are on the development branch. Check your installed build before relying on them.

| Check | Observed behavior |
| --- | --- |
| **Ran** · Clean start and navigation | Both Rust clients opened in disposable Linux terminals at 108×30. OpenCode `/models`, Harness `/model`, and both clients’ `/sessions` and `/help` ran without an inference request. At 42×14, Harness still showed the selected profile and picker controls. Its help scrolled to the trailing keyboard tips, hiding the command list. |
| **Ran** · Find text | A loopback fixture returned a known answer. With OpenCode’s `experimental.session-find` enabled, `/find` reported **1 of 2** for a word in the prompt and response, including after resize. The feature is gated in [the Rust client][oc-actions]. Baseline Harness reported an unknown command and made no extra model request. |
| **Ran** · Editor lifecycle | The Rust OpenCode adapter initialized, created a session, switched modes, listed, forked an empty session, closed and deleted the test child, then closed and resumed the parent. No model call was needed. Harness switched between two explicitly configured model choices, completed a loopback prompt, forked, closed and resumed. It returned `-32601` for `session/set_mode`, consistent with its advertised controls. |
| **Ran** · Editor selection | An ACP text resource carried a unique marker for a nonexistent test file. OpenCode passed the embedded text to the local fixture. Harness advertised `embeddedContext=false` and rejected the block with `-32602` before dispatch. A plain text prompt still worked. |
| **Ran** · Project identity | With `tools = []`, a successful Harness prompt was followed by a failed rename, zero inventory results and successful reattachment from the wrong subdirectory. A second run granting only `read_file` behaved correctly. Details below. |
| **Ran** · Harness regression suite | The baseline passed 947 tests. With inline editor selections, 954 passed and zero failed. One live test was skipped by default in both runs. We ran it separately against three local models and checked the artifacts and recorded permission counts. |
| **Ran** · Real local inference | On Qwen4, Halogen Qwen 3.8 Flash Next and Qwen38, the official Rust ACP client received exactly one permission request for each of allow, reject and cancel. Only the approved file existed. Its bytes were exactly `RS_ACP_OK 3306`. Cancel returned `Cancelled`. This qualifies Harness on those endpoints, without ranking model quality or speed. |

### Editor and command-line follow-ups

- **Neovim.** The [documented adapter](EDITORS.md) launched through `soulsteads-harness neovim` in an isolated configuration using Neovim 0.12.5 and CodeCompanion 20.2.0. A two-turn conversation with Halogen produced the correct first calculation and a second result based on the first. Both turns shared one journal with no tool attempts. CodeCompanion sent ordinary prompts. The inline resource tests used a separate protocol client.
- **Harness CLI.** `run --format jsonl` returned a structured session ID. From separate processes, `sessions`, `show` and `fork` worked without a provider request. The parent journal was byte-identical after forking. The diagnostic summary did not include our synthetic prompt marker.
- **OpenCode CLI.** `run --standalone --format json --title` created a named session. `session list --format json` found it. `session export` included the test prompt and `session export --sanitize` removed that marker. This one marker is not a general guarantee of redaction. A new `run --session … --fork` prompted a child successfully.

### The project association bug

Create a session at a permitted project root with no tools. Send one prompt, set a title and list sessions for that root. At the baseline, `session/set_title` returned `-32002` and the list was empty. After closing the attachment, load, resume and fork all accepted an **admitted subdirectory** as the current project. The same three operations correctly refused a folder outside the permitted root. No file access was obtained.

The [engine](../src/lib.rs) omits the workspace from the authority granted to a tool-free model. [Session inventory](../src/acp.rs) and [title storage](../src/journal.rs) used that grant as the project identity. A missing grant therefore hid the conversation. New sessions record the canonical editor folder separately when there is no workspace grant. Forks retain it, and a change of grants clears it. Existing journals with no recorded directory remain outside the directory inventory. The [reconnection test](../tests/acp.rs) verifies that the model still receives no tools.

## Terminal and session history

| Workflow | What exists in Harness | What is missing or different |
| --- | --- | --- |
| **Ran** · Find and revisit | [Local search](START-HERE.md#find-text-in-the-open-conversation) and [project sessions](START-HERE.md#find-and-switch-terminal-sessions) support loaded-text search, project listings, rename, archive and restore. | OpenCode also has [local text search][oc-find] and a [message timeline][oc-actions]. [Saved conversation search](START-HERE.md#search-saved-conversations) reads bounded local history. The full-screen picker stays within the active project. CLI operators can request archived or cross-project matches. |
| **Ran** · Rename and branch | [Timeline and CLI forks](conversation-forks.md) create a separate child at a reviewed point. The picker shows parent and branch relationships. | A conversation fork preserves the existing files. Restoring file changes by turn requires separate review and recovery. |
| **Ran** · Resume and share | [Local handoffs](session-handoffs.md) move selected conversation text into a fresh session. `show`, `observe` and `watch` inspect the original work. | [OpenCode][oc-sessions] also offers session import and export. Harness has no remote sharing, arbitrary history import or cross-client file format. |
| **Ran** · Compose | [Review a file excerpt](START-HERE.md#review-a-file-excerpt-before-sending) in the terminal or CLI before attaching it. [Stash or edit an unsent draft](START-HERE.md#stash-or-edit-an-unsent-draft) in the terminal. Inline images require an enabled model. | OpenCode supports [broader attachments][oc-attach]. |
| **Source** · Discover commands | [Harness commands](../src/terminal_ui.rs) cover setup, profile review, storage, sessions, copy, skills and recovery. Escape cancels a turn or dismisses the current modal. | OpenCode’s palette is contextual and its [CLI settings][oc-settings] support key bindings. Keep one discoverable list of active shortcuts in Harness, including at narrow sizes. Avoid placing a long help response at the bottom of the conversation. |

## Editors and ACP

| Workflow | OpenCode Rust client | Current Harness behavior and practical gap |
| --- | --- | --- |
| **Ran + source** · Session operations | [Dispatch][oc-acp] includes delete and mode selection. Renaming is a TUI action. No `session/set_title` handler appeared in this Rust dispatcher. | [ACP operations](PROTOCOLS.md#session-operations) include new, prompt, list, load, resume, cancel, close, fork and title. An eligible ACP session offers Plan and Build; an explicitly configured trusted local stdio editor can also [start every attachment in protected Plan](PROTOCOLS.md#start-every-trusted-editor-attachment-in-plan). Local stdio [session deletion](PROTOCOLS.md#restore-an-archived-editor-session) archives an attached idle conversation. [Tests](../tests/acp/delete.rs) cover removal, slot reuse, refusal during review and local recovery. |
| **Ran + source** · Model and effort | [Config options][oc-options] include model, mode and effort when the selected model offers variants. | [Configured model choices](PROTOCOLS.md#model-providers) can change between turns on one attachment. The [ACP effort selector](PROTOCOLS.md#choose-an-editor-mode-or-reasoning-effort) offers declared levels for the active model. Profile default restores the configured [fixed or adaptive policy](reasoning-effort.md). A fresh process starts with the configured model and effort. |
| **Ran + source** · Files and context | [Content conversion][oc-content] accepts embedded text and resource references. Initialization advertised image input, additional directories and client-supplied HTTP MCP. | Harness accepts text and optional inline images under bounds. It binds to one permitted workspace. [Client-supplied MCP](PROTOCOLS.md#client-supplied-mcp-trusted-stdio-clients-only) requires explicit opt-in and accepts stdio commands. Operator-configured HTTP MCP is a different path. The [follow-up][h-selection] accepts inline text selections. Broader resource types and additional directories remain separate decisions. |
| **Ran + source** · Interactive updates | [Turn translation][oc-turn] includes child work and usage. [Elicitation][oc-forms] checks whether the client can display forms and supports a wider question schema. Mid-turn steering uses `_session/steering`. | Harness has tool progress and approval, optional WebSocket transport and `_soulsteads/steer`. Opted-in stdio clients can answer a numbered question through ACP form elicitation. [Question protocol](PROTOCOLS.md#answer-a-numbered-operator-question) · [Harness transport](PROTOCOLS.md#acp-over-websocket) |

## Command-line coverage

The following is a map of user tasks across the two binaries. We checked the compiled help for these command groups. The runs above identify which ones we also exercised.

| Task | OpenCode native | Harness and remaining work |
| --- | --- | --- |
| Start work from a script | `run` supports an agent, model variant, file, worktree, title, fork and archived session. | `run` accepts stdin, explicit model and workspace, images, a session ID, approval options and text or JSONL output. File selection, branching and choosing a role are separate workflows. |
| Inspect settings and connect | `debug config`, `debug paths`, `models`, `auth` and `mcp` cover inspection, login and connection management. | `capabilities`, `settings`, private TOML profiles, terminal setup and protocol-specific checks cover parts of this. A single redacted view of the selected profile, effective paths and capability mismatches would simplify support. |
| Review usage | `stats` can group by project, model and tool and emit JSON. | Harness also provides project-scoped statistics with optional model and tool totals and JSON output. `show`, `observe` and the session journal provide per-run reconciliation. [Harness statistics](OPERATIONS.md#review-local-usage-statistics) |
| Manage a service or peer | `service`, `serve`, `machine` and `pair` support a managed server and clients. | `acp` supports stdio and an opt-in listener. `a2a` provides peer operations. Keep machine enrollment in optional management tools and preserve local startup without a daemon. |
| Recover interrupted work | Commands for session history, continuation, export and import. | [`work`](LIFECYCLE.md#inspect-current-project-work) links project-scoped live, waiting, and interrupted records to read-only inspection commands. `jobs`, `children`, `watch`, `cancel-run`, detached task receipts and explicit interrupted-attempt acknowledgement cover deeper recovery. [Background recovery](BACKGROUND.md#inspect-and-continue) |

## Editing and running code

| Workflow | What exists in Harness | What is missing or different |
| --- | --- | --- |
| **Source** · Locate code | [File search](OPERATIONS.md#choose-file-and-command-tools) supports literal, regex, glob filtering and filename-only discovery. [Batch reads](../src/tools/read_batch.rs), [Rust declarations](../src/tools/rust_declaration.rs), [Cargo navigation](../src/tools/cargo_navigation.rs) and [diagnostics](../src/tools/cargo_diagnostics.rs) narrow the result. | OpenCode has [grep][oc-grep] and [glob][oc-glob]. Core search is already covered. Faster navigation from a result to a precise line in the terminal is the practical opportunity. |
| **Ran + source** · Review changes | [Reviewed edits](OPERATIONS.md#review-a-batch-of-workspace-changes) support up to eight non-overlapping replacements or file creations in one batch. Each new file must have an existing parent and an absent target. The same approval, identity rechecks, and partial recovery cover both operations. | The [OpenCode patch tool][oc-patch] handles add, update, delete and move operations. Harness supports deletion through reviewed undo of a confirmed creation. Arbitrary deletions, moves, and directory creation remain open. |
| **Ran + source** · Undo and redo | Turn edit history links approved `edit_files` batches and reversals to their runs. Confirmed creations can be undone and recreated through separate reviews. An operator-only workspace checkpoint captures up to 32 existing regular files and requires a fresh restore plan. [Turn history](OPERATIONS.md#find-and-review-a-turns-edits) · [Checkpoint implementation](../src/workspace_checkpoint.rs) | OpenCode links session diffs, snapshots and revert. Harness recovery is scoped to selected files or approved batches. Session-wide change tracking across created and removed paths remains open. [OpenCode snapshots][oc-snapshot] |
| **Source** · Diagnostics | Harness reads bounded Cargo JSON diagnostics and uses approved Cargo commands. Lexical lookup has limits. | OpenCode’s TUI [renders diagnostics][oc-diagnostics], but the V2 [write][oc-write] and [edit][oc-edit] tools still mark live LSP work as unfinished at this revision. We could not establish an end-to-end language server advantage here. |
| **Ran + source** · Approve work | [Policy](../src/policy.rs) separates tool grants, approval modes and minimum requirements. The real-model test verified per-request decisions. | [OpenCode policies][oc-policy] can match resources and [remember approvals][oc-permission]. Consider a clearly scoped, expiring choice for repeated reads. Keep the existing grant ceiling and required review for edits. |
| **Source** · Commands and jobs | [Command execution](../src/tools/command.rs) uses approved argument lists. [Jobs](../src/engine/jobs.rs) provide bounded background work. [Isolation](COMMAND_ISOLATION.md) describes actual limits, including what Linux restrictions leave accessible. | OpenCode has a [shell tool][oc-shell], [terminal panes][oc-pane] and [worktree controls][oc-worktree]. Show progress, output and stop controls for existing jobs first. A general shell would change the trust boundary. |

## Models and context

A redacted [`doctor` report](OPERATIONS.md#check-the-model-destination)
now checks the exact selected profile, destination, credential availability,
effective local approvals and adapter declarations before any task is sent.
Its opt-in synthetic probes passed text, streaming, and function selection on
qwen38, qwen4, and halogen-qwen3.8-flash-next. qwen4 also identified the
synthetic image, while the other two endpoints returned HTTP 400 for that
image request. The probes executed no tools and created no sessions. This
records the tested endpoints and requests. Hosted and other model variants
still need separate checks. [Doctor fixtures](../tests/doctor.rs)

| Workflow | Evidence and assessment |
| --- | --- |
| **Source** · Connect a provider | The [Harness provider selector](../src/provider/mod.rs) dispatches OpenAI-compatible Chat Completions, Responses, [Anthropic Messages](PROTOCOLS.md#anthropic-messages-opt-in) and [Gemini generateContent](PROTOCOLS.md#gemini-generatecontent-opt-in). The two new adapters support text and ordinary tools with API keys. Gemini models requiring thought signatures are unsupported. Hosted account tests, broader cloud authentication and coverage of [OpenCode’s service catalog][oc-provider] remain open. For a local stack, [preview the selected origin and model](OPERATIONS.md#check-the-model-destination), then test feature support on the selected server. |
| **Ran + source** · Change models | The terminal can review a profile, start a fresh chat or find a matching profile for an older chat. ACP model selection keeps the attached conversation. These behaviors are different from switching a whole Messaging backend with `/backend`. Make the effect on history and permissions explicit before a switch. See [model selection](START-HERE.md#choose-a-saved-model). |
| **Source** · Stream a response | All four Harness adapters accept server-sent events for working turns. [Chat Completions](../src/provider/openai.rs) validates the terminal outcome before delivering text fragments. [Responses](../src/provider/responses.rs), Anthropic Messages and Gemini generateContent hold results until a validated terminal event and clean end of stream. They do not emit incremental text callbacks. [OpenCode’s client][oc-turn] can forward deltas. Show that work is progressing without publishing refused content or partially received tool calls. A transport supporting SSE alone does not prove low time to first displayed text. |
| **Source** · Fit a context window | Harness supports ordinary manual and automatic checkpoints and a separately enabled, charged checkpoint at a clean in-run tool boundary for supported goals. OpenCode has background preparation and multiple compaction paths. Compare the same task, served model, recall and usage before changing compaction behavior. [Harness context management](CONTEXT_MANAGEMENT.md) · [Goal checkpoints](WORKBOARD-GOALS.md#bound-context-during-a-goal) · [OpenCode compaction][oc-compact] |
| **Source** · Project knowledge | [Scoped memory](SCOPED_LOCAL_MEMORY.md) is an explicit read-only source. Agent instructions, skills and journal evidence are separate. OpenCode includes [project instruction discovery][oc-instructions] and [cross-session search][oc-session-search]. Harness now offers [local history search](START-HERE.md#search-saved-conversations) with opt-in cross-project results. A reviewable project-instructions preview could reduce setup. |
| **Source** · Parallel work | [Batch reads](OPERATIONS.md#choose-file-and-command-tools) can use two joined workers for explicit windows in distinct local files, preserving request order, grants and tool charges. Model tool calls remain sequential within a turn. [OpenCode’s runner][oc-step] can start work from streamed events. |

## Delegation and integrations

| Workflow | Evidence and assessment |
| --- | --- |
| **Source** · Delegate and review | [Harness children](DELEGATION.md) support named roles with narrower tool grants, activity counts on owned handles, scoped operator corrections, a bounded worker group and independent review. The parent shares its provider and budget and tracks interrupted work. [OpenCode subagents][oc-child] support configured model or role selection, follow-up by session ID and [background recovery][oc-child-job]. Harness correction requires the original active child. Process loss calls for read-only inspection before the operator decides what to do. |
| **Source** · Add skills, tools and extensions | [Harness skills](../src/skills.rs) use selected roots. [Plugin manifests](../src/plugins.rs) pin remote MCP configuration. OpenCode has [skill discovery][oc-skills] and an [executable TUI plugin interface][oc-plugins]. Make installed integrations and their permissions easy to inspect. Executing arbitrary extension code is a separate product decision. |
| **Ran + source** · Ask questions | Harness offers an explicit operator-question grant with single-choice answers and a separate approval channel in [full-screen chat](START-HERE.md#answer-an-agent-question), [detached tasks](BACKGROUND.md#answer-an-operator-question) and [negotiated ACP stdio](PROTOCOLS.md#answer-a-numbered-operator-question). OpenCode supports multiple questions, multi-select and eligible custom answers. [OpenCode question schema][oc-question] |
| **Source** · Use external services | Harness offers operator-approved MCP integrations and pinned public-document reads. OpenCode includes configured web search and media tools. Any broader access needs a destination, data and approval review. [Pinned public documents](PINNED_WEB.md) · [OpenCode web search][oc-web] |
| **Ran + source** · Operate across clients | OpenCode CLI help exposes service, server, machine, pairing, usage statistics and session transfer commands. Harness provides [ACP and A2A](PROTOCOLS.md), [lifecycle observation](LIFECYCLE.md), [Workboard goals](WORKBOARD-GOALS.md) and [local artifact checks](LOCAL-GOALS.md). A general web control plane is outside the current binary. Preserve standalone use and let optional Soulsteads interfaces connect through documented protocols. |

## Recommended order

| Priority | User outcome | Acceptance check |
| --- | --- | --- |
| 1 · Fixed | Tool-free editor conversations stay in their project. | Rename, list, reload, resume and fork after restarting the client. A different subdirectory is refused. Parent bytes and effective grants stay unchanged. |
| 2 · Implemented | Find a previous answer and understand the available commands. | Search loaded prompts and replies without contacting a provider. Navigate both directions. Preserve a draft and the match on resize. Escape closes search. Help remains usable at 42×14. |
| 3 · Implemented | Ask about an unsaved selection without granting filesystem access. | Accept bounded text already supplied by the editor. Treat labels and content as untrusted. Never dereference an arbitrary path or URL. Reject oversized and unsupported blocks before a model call. |
| 4 · Implemented | Understand exactly which lines a tool would change. | Review multiple replacements in one file in the CLI, terminal and ACP. Verify original and updated coordinates, reject conflicts, and recover one original per file. |
| 5 · Implemented | Rename, branch, archive, restore and transfer reviewed chat. | Verify the source journal stays unchanged. Confirm that an imported reference grants no permissions and that the destination profile controls subsequent work. |
| 6 · Implemented | Know which endpoint will receive a prompt and why a feature is unavailable. | [`doctor`](OPERATIONS.md#check-the-model-destination) shows the selected adapter, model and origin, redacted readiness, and local approvals. Optional synthetic probes distinguish declared streaming, vision and tool selection from the observed result. Review one planned task with `context preview --destination`. |

Larger changes such as automatic workspace snapshots, new provider protocols, remembered permissions, nested workers, a plugin runtime and interactive shells need individual design reviews. Existing controls protect local files and reduce surprising side effects. Keep each built product independently usable.

### Next acceptance checks

| Priority | Bounded change | Acceptance check |
| --- | --- | --- |
| 1 · Implemented | Review new files in the same batch as existing-file replacements. | Validate exact bytes, refuse occupied or linked destinations, and identify partial writes. Undo and redo use separate reviews of a confirmed creation. General moves and deletions remain open. [Workspace operations](OPERATIONS.md#review-a-batch-of-workspace-changes) |
| 2 · Implemented | Let a capable ACP client display a numbered operator question. | Verify the explicit grant, client capability, exact session and attempt binding, stale input, cancellation, and independent write approval. The local qwen38 trial verified the wire and model behavior. Each editor's rendering still needs client-specific verification. [Question protocol](PROTOCOLS.md#answer-a-numbered-operator-question) |
| 3 · Implemented | Give an operator one local view of waiting or interrupted work. | Show exact project scope, task identity, last recorded action, evidence, and an inspection command. Flag bounded scans and verify that inspection requires neither inference nor restart. [Work view](LIFECYCLE.md#inspect-current-project-work) |
| 4 · Pending | Qualify one authorized hosted model for sustained native work. | Record the exact destination, adapter, model and budget. Complete a reviewed write across several tool turns and a checkpoint, then verify the file after reconnecting. Exercise refusal, rate limiting, idle timeout and unknown usage with a controlled peer. Record those controls separately from live provider evidence. |

## Repeat the checks

1. Use isolated home, configuration, cache, data and workspace directories. Build the [pinned Rust client][oc-cli] with its Bun wrapper and a compatible TypeScript companion. Use a loopback provider with synthetic content, disable external plugins and avoid sharing existing account data. The upstream [testing guide][oc-tests] explains its terminal and protocol comparisons.
2. In Harness, run `cargo test --locked --offline --no-fail-fast -- --test-threads=1` after dependencies are available. The [ACP test module](../tests/acp.rs) documents the `LIVE_*` variables for the separately ignored `live_official_rust_client_allow_reject_and_cancel` case. Use a disposable workspace, grant only `write_file` with approval set to `ask`, and check permission counts and exact files in addition to the exit code.
3. Start `opencode-native --standalone --no-plugins` and `soulsteads-harness --config <profile> --home <private-home> chat --tui` in separate terminals. Compare pickers, help, a known answer, resize, search and cancellation. Enable `experimental.session-find` in the test OpenCode `cli.json` for the search case. Count provider requests while navigating.
4. For each `acp` process, exchange newline-delimited JSON-RPC 2.0 messages for ACP v1 over stdio. Initialize with `protocolVersion: 1`, create a session with an absolute `cwd` and empty `mcpServers`, then inspect the returned capabilities before exercising the operations above. Use both empty and read-only grants in Harness. Repeat after closing and from a fresh process. Separate unsupported methods from failures of advertised features.
5. Keep the [terminal](../tests/tty_approval.rs), [WebSocket](../tests/acp_websocket.rs), [coding tool](../tests/coding_tools.rs) and [batch read](../tests/read_batch.rs) regressions alongside the editor cases. Record expected differences explicitly rather than treating screenshots alone as proof of behavior.

### Limits

This was a Linux comparison of selected workflows and a broader code review. It did not qualify hosted credentials, all provider variants, editors beyond the stated Neovim scenario, full plugin compatibility, every terminal emulator, non-Linux packaging or OpenCode’s separate desktop projects. The local model trials exercised Harness. The side-by-side terminal and protocol checks used synthetic providers. No performance or security-equivalence claim follows from these tests.

[h-base]: https://github.com/soulsteads/soulsteads-agent-harness/tree/ef3f12c4d924
[h-label]: https://github.com/soulsteads/soulsteads-agent-harness/commit/baa08a6bfd42
[h-selection]: https://github.com/soulsteads/soulsteads-agent-harness/commit/01942370c36b
[h-cwd]: https://github.com/soulsteads/soulsteads-agent-harness/commit/9747cb51b98a
[h-find]: https://github.com/soulsteads/soulsteads-agent-harness/commit/ea6bd79fdf8b
[oc-cli]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/README.md
[oc-architecture]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/docs/architecture.md
[oc-sdk]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/ai-rs/README.md
[oc-tests]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/docs/testing.md
[oc-actions]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/tui/src/routes/session/actions.rs#L93-L130
[oc-find]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/tui/src/routes/session/find.rs
[oc-sessions]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/tui/src/dialogs/session_list.rs
[oc-reference]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/tui/src/prompt/autocomplete/reference.rs
[oc-stash]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/tui/src/prompt/stash.rs
[oc-editor]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/tui/src/prompt/external_editor.rs
[oc-attach]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/tui/src/prompt/attach.rs
[oc-settings]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/local/src/cli_config.rs
[oc-acp]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/acp/src/agent.rs#L26-L73
[oc-options]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/acp/src/config_option.rs#L35-L95
[oc-content]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/acp/src/content.rs#L24-L102
[oc-turn]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/acp/src/turn.rs
[oc-forms]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/acp/src/elicitation.rs
[oc-grep]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/tool/plugin/grep.ts
[oc-glob]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/tool/plugin/glob.ts
[oc-patch]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/tool/plugin/patch.ts
[oc-diff]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/session/diff.ts
[oc-snapshot]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/snapshot.ts
[oc-revert]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/session/revert.ts
[oc-diagnostics]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/tui/src/routes/session/tools/diagnostics.rs
[oc-write]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/tool/plugin/write.ts#L31
[oc-edit]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/tool/plugin/edit.ts#L280
[oc-policy]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/permission/policy.ts
[oc-permission]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/permission.ts
[oc-shell]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/tool/plugin/shell.ts
[oc-pane]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/tui/src/terminal/pane.rs
[oc-worktree]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/crates/tui/src/dialogs/worktrees.rs
[oc-provider]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/provider.ts
[oc-background]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/session/compaction-background.ts
[oc-compact]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/session/compaction.ts
[oc-instructions]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/instruction-discovery.ts
[oc-session-search]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/tool/plugin/session-search.ts
[oc-step]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/session/runner/step.ts#L150-L174
[oc-child]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/tool/plugin/subagent.ts
[oc-child-job]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/session/subagent-job.ts
[oc-skills]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/config/plugin/skill.ts
[oc-plugins]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/cli-rs/docs/plugins.md
[oc-question]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/tool/plugin/question.ts
[oc-web]: https://github.com/anomalyco/opencode/blob/67ce63eaccd2/packages/core/src/tool/plugin/websearch.ts
[oc-stats]: https://github.com/anomalyco/opencode/blob/66c84e018b/packages/cli-rs/crates/cli/src/commands/stats.rs
