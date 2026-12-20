# Protocols and integrations

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

## Model providers

Chat Completions is the default. Set the provider base URL and model explicitly.
Streaming is opt-in and uses the Chat Completions SSE format. For inline PNG,
JPEG, GIF or WebP attachments, declare `provider.vision = true` and use
`run --image` or ACP inline image blocks. The harness validates the bytes and
attachment limits before dispatch. It does not fetch image URLs.

Chat Completions waits for a validated SSE terminal outcome before displaying
text. When the provider reports a refusal or a content filter, the run fails
without publishing its answer or dispatching its tool calls. This also
applies to before-stop checks; reported usage is still counted.

Opt in to the Responses adapter with `provider.kind = "openai-responses"` and
an `api_key_env` reference. Configure an HTTPS base URL or literal HTTP
loopback for a local test peer. The adapter sends local history and
`store:false` on each request. Provider retention and billing are separate.
It supports a completed plain message, one ordinary function call, or the
message immediately followed by that call. Tools still need normal grants
and approvals. Reasoning items, hosted tools, other mixed outputs,
`temperature`, `extra_body` and Codex OAuth are outside this path.

A validated standalone JSON refusal produces `response_refusal` without
returning refusal text. With `provider.stream = true`, working turns use
bounded SSE assembly. The adapter releases results only after a validated
`response.completed` and clean EOF. Incomplete or failed streams and
unsupported outputs are refused. SSE does not expose incremental text or
calls and reports refusal content as unsupported. Checker and compaction
requests use JSON. The Responses adapter uses the declared credential and
does not follow redirects or retry with another provider.

## ACP editor agent

Sessions advertise the configured `provider.model` as their ACP `model` option.
By default it is the only choice. To allow switching, add the exact model IDs
the agent is authorized to use with the same endpoint and credential:

```toml
[acp]
model_choices = ["another-approved-model"]
```

An ACP client (including Soulsteads Messaging via `/model`) can choose one of
these models between turns. Switching keeps the conversation and changes the
model for subsequent turns of that attached session only. It does not change
the endpoint, credential, other sessions, or config file. Loading or resuming the
session in a new ACP process starts with `provider.model` again.

Configure your client to launch
`soulsteads-harness --config agent.toml --home STATE_DIR acp`.
The ACP v1 transport uses stdio. Standard output carries protocol frames.
[A Neovim example](EDITORS.md) shows the adapter configuration.

- `session/new` and `session/prompt` use the configured workspace and grants.
  Each connection has a session slot limit and each session admits one
  active prompt. Tool progress and approvals use ACP updates and requests.
- `session/list` gives read-only inventory in session ID order, 50 entries
  per page. Continue with `nextCursor` in the same agent, canonical home and
  canonical cwd filter. Unreadable, corrupt, torn or live-writer journals are
  omitted. Inventory neither repairs state nor claims that a session will load.
- `session/load` attaches and replays historical updates. `session/resume`
  attaches with the same admission and slots without historical updates.
  The next prompt uses the same journal context and normal identity and
  unknown-effect checks. Resolve interrupted effects through the CLI.
- `session/cancel` cancels the local wait and owned turn cleanup. This does
  not promise remote cancellation or rollback of an already started effect.
- Client-supplied `mcpServers` are denied by default. With
  `[acp] client_mcp_servers = "allow"`, only absolute stdio commands are
  admitted, up to eight. Every supplied server can run with your OS
  privileges, and each of its tools requires approval. Its configuration
  is pinned when the session is loaded or resumed. Only enable this for
  trusted clients and servers.

### Same-connection corrections

Set `[acp] steering = true` to let a local stdio client steer its own active
prompt turns. This is a Soulsteads extension to ACP v1. When enabled,
`initialize` advertises `agentCapabilities._meta["soulsteads/steer"]` with
`version: 1`, `maxBytes: 8192`, `maxQueued: 8` and `statusEntries: 64`.
Both extension methods return `-32601` with the default configuration.

