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

### Experimental inline file upload (operator-only)

This narrow opt-in follows the frozen experimental draft
`io.modelcontextprotocol/files` at commit
`8a859b8f268926fe4beb84d78565e7cc6f9fa617`; it is not a stable MCP File
Transfer implementation. It is available only on an operator-configured **stdio**
`[[mcp_servers]]` entry with an explicit table such as:

```toml
[mcp_servers.inline_files]
enabled = true
max_inline_bytes = 65536

[mcp_servers.tools]
receiver = "ask" # exact remote tool name; no default-approval fallback
```

The selected tool must publish one closed, required top-level `x-mcp-file`
object field. The operator invokes `mcp-upload --origin ORIGIN --tool TOOL
--argument FIELD --mime-type TYPE` and provides the file bytes on stdin. The
CLI resolves that exact effective operator origin and its explicitly named
non-denied tool before consuming stdin; it never starts other configured MCP
peers for an upload. It accepts neither paths nor filenames, URLs,
destinations, stored handles, or additional attachments. SIGINT and SIGTERM
are registered before stdin polling and peer startup. The bounded stdin read
uses a finite 30-second deadline; cancellation during a partial/open pipe exits
without starting a peer. It negotiates only modern MCP 2026-07-28 and the
initial extension revision, requires the peer's positive `maxInlineBytes`,
and takes the minimum of that cap, `max_inline_bytes`, the schema `maxSize`,
and the 1 MiB local absolute cap.

This route implements a deliberately small, fail-closed schema subset, **not**
general JSON Schema conformance. The input must be one closed root object with
one required selected file argument. That argument must be a closed direct
`x-mcp-file` object whose properties are only `id`, optional `name`,
`mimeType`, `size`, `digest`, and `data`; generated draft file-locator metadata
such as `name` remains omitted. `id`, `mimeType`, and `size` are required.
`digest`, when required, is a closed `{algorithm, value}` object with both
string members. `data` is a string and is omitted for an empty file. Leaf
schemas accept only their exact `string`/`integer` type plus `const` and
nonempty `enum`, which are evaluated against the final generated arguments.
The route accepts inert annotations (`title`, `description`, `examples`,
`default`, `$comment`, `deprecated`, `readOnly`, and `writeOnly`) without
injecting defaults. It rejects all other assertion, dialect/vocabulary,
reference, composition, or extension keywords, unknown descriptor members,
non-closed objects, malformed or extra required members, and any incompatible
actual generated value. The direct `x-mcp-file` descriptor accepts only a non-negative integer
`maxSize` and a nonempty `accept` array of exact valid MIME types (not filename
extensions), because this CLI accepts no filename. MIME acceptance and size are
likewise checked before that call; a required SHA-256 digest uses unpadded
base64url.

The route is not registered as a model tool and is unavailable through ACP,
sessions, journals, plugins, or ordinary MCP calls. `ask` still requires
`--ask-tty` or explicit `--approve-ask`; otherwise it is denied. A success is
only an explicit modern `complete` result with `isError: false`, yielding the
stable non-content receipt (origin, tool, argument, byte count). It is a peer
call acknowledgement, not storage or effect verification. After dispatch,
timeout, cancellation, transport/JSON-RPC or deserialize failure, missing or
invalid acknowledgement, `isError`, an intermediate continuation/task result,
or any out-of-band request (including reserved `_meta`
`io.modelcontextprotocol/files` download metadata) all return sanitized
`mcp_inline_upload_unknown`.
The client performs no retry, polling, follow-up transfer, or target handling,
and returns no peer content, bytes, digest, filename, URL, or credential.

### Skills-over-MCP (read-only inspection + explicit entry activation)

A server's Skills extension is ignored unless its own `[[mcp_servers]]` entry
sets `skills = true`; omission is the legacy tool-only behavior. After the
negotiated server capabilities declare `io.modelcontextprotocol/skills`, the
client pages `skills/list`, holds each complete static manifest under the
configured server name, and keeps remote origins separate from local skills
and from every other server. Dynamic manifests are rejected. The catalog is available through the read-only `mcp-skills` CLI subcommands
(`list`, `inspect`, and `read`). For `inspect` or `read`, supply the configured
server name and the exact `SKILL.md` URI. If the opted-in server did not
enumerate it, the client requests its manifest with `skills/get` on that same
connection. `mcp-skills read` remains an operator-only inspection and may name
one declared supporting resource URI. No remote bytes are fetched during
catalog discovery. Each lazy read requires the exact held URI, size, SHA-256
digest and (for SKILL.md) strict frontmatter equality before it is printed;
reads use `limits.mcp_call_timeout_secs` and can be cancelled. The MCP
transport bounds inbound data before JSON decoding; files are never executed.

For one **fresh CLI run** only, an operator can explicitly select a verified
entry point with both `run --remote-skill-origin SERVER --remote-skill-uri URI
TASK`. The pair cannot be combined with `--session`, acknowledgement/change
flags, or images; it does not enable chat, ACP, local skill discovery, or any
future/resumed turn. The Harness lazily reads only that entry point through the
same opted-in origin, verifies its digest and recognized strict frontmatter,
and frames its body as untrusted model context. The provider receives that
framed remote content and may retain or repeat it. The remote body is never
written to the local session journal, file system, or durable grants; its
origin/URI selection is not a general authorization grant. Supporting resource
files remain unavailable to run activation and are not read, materialized, or
executed. If an in-run semantic compaction is accepted, its `CompactionUsed`
record contains selected underlying session history, not the ephemeral remote
entry. A provider response can still indirectly echo remote content and remains
ordinary response history; the Harness cannot suppress that provider behavior.

### Tasks (foreground, non-interactive)

