# Changelog

## 0.3.0

[Published release and downloads](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.3.0) · [First-run walkthrough](docs/START-HERE.md)

This release adds full-screen terminal chat with guided model setup, foreground MCP task tracking, and a native model/tool loop that no longer depends on the Strands SDK.

### Added

- Start an opt-in full-screen terminal chat with `soulsteads-harness chat --tui`. It adds Markdown rendering, a multiline composer, expandable per-turn tool activity, prompt history, and commands to copy the latest answer or its last code block. Plain chat and piped use do not require `--tui`.
- Reopen a saved terminal chat with `chat --tui --session SESSION` to inspect recent recorded turns and tool activity before starting new work. Review the session journal for the full record.
- Configure an LLM endpoint, model, API style and optional credential environment-variable name from the native TUI using `/config`, including first-run setup without an existing configuration. Saving creates a separate private profile (or the first profile), with explicit relaunch instructions; it neither starts provider work nor changes existing sessions.
- Follow negotiated MCP tasks in the foreground over stdio and Streamable HTTP. Experimental inline uploads are available through an explicit operator command on supported servers.
- Watch detailed local goal status from a fresh terminal without replaying work or repeating unchanged snapshots (`--watch-secs`). Local artifact status distinguishes recorded verification from current evidence.

### Changed

- Use a native sequential model/tool loop instead of the Strands SDK, preserving the session journal, admissions, limits, and recovery. Deferred MCP input validation retains the same pinned JSON Schema implementation. The locked native dependency graph no longer includes AWS-LC.
- Workboard-backed A2A tasks verify delivery before reporting completion. This applies when Workboard delivery is configured, not to every A2A task.
- The [first-run guide](docs/START-HERE.md) starts with an installed CLI and real workspace, then walks through a first task and how to inspect or resume its retained session. The product-owned Bash installer verifies the published download.
- Native isolation documentation records the scope and evidence from the four-platform v0.2.0 qualification, including the differences between Linux and macOS.

### Fixed

- Keep terminal retry status separate from the original turn and bound composer input. Honor an explicitly narrowed workspace when saving a new profile, and allow `/stop` to cancel first-prompt runtime startup without dispatching the queued prompt.
- Preserve private context and recovery boundaries across checkpoints: bound repeated recovery attempts and keep run-local recall out of durable selected-history snapshots.
- Retain reported numeric usage for validated standalone JSON Responses refusals without emitting the refused output or accepting malformed accounting data.

### Upgrade

- Before upgrading, stop running Harness processes and back up the Harness home and session journal. Download the package and `SHA256SUMS` from the same release, follow the [native release guide](docs/native-releases.md) to verify the download, then confirm `soulsteads-harness --version` reports `0.3.0`.

## 0.2.0

[Published release](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.2.0)

- Native packages are prepared for Linux amd64 and ARM64 and macOS Intel and Apple Silicon. Linux also has Debian packages. Each package includes the reviewed notice bundle.
- Run and resume local sessions, inspect recorded tool use and recover interrupted runs from the session journal.
- Use ACP, A2A or MCP in the documented modes, with explicit tool grants and optional approval rules. See the [operator guides](docs/guide.md) for limits and setup.
- Linux command isolation uses Landlock where the kernel supports it. macOS supports the documented CLI and session paths, and refuses grants that require Linux command isolation.
- Before upgrading, stop existing processes using the binary and back up the Harness home and session journal. Verify the installed CLI and review the corresponding release guide.

## 0.1.0 prerelease

Source-only prerelease. See the [original prerelease](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0).
