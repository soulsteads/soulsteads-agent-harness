# Changelog

## 0.2.0

- Native packages are prepared for Linux amd64 and ARM64 and macOS Intel and Apple Silicon. Linux also has Debian packages. Each package includes the reviewed notice bundle.
- Run and resume local sessions, inspect recorded tool use and recover interrupted runs from the session journal.
- Use ACP, A2A or MCP in the documented modes, with explicit tool grants and optional approval rules. See the [operator guides](docs/guide.md) for limits and setup.
- Linux command isolation uses Landlock where the kernel supports it. macOS supports the documented CLI and session paths, and refuses grants that require Linux command isolation.
- Before upgrading, stop existing processes using the binary and back up the Harness home and session journal. Verify the installed CLI and review the corresponding release guide.

## 0.1.0 prerelease

Source-only prerelease. See the [original prerelease](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0).