Tasks are off by default. Set `tasks = true` only on a trusted operator-managed
`[[mcp_servers]]` entry. The Harness advertises the SEP-2663 extension only for
that entry's initial modern negotiation; it never injects Tasks on the
2025-11-25 resolver fallback and requires the negotiated server declaration
before polling. On Streamable HTTP, the existing transport starts each
foreground `tools/call`, `tasks/get`, and best-effort `tasks/cancel` at the
configured endpoint with the configured authorization and modern request
metadata. `tasks/get` and `tasks/cancel` route through `Mcp-Name: <taskId>`.

For one already-authorized `tools/call`, a task handle is kept only in memory
and foreground-polled on the same peer until a terminal result or the existing
call/parent deadline. The opaque task ID, status messages, and task errors are
never exposed or journaled. Each poll must echo the original task ID before its
interval, state, or terminal result is accepted. Completed results must decode
as the original `tools/call` result before ordinary tool-result mapping. Failed
or cancelled tasks are ordinary tool failures; `input_required` never receives
invented user/model input, requests best-effort `tasks/cancel`, and remains an
unknown-effect attempt because an acknowledgement is intent, not proof the
remote work stopped. A parent cancellation/deadline can drop the polling future
at the Engine guard, so it makes no remote-cancellation claim. There is no task
persistence, detach, restart/recovery handle, or automatic replay.

- A stdio server is a subprocess with your OS privileges. Its environment
  consists of configured entries and named pass-through variables.
- HTTP permits HTTPS or plaintext loopback. Set `header_value_env` to name
  the variable holding a static header value. The default client follows only
  same-origin HTTP 307/308 redirects. Setting `ca_file` replaces system trust
  roots for that server and disables redirects. Both clients can honor proxy
  environment variables. Legacy HTTP+SSE is unsupported.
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

A coordinator may also be granted `a2a_get_task` or `a2a_wait`. Those are
separate read-only tools. Before contacting a peer, the harness requires a
successful `a2a_send` receipt in the active session journal for that task ID
and the same configured peer. A resumed session can use its earlier receipts.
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

A blocking `SendMessage` (with `returnImmediately: false` or omitted) waits
for the result up to `[a2a].request_timeout_secs`. If the wait expires
after admission and the task is still running, the server returns a JSON-RPC
server error (`-32000`, `BLOCKING_WAIT_TIMEOUT`) instead of a successful
working-task result. Use `error.data[0].metadata.taskId` with authenticated
`GetTask` to follow the same task; `contextId` is also included. Do not
resubmit the message. The task continues under its existing run deadline.
For an immediate successful admission receipt, set `returnImmediately: true`.

The A2A v1 JSON-RPC server is off by default. It needs
`[a2a] enabled = true`, a loopback bind and an explicit `token_env`
holding a bearer of at least 32 visible ASCII characters. Run `a2a serve`
with that config. The Agent Card is public on the loopback listener.
Task requests require the bearer. This is a text-only subset with bounded
send, task read/list, subscription and cancellation. A task is one run in
a server-owned context. Lost working runs can be reported as failed after
restart. They do not resume automatically. TLS, public listening, push
notifications, extended cards and other protocol bindings are unsupported.

#### Workboard-backed delivery

Run a dedicated listener for tasks that must leave submission evidence on
Workboard. In its config, name the existing trusted Workboard MCP server:

```toml
[a2a.workboard]
server = "board"
project = "DEMO"
require_approval = false
```

The named server must already allow `workboard_execute` without approval.
If the Harness rejects the Workboard command schema at discovery, set
`mcp_max_schema_bytes = 65536` in the listener's `[limits]`. Workboard
publishes all commands in one schema, which can exceed the default limit.
The verifier issues only `issue_get`; it cannot claim, submit, approve, or
transition an issue. This setting does not grant the agent any new tools.

For `a2a_send`, pass `workboard: {"issueKey":"DEMO-1","afterRevision":4}`
separately from the brief. Direct A2A callers put the object in
`message.metadata.soulsteads.workboard`. Put the issue and the requested work
in the brief as well; metadata is not model input. A Workboard listener
requires the binding on every send, and a listener without this setting
rejects an explicit binding. The initial read requires the exact current
revision before the agent runs.

Before recording successful completion, the Harness reads the same issue
again. It requires a newer submission from the assignee with evidence
references. If `require_approval` is true, the board must also have an
independent approval for that exact submission. A rejected review is not
accepted even when approval is optional. This is a point-in-time board check,
not proof that this run authored the submission and not verification of
external artifacts or later changes to the issue. If the check fails, the
Harness reports failure without a result artifact.
The journal and A2A task preserve the terminal outcome; reads do not retry
the work or re-evaluate later board changes. Coordinator receipts expose the
peer's claim as `peer_workboard_delivery_verified`, not as an independent
verification by the coordinator. Keep approval off for standalone worker
runs that must return before a reviewer starts.

When A2A renders task history or a result artifact, it redacts exact
Workboard lease values from that context's recorded tool exchanges. The
private journal and model tool context still retain those values so the
worker can use its lease. This is not a general secret scanner.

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

### A2A task list pagination

`ListTasks` orders tasks by latest status timestamp, newest first. With equal
timestamps, newest admissions come first. `statusTimestampAfter` is inclusive
and accepts a ProtoJSON timestamp string, including numeric UTC offsets.
Omitting it or sending null leaves the filter off; wrong types are rejected.

Pass the returned `nextPageToken` unchanged with the same filters. It resumes
strictly after the last task's returned timestamp and admission order, even if
that task has been evicted. This is a live list, not a snapshot: new or updated
tasks that now sort ahead of that boundary are visible on a fresh walk, and
tasks that have been evicted or no longer match are absent. `totalSize` is the
current count before applying the cursor. A server restart or changed filters
invalidate the token; restart the list without `pageToken`.
