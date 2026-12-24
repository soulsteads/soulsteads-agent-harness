<a name="soulsteads-harness"></a>

# Soulsteads Agent Harness

![Agent Harness — Run a session you can inspect.](assets/masthead.svg)

**Run a team of AI agents with independent roles, durable handoffs and reviewable results.**

Run one agent for a quick question or give a larger job to a team. Harness records what the agents did so you can review their work, decide what to accept, and come back later without guessing what happened.

[Build a team](#build-a-team-with-a2a) · [Install Harness](#install-from-source) · [Run your first task](#run-a-read-only-task) · [Use in Neovim](docs/EDITORS.md) · [All guides](docs/guide.md)

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

Harness is a self-hosted agent runtime for developers and small teams building more than a single conversational assistant. Give workers and reviewers different instructions, models, workspaces and permissions. Start with one agent, then delegate a job through Agent-to-Agent (A2A) or a configured worker group when you need independent work. Durable session records help you inspect and resume work, rather than treating a new answer as proof of completion.

*Part of [Soulsteads team agent infrastructure](https://github.com/soulsteads/soulsteads). Harness works alone; Workboard is an optional shared goal and task layer.*

## What you can do with it

**Ship a small change with a second set of eyes.** Ask a lead to coordinate a clearer error message. It can hand the edit to a worker, send the result to a read-only reviewer, and bring back findings for you to act on. The reviewer can look for a missing test without being able to rewrite the patch.

**Pick up a release checklist tomorrow.** Ask the agent to check what’s ready and what still needs attention. If the session ends mid-task, you can return to see what actually ran and distinguish work that finished from work you still need to verify.

**Start with a single agent.** There’s no team to set up just to ask where a change belongs. Try one read-only task first, then add a separate worker or reviewer when the work warrants it.

## Build a team with A2A

[Agent-to-Agent (A2A)](docs/PROTOCOLS.md#independent-a2a-peers) lets one agent hand a task to another and get back a task ID it can check later. The other agent runs with its own model, instructions, workspace, and permissions. It receives the brief you approve, not the lead’s whole conversation or tool access.

**Why that matters:** You can give an editing agent write access and keep its reviewer read-only. The lead can get the reviewer’s status and finding even after the lead’s own session restarts, provided the original handoff was recorded. A reported completion isn’t proof the patch is correct, and an uncertain handoff isn’t silently sent again. That’s the difference between a team with clear responsibilities and one long chat where a model plays every role.

[Set up a coordinator and reviewer](docs/PROTOCOLS.md#independent-a2a-peers) · [Try a built-in worker group](docs/DELEGATION.md#fixed-worker-group-with-distinct-review)

## Keep longer work on track

- **Resume without starting over.** After a process exits, open the session record to see what ran, what completed, and what needs checking. Resume the same session instead of replaying an action with an unknown outcome.
- **Keep the important context.** Supported sessions can checkpoint the goal, changed files, verified results, and next step while keeping the original record. [See how checkpoints work](docs/OPERATIONS.md#context-checkpoints-and-usage).
- **Decide what counts as done.** In the optional [Workboard goal workflow](docs/OPERATIONS.md#inspect-a-durable-goal), a goal can wait for independent review. On explicit resume, Harness checks the recorded result instead of taking an agent’s “done” at face value.

### Work directly in your terminal

![Soulsteads Agent Harness full-screen terminal chat showing a reopened session, readable replies, expanded tool activity and the message composer](assets/harness-tui.png)

Chat with your agent, follow its tool activity, and reopen an earlier session without starting new work. Expand individual turns to see which tools ran and whether they completed. Pick up the conversation from the same composer when you're ready.

*Shown: a recorded release-checklist session using the native terminal UI with an example model. The full-screen UI is in the v0.3.0 source.* [Try the terminal UI](docs/START-HERE.md#try-the-full-screen-terminal-ui)

**Source preview.** A2A currently connects named peers on the same machine. The local patch trial and goal recovery are separate workflows, not a promise of unattended team execution. Check the [tested workflows and limits](docs/QUALIFICATION.md) before relying on them.

<a name="what-you-can-do"></a>

Harness runs the sessions and uses a tool-capable OpenAI-compatible model endpoint you provide. [Agent Home](https://github.com/soulsteads/soulsteads-agent-home) keeps an agent’s instructions and skills; [Agent Messaging](https://github.com/soulsteads/soulsteads-agent-messaging) brings a supported agent into chat. Neither is required.

## Get started

### Install Harness

<a name="install-from-source"></a>
<a name="what-you-can-download"></a>

Install the released CLI on Linux or macOS. No clone or source build needed:

```bash
curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/scripts/install-release.sh | bash
```

Run the printed PATH command if needed, then check `soulsteads-harness --version`.
[Native packages and platform requirements](docs/native-releases.md) · [Build from source](docs/START-HERE.md#install-from-source)
The original [v0.1.0 prerelease](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0)
remains source-only.

### Run a read-only task

[Connect your model and choose your workspace](docs/START-HERE.md#set-up-your-workspace), then [run one read-only task](docs/START-HERE.md#run-a-read-only-task) on a file you choose. Your configuration and session stay in place for the next run.

### Inspect and recover

Use the [session walkthrough](docs/START-HERE.md#inspect-and-recover) to find the session, see what it did and continue it. For longer work, see [how to inspect a durable goal](docs/OPERATIONS.md#inspect-a-durable-goal).

### Neovim

Follow the [CodeCompanion setup](docs/EDITORS.md) to use Harness in Neovim.

<a name="guides"></a>

## Operator guides

[All guides](docs/guide.md) · [Tools, approvals and recovery](docs/OPERATIONS.md) · [Preview limits and tested workflows](docs/QUALIFICATION.md) · [Read-only run status export](docs/LIFECYCLE.md)

## License

[Apache-2.0](LICENSE)