| Request | Parameters | Result |
|---|---|---|
| `_soulsteads/steer-status` | `{sessionId}` | `active` and the exact `runId` once the run opens the inbox. `idle` means there is no eligible turn, including during startup or cleanup. |
| `_soulsteads/steer` | `{sessionId, runId, followupId, text}` | `queued` with the same `followupId` and sequence number. Supply a new lowercase UUID v4 for each correction. Text must be nonblank and at most 8192 UTF-8 bytes. |
| `_soulsteads/steer-status` | `{sessionId, runId, followupId}` | The exact correction's inbox or journal state, with the state source and reason when available. |

`queued` confirms inbox admission. `injected` means the engine added the
correction to context at its existing checkpoint. `rejected` and `cancelled`
mean delivery did not happen. A busy inbox or an inactive/stale turn refuses
submission. Reusing a correction ID is refused with `duplicate_followup_id`
while queued or after disposition. Keep the original ID to check status if an
acknowledgement is lost. A second `session/prompt` still fails while one is
active. Neither extension method changes approvals, tools, workspace grants,
or run limits.
The engine settles undelivered corrections on cancellation and normal exit.

ACP status is scoped to the 64 most recent acknowledgements on that
connection. A different connection, even after `session/resume`, cannot
inspect their ACP status. Keep the returned ID for local CLI `steer-status`
readback after disconnect. Resuming a session does not deliver corrections
still bound to a previous run.

```bash
python3 tests/fixtures/acp_corrections.py "$(command -v soulsteads-harness)" /tmp/acp-corrections
```

## MCP client

Use `[[mcp_servers]]` to attach an operator-configured stdio server or a
Streamable HTTP endpoint. The pinned client accepts MCP 2026-07-28 and
2025-11-25. It exposes bounded `tools/list` and `tools/call` results, with tool
names of the form `mcp__SERVER__TOOL`. Default approval is deny. Tool lists
and schemas are fixed for a connection. The harness has no MCP server,
OAuth, sampling, elicitation, or prompt browsing surface.
For operator-configured servers, opt into `refresh_before_call = true` to
recheck the exact advertised definition on the same bounded MCP connection
immediately before sending each call. A removed, changed, duplicate or
inaccessible definition is not dispatched. The startup catalog and its
approval modes stay fixed; newly listed tools are never picked up mid-run.
This is a best-effort check against server drift, not an atomic server-side
assertion: use this only with servers you trust to execute the listed tool.
Omit the option to retain the existing direct-mode behavior.

### Deferred tool schemas

Set `defer_tools = true` on an operator-configured server to send only
`mcp_discover__SERVER` initially. The selector lists the names of already
authorized tools, with an optional page offset. To load one schema, select
its exact namespaced name. The exact schema appears on the next model
request, not in the response that asked to select it. A guessed tool or a
call in that same response does not dispatch. Up to eight selections
(up to 32 KiB total) are scoped to the current run; a new or resumed run
starts with none. Unselected provider schemas remain off the wire.

The catalog does not add grants or change approvals. Selection and dispatch
both recheck the startup definition on the configured MCP connection, so
new, removed, revoked or changed tools do not silently replace it. Reconnect
to review and adopt an intentional server-side catalog change. This reduces
the model request size; it does not avoid the initial MCP
`tools/list` needed to validate the catalog. Direct mode is unchanged.

### Skills-over-MCP (read-only preview)

A server's Skills extension is ignored unless its own `[[mcp_servers]]` entry
sets `skills = true`; omission is the legacy tool-only behavior. After the
negotiated server capabilities declare `io.modelcontextprotocol/skills`, the
client pages `skills/list`, holds each complete static manifest under the
configured server name, and keeps remote origins separate from local skills
and from every other server. Dynamic manifests are rejected. The catalog is
available only through the read-only `mcp-skills` CLI subcommands (`list`,
`inspect`, and `read`). For `inspect` or `read`, supply the configured server
name and the exact `SKILL.md` URI. If the opted-in server did not enumerate it,
the client requests its manifest with `skills/get` on that same connection.
This does not add it to the enumerated catalog. `read` can also name a
supporting resource URI from that manifest. Both `skills/get` and
`resources/read` have a per-request deadline.

