# Architecture

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

Read this when deciding where an integration or policy change should live.
The important distinction is between entry points, the shared execution
engine, and the durable record. This guide describes component ownership;
for operator commands and current release setup use [Operations](OPERATIONS.md)
and [Start here](START-HERE.md).

Soulsteads Harness is a standalone, local agent runner. It accepts work from a
CLI, an editor-facing ACP connection, or the bounded A2A surface, but those
are entry points rather than separate agents. Each admitted turn reaches the
same [`Engine`](../src/engine.rs), which owns the model/tool loop, policy
checks, events, and durable session record. The shared layering is declared in
[`src/lib.rs`](../src/lib.rs); protocol adapters call the engine rather than
reimplementing its behavior.

```mermaid
flowchart LR
    C[CLI: run or chat] --> E[Engine]
    ACP[ACP stdio adapter] --> E
    A2A[A2A loopback adapter] --> E
    E --> P[Provider adapter]
    E --> G[Grant and approval policy]
    E --> T[Built-in and admitted tools]
    E --> J[Per-agent session journal]
    P --> M[Configured model endpoint]
    T --> W[Granted workspace or configured peer]
    J --> I[Read-only inspection and recovery]
```

## Configuration, model, and runner

A TOML file names the agent, provider, limits, workspace, and explicit tool
grants; credentials are references to environment variables rather than source
settings. [`config.rs`](../src/config.rs) validates this input, and engine
construction resolves instructions, the provider adapter, the tool registry,
and the session store before a run begins. The provider boundary currently
supports OpenAI-compatible Chat Completions and an opt-in Responses adapter
([`provider/mod.rs`](../src/provider/mod.rs)). The harness sends the configured
model and local conversation to that endpoint; it does not provide a model,
select a fallback, or infer an endpoint from a prompt.

The runner pins provider kind, endpoint fingerprint, model, instructions,
workspace, and tool grants in each session. Resume compares those identities:
provider, endpoint, and model changes are refused, while instruction or grant
changes need explicit operator approval and are recorded. Limits bound turns,
calls, time, outputs, and optional context or usage admission. A tool-less
provider completion whose finish reason is `length` and whose visible text is
empty stops as `limit_exceeded` with reason `max_tokens`; a truncated tool-less
completion that still contains visible text may complete with a truncation
warning. The final provider response—not a UI rendering—is what the engine
journals and acts on.

## Tools are capabilities, not suggestions

A model sees only tools named in `grants.tools`. The policy layer separates
being granted from being approved: `allow` runs, `ask` requires an attached
approver, and `deny` never runs; an unattended `ask` fails closed
([`policy.rs`](../src/policy.rs)). Before a tool effect, the engine validates
arguments, applies policy and approval, and writes the decision and attempt to
the journal.

Built-in file tools operate under a canonical granted workspace; their
component-by-component path handling refuses traversal and symlink escapes.
This is file-path confinement, not a general operating-system sandbox. Command
execution is a distinct, opt-in capability with an argv allowlist and an
explicit sandbox choice. MCP is also a client boundary, not an MCP server:
operator-configured or specifically allowed ACP-client servers are connected as
namespaced tools and still pass through the same policy, approval, limits, and
journal ([`mcp.rs`](../src/mcp.rs)). Server descriptions and results are model
context, not new authority.

## One turn, durable state, and recovery

The journal is a per-agent JSONL record. Its ordering is central: a
`tool_attempt` is durably appended before the effect, followed by a
`tool_result` only after an outcome is known ([`journal.rs`](../src/journal.rs)).
Provider call IDs remain conversation data; the harness assigns separate
attempt IDs for durable pairing.

```mermaid
sequenceDiagram
    participant Client as CLI or ACP client
    participant Engine
    participant Journal
    participant Model
    participant Tool
    Client->>Engine: task or prompt
    Engine->>Journal: admit run and record user message
    Engine->>Model: prepared history and granted tool definitions
    Model-->>Engine: tool call
    Engine->>Journal: approval decision and tool_attempt
    Engine->>Tool: approved call
    Tool-->>Engine: result
    Engine->>Journal: tool_result
    Engine->>Model: result in conversation
    Model-->>Engine: final reply
    Engine->>Journal: run_finished
    Note over Journal,Engine: On restart, replay journal and validate identity
    Engine->>Journal: mark a missing tool result uncertain after inspection
    Client->>Engine: explicit acknowledgement, then resume
```

If a process stops after an attempt but before a result, the harness does not
assume failure or repeat the effect. Resume is refused until the operator
inspects the real filesystem, subprocess, or external state and explicitly
acknowledges that exact attempt as uncertain. Acknowledgement records the
uncertainty; it is not a replay command. A live run owns an exclusive session
lock. Only opening a session for a run may trim a torn final record, preserving
removed bytes separately; read-only inspection does not repair state. Corrupt
complete records are refused. This delivers at-most-once *automatic* execution
of a recorded attempt, not exactly-once effects.

## Client and API boundaries

The CLI is the primary operator boundary: it starts or resumes runs and offers
read-only session, evidence, job, and observation views. ACP is a stdio agent
adapter whose `session/new`, prompt, load, resume, update, and permission
flows project the same engine events and policy; it does not bypass local
journal checks ([`acp.rs`](../src/acp.rs)). A2A is separately configured,
loopback-only, and maps one accepted task to one engine run; it has its own
bounded server/client subset while retaining the same execution core
([`a2a.rs`](../src/a2a.rs)). These adapters do not promise cross-harness
history portability, automatic recovery of remote effects, or a background
service. Consult [recorded qualification limits](QUALIFICATION.md) before
relying on a path beyond its documented scope.
