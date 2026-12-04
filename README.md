# Soulsteads Harness

A standalone Linux CLI for running a model with explicitly granted tools in a
local workspace. It records each session in a local journal so you can inspect
what happened and continue in a fresh process. You supply the model endpoint.

This source preview covers local CLI tasks, explicit tool approval, and
session inspection and recovery on Linux x86-64. ACP, MCP, Agent Skills
and loopback A2A are optional and have separate scope and setup. See the
[recorded qualification and preview limits](docs/QUALIFICATION.md).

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
