<a name="soulsteads-harness"></a>

# Soulsteads Agent Harness

![Agent Harness — Run a session you can inspect.](assets/masthead.svg)

**Run an agent against your own workspace, with tools you choose and a record you can pick up later.**

Give a model a task, such as drafting release notes from a project. Start by letting it read the files it needs, then decide whether it should be able to edit anything. If the run is interrupted, inspect what happened and continue the same session instead of starting over.

[Try a read-only task](#run-a-read-only-task) · [Install from source](#install-from-source) · [Use in Neovim](docs/EDITORS.md) · [All guides](docs/guide.md)

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

## What you can do

- **Choose what the agent can do.** Point it at a workspace and grant only the tools the task needs. Start with read-only access; enable edits or commands when needed.
- **See what happened before continuing.** Open the local session record to review tool results and where the run stopped. Continue in a fresh process. If an interrupted edit has an unknown outcome, check the files before proceeding.
- **Use the model you choose.** Bring a tool-capable OpenAI-compatible endpoint. Run from the terminal or connect through a [supported editor or protocol](docs/PROTOCOLS.md).

Harness actually runs the agent session. [Agent Home](https://github.com/soulsteads/soulsteads-agent-home) keeps an agent’s instructions and skills, and [Agent Messaging](https://github.com/soulsteads/soulsteads-agent-messaging) brings a supported agent into your chat app. Neither is required to use Harness.

## Try it

### Install from source

<a name="what-you-can-download"></a>

Harness is a source preview. Follow the [build and install guide](docs/START-HERE.md#install-from-source). The linked prerelease is [source-only](docs/START-HERE.md#what-you-can-download).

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
