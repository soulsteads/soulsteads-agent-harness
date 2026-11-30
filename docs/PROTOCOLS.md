# Protocols and integrations

## Model providers

Chat Completions is the default. Set the provider base URL and model explicitly.
Streaming is opt-in and uses the Chat Completions SSE format. For inline PNG,
JPEG, GIF or WebP attachments, declare `provider.vision = true` and use
`run --image` or ACP inline image blocks. The harness validates the bytes and
attachment limits before dispatch. It does not fetch image URLs.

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
response contains a task ID, a peer-reported state and optional bounded
untrusted text. With `return_immediately = true` the coordinator can return
while the peer is still working. A lost or unusable receipt means uncertainty.
The harness never resends automatically.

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
Task readback is operator-invoked. Automatic coordinator readback remains
unavailable pending an isolated receipt-authority design.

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
