# Agent Harness guides

**[Agent Harness](../README.md)** / [First-run walkthrough](START-HERE.md)

Choose the guide that matches what you want to accomplish. Most daily tasks
start with the installed CLI and a private agent configuration. Protocol
and developer guides are separate from published-release qualification.

## Run and inspect a session

| I want to... | Guide |
| --- | --- |
| Install Harness and send my first prompt | [Build and run Agent Harness](START-HERE.md) |
| Close my terminal, check progress and steer a live task | [Background tasks](BACKGROUND.md) |
| Set permissions, troubleshoot or recover after an interruption | [Operator guide](OPERATIONS.md) |
| Compare backend profiles without dispatching a task | [Backend shadow evaluation](backend-shadow.md) |
| Start an alternate conversation without rewinding files | [Fork a conversation](conversation-forks.md) |
| Share reviewed chat between local installations | [Local handoffs](session-handoffs.md) |
| Check a peer handoff against local run and file evidence | [Agent network](AGENT-NETWORK.md) |
| Work on a fork while a peer reviews, then join the answers | [Parallel review](parallel-review.md) |
| Recall exact recorded session evidence | [Bounded current-session evidence](SESSION_EVIDENCE.md) |
| Observe an exact run from another program | [Read-only lifecycle consumers](LIFECYCLE.md) |
| Review model usage or tool outcomes across sessions | [Local usage statistics](OPERATIONS.md#review-local-usage-statistics) |
| Get an independent review before applying an edit | [Review a proposed patch](PATCH-REVIEW.md) |
| Undo a previously approved file edit | [Undo a reviewed edit](OPERATIONS.md#undo-a-reviewed-edit) |
| Run a child task or fixed worker group | [Owned child tasks](DELEGATION.md) |
| Work toward an independently reviewed epic | [Work toward a Workboard epic](WORKBOARD-GOALS.md) |
| Check one file against an independently approved digest | [Verify one local artifact](LOCAL-GOALS.md) |
| Define an agent in AGENT.yaml and run a WORKFLOW.md or WORKFLOW.yaml | [Agent identities and workflows](MARKDOWN-DEFINITIONS.md) |

## Architecture and verification

| I want to understand... | Guide |
| --- | --- |
| How CLI, ACP and model/tool execution share the same engine | [Architecture](ARCHITECTURE.md) |
| What is missing compared with the OpenCode Rust client | [Investigation and next steps](OPENCODE-GAP-ANALYSIS.md) |
| Which earlier OpenCode workflows were tested and improved | [Six-workflow assessment](OPENCODE-PARITY.md) |
| Where tool and command isolation applies | [Command and tool isolation](COMMAND_ISOLATION.md) |
| What the recorded tests actually proved, and what was not qualified | [Recorded qualification and preview limits](QUALIFICATION.md) |
| Context budgets, checkpoints and measurement | [Context management](CONTEXT_MANAGEMENT.md) |
| Historical checkpoint continuity pilot | [Checkpoint continuity](CHECKPOINT-CONTINUITY-PILOT.md) |
| Replanning with equal model budgets | [H5 replanning qualification](H5-REPLANNING.md) |
| Archive-to-archive journal continuity fixture | [Check session continuity between Linux archives](ARCHIVE-UPGRADE-TEST.md) |
| Independent foreground Workboard review fixture | [Qualify a foreground Workboard goal](FOREGROUND-GOAL-QUALIFICATION.md) |

## Connections and reference

| I want to connect or configure... | Guide |
| --- | --- |
| Neovim with CodeCompanion | [Neovim through ACP](EDITORS.md) |
| ACP, MCP, A2A, providers, plugins or Agent Skills | [Protocols and integrations](PROTOCOLS.md) |
| OpenClaw workspaces or Hermes profiles | [Read native Markdown in place](AGENT-CONTEXT.md) |
| OpenClaw or Hermes skill libraries | [Use native skills in place](NATIVE-SKILLS.md) |
| A curated local project-memory source | [Scoped local memory](SCOPED_LOCAL_MEMORY.md) |
| Pinned public documents and verifiable citations | [Read pinned public documentation](PINNED_WEB.md) |
| Supported working-model reasoning effort | [Working-model reasoning effort](reasoning-effort.md) |

## Install or qualify a release

- [Native release packages and checksum verification](native-releases.md)
- [Source build instructions](../README.md#install-from-source)
- [Contributing and local checks](../CONTRIBUTING.md)
- [Security reporting](../SECURITY.md)

The qualification guides describe specific recorded builds or fixtures. Use
the first-run and native-release guides for the published v0.3.0 path; do not
treat experimental or source-only capabilities as fully deployed just because
they are documented.
