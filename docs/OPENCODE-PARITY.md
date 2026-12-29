# Native Harness and OpenCode

[All guides](guide.md)

For the later side-by-side Rust terminal and editor runs, see the
[OpenCode gap investigation](OPENCODE-GAP-ANALYSIS.md). This page records
the earlier six workflows and the changes made during that pass.

## Reference

This assessment uses the OpenCode `dev` checkout at `763300946d` and the installed OpenCode v2.0.23 command. OpenCode’s Rust CLI and TUI are built on OpenTUI and connect to the TypeScript session server over HTTP. The checkout describes `opencode-native` as a separate binary under development. OpenCode also has a separate Rust provider SDK. Harness combines its Rust model client, policy, workspace tools, session engine, and terminal UI in one executable. [Rust CLI reference](https://github.com/anomalyco/opencode/blob/763300946d/packages/cli-rs/README.md) · [Rust provider SDK](https://github.com/anomalyco/opencode/blob/763300946d/packages/ai-rs/README.md) · [Harness architecture](ARCHITECTURE.md)

## Capabilities and gaps

| Workflow | OpenCode reference | Harness and the remaining gap |
| --- | --- | --- |
| Find code | `glob` and `grep` provide filename discovery and regular-expression search. [OpenCode implementation](https://github.com/anomalyco/opencode/blob/763300946d/packages/core/src/ripgrep.ts) | `search_files` supports literal and regular-expression search, file glob filtering, and a metadata-only filename mode. `read_batch` adds bounded numbered excerpts and lexical Rust declaration lookup. [Harness tools](OPERATIONS.md#choose-file-and-command-tools) |
| Work in an editor over ACP | The agent implements new, list, load, resume, fork, close, delete, model settings, and execution-mode selection. [OpenCode ACP dispatch](https://github.com/anomalyco/opencode/blob/763300946d/packages/cli/src/acp/agent.ts) | Harness supports new, list, load, resume, close, and the SDK’s unstable fork and title methods. Forking keeps the source journal and grants intact. Session-scoped models and tool approvals remain available. [Harness protocol](PROTOCOLS.md#session-operations) |
| Use and switch models | The Rust client reuses the server’s provider catalog and session state. The Rust SDK supports multiple provider protocols and media. [OpenCode Rust CLI](https://github.com/anomalyco/opencode/blob/763300946d/packages/cli-rs/README.md) | Harness supports OpenAI-compatible Chat Completions and Responses, streaming, and explicitly configured ACP model choices. The terminal shows the active model and profile, and `/model` reviews the selected model, profile, and endpoint. [Harness model selection](START-HERE.md#choose-a-saved-model) |
| Navigate terminal sessions | The Rust CLI includes a session menu, project continuation, transcript navigation, and an OpenTUI composer. [OpenCode CLI architecture](https://github.com/anomalyco/opencode/blob/763300946d/packages/cli-rs/docs/architecture.md) | Harness has a multiline composer, prompt recall, transcript scrolling, tool expansion, exact-answer copy, and configured session resume. The session picker reopens transcripts without a provider request. When a saved session needs its original model, `/model` offers a reviewed way to activate a matching profile. A different model starts a fresh conversation. [Harness terminal UI](START-HERE.md#try-the-full-screen-terminal-ui) |
| Edit, run, and verify | OpenCode `dev` prepares and authorizes per-file patch diffs and renders them in the Rust TUI. The `patch` tool also supports adds, deletes, and moves. [OpenCode patch tool](https://github.com/anomalyco/opencode/blob/d538749b77/packages/core/src/tool/plugin/patch.ts) | Harness reviews exact replacements and creations of absent files in the same `edit_files` batch. It rechecks each reviewed path before writing and records partial outcomes for recovery. It also provides confined file tools, Cargo navigation, and allowlisted commands. Opt-in language-server diagnostics remain a separate gap. [Harness operations](OPERATIONS.md#review-a-batch-of-workspace-changes) |
| Extend or delegate work | OpenCode exposes subagents, plugins, and MCP integrations. [OpenCode agents](https://opencode.ai/docs/agents/) | Harness provides scoped workers and independent review, session journals, context checkpoints, MCP, and A2A. Its delegated job, tool, and recovery evidence supports auditing work across processes. Broader extension discovery is a distinct product surface. [Harness delegation](DELEGATION.md) · [Recovery](OPERATIONS.md#recovery) |

## What this pass delivered

- A long-lived ACP client can close an attachment and reuse its slot while keeping journal history. The WebSocket regression exercises closing during an active permission request, observing cancellation before the close response, and continuing from a second connection. [Stdio test](../tests/acp.rs) · [WebSocket test](../tests/acp_websocket.rs)
- `search_files` can match a bounded regex and filter by relative file glob. The traversal remains descriptor-relative with a total directory-entry budget and cancellation checks. Tests cover literal compatibility, nested globs, symlinks, hidden entries, malformed patterns, and read-batch compatibility. [Coding tool tests](../tests/coding_tools.rs) · [Read-batch tests](../tests/read_batch.rs)
- The terminal adapts composer height and shortcut help to available space, keeps older transcript text in view while live output grows, and ignores hidden composer input below the minimum size. Even a restored session at 28×10 shows approval arguments before it accepts a fresh typed confirmation. [PTY tests](../tests/tty_approval.rs)
- The terminal session picker opens recent journals, filters by first prompt, model, or ID, and switches transcripts without dispatching provider work. The PTY test covers canceling back to a draft, resuming and starting fresh with one runtime, and keeping journal history and queued acknowledgements scoped to the right chat. [PTY tests](../tests/tty_approval.rs)

A live terminal run against an isolated Qwen model used the new `search_files` arguments to retrieve a synthetic Rust constant. After resizing to 38×14, the operator inspected a write request, approved it once, and verified the exact file bytes. The journal records the regex, glob, and terminal decision for those turns.

In a second live run, the picker kept its filter when resized from 42×14 to
115×28 and dismissed with Escape at 24×8. The operator reopened two journals
and Qwen recalled the separate value saved in each conversation.

The current parity additions cover filename-only discovery and ACP fork and title editing. ACP deletion and execution-mode selection remain separate gaps. Larger editing and provider work can be qualified independently against the same journal, approval, and workspace boundaries.

Live terminal profile selection also passed with Qwen4 and Halogen Qwen 3.8. The owner canceled a profile review after shrinking the pane, recovered the draft, then confirmed a fresh chat at 44×15. Each model answered in its own journal.

A raw ACP v1 client against Qwen4 used filename-only discovery against synthetic source, forked the admitted journal, and recalled its marker from the child. Parent bytes stayed identical. A new ACP connection listed both titles and replayed the child’s inherited history without executing a tool.

An interactive terminal comparison used a loopback fixture that held the first
model response. OpenCode v2.0.23 accepted a subsequent request after Escape
interrupted the first. Harness now uses Escape to cancel the active turn and
keeps any unsent draft available in the composer. With an approval or picker
open, Escape declines the request or closes the picker.
