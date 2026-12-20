<a name="soulsteads-harness"></a>

# Soulsteads Agent Harness

![Agent Harness — Run a session you can inspect.](assets/masthead.svg)

**Build a team of agents that can hand off work, review each other’s results, and pick up where they left off.**

Give a lead agent a small patch. It can send the change to an implementer, then ask a separate, read-only reviewer to check the diff. You approve the handoffs and decide what to merge.

[Build a team](#build-a-team-with-a2a) · [Try a read-only task](#run-a-read-only-task) · [Install from source](#install-from-source) · [Use in Neovim](docs/EDITORS.md) · [All guides](docs/guide.md)

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

## Build a team with A2A

[Agent-to-Agent (A2A)](docs/PROTOCOLS.md#independent-a2a-peers) lets one agent hand a task to another and get back a task ID it can check later. The other agent runs with its own model, instructions, workspace, and permissions. It receives the brief you approve, not the lead’s whole conversation or tool access.

**Why that matters:** You can give an editing agent write access and keep its reviewer read-only. The lead can get the reviewer’s status and finding even after the lead’s own session restarts, provided the original handoff was recorded. A reported completion isn’t proof the patch is correct, and an uncertain handoff isn’t silently sent again. That’s the difference between a team with clear responsibilities and one long chat where a model plays every role.

[Set up a coordinator and reviewer](docs/PROTOCOLS.md#independent-a2a-peers) · [Try a built-in worker group](docs/DELEGATION.md#fixed-worker-group-with-distinct-review)

## Keep longer work on track

- **Resume without starting over.** After a process exits, open the session record to see what ran, what completed, and what needs checking. Resume the same session instead of replaying an action with an unknown outcome.
- **Keep the important context.** Supported sessions can checkpoint the goal, changed files, verified results, and next step while keeping the original record. [See how checkpoints work](docs/OPERATIONS.md#context-checkpoints-and-usage).
- **Decide what counts as done.** In the optional [Workboard goal workflow](docs/OPERATIONS.md#inspect-a-durable-goal), a goal can wait for independent review. On explicit resume, Harness checks the recorded result instead of taking an agent’s “done” at face value.

### See a recorded goal in the browser

![Desktop view of a verified Harness goal, with review evidence, remaining budget, and activity history](assets/goal-inspection-desktop.webp)

This [read-only report](docs/OPERATIONS.md#inspect-a-durable-goal) shows what Harness recorded for a demo goal. Export a new snapshot to see later activity.

**Source preview.** A2A currently connects named peers on the same machine. The local patch trial and goal recovery are separate workflows, not a promise of unattended team execution. Check the [tested workflows and limits](docs/QUALIFICATION.md) before relying on them.

<a name="what-you-can-do"></a>

Harness runs the sessions and uses a tool-capable OpenAI-compatible model endpoint you provide. [Agent Home](https://github.com/soulsteads/soulsteads-agent-home) keeps an agent’s instructions and skills; [Agent Messaging](https://github.com/soulsteads/soulsteads-agent-messaging) brings a supported agent into chat. Neither is required.

## Try it

### Install from source

<a name="what-you-can-download"></a>

Follow the [build and install guide](docs/START-HERE.md#install-from-source). The linked prerelease is [source-only](docs/START-HERE.md#what-you-can-download).

### Run a read-only task

The [first task walkthrough](docs/START-HERE.md#run-a-read-only-task) uses a disposable project: give the agent permission to read one file and ask where release notes belong. It needs an installed Harness binary and a model endpoint that supports tool calls.

### Inspect and recover

Use the [session walkthrough](docs/START-HERE.md#inspect-and-recover) to find the session, see what it did and continue it. For longer work, see [how to inspect a durable goal](docs/OPERATIONS.md#inspect-a-durable-goal).

### Neovim

Follow the [CodeCompanion setup](docs/EDITORS.md) to use Harness in Neovim.

<a name="guides"></a>

## Operator guides

[All guides](docs/guide.md) · [Tools, approvals and recovery](docs/OPERATIONS.md) · [Preview limits and tested workflows](docs/QUALIFICATION.md) · [Read-only run status export](docs/LIFECYCLE.md)

## License

[Apache-2.0](LICENSE)
