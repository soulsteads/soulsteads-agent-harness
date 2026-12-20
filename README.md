# Soulsteads Harness

![Agent Harness — Run a session you can inspect.](assets/masthead.svg)

**[Install from source](#install-from-source) · [Use in Neovim](docs/EDITORS.md) · [Lifecycle](docs/LIFECYCLE.md) · [All guides](docs/guide.md)**

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

**Run model sessions with explicitly granted tools and inspectable local journals.**

A standalone CLI for running a model with explicitly granted tools in a
local workspace. It records each session in a local journal so you can inspect
what happened and continue in a fresh process. You supply the model endpoint.

This source preview covers local CLI tasks, explicit tool approval, and
session inspection and recovery on Linux x86-64. ACP, MCP, Agent Skills
and loopback A2A are optional and have separate scope and setup. See the
[recorded qualification and preview limits](docs/QUALIFICATION.md).

## What you can do

Soulsteads Harness runs model sessions in a local workspace using explicitly granted tools. It records sessions in a local journal so you can inspect what happened. It runs sessions; it does not manage durable agent homes or their configuration.

**Harness runs a session; [Agent Home](https://github.com/soulsteads/soulsteads-agent-home) manages the files and settings an agent keeps between runs.** Use Harness when you need to connect a model to a workspace and resume the resulting session later.

## Try it

Start with the [read-only task example](#run-a-read-only-task). It creates a disposable project and demonstrates a bounded task before you configure a real workspace. For a safe orientation without running a session, use `soulsteads-harness --help`.

### Neovim

Follow the [one-time CodeCompanion setup](docs/EDITORS.md), then open a Harness chat:

```sh
soulsteads-harness --config ./agent.toml --home ./state neovim
```

## Guides

- [Install and verify a source build](#install-from-source)
- [Run a read-only task](#run-a-read-only-task)
- [Inspect sessions and recover](#inspect-and-recover)
- [Operator guides](#operator-guides), including release and operations details

## Install from source

Use Linux or macOS, a current stable Rust toolchain, and a C compiler and linker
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

On macOS, run the source test suite with `cargo test --locked`. Landlock and
delegated trusted launch require Linux. A configuration that requests either
is refused on macOS. Native read-only and file-tool sessions use the same
workspace grants. Use a Linux environment when you need kernel-confined
command execution.

### What you can download

The [v0.1.0 prerelease](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0)
contains source only. Download its source archive and follow the
[matching build instructions](https://github.com/soulsteads/soulsteads-agent-harness/blob/v0.1.0/README.md#install-from-source).
There is no prebuilt binary or Debian package attached to the prerelease.

GitHub Actions builds the Linux amd64 CLI on Ubuntu 24.04 (glibc 2.39), and
builds and smoke-tests a checksummed native Apple Silicon macOS archive. It runs
the locked Rust tests and verifies the Linux tarball and Debian package. The
macOS archive is validated in CI but is not retained or published. Routine
public CI does not publish packages. Binary distribution requires
[separate notice review](docs/OPERATIONS.md#attach-packages-to-a-draft-release).

## Run a read-only task

If the Harness binary is already installed and your local server supports tool calls, run the Bash quickstart from this checkout:

```bash
HARNESS_BASE_URL=http://127.0.0.1:8000/v1 bash install.sh YOUR_MODEL_ID
```

It reads one disposable sample file and removes the scratch session on exit. It does not install a model server or build the source preview. Set `HARNESS_API_KEY` privately only if your endpoint requires it.

To run the quickstart without cloning the repo:

```bash
export HARNESS_BASE_URL=http://127.0.0.1:8000/v1
set -o pipefail
curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/install.sh | bash -s -- YOUR_MODEL_ID
```

This currently needs a separately built Harness binary. The v0.1.0 prerelease has no attached binary; a build-free installer requires a trusted binary to be published in the Harness release.

For a manual run whose session you can inspect afterward, create a scratch project and config:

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

On Linux, the client loads system CA roots at startup even for a plain HTTP
endpoint. In a minimal container, install the system CA bundle (for example,
`ca-certificates` on Debian) or set `SSL_CERT_FILE` to a readable CA bundle.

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

To start a new conversation from an earlier turn without rerunning tools or
rewinding files, see [Fork a conversation](docs/conversation-forks.md).

For a session with a durable goal, inspect its recorded decisions, remaining
budget and verification in the terminal or export a private local browser
report. [Inspect a durable goal](docs/OPERATIONS.md#inspect-a-durable-goal)

After unexpected process loss during a receipt-backed Workboard review, reopen
the original session with `chat --session SESSION_ID` and enter `/retry`.
Harness checks the current review before doing more work. [Retry a Workboard goal](docs/OPERATIONS.md#retry-a-workboard-goal)

## Operator guides

- [Architecture](docs/ARCHITECTURE.md)
- [Tools, recovery, approvals, context and usage](docs/OPERATIONS.md)
- [ACP, MCP, A2A and Agent Skills](docs/PROTOCOLS.md) and [Neovim setup](docs/EDITORS.md)
- [Run an authenticated ACP WebSocket listener](docs/OPERATIONS.md#serve-acp-over-websocket)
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

## License

See [LICENSE](LICENSE).
