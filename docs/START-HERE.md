# Build and run Agent Harness

[Back to Agent Harness](../README.md) · [All guides](guide.md)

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
[Linux verification command](../docs/OPERATIONS.md#verify-on-linux-without-credentials).

On macOS, run the source test suite with `cargo test --locked`. Landlock and
delegated trusted launch require Linux. A configuration that requests either
is refused on macOS. Native read-only and file-tool sessions use the same
workspace grants. Use a Linux environment when you need kernel-confined
command execution.

### What you can download

The [native release guide](native-releases.md) lists tar.gz archives for Linux
amd64 and ARM64 and for Mac Intel and Apple Silicon. Linux also has Debian
packages. Verify the checksum before installing and keep the shipped notice
files with the executable. The original [v0.1.0 prerelease](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0)
remains source-only.

## Run a read-only task

This demo needs Harness and a local Chat Completions server with tool support. The script is named `install.sh`, but it only runs the demo. It does not install Harness or a model server.

If you unpacked a [native release archive](native-releases.md) without adding it to your PATH, run this from the directory containing the verified executable:

```bash
export HARNESS_BIN="$PWD/soulsteads-harness"
```

If `soulsteads-harness --version` already works from any directory, skip that export. Then run the demo from the checkout:

```bash
HARNESS_BASE_URL=http://127.0.0.1:8000/v1 bash install.sh YOUR_MODEL_ID
```

Replace `YOUR_MODEL_ID` with the exact model ID your server exposes, and change port `8000` if needed. The demo reads one disposable sample file and removes the scratch session on exit. Set `HARNESS_API_KEY` privately only if your endpoint requires it.

To run the quickstart without cloning the repo:

```bash
export HARNESS_BASE_URL=http://127.0.0.1:8000/v1
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/install.sh | bash -s -- YOUR_MODEL_ID)
```

Use the verified CLI from a native release package or the source build above. The walkthrough uses an installed binary and a model endpoint you choose.

For a manual run whose session you can inspect afterward, create a scratch project and config. If your executable is not on PATH, replace each `soulsteads-harness` command below with `"$HARNESS_BIN"`:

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
interactive session with terminal approval prompts. In chat, use `/help` to
find commands, `/status` to check your model, workspace, session and last turn,
and `/stop` or Ctrl-C to cancel an active turn. See the [annotated example
config](../examples/agent.example.toml) for optional grants and limits.

## Try the full-screen terminal UI

The full-screen UI requires a current source build. On the v0.2.0 release,
use plain `chat`; it does not support `--tui`.

Use `chat --tui` in a terminal to get the conversation above a fixed multiline
composer. Press Enter to send, Alt+Enter for a newline, F2 to expand tool
activity, and Page Up or Page Down to scroll. The timeline shows tool names and
status, not their output. Approval prompts show complete arguments and ask
for a fresh, one-time decision. Plain `chat` and scripted output are unchanged.

Reopen a saved session with `chat --tui --session SESSION`. The UI shows
recent recorded turns and any unknown tool effects before starting a model or
MCP server. Press F3/F4 to select an older/newer tool group, then F2 to expand
just that group. Ctrl-P/Ctrl-N recall prompts. Type `/` to find commands and
press Tab to complete the selected one. Use `/copy` for the latest answer or
`/copy code` for its last code block. An answerless turn does not hide an earlier
answer. Copy does not use the clipped display text: exact source is retained up
to 64 KiB per visible turn, and clipboard payloads are limited to 8 KiB.
Clipboard copy requires an OSC 52-capable
terminal and does not include transcript borders or tool activity.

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
[recovery and operator limits](../docs/OPERATIONS.md#recovery) before resuming a
mutating task or responding to a journal error.

To start a new conversation from an earlier turn without rerunning tools or
rewinding files, see [Fork a conversation](../docs/conversation-forks.md).

For a session with a durable goal, inspect its recorded decisions, remaining
budget and verification in the terminal or export a private local browser
report. [Inspect a durable goal](../docs/OPERATIONS.md#inspect-a-durable-goal)

After unexpected process loss during a receipt-backed Workboard review, reopen
the original session with `chat --session SESSION_ID` and enter `/retry`.
Harness checks the current review before doing more work. [Retry a Workboard goal](../docs/OPERATIONS.md#retry-a-workboard-goal)

## Operator guides

- [Architecture](../docs/ARCHITECTURE.md)
- [Tools, recovery, approvals, context and usage](../docs/OPERATIONS.md)
- [ACP, MCP, A2A and Agent Skills](../docs/PROTOCOLS.md) and [Neovim setup](../docs/EDITORS.md)
- [Run an authenticated ACP WebSocket listener](../docs/OPERATIONS.md#serve-acp-over-websocket)
- [Installable MCP plugins](../docs/PROTOCOLS.md#installable-mcp-plugins)
- [Owned child tasks](../docs/DELEGATION.md), [session evidence](../docs/SESSION_EVIDENCE.md), and
  [read-only pinned web retrieval](../docs/PINNED_WEB.md)

File tools are confined by workspace path checks. Use the documented command
sandbox settings for subprocesses and run only trusted MCP servers. Keep
the harness home private. Journals can contain prompts, tool output, and
attachment references. For support, share the version and a redacted
diagnostic rather than a raw journal or config.

Licensed under [Apache-2.0](../LICENSE). Third-party components retain their own
licenses and notices. See [distribution notes](../docs/OPERATIONS.md#distribution).
