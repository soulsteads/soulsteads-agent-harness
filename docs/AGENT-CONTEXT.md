# Use OpenClaw and Hermes Markdown in Harness

**[Agent Harness](../README.md) / [Guides](guide.md)**

In a source build with `[agent.context]`, you can point one Harness agent at
an existing OpenClaw workspace or Hermes profile. Harness reads the files in
place when building the engine. No import command, conversion, environment
variable, home-directory search or profile migration is needed.

To use the same profile's [native skills](NATIVE-SKILLS.md), configure
`[skills]` separately. Set its `format` to match the profile and include
the profile's `skills` directory in `roots`. Loading profile Markdown
alone leaves skill discovery unchanged.

**Only select directories whose authors you trust with system instructions.**
Review their contents first. The model provider receives the selected text on
every turn. Replies, tool calls and saved session history can include details
the model repeats. Keep each user's profile, agent ID and state home separate.

## OpenClaw

Add this table to your existing agent configuration. Replace the path with
the workspace for this agent. A standard personal OpenClaw installation
typically keeps it at `~/.openclaw/workspace`. Use the actual absolute path
or a path relative to the Harness config file. Harness does not expand `~`.

```toml
[agent.context]
format = "openclaw"
root = "/home/alex/.openclaw/workspace"
# private_memory = true
# daily_memory = ["2026-05-27", "2026-05-28"]
# event = "heartbeat"
```

| Setting | Files selected in order |
| --- | --- |
| Default | `AGENTS.md`, `SOUL.md`, legacy `TOOLS.md`, `IDENTITY.md` |
| `private_memory = true` | Also `USER.md` and `MEMORY.md` |
| `daily_memory` with private memory | Also `memory/YYYY-MM-DD.md` for up to seven distinct dates in the supplied order |
| `event` | Also one of `BOOT.md`, `BOOTSTRAP.md` or `HEARTBEAT.md` for `boot`, `bootstrap` or `heartbeat` |

Event checklists remain in context on each turn until you remove the setting.
Harness never starts a timer or a gateway, deletes a bootstrap file or edits
the original profile. The Markdown supplies guidance. Actual tools and
approvals still come from the Harness configuration.

## Hermes

Point `root` at the selected Hermes profile, typically `~/.hermes` for the
default profile. This loads `SOUL.md`. To include `memories/USER.md` and
`memories/MEMORY.md`, enable `private_memory` for a private session.

```toml
[agent.context]
format = "hermes"
root = "/home/alex/.hermes/profiles/reviewer"
# private_memory = true
project = "trusted-project"
project_subdir = "services/ledger"
```

Set `project` only for an explicitly trusted project. Use its repository root
as the search boundary. Omit `project_subdir` to start at that root. An
optional relative subdirectory may have up to 32 components. Harness uses
the first group with nonempty guidance.

1. Search upward from the selected subdirectory for `.hermes.md` or
   `HERMES.md`, preferring the dotfile within a directory. Remove any
   leading YAML frontmatter from that file.
2. Walk from the project root down to the subdirectory. Take the first
   nonempty `AGENTS.override.md`, `AGENTS.md` or `agents.md` per directory
   and skip repeated content.
3. Use `CLAUDE.md` or `claude.md` in the selected directory.
4. Use `.cursorrules` followed by `.cursor/rules/*.mdc` in filename order
   there. The rules directory may contain up to 64 entries.

## Verify the configuration

Run a local check before sending a request. It shows the context size and
any configuration error without contacting a provider.

```sh
soulsteads-harness --config agent.toml --home ./private-state context preview "Verify the release ledger."
```

Profile and project content precede inline agent instructions and
`instructions_files`. The journal records the selected relative names and
file digests. A changed system prompt triggers the normal
`instructions_changed` check on resume. Start a new session or review the
change before accepting it with `run --allow-instruction-change`.

Keep the profile root outside the granted and effective workspaces, child
workspaces and any Landlock writable directories. For read-only code review,
you can point Hermes `project` and `grants.workspace` at the same checkout.
Grant only `read_file`, `list_dir`, `search_files`, `read_batch`,
`session_search`, `session_read` or `task_list` and omit MCP servers. For
editing, use a separate worktree and keep the reviewed project rules in
the original checkout. Unsandboxed commands and external MCP servers still run
with their own access. The context reader accepts regular, single-link
UTF-8 files only, rejects symlinks below selected roots, and limits reads
to 64 KiB per file and 256 KiB combined. Missing files are optional. At
least one selected file must have content.

Private memory is off by default. Enable it only for a private local
operator and a trusted provider, including any local editor client you use.
Harness refuses private memory with an A2A server, ACP WebSocket listener,
goal or delegated worker configuration. Trusted launch and OAuth
qualification exclude profile loading altogether.

See the native [OpenClaw workspace guide](https://docs.openclaw.ai/concepts/agent-workspace)
and [Hermes project context loader](https://github.com/NousResearch/hermes-agent/blob/main/agent/prompt_builder.py).
