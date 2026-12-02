![Soulsteads Agent Harness](assets/banner.svg)

# Soulsteads Harness

**An inspectable AI agent runtime built in Rust.**

A standalone Linux CLI for running a model with explicitly granted tools in a
local workspace. It records each session in a local journal so you can inspect
what happened and continue in a fresh process. You supply the model endpoint.

This source preview covers local CLI tasks, explicit tool approval, and
session inspection and recovery on Linux x86-64. ACP, MCP, Agent Skills
and loopback A2A are optional and have separate scope and setup. See the
[recorded qualification and preview limits](docs/QUALIFICATION.md).

[![Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE) [![CI](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml) · [Source preview v0.1.0](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0)

[Quickstart](#install-from-source) · [Documentation](docs/QUALIFICATION.md) · [Architecture](docs/ARCHITECTURE.md) · [Ecosystem](https://soulsteads.github.io/soulsteads/#agent-harness)

**[Watch the source preview read a file and write a session journal](https://github.com/soulsteads/soulsteads/blob/main/examples/adoption/README.md#agent-harness-read-a-file-and-write-a-session-journal)**. The runtime and read tool are real; the model endpoint is scripted. The native harness is optional and still a source preview.

## Install from source

Use Linux x86_64, a current stable Rust toolchain, and a C compiler and linker
for the TLS dependency. The preparation build used Rust and Cargo 1.100.0.
From the extracted source directory:

```sh
cargo fetch --locked
cargo build --release --locked --offline --target-dir ../harness-target
install -d "$HOME/.local/bin"
install -m 755 ../harness-target/release/soulsteads-harness "$HOME/.local/bin/"
export PATH="$HOME/.local/bin:$PATH"
soulsteads-harness --version
```

Skip the fetch if you already have the locked dependencies cached. For an
offline build, test and installed smoke check, use the
[Linux verification command](docs/OPERATIONS.md#verify-on-linux-without-credentials).

### CI packages

GitHub Actions builds the Linux amd64 CLI on Ubuntu 24.04 (glibc 2.39),
checks the locked Rust suite, and smoke-tests both the tarball and the `.deb`.
The Debian package installs `/usr/bin/soulsteads-harness` without adding a
service or running package scripts. It requires `libc6` 2.39 or newer and
`libgcc-s1`, plus `ca-certificates` for HTTPS trust roots.

Same-repository CI runs can retain a tarball, `.deb`, and `SHA256SUMS` while
this repository is private. These are test artifacts, not GitHub Releases.
Routine public CI does not upload builds. Before changing repository visibility,
stop or drain queued and running private workflow runs, then expire or remove
retained packages. Binary redistribution needs a separate third-party notice
review. When using a private CI artifact, verify the contained files with
`sha256sum -c SHA256SUMS` before extracting or installing.

Maintainers can [attach verified packages to a draft release](docs/OPERATIONS.md#attach-packages-to-a-draft-release)
once binary notice review is complete.

## Run a read-only task

From the extracted source directory, create a scratch project and config:

```sh
demo=$(mktemp -d)
mkdir "$demo/project"
printf 'Release notes belong in docs/.\n' > "$demo/project/notes.txt"

cat > "$demo/agent.toml" <<TOML
[agent]
id = "reader"
instructions = "Inspect the project using the granted tools. Cite the file you read."

[provider]
base_url_env = "HARNESS_BASE_URL"
model = "MODEL_ID"
# api_key_env = "HARNESS_API_KEY"

[grants]
workspace = "$demo/project"
tools = ["read_file"]
TOML
```

Set the actual model ID in the config and export `HARNESS_BASE_URL` with the
base URL of an OpenAI-compatible Chat Completions endpoint that supports tool
calls. Use the API key environment reference if your endpoint requires one.

```sh
soulsteads-harness --config "$demo/agent.toml" --home "$demo/state" \
  run 'Read notes.txt and tell me where release notes belong.'
```

The default JSONL output includes the session ID, tool outcomes, and terminal
status. Use `run --format text` for a plain final answer or `chat` for an
interactive session with terminal approval prompts. See the [annotated example
config](examples/agent.example.toml) for optional grants and limits.

## Inspect and recover

After a cancellation or process exit, list sessions and inspect one before
continuing. Use the same config and data home:

```sh
soulsteads-harness --config "$demo/agent.toml" --home "$demo/state" sessions
session=REPLACE_WITH_SESSION_ID
soulsteads-harness --config "$demo/agent.toml" --home "$demo/state" show --human "$session"
soulsteads-harness --config "$demo/agent.toml" --home "$demo/state" \
  run --session "$session" 'Continue from the recorded evidence and check the current files.'
```

Ctrl-C cancels an active run. Completed edits stay on disk. If inspection
reports an interrupted attempt with unknown effects, check the actual state
before using `--ack-interrupted ATTEMPT_ID`. The acknowledgement records the
uncertainty and allows continuation without replaying the attempt. See
[recovery and operator limits](docs/OPERATIONS.md#recovery) before resuming a
mutating task or responding to a journal error.

## Operator guides

- [Architecture](docs/ARCHITECTURE.md)
- [Tools, recovery, approvals, context and usage](docs/OPERATIONS.md)
- [ACP, MCP, A2A and Agent Skills](docs/PROTOCOLS.md) and [Neovim setup](docs/EDITORS.md)
- [Installable MCP plugins](docs/PROTOCOLS.md#installable-mcp-plugins)
- [Owned child tasks](docs/DELEGATION.md), [session evidence](docs/SESSION_EVIDENCE.md), and
  [read-only pinned web retrieval](docs/PINNED_WEB.md)

File tools are confined by workspace path checks. Use the documented command
sandbox settings for subprocesses and run only trusted MCP servers. Keep
the harness home private. Journals can contain prompts, tool output, and
attachment references. For support, share the version and a redacted
diagnostic rather than a raw journal or config.

Licensed under [Apache-2.0](LICENSE). Third-party components retain their own
licenses and notices. See [distribution notes](docs/OPERATIONS.md#distribution).

## Ecosystem and contributions

Use the Harness on its own. Add [Agent Workboard](https://github.com/soulsteads/soulsteads-agent-workboard) for shared task coordination, or use [Model Router](https://github.com/soulsteads/soulsteads-model-router) as an endpoint after checking request compatibility.
See the [Soulsteads lineup](https://soulsteads.github.io/soulsteads/) for other components.

For planned or in-review changes, see the [issue tracker](https://github.com/soulsteads/soulsteads-agent-harness/issues) and [open pull requests](https://github.com/soulsteads/soulsteads-agent-harness/pulls). Test changes with disposable state and include the version, platform, and a minimal reproduction. Do not include private logs, credentials, or agent files.