No remote bytes are fetched during catalog discovery. A lazy textual read
requires the exact held URI, size, SHA-256 digest, and (for SKILL.md) strict
frontmatter equality before it is printed. A read uses
`limits.mcp_call_timeout_secs` and can be cancelled with SIGINT or SIGTERM.
The pinned MCP transport bounds inbound data before JSON decoding: 16 MiB
per stdio line, HTTP JSON response body, or HTTP SSE event. This wire limit
is separate from `limits.skills_max_resource_bytes` (64 KiB by default), which
limits the decoded file. Files are not materialized or executed. This
milestone does **not** offer remote skills to model runs, activate them,
persist approval, grant local code execution, spawn child agents, or enable
hooks. `allowed-tools` and all remote content stay untrusted.

- A stdio server is a subprocess with your OS privileges. Its environment
  consists of configured entries and named pass-through variables.
- HTTP permits HTTPS or plaintext loopback. Set `header_value_env` to name
  the variable holding a static header value. A configured `ca_file` replaces
  the system trust roots for that server. Redirects and environment proxies
  are disabled, and legacy HTTP+SSE is unsupported.
- MCP effects are unknown while in flight. A dropped connection or timeout
  can leave an interrupted attempt. Inspect the effect before acknowledging
  it. The client will not retry a lost call. A stopped harness may leave a
  configured subprocess or its descendants alive.

The [pinned public docs helper](PINNED_WEB.md) is an opt-in stdio MCP server for
a catalog of operator-selected HTTPS source IDs.

## Independent A2A peers

Use standing peer agents for recurring roles such as a reviewer. Each peer
runs under its own instructions, grants, workspace and session home. The
[coordinator and reviewer example](../examples/a2a-review/) illustrates a brief
about a synthetic PR. Review the example paths and replace its endpoint
and model placeholders before use.

Grant `a2a_send` and configure a named peer under `[a2a_peers.NAME]` with a
literal loopback address and a bearer `token_env` reference. A send needs
operator approval and carries one short text brief (up to 2048 UTF-8 bytes).
It does not inherit the coordinator's conversation or tools. A successful
response contains a task ID, a peer-reported state, a peer-context hash for
reconciliation and optional bounded untrusted text. With `return_immediately = true` the coordinator can return
while the peer is still working. A lost or unusable receipt means uncertainty.
The harness never resends automatically.

For optional task preferences, label peers you have already configured:

```toml
[a2a_preferences]
research = "local-reader"
second_opinion = "reviewer"
```

The names are your own hints, not fixed roles. Set the model in each peer's
own configuration. Harness shows these preferences when offering
`a2a_send`; the agent must still select an actual peer alias, and the
operator still approves that exact destination and brief. Omit the table to
keep the previous schema. It does not add peers, change anyone's grants,
check which model the peer serves, or send the whole session. A lost
receipt cannot trigger a fallback or resend.

For a local check with two trusted GGUF models and a local llama.cpp binary:

```sh
python3 -B tests/fixtures/real_a2a_preferences.py   /path/to/soulsteads-harness /path/to/llama-server   /path/to/qwen3-4b.gguf /path/to/qwen2.5-0.5b.gguf
```

The fixture uses disposable workspaces and loopback only. It requires
the selected alias to follow the changed preference, the receiver's task
to belong to that peer, and no unapproved dispatch. It reports independent
read and answer checks separately: successful routing does not make a
peer's answer true.

