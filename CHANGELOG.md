# Changelog

## 0.4.0

Changes since the [v0.3.0 release](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.3.0)
through the reviewed [source comparison](https://github.com/soulsteads/soulsteads-agent-harness/compare/v0.3.0...537d7138cd098c327b108d131c4b8af7adf972d7).

### Define and coordinate work

- Define a portable agent identity in reviewed, digest-pinned `AGENT.yaml`
  or existing `AGENT.md` roles. Inspect identities offline, and run linear
  `WORKFLOW.md` or `WORKFLOW.yaml` definitions with resumable, bounded step
  records and explicit verifier requirements. Credentials, effective grants
  and provider settings remain in operator configuration.
- Fork independent work while an explicitly configured A2A peer reviews the
  original session, then continue the original only after a usable reviewed
  result. Keep cancellation, deadlines, delivery and durable reviewer status
  separate from successful completion. See the [workflow guide](docs/MARKDOWN-DEFINITIONS.md).
- Read trusted OpenClaw and Hermes Markdown profiles and local skill libraries
  in place, with explicit formats and project scope. Select a configured local
  skill for one CLI run or one trusted ACP-editor prompt. No automatic profile
  migration, credentials import or grant expansion is implied. See
  [agent context](docs/AGENT-CONTEXT.md) and [native skills](docs/NATIVE-SKILLS.md).

### Manage local conversations and reviewed edits

- Find, title, reopen and fork saved sessions through the terminal or supported
  ACP operations. Organize local conversations by project and fork lineage;
  compare model destinations before continuing reviewed conversations on a
  different model in a child. Transfer reviewed local chat between installations
  without carrying unrestricted journal state.
- Review exact workspace excerpts before attaching them to a prompt. Accept
  bounded inline ACP editor selections, and keep tool-free sessions in their
  original reviewed project. Search and find files with bounded regex/glob
  filters without reading unrelated file contents.
- Preview and confirm bounded workspace edits across existing files, including
  several exact replacements in one file. Recover interrupted edits using the
  reviewed home/profile; refuse stale or concurrently replaced staging, and
  report files that grew after review. See [operations](docs/OPERATIONS.md).

### Terminal, installation and reliability

- Improve terminal model/profile selection, saved chat recovery, project
  navigation, preferences, search and compact layouts. Escape cancels active
  turns without silently leaving the selected context; approval questions
  require fresh input and deferred startup cancellation is reported.
- Keep first-run profiles and per-user/system configuration defaults explicit.
  Root `install.sh` installs the real published CLI; root `build.sh` provides
  a cached locked source build with optional explicit install directory.
- Keep generated Platform components and verified legal notices pinned,
  while consolidating repeated code. The isolated multi-actor session/receipt
  fixtures do not enable a production team authentication mode.

### Upgrade

Stop existing Harness processes and back up the configuration and session
journal before upgrading. Verify the exact published package and checksum
manifest when available, and read the [native release guide](docs/native-releases.md).
Do not move an active session to a new provider or profile without reviewing
its destination and retained context.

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
