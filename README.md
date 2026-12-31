<a name="soulsteads-harness"></a>

# Soulsteads Agent Harness

🌐 [English](README.md) · [简体中文](README.zh-CN.md) · [Español](README.es.md) · [Português (Brasil)](README.pt-BR.md) · [日本語](README.ja.md) · [Deutsch](README.de.md) · [Bahasa Indonesia](README.id.md) · [Русский](README.ru.md) · [Français](README.fr.md)

![Agent Harness — Run a session you can inspect.](assets/masthead.svg)

**Build an agent team that can pick up where it left off.**

Self-hosted Harness runs agents with separate roles, models and permissions. Let one agent make a change and another independently review it; keep their task history so you can inspect the results and resume work later. Start with a single agent, then add teammates when a job needs another set of eyes.

The v0.3.0 source includes a full-screen terminal UI. [Try the terminal UI](docs/START-HERE.md#try-the-full-screen-terminal-ui)

[Build a team](#build-a-team-with-a2a) · [Install Harness](#install-from-source) · [Run your first task](#run-a-read-only-task) · [Use in Neovim](docs/EDITORS.md) · [All guides](docs/guide.md)

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

[Build and test the container image](docs/container-image.md)

## What you can do with it

**Ship a small change with a second set of eyes.** Ask a lead to coordinate a clearer error message. It can hand the edit to a worker, send the result to a read-only reviewer, and bring back findings for you to act on. The reviewer can look for a missing test without being able to rewrite the patch.

**Pick up a release checklist tomorrow.** Ask the agent to check what’s ready and what still needs attention. If the session ends mid-task, you can return to see what actually ran and distinguish work that finished from work you still need to verify.

**Review a patch before it lands.** With a source build, [rehearse an edit in isolation](docs/PATCH-REVIEW.md), get a second opinion on each affected file and decide whether to apply the exact reviewed changes.

**Start with a single agent.** There’s no team to set up just to ask where a change belongs. Try one read-only task first, then add a separate worker or reviewer when the work warrants it.

**Define a reusable agent identity.** In a source build, use [`AGENT.yaml`](docs/MARKDOWN-DEFINITIONS.md) for the agent’s role, voice and instructions. Keep project guidance in `AGENTS.md` and put repeatable steps in `WORKFLOW.md` or `WORKFLOW.yaml`.

## Build a team with A2A

[Agent-to-Agent (A2A)](docs/PROTOCOLS.md#independent-a2a-peers) lets one agent hand a task to another and get back a task ID it can check later. The other agent runs with its own model, instructions, workspace, and permissions. It receives the brief you approve, not the lead’s whole conversation or tool access.

**Why that matters:** You can give an editing agent write access and keep its reviewer read-only. The lead can get the reviewer’s status and finding even after the lead’s own session restarts, provided the original handoff was recorded. A reported completion isn’t proof the patch is correct, and an uncertain handoff isn’t silently sent again. That’s the difference between a team with clear responsibilities and one long chat where a model plays every role.

In a source build, press **F10** or type `/agents` to [check a handoff](docs/AGENT-NETWORK.md). Follow a peer’s receipt back to the run, see which tools the completion checker cited and compare reviewed edits with files on disk.

[Set up a coordinator and reviewer](docs/PROTOCOLS.md#independent-a2a-peers) · [Try a built-in worker group](docs/DELEGATION.md#fixed-worker-group-with-distinct-review)

## Keep longer work on track

- **Leave a task running.** With a source build, use [background tasks](docs/BACKGROUND.md) to close the terminal, check progress, send a correction or review a single tool request. Inspect the result and continue the same session later.
- **Resume without starting over.** After a process exits, open the session record to see what ran, what completed, and what needs checking. Resume the same session instead of replaying an action with an unknown outcome.
- **Keep the important context.** Supported sessions can checkpoint the goal, changed files, verified results, and next step while keeping the original record. [See how checkpoints work](docs/OPERATIONS.md#context-checkpoints-and-usage).
- **Decide what counts as done.** In the optional [Workboard goal workflow](docs/OPERATIONS.md#inspect-a-durable-goal), a goal can wait for independent review. On explicit resume, Harness checks the recorded result instead of taking an agent’s “done” at face value.

### Work directly in your terminal

In the terminal UI, expand individual turns to see which tools ran and whether they completed. Reopen an earlier session and continue from the same composer.

**Source preview.** Connect named A2A peers locally or [over HTTPS](docs/PROTOCOLS.md#a2a-over-https). Native ACP clients can use [WebSocket](docs/PROTOCOLS.md#acp-over-websocket) or [Streamable HTTP](docs/PROTOCOLS.md#acp-over-streamable-http). The local patch trial and goal recovery are separate workflows, not a promise of unattended team execution. Check the [tested workflows and limits](docs/QUALIFICATION.md) before relying on them.

<a name="what-you-can-do"></a>

Harness is the agent runtime in [Soulsteads team agent infrastructure](https://github.com/soulsteads/soulsteads). It runs sessions using a tool-capable OpenAI-compatible model endpoint you provide; Workboard is an optional shared goal and task layer. [Agent Home](https://github.com/soulsteads/soulsteads-agent-home) keeps an agent’s instructions and skills; [Agent Messaging](https://github.com/soulsteads/soulsteads-agent-messaging) brings a supported agent into chat. Neither is required.

Source builds can [read native OpenClaw and Hermes skills and sync a dedicated skill library with Skillstore](docs/NATIVE-SKILLS.md). Each agent can back up local skills, receive selected skills after review and update clean, managed catalog installs on startup.

## Get started

### Install Harness

<a name="install-from-source"></a>
<a name="what-you-can-download"></a>

Install the latest stable published CLI on Linux or macOS. No clone or source build needed:

**Linux compatibility**

- **Tested:** Debian 13 and Arch Linux (x86-64), installing stable v0.3.0.
- **Requirements:** glibc 2.39 or newer, Bash, curl, tar and checksum tools. Ubuntu 24.04+ and Debian 13 meet this glibc requirement; no DEB or package manager needed. The prebuilt archive targets glibc, not Alpine’s musl.
- **Omarchy:** Its Arch base should work with these requirements; the desktop environment has not been directly tested.

```bash
curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/install.sh | bash
```

Run the same installer to update the CLI in `~/.soulsteads/bin`. It leaves your model settings and sessions untouched. The default follows the latest stable release; append `-s -- --version vX.Y.Z` to select or stay on an exact release, including a newer prerelease. Source builds (`-s -- --source`) and custom install locations still refuse a differing executable.

To install an explicitly selected prerelease before all platforms are published, use `--version vX.Y.Z` with `jq` installed. The selected archive must be available and checksum-verified; the default stable installer still requires a complete release.

Or install with Homebrew:

```bash
brew tap soulsteads/tools https://github.com/soulsteads/soulsteads.git
brew install --formula soulsteads/tools/soulsteads-agent-harness
```

Run the printed PATH command if needed, then check `soulsteads-harness --version`.
[Native packages and platform requirements](docs/native-releases.md) · [Build from source](docs/START-HERE.md#install-from-source)
The original [v0.1.0 prerelease](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0)
remains source-only.

### Run a read-only task

[Connect your model and choose your workspace](docs/START-HERE.md#set-up-your-workspace), then [run one read-only task](docs/START-HERE.md#run-a-read-only-task) on a file you choose. Your configuration and session stay in place for the next run.

In source builds containing the new layout, starting `chat --tui` without a profile saves the first profile to `~/.soulsteads/harness/llm-profile.toml` only on explicit save. Use `--system` to select `/etc/soulsteads/harness/llm-profile.toml` and separate persistent state in `/var/lib/soulsteads/harness/`. The administrator must prepare appropriate private directories; no service is installed and no old data is moved. Explicit `--config` and `--home` or their environment overrides still win. Select the saved profile explicitly on relaunch; other commands still require a profile. Published v0.3.0 retains its earlier behavior.

### Inspect and recover

Use the [session walkthrough](docs/START-HERE.md#inspect-and-recover) to find the session, see what it did and continue it. For longer work, see [how to inspect a durable goal](docs/OPERATIONS.md#inspect-a-durable-goal).

### Neovim

Follow the [CodeCompanion setup](docs/EDITORS.md) to use Harness in Neovim.

<a name="guides"></a>

## Operator guides

[All guides](docs/guide.md) · [Tools, approvals and recovery](docs/OPERATIONS.md) · [Preview limits and tested workflows](docs/QUALIFICATION.md) · [Read-only run status export](docs/LIFECYCLE.md)

## License

[Apache-2.0](LICENSE)

<!-- Soulsteads project concept and direction: Scott Glover (scottgl@gmail.com). -->