If the model requests a peer that is not configured or has no usable
credential, the send is refused before approval or contact. An explicit
selection of a different configured peer still needs approval for that
request; the preference does not replace either choice. Changing a hint does
not make a send with an unknown result recoverable or authorize an automatic
retry to another peer.

For a separate end-to-end patch trial, use the same pinned local model in
both the team and single-agent runs:

```sh
python3 -B tests/fixtures/real_a2a_patch.py \
  /path/to/soulsteads-harness /path/to/llama-server /path/to/qwen3-4b.gguf \
  --logs ./local-patch-trial
```

The fixture creates two disposable Git repositories per arm. The two team
leads take turns coordinating: a peer makes the one-file change and a
different, read-only peer checks the resulting bytes. It grades the exact
diff, one write, two original sends and matching receipts, independent review
and the absence of any commit by an agent. A claimed completion does not pass
the grader on its own. Logs include the synthetic journals, diffs, and
provider usage in the requested new directory. The fixture uses loopback,
a shared per-case request limit, and synthetic approval in its disposable
workspaces only. Do not use its blanket fixture approval for a real repo.
It does not run model-generated code, merge patches, or require network
accounts. Treat the numbers as two small controlled trials, not as evidence
that delegation is generally faster or cheaper.

To check artifact qualification rather than just delegation, run the same
command with `--review-controls` and a separate logs directory. Both cases
give a read-only reviewer the exact Git diff and a smoke receipt that checks
only the requested key. A separate, trusted verifier compares the exact
expected bytes and Git state. It must reject an unrelated change even if
both models report success, and it must reject a later edit after a valid
review. A completed model task is not permission to accept or merge a patch.
The trial records both verdicts, including whether the reviewer actually
spotted the defect. A successful control run means the verifier behaved as
expected, not that the reviewer caught every defect. This is a test-only
fixture, not an automatic merge or completion gate in the Harness.

A coordinator may also be granted `a2a_get_task` or `a2a_wait`. Those are
separate read-only tools. Before contacting a peer, the harness requires a
successful `a2a_send` receipt in the active session journal for that task ID
and the same configured peer. A resumed session can use its earlier receipts
only when they record the original task context. Each returned snapshot must
match that context as well as the task ID. An old receipt without a context
binding remains visible in offline inspection but cannot authorize a model
read; an unexpected context reports a read error, with no new send.
The harness denies reads if it cannot validate the complete journal within
its evidence limits. Keep the harness home outside the agent workspace.
If the coordinator grants `run_command` or command jobs, it must set
`[commands]` `sandbox = "landlock"` and keep all command writable roots
disjoint from the harness home. Resume only from journals protected from
untrusted writes. If other agents need unconfined commands, isolate them
at the OS level; separate home paths alone do not provide isolation.
Run only trusted MCP servers.

`a2a_wait` polls for 1–60 seconds and returns the last valid snapshot if the
task remains non-terminal. Peer text remains untrusted evidence.

```sh
soulsteads-harness --config coordinator.toml --home STATE_DIR a2a receipts SESSION_ID
soulsteads-harness --config coordinator.toml --home STATE_DIR a2a get-task reviewer TASK_ID
```

`receipts` is offline. It returns a bounded set of correlated send receipts
and unknown attempts with journal provenance. It excludes briefs, peer text
and credentials. `get-task` makes one read through the configured alias and
checks the exact returned task ID. An explicit `--wait SECONDS` (1–60) reads
serially until a terminal state, the first error, or expiry. Expiry reports
the last observed state if available. Use evidence to verify completion.

### Reconcile a recorded independent peer send

After the coordinator stops, list the original send attempts and choose the
exact local attempt UUID. One reconciliation reads one current snapshot of
that same peer task; it never submits, restarts, or cancels anything.

```bash
soulsteads-harness --config agent.toml a2a receipts SESSION
soulsteads-harness --config agent.toml a2a reconcile SESSION ATTEMPT
```

