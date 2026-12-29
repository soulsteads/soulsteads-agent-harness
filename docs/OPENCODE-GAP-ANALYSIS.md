# What Soulsteads Agent Harness still needs compared with OpenCode

**Investigation date** 28 December 2026 · **Scope** Native Rust client, terminal, editor protocol and coding workflows

The [earlier assessment](OPENCODE-PARITY.md) covered six workflows. It established useful overlap, but it did not exercise OpenCode’s Rust client directly. This investigation adds a build of that client, side-by-side terminal and editor runs, and a source review of the features behind them. It does not certify identical behavior across every provider, editor, operating system or plugin.

**Updated after the initial comparison.** The current Harness source supports project-scoped conversations, terminal search and branching, inline editor selections, reviewed file excerpts, model profile comparison and [reviewed local handoffs](session-handoffs.md). [Edit review](OPERATIONS.md#review-an-edit-across-existing-files) covers up to eight exact replacements in existing files, including several changes in one file. General patches that add, move or delete files, selectable editor modes and broader provider support remain open.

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
| **Ran** · Find and revisit | [Local search](START-HERE.md#find-text-in-the-open-conversation) and [project sessions](START-HERE.md#find-and-switch-terminal-sessions) support loaded-text search, project listings, rename, archive and restore. | OpenCode also has [local text search][oc-find] and a [message timeline][oc-actions]. Searching the entire history across projects remains a separate question. |
| **Ran** · Rename and branch | [Timeline and CLI forks](conversation-forks.md) create a separate child at a reviewed point. The picker shows parent and branch relationships. | A conversation fork preserves the existing files. Restoring file changes by turn requires separate review and recovery. |
| **Ran** · Resume and share | [Local handoffs](session-handoffs.md) move selected conversation text into a fresh session. `show`, `observe` and `watch` inspect the original work. | [OpenCode][oc-sessions] also offers session import and export. Harness has no remote sharing, arbitrary history import or cross-client file format. |
| **Ran** · Compose | [Review a file excerpt](START-HERE.md#review-a-file-excerpt-before-sending) in the terminal or CLI before attaching it. Inline images require an enabled model. | OpenCode also offers [stashed drafts][oc-stash], an [external editor][oc-editor] and [broader attachments][oc-attach]. |
| **Source** · Discover commands | [Harness commands](../src/terminal_ui.rs) cover setup, profile review, storage, sessions, copy, skills and recovery. Escape cancels a turn or dismisses the current modal. | OpenCode’s palette is contextual and its [CLI settings][oc-settings] support key bindings. Keep one discoverable list of active shortcuts in Harness, including at narrow sizes. Avoid placing a long help response at the bottom of the conversation. |

## Editors and ACP

| Workflow | OpenCode Rust client | Harness baseline and practical gap |
| --- | --- | --- |
| **Ran + source** · Session operations | [Dispatch][oc-acp] includes delete and mode selection. Renaming is a TUI action. No `session/set_title` handler appeared in this Rust dispatcher. | [ACP operations](PROTOCOLS.md#session-operations) include new, prompt, list, load, resume, cancel, close, fork and title. Deletion and mode selection are missing. Treat deletion separately from closing and retain recoverable evidence. |
| **Ran + source** · Model and effort | [Config options][oc-options] include model, mode and effort when the selected model offers variants. | [Configured model choices](PROTOCOLS.md#model-providers) can change between turns on one attachment. [Reasoning effort](reasoning-effort.md) supports fixed and adaptive policies, but the editor cannot select it the same way. A fresh process starts with the configured model. |
| **Ran + source** · Files and context | [Content conversion][oc-content] accepts embedded text and resource references. Initialization advertised image input, additional directories and client-supplied HTTP MCP. | Harness accepts text and optional inline images under bounds. It binds to one permitted workspace. [Client-supplied MCP](PROTOCOLS.md#client-supplied-mcp-trusted-stdio-clients-only) requires explicit opt-in and accepts stdio commands. Operator-configured HTTP MCP is a different path. The [follow-up][h-selection] accepts inline text selections. Broader resource types and additional directories remain separate decisions. |
| **Source** · Interactive updates | [Turn translation][oc-turn] includes child work and usage. [Elicitation][oc-forms] handles supported forms. Mid-turn steering uses `_session/steering`. | Harness has tool progress and approval, optional [WebSocket transport](PROTOCOLS.md#acp-over-websocket) and `_soulsteads/steer`. The extension names are distinct. Verify child progress, usage and non-secret questions in a real editor before advertising equivalence. |

## Command-line coverage

The following is a map of user tasks across the two binaries. We checked the compiled help for these command groups. The runs above identify which ones we also exercised.

| Task | OpenCode native | Harness and remaining work |
| --- | --- | --- |
| Start work from a script | `run` supports an agent, model variant, file, worktree, title, fork and archived session. | `run` accepts stdin, explicit model and workspace, images, a session ID, approval options and text or JSONL output. File selection, branching and choosing a role are separate workflows. |
| Inspect settings and connect | `debug config`, `debug paths`, `models`, `auth` and `mcp` cover inspection, login and connection management. | `capabilities`, `settings`, private TOML profiles, terminal setup and protocol-specific checks cover parts of this. A single redacted view of the selected profile, effective paths and capability mismatches would simplify support. |
| Review usage | `stats` can group by project, model and tool and emit JSON. | `show`, `observe`, `context preview` and the session journal surface per-run evidence. An opt-in local aggregate would help owners compare usage across sessions without exporting conversations. |
| Manage a service or peer | `service`, `serve`, `machine` and `pair` support a managed server and clients. | `acp` supports stdio and an opt-in listener. `a2a` provides peer operations. Keep machine enrollment in optional management tools and preserve local startup without a daemon. |
| Recover interrupted work | Commands for session history, continuation, export and import. | `jobs`, `children`, `watch`, `cancel-run` and explicit interrupted-attempt acknowledgement cover operational recovery. A guided view could connect the commands to the affected turn without resubmitting a side effect. |

## Editing and running code

| Workflow | What exists in Harness | What is missing or different |
| --- | --- | --- |
| **Source** · Locate code | [File search](OPERATIONS.md#choose-file-and-command-tools) supports literal, regex, glob filtering and filename-only discovery. [Batch reads](../src/tools/read_batch.rs), [Rust declarations](../src/tools/rust_declaration.rs), [Cargo navigation](../src/tools/cargo_navigation.rs) and [diagnostics](../src/tools/cargo_diagnostics.rs) narrow the result. | OpenCode has [grep][oc-grep] and [glob][oc-glob]. Core search is already covered. Faster navigation from a result to a precise line in the terminal is the practical opportunity. |
| **Source** · Review changes | [Reviewed edits](OPERATIONS.md#review-an-edit-across-existing-files) support up to eight non-overlapping replacements, including several in one existing file. Approval, rechecking and partial recovery are built in. `write_file` is a distinct grant. | The [OpenCode patch tool][oc-patch] handles add, update, delete and move operations. Harness keeps edits to existing files. New destructive operations warrant distinct policy, conflict and recovery tests. |
| **Source** · Undo and redo | [Workspace checkpoints](../src/workspace_checkpoint.rs) can capture explicitly chosen existing files, up to 32 and 4 MiB total. Restoration is a separate operator decision with a preview. | OpenCode links [diffs][oc-diff], [snapshots][oc-snapshot] and [revert][oc-revert] to a session. Harness lacks turn-linked undo and redo. Do not infer that forking the conversation rolls files back. Preserve concurrent edits even on a confirmed restore. |
| **Source** · Diagnostics | Harness reads bounded Cargo JSON diagnostics and uses approved Cargo commands. Lexical lookup has limits. | OpenCode’s TUI [renders diagnostics][oc-diagnostics], but the V2 [write][oc-write] and [edit][oc-edit] tools still mark live LSP work as unfinished at this revision. We could not establish an end-to-end language server advantage here. |
| **Ran + source** · Approve work | [Policy](../src/policy.rs) separates tool grants, approval modes and minimum requirements. The real-model test verified per-request decisions. | [OpenCode policies][oc-policy] can match resources and [remember approvals][oc-permission]. Consider a clearly scoped, expiring choice for repeated reads. Keep the existing grant ceiling and required review for edits. |
| **Source** · Commands and jobs | [Command execution](../src/tools/command.rs) uses approved argument lists. [Jobs](../src/engine/jobs.rs) provide bounded background work. [Isolation](COMMAND_ISOLATION.md) describes actual limits, including what Linux restrictions leave accessible. | OpenCode has a [shell tool][oc-shell], [terminal panes][oc-pane] and [worktree controls][oc-worktree]. Show progress, output and stop controls for existing jobs first. A general shell would change the trust boundary. |

## Models and context

| Workflow | Evidence and assessment |
| --- | --- |
| **Source** · Connect a provider | The [Harness provider selector](../src/provider/mod.rs) dispatches OpenAI-compatible Chat Completions and a bounded Responses adapter. [OpenCode’s service catalog][oc-provider] includes provider-specific routes. Direct Anthropic Messages, Gemini and cloud-specific authentication would need separate support. For a local stack, [preview the selected origin and model](OPERATIONS.md#check-the-model-destination), then test feature support on the selected server. |
| **Ran + source** · Change models | The terminal can review a profile, start a fresh chat or find a matching profile for an older chat. ACP model selection keeps the attached conversation. These behaviors are different from switching a whole Messaging backend with `/backend`. Make the effect on history and permissions explicit before a switch. See [model selection](START-HERE.md#choose-a-saved-model). |
| **Source** · Stream a response | Both Harness adapters accept server-sent events. [Chat Completions](../src/provider/openai.rs) validates the terminal outcome before delivering text fragments. [Responses](../src/provider/responses.rs) assembles a completed result without an incremental text callback. [OpenCode’s client][oc-turn] can forward deltas. Show that work is progressing without publishing refused content or partially received tool calls. A transport supporting SSE alone does not prove low time to first displayed text. |
| **Source** · Fit a context window | [Harness context management](CONTEXT_MANAGEMENT.md) includes estimates, offline inspection, manual and automatic checkpoints, and retained history. OpenCode supports [background preparation][oc-background] and [multiple compaction paths][oc-compact]. Compare cost and recall on the same long task before changing compaction. |
| **Source** · Project knowledge | [Scoped memory](SCOPED_LOCAL_MEMORY.md) is an explicit read-only source. Agent instructions, skills and journal evidence are separate. OpenCode includes [project instruction discovery][oc-instructions] and [cross-session search][oc-session-search]. A reviewable project-instructions preview could reduce setup. Keep cross-project exposure opt-in. |
| **Source** · Parallel work | Harness runs model tool calls serially within the turn, separately from child workers. [OpenCode’s runner][oc-step] can start work from streamed events. Measure safe independent reads first. Preserve request order, approvals, cancellation and durable tool outcomes for changes. |

## Delegation and integrations

| Workflow | Evidence and assessment |
| --- | --- |
| **Source** · Delegate and review | [Harness children](DELEGATION.md) support scoped work, handles for status, wait and cancel, a bounded worker group and independent review. The parent controls the budget and tracks interrupted work. [OpenCode subagents][oc-child] support configured model or role selection, follow-up by session ID and [background recovery][oc-child-job]. Reusable roles and progress are the gaps. Recovery must never silently rerun an uncertain action. |
| **Source** · Add skills, tools and extensions | [Harness skills](../src/skills.rs) use selected roots. [Plugin manifests](../src/plugins.rs) pin remote MCP configuration. OpenCode has [skill discovery][oc-skills] and an [executable TUI plugin interface][oc-plugins]. Make installed integrations and their permissions easy to inspect. Executing arbitrary extension code is a separate product decision. |
| **Source** · Ask questions and use external services | OpenCode provides [questions][oc-question], [web search][oc-web] and media tools subject to configuration. Harness offers approved MCP integrations and [pinned public documents](PINNED_WEB.md). A bounded structured question is more generally useful than granting broad web or media access. |
| **Ran + source** · Operate across clients | OpenCode CLI help exposes service, server, machine, pairing, usage statistics and session transfer commands. Harness provides [ACP and A2A](PROTOCOLS.md), [lifecycle observation](LIFECYCLE.md), [Workboard goals](WORKBOARD-GOALS.md) and [local artifact checks](LOCAL-GOALS.md). A general web control plane is outside the current binary. Preserve standalone use and let optional Soulsteads interfaces connect through documented protocols. |

## Recommended order

| Priority | User outcome | Acceptance check |
| --- | --- | --- |
| 1 · Fixed | Tool-free editor conversations stay in their project. | Rename, list, reload, resume and fork after restarting the client. A different subdirectory is refused. Parent bytes and effective grants stay unchanged. |
| 2 · Implemented | Find a previous answer and understand the available commands. | Search loaded prompts and replies without contacting a provider. Navigate both directions. Preserve a draft and the match on resize. Escape closes search. Help remains usable at 42×14. |
| 3 · Implemented | Ask about an unsaved selection without granting filesystem access. | Accept bounded text already supplied by the editor. Treat labels and content as untrusted. Never dereference an arbitrary path or URL. Reject oversized and unsupported blocks before a model call. |
| 4 · Implemented | Understand exactly which lines a tool would change. | Review multiple replacements in one file in the CLI, terminal and ACP. Verify original and updated coordinates, reject conflicts, and recover one original per file. |
| 5 · Implemented | Rename, branch, archive, restore and transfer reviewed chat. | Verify the source journal stays unchanged. Confirm that an imported reference grants no permissions and that the destination profile controls subsequent work. |
| 6 · Partial | Know which endpoint will receive a prompt and why a feature is unavailable. | [Profile comparison and reviewed continuation](START-HERE.md#choose-a-saved-model) are available. The CLI shows the selected model, origin and adapter declarations with `context preview --destination`. Check actual streaming, vision and tool support for each provider separately. |

Larger changes such as automatic workspace snapshots, new provider protocols, remembered permissions, nested workers, a plugin runtime and interactive shells need individual design reviews. Existing controls protect local files and reduce surprising side effects. Keep each built product independently usable.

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
