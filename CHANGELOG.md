# Changelog

## 0.3.0

### Added

- Start an opt-in full-screen terminal chat with `soulsteads-harness chat --tui`. It adds a multiline composer, per-turn tool activity, prompt history, and commands to copy the latest answer or its last code block. Plain chat and piped use do not require `--tui`.
- Reopen a saved terminal chat with `chat --tui --session SESSION` to inspect recent recorded turns and tool activity before starting new work. Review the session journal for the full record.
- Follow negotiated MCP tasks in the foreground over stdio and Streamable HTTP. Experimental inline uploads are available through an explicit operator command on supported servers.

### Changed

- Workboard-backed A2A tasks verify delivery before reporting completion. This applies when Workboard delivery is configured, not to every A2A task.
- The [first-run guide](docs/START-HERE.md) starts with an installed CLI, then walks through a read-only task and how to inspect or resume its session.

### Upgrade

- Stop running Harness processes and back up the Harness home and session journal. Follow the [native release guide](docs/native-releases.md) to verify the download, then confirm `soulsteads-harness --version` reports `0.3.0`.
- [Compare v0.2.0 and v0.3.0](https://github.com/soulsteads/soulsteads-agent-harness/compare/v0.2.0...v0.3.0).

## 0.2.0

- Native packages are prepared for Linux amd64 and ARM64 and macOS Intel and Apple Silicon. Linux also has Debian packages. Each package includes the reviewed notice bundle.
- Run and resume local sessions, inspect recorded tool use and recover interrupted runs from the session journal.
- Use ACP, A2A or MCP in the documented modes, with explicit tool grants and optional approval rules. See the [operator guides](docs/guide.md) for limits and setup.
- Linux command isolation uses Landlock where the kernel supports it. macOS supports the documented CLI and session paths, and refuses grants that require Linux command isolation.
- Before upgrading, stop existing processes using the binary and back up the Harness home and session journal. Verify the installed CLI and review the corresponding release guide.

## 0.1.0 prerelease

Source-only prerelease. See the [original prerelease](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0).