Leave the original peer configured and keep both `a2a_send` and
`a2a_get_task` granted. The read must be allowed without overriding the
configured approval policy. The command checks the complete local journal's
approved send attempt and peer binding, and verifies both the returned task
ID and a hash of its original peer context. It neither needs nor prints the
peer's context ID. A changed or revoked route, missing send acknowledgement,
cancelled coordinator, or historical receipt without a context binding is
reported as non-success. A live coordinator still holds its session lock;
stop it before attempting recovery.

Exit 0 means only that the peer reports Completed; other reported task states
are returned as JSON with exit 6. Peer text remains untrusted. The result is
operator evidence: it does not update the journal, transfer authority, restart
a parent-owned child, automatically advance a goal, or retry a lost send.

### A2A server

The A2A v1 JSON-RPC server is off by default. It needs
`[a2a] enabled = true`, a loopback bind and an explicit `token_env`
holding a bearer of at least 32 visible ASCII characters. Run `a2a serve`
with that config. The Agent Card is public on the loopback listener.
Task requests require the bearer. This is a text-only subset with bounded
send, task read/list, subscription and cancellation. A task is one run in
a server-owned context. Lost working runs can be reported as failed after
restart. They do not resume automatically. TLS, public listening, push
notifications, extended cards and other protocol bindings are unsupported.

## Installable MCP plugins

A schema-1 plugin is a local TOML manifest for an already-running
Streamable HTTP MCP server. It contains data only:

```toml
schema = 1
name = "catalog"
url = "http://127.0.0.1:8765/mcp"
```

Install it and inspect the returned `sha256` before selecting it:

```sh
soulsteads-harness plugin install ./catalog.toml
soulsteads-harness plugin show <sha256>
```

The installer needs no agent config, starts no process, and makes no network
requests. It copies the manifest into `mcp-plugins/` beneath the Harness data
home. Use the same `--home` (or `SOULSTEADS_HARNESS_HOME`) for installation and
every run that selects the plugin. Reinstalling identical bytes is idempotent.

Add a pin and only the tool approvals you want to the agent config:

```toml
[[plugins]]
sha256 = "<sha256 returned by install>"
[plugins.tools]
lookup = "ask"
```

A configured pin opts in to connecting to that server. Tools not listed in
`[plugins.tools]` remain denied; install itself grants nothing. Names must not
collide with other selected plugins or inline MCP servers. The Harness verifies
the stored bytes on config load. To deactivate a plugin, remove the pin and
start a new Harness process. To update it, install the new manifest and change
the pin explicitly. The pin verifies the manifest, not the server's code or
responses; only select servers you trust.

This preview supports HTTPS and plaintext loopback endpoints. It does not
install executables, fetch remote packages, accept URL credentials, queries or
fragments, or load Forge plugins. For stdio servers, authentication headers or
custom CA files, use an operator-managed `[[mcp_servers]]` entry instead.

## Agent Skills

Set `[skills] roots` to explicit local directories. Each valid package
contains a `SKILL.md` with supported frontmatter and a matching ASCII name.
Hermes-style files use the same discovery and explicit skill-loading workflow.
The harness accepts `metadata.hermes` and the top-level Hermes annotations
`version`, `author`, `platforms`, `tags`, `related_skills`, and `requires_toolsets`.
These annotations are inert: they neither grant tools nor enforce Hermes-specific
availability or platform rules. For libraries organized into categories, configure
the category directories as skill roots.
The harness offers a bounded catalog and read-only activation and resource
tools. In chat, `/skill NAME TASK` activates an eligible skill for one turn.
Use `[skills] approval = "deny"` to disable skills or `"ask"` to require
approval. Invalid or changed packages cannot be used silently. Roots must be
outside the writable workspace. Skill content is untrusted context.
`allowed-tools` carries metadata and neither grants tools nor bypasses
approval. Bundled scripts are never executed by skill activation.

These supported paths are narrower than full protocol conformance. Check the
source tests for specific compatibility and limits.
