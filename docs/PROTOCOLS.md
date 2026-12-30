# Protocols and integrations

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

Harness has several ways to receive a task or request a capability. Choose
one that matches your host rather than wiring every protocol at once.

| Boundary | When to use it |
| --- | --- |
| [Model providers](#model-providers) | Send work to your configured Chat Completions or supported Responses endpoint. |
| [ACP editor agent](#acp-editor-agent) | Run Harness from an editor or another ACP host. |
| [MCP client](#mcp-client) | Grant selected tools from a configured, trusted MCP server. |
| [Independent A2A peers](#independent-a2a-peers) | Ask a separately configured peer for a bounded task and reconcile its recorded receipt. |
| [Installable MCP plugins](#installable-mcp-plugins) / [Agent Skills](#agent-skills) | Set up explicitly chosen capabilities or instructions. |

A protocol connection does not grant unrestricted authority. Model, tool and
workspace policy still belongs to the selected agent; optional and preview
features have their own limits below. For terminal setup, start with the
[first-run guide](START-HERE.md).

## Model providers

An ordinary turn needs a nonblank answer or a tool call. If the model stops
with neither, Harness records reported usage and fails the turn with
`malformed_response`. The CLI exits with code 3 and ACP returns a prompt
error. Harness skips the completion checker and does not retry. Inspect any
earlier tool effects with `show SESSION_ID` before submitting a new prompt.
An empty reply at the generation limit still reports `max_tokens`. Goals
pause on inconclusive replies.

### Chat Completions (default)

Chat Completions is the default. Set the provider base URL and model explicitly.
Supply an HTTP or HTTPS base URL such as `https://models.example.org/v1`.
The client appends `/chat/completions` to that path. It refuses embedded
credentials, query parameters and fragments before sending a request.
Use `api_key_env` to name the environment variable holding the credential.
When `api_key_env` is configured, the endpoint must use HTTPS or HTTP on exact
`localhost` or a literal loopback IP. Credentialed loopback requests bypass
ambient HTTP proxies. An unauthenticated HTTP endpoint remains available for
local and private-network model servers, including Tailnet deployments; those
connections do not provide transport confidentiality by themselves. Existing
credentialed non-loopback HTTP deployments must use HTTPS or a secure local
relay. Offline provider identity and destination preview apply the same rule
for configured keys without reading the credential value or contacting the
server. A credential-free offline budget preview can still display a hidden
destination for an invalid URL. It does not validate connectivity.
Streaming is opt-in and uses the Chat Completions SSE format. For inline PNG,
JPEG, GIF or WebP attachments, declare `provider.vision = true` and use
`run --image` or ACP inline image blocks. The harness validates the bytes and
attachment limits before dispatch. It does not fetch image URLs.

Chat Completions waits for a validated SSE terminal outcome before displaying
text. When the provider reports a refusal or a content filter, the run fails
without publishing its answer or dispatching its tool calls. This also
applies to before-stop checks; reported usage is still counted. If the
provider stops at the output limit while returning tool calls, Harness
discards the unfinished result and records `max_tokens`. Reported usage
is retained.

### Responses API (opt in)

Opt in to the Responses adapter with `provider.kind = "openai-responses"` and
an `api_key_env` reference. Configure an HTTPS base URL or literal HTTP
loopback for a local test peer. The adapter sends local history and
`store:false` on each request. Provider retention and billing are separate.
It supports a completed plain message, one ordinary function call, or the
message immediately followed by that call. Tools still need normal grants
and approvals. For [typed reasoning effort](reasoning-effort.md#responses),
enable the bounded encrypted continuation path on a compatible model.
Hosted tools, other mixed outputs, `temperature`, `extra_body` and Codex OAuth
are outside this path.

A validated standalone JSON refusal produces `response_refusal` without
returning refusal text. With `provider.stream = true`, working turns use
bounded SSE assembly. The adapter releases results only after a validated
`response.completed` and clean EOF. When a validated JSON response or
`response.incomplete` event reports `max_output_tokens`, Harness records
`max_tokens` and reported usage without publishing partial text or executing
calls. Other incomplete or failed streams and unsupported outputs are refused. SSE does not expose incremental text or
calls and reports refusal content as unsupported. Checker and compaction
requests use JSON. The Responses adapter uses the declared credential and
does not follow redirects or retry with another provider.

### Anthropic Messages (opt in)

Set `provider.kind = "anthropic-messages"`, a Messages API base URL such as
`https://api.anthropic.com/v1`, a model, and `provider.api_key_env` naming an
exported credential. HTTPS and literal loopback HTTP are supported; redirects,
proxies and automatic retries are disabled. The adapter sends `x-api-key` and
`anthropic-version: 2023-06-01`, and never falls back to a different provider.
The terminal wizard accepts `/config kind anthropic-messages`.

The supported subset is text, ordinary tool calls and matching tool results;
normal grants and approvals still apply. Images, reasoning, arbitrary extra
body fields and encrypted Responses replay are unsupported. A configured
`max_tokens` and request output cap are both honored; the default is 4096.
Usage includes reported input, cache and output counts when available.
Provider error bodies and credentials are withheld from errors. Refusals and
output limits never release partial text or tool calls.

With `provider.stream = true`, working turns use bounded Messages SSE. Text
and tool calls are held until a valid `message_stop` and clean end of stream;
there are no incremental callbacks. Checker and compaction requests use JSON.
Incomplete, unsupported or malformed events fail closed, and interrupted
streams are not retried. Loopback tests use synthetic fixtures, not paid
inference.

### Gemini generateContent (opt in)

Set `provider.kind = "gemini-generate-content"`, a base URL such as
`https://generativelanguage.googleapis.com/v1beta`, a simple model ID such as
`gemini-2.5-flash`, and `provider.api_key_env` naming an exported credential.
The adapter appends the model and method, sends the key in `x-goog-api-key`,
and accepts only HTTPS or literal loopback HTTP. It disables redirects,
proxies and automatic retries. The terminal wizard accepts
`/config kind gemini-generate-content`.

Text, ordinary function calls and matching function responses are supported;
multiple simultaneous calls with the same function name are rejected because
the wire format does not reliably identify their results. Tools still require
normal grants and approvals. The adapter uses JSON Schema
function declarations, rejects images, reasoning and arbitrary provider body
fields, and refuses thought content or thought signatures: the current
history cannot preserve signatures for continuation. Signature-dependent
models are therefore unsupported. Output limits and safety refusals do not
release partial answers or tool calls. Reported usage is retained and provider
error bodies and credentials are withheld.

With `provider.stream = true`, working turns use bounded SSE with the nonsecret
`alt=sse` query. Results are held until a terminal candidate and clean EOF;
there are no incremental callbacks. Unsupported or malformed stream events
fail closed, and interrupted streams are not retried. Checker and compaction
requests use JSON. Loopback tests use synthetic fixtures, not paid inference.

### Limits for long provider requests

Use `limits.deadline_secs` for the full run, including tool rounds. The
optional `provider.read_timeout_secs` bounds the idle wait for provider
headers or the next body chunk for all protocol adapters. Each incoming
chunk renews the idle timer, and the run deadline still applies. Leave
the provider setting unset if the server needs long silent intervals
during generation.

An idle timeout reports `provider_idle_timeout` without retrying the
request. The provider may have accepted it before the timeout. The
HTTP clients do not automatically retry model POSTs. Inspect the
session before submitting more work.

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
The default transport is ACP v1 stdio. Standard output carries protocol frames.
[A Neovim example](EDITORS.md) shows the adapter configuration. The Harness
also offers a listener for [WebSocket](#acp-over-websocket) and
[Streamable HTTP](#acp-over-streamable-http).

### Choose an editor mode or reasoning effort

The session mode selector offers **Build** and **Plan**. Build uses the
operator's normal tool grants and approval rules. Plan limits the turn to
granted `read_file`, `list_dir`, `search_files`, `read_batch`, and a
[negotiated `ask_operator` tool](#answer-a-numbered-operator-question).
Existing approvals still apply. The engine rejects attempted writes,
commands, skill calls, and other tools outside those grants.
Profiles with MCP, a goal, delegation, or an enabled `before_stop` hook
keep their configured workflow and omit the mode selector.

Choose `mode` with `session/set_config_option`, or use
`session/set_mode` with `modeId: "plan"` or `"build"`. Both apply to the
same conversation between turns. A mode or model choice stays selected
for that attachment and a fork made from it. Closing and reopening a
session starts with Build and the configured model. Operator grants and
the journal's identity stay tied to the profile.

When the selected model has a [declared reasoning policy](reasoning-effort.md),
the `effort` selector offers **Profile default** and the profile's declared
levels. Selecting a level uses it for each working model request in
subsequent turns. Profile default restores the configured fixed or adaptive
behavior. Selecting a different model clears the override. An alternate
model receives no typed reasoning setting from the first model's profile.

### Start every trusted editor attachment in Plan

For a stricter read-only starting policy, set `[acp] planning_mode = true`
for a **trusted local stdio editor** and start a new session. This option is
off by default; ordinary mode selection described above is unchanged. The
first ACP v1 initialize must include `"clientCapabilities": {"session": {"configOptions": {}}}`.
Unsupported connections cannot attach. See [Neovim setup](EDITORS.md#plan-before-editing).

- New, loaded, resumed and forked attachments always begin in **Plan**.
  Only already granted `read_file`, `list_dir` and `search_files` with their
  configured approvals are offered or executable. Plan hides the local skill
  catalog, clears the one-prompt picker and refuses slash commands. Operator
  instructions, prior history and attachments remain available to the model;
  provider requests and private journal storage continue normally.
- **Build** restores the existing configured tools and approval rules for this
  attachment only. Select it explicitly with the fresh value in the current
  `mode` config options, via `session/set_config_option` or `session/set_mode`.
  The selector has no category so a saved editor default cannot select Build.
  Model or reasoning changes and cancellation preserve the current mode.
  Use a read-only profile if even the trusted editor must never authorize edits.
- Protected planning profiles refuse MCP servers, plugins, goals, enabled
  delegation and enabled `before_stop` checks. Keep the original profile on
  reconnect: it pins the planning requirement, configured approval rules and
  relevant editor permissions alongside the original tool grants. Changed
  profile inputs require restoring the original profile or starting a new
  session after review. Ordinary CLI resume also refuses that protected session;
  the existing explicit operator recovery that replaces recorded grants is a
  separate permission-changing operation. This is a workspace/tool restriction,
  not a replacement for ordinary session metadata or lifecycle controls.

### Choose a local skill for one prompt

The [editor picker](EDITORS.md#choose-a-skill-for-one-prompt) is off by
default. Enable `[acp] local_skill_picker = true` only for a trusted local
stdio client. This gives the client the operator's ability to choose a
manual skill. It may see eligible names hidden from model discovery.

- The first ACP v1 `initialize` must include
  `"clientCapabilities": {"session": {"configOptions": {}}}`.
  Harness uses this field as an explicit signal for this optional picker.
  Model selection works independently.
- The picker requires effective `allow` for `skill_activate` and at least
  one admitted, user-invocable local package. It lists up to 512 such
  names in discovery order. It is unavailable for goal configurations,
  remote ACP connections and custom SDK transports.
- Use `session/set_config_option` with the session ID, `configId`
  `local-skill-once` and an opaque `value` from the advertised select.
  Send `none` or an empty string to clear it. A rejected skill ID clears a
  pending choice. A running turn rejects changes. Switching models
  preserves the choice. Entering Plan clears it and hides the picker.
  Sending slash text never selects a skill.
- The next `session/prompt` must contain one nonempty text block. Attachments,
  multiple blocks, `/retry`, `/usage` and `/compact` are refused. On receiving a decoded prompt
  for an idle session, Harness consumes the choice and sends a
  `config_option_update` reset before validation and inference. A failed or
  cancelled turn consumes it too. Use `session/cancel` to disarm an idle
  session. Frames rejected before dispatch cannot change the selection.
- The choice and its IDs belong to the current attachment. Forked, loaded
  and resumed sessions start clear with new IDs. A changed skill catalog
  or grant prevents the selected turn from reaching the provider. Restore
  the original files or review the change and start a new session.
  [Skill content](NATIVE-SKILLS.md) is untrusted. The model can still repeat
  it in a saved reply or request an eligible tool through normal policy.

### Send selected text from an editor

Harness advertises `promptCapabilities.embeddedContext`. For a selection
or unsaved buffer, send an ACP `resource` block with a nonempty URI and
inline UTF-8 text. For example, this array can be the `prompt` field of
`session/prompt`.

```json
[
  { "type": "text", "text": "What would this function return?" },
  {
    "type": "resource",
    "resource": {
      "uri": "untitled:example.rs",
      "mimeType": "text/plain",
      "text": "fn answer() -> i32 { 6 * 7 }"
    }
  }
]
```

The editor supplies the actual text. Harness does not open the file, fetch
the URI or include the URI in the excerpt. It sends the selected text to
the model as untrusted user content and records it in the private session
journal. Loading the session replays the excerpt as ordinary text. Only
select content you want to share with the configured model and retain
in that conversation.

All inline selections together can use 64 KiB of UTF-8 text including
their labels and separators. The entire joined prompt must fit in 1 MiB.
Configured model context limits still apply. Binary resources, ambiguous
text and blob combinations, and selections addressed only to the user
are refused. A `resource_link` remains a name and URI reference. It does
not attach contents. Images have [separate requirements](#chat-completions-default).

### Session operations

| Request | What it does |
| --- | --- |
| `session/new` and `session/prompt` | Use the configured workspace and grants. Each connection has a session slot limit, and each session admits one active prompt. Tool progress and approvals use ACP updates and requests. |
| `session/list` | Read-only inventory in session ID order, 50 entries per page. Continue with `nextCursor` in the same agent, canonical home and canonical cwd filter. Unreadable, corrupt, torn or live-writer journals are omitted. Inventory neither repairs state nor claims that a session will load. |
| `session/load` | Attach and replay historical updates. |
| `session/resume` | Attach with the same admission and slots, without historical updates. |
| `session/fork` (unstable) | Attach a new child session with the source's admitted history and exact workspace, model identity and grants. Forks require a clean source and a free slot. On remote ACP the source must already belong to that connection. |
| `session/set_config_option` and `session/set_mode` | Change advertised editor controls between turns. Plan narrows the tools available in the current turn. |
| `session/set_title` (unstable) | Save a plain single-line title of up to 240 bytes for an attached idle session. The title appears in `session/list` and the terminal session picker. |
| `session/close` | Cancel and settle an active turn on this connection, then detach and release its slot. The saved journal remains available for an explicit load or resume. |
| `session/delete` (unstable) | Archive an attached idle session and release its slot. Removes it from `session/list` while retaining its journal, title and recovery history. Available on local stdio without a goal profile. |
| `session/cancel` | Cancel the local wait and owned turn cleanup. This does not promise remote cancellation or rollback of an already started effect. |

After loading or resuming, the next prompt uses the same journal context and
normal identity and unknown-effect checks. Resolve interrupted effects
through the CLI.

New ACP sessions retain their canonical project directory even when the
model has no workspace tools. That directory identifies the conversation
for listing, titles, reconnects and forks. It gives the model no additional
access. Reopen the session in the same directory. Older journals without
a recorded directory stay out of the ACP inventory.

Forking copies eligible conversation context. It sends no model request,
runs no tool, and preserves the source journal. Forks start with their own
title. Clients can call `session/load` on the child to display inherited
history. Title edits update a private metadata file beside the existing
journal, so older journal readers can still open the conversation.

### Restore an archived editor session

Check `agentCapabilities.sessionCapabilities.delete` before offering removal.
Call `session/delete` on the attachment before closing it. A closed session
must first be attached again. A busy, locked or unresolved session stays in
place. Remote ACP, custom transports and configured goals omit this capability.
Archiving preserves the files and permits explicit load or resume by ID under
the original admission rules. It does not erase stored data.

To return a conversation to the active list, use the same agent, data home
and absolute project directory. A profile without a workspace or context
project can use the editor's directory for metadata management. That selection
grants no file access.

```sh
soulsteads-harness --config FILE --home STATE sessions list --archived --workspace /path/to/project
soulsteads-harness --config FILE --home STATE sessions restore SESSION_ID --workspace /path/to/project
```

For a profile scoped only by its configured context project, omit
`--workspace` and select the profile for the original project.

### Client-supplied MCP (trusted stdio clients only)

Client-supplied `mcpServers` are denied by default on stdio. With
`[acp] client_mcp_servers = "allow"`, only absolute stdio commands are
admitted, up to eight. Every supplied server can run with your OS privileges,
and each of its tools requires approval. Its configuration is pinned when
the session is loaded or resumed. Only enable this for trusted clients
and servers.

### ACP over WebSocket

A native client opens an HTTP/1.1 WebSocket upgrade at `/acp` and sends a
single `Authorization: Bearer TOKEN` header. Use `ws://` for an explicit
loopback bind or `wss://` with the listener certificate and standard client
hostname verification. The upgrade returns `101` and a unique
`Acp-Connection-Id` for diagnostics. Any `Origin` header or query string
causes refusal. The bearer is the authority for this listener and its
session home. A connection ID and a session ID are routing identifiers.

Start each socket with the usual ACP v1 `initialize` request. Send one
UTF-8 JSON-RPC object per WebSocket text message. WebSocket fragmentation
is supported within the 4 MiB message limit. Binary messages are ignored.
A JSON array receives one `-32600` error with a null ID. For WebSocket
requests and callback responses, IDs may be strings of up to 256 UTF-8
bytes or signed 64-bit integers. A request ID must be unique for the life of
the socket. Explicit `null` IDs, values outside this profile and invalid
message envelopes are refused before dispatch. Omit the ID for notifications.
The client handles ordinary ACP updates,
server-initiated permission requests and prompt responses on that same
socket. The server uses WebSocket ping/pong and closes stalled peers. The
listener caps concurrent connections, outstanding requests and queued output.

#### Reconnect to an existing session

Send the exact canonical directory configured in `grants.workspace` as
`cwd` in session requests. An omitted `session/list` filter still uses that
directory. Send an empty `mcpServers` list. One live connection can attach a
given session at a time across both remote transports. On disconnect, Harness cancels the owned turn and
drains local cleanup before releasing the attachment. Reconnect, initialize
again and explicitly send `session/load` to see journal updates, or
`session/resume` to attach without history. Start a fresh prompt only as a
deliberate action. A disconnected client's pending callbacks, requests and
updates have no delivery replay. Check the journal and any external effects
before deciding whether to continue. An interrupted Workboard goal can only
continue through explicit `/retry`. An accepted `session/cancel` or
permission cancellation stays in force after reconnect. See
[listener setup](OPERATIONS.md#serve-acp-over-websocket).

### ACP over Streamable HTTP

Both remote transports follow the ACP v1
[remote transport proposal](https://agentclientprotocol.com/rfds/streamable-http-websocket-transport),
which is still a draft. The [published transport spec](https://agentclientprotocol.com/protocol/v1/transports)
defines stdio. Use a native client capable of sending the bearer header.
Stdio-only editors can keep using `acp` without `--listen`.

Use the [same listener](OPERATIONS.md#serve-acp-over-websocket) and path
`/acp`. Negotiate HTTP/2 via TLS ALPN, or use HTTP/2 prior knowledge on
plaintext loopback. HTTP/1.1 is reserved for WebSocket upgrades. Send one
`Authorization: Bearer TOKEN` header on **every** request. Omit Origin and
query strings. The WebSocket message size, ID and workspace rules apply.

1. POST one JSON-RPC object with `Content-Type: application/json` and no
   routing headers. For example, send
   `{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}`.
   The inline HTTP 200 response includes `result.connectionId`. Copy its
   `Acp-Connection-Id` response header onto every following request.
2. Within ten seconds open a GET with `Accept: text/event-stream` and keep
   it open. POST `session/new` with the canonical workspace and empty
   `mcpServers`. Accepted POSTs after initialization return HTTP 202. Read
   the JSON-RPC response from the connection event stream.
3. Open another GET with both headers and `Acp-Session-Id` set to the
   returned session ID. Include that session header on all related POSTs,
   including `session/prompt`, `session/cancel` and permission replies.
   Each SSE data event contains one JSON-RPC object. Read updates, permission
   requests and prompt results on this session stream. Keep reading the
   connection stream too. When a turn is cancelled, the SDK can withdraw
   a pending permission there with `$/cancel_request` and its request ID.
4. To reload history, open the session stream for the saved ID **before**
   posting `session/load` with that ID in both the header and parameters.
   Replay arrives on the session stream and the final response arrives on
   the connection stream.
5. `session/close` ends one session stream after its reply. DELETE with
   the connection header alone returns 202 and ends the whole connection.
   Dropping a live stream also cancels the connection and its active turns.
   Follow the [reconnect procedure](#reconnect-to-an-existing-session)
   after an interruption. There is no SSE event replay by event ID.

### Inspect usage and compact a session

After `session/new`, `session/load`, `session/resume` or `session/fork`,
read the `available_commands_update` for the attached session ID. A client
should accept discovery notifications on either side of the RPC response.
Clear the previous catalog on a session change. Send an advertised command
in a single `session/prompt` text block with no arguments, attachments or
pending skill selection.

| Command | Expected behavior |
| --- | --- |
| `/usage` | Read a closed snapshot of this session's journal, up to 16 MiB. Return known input and output tokens, requests with missing or partial usage and any configured session limit. The total is a lower bound. No model, MCP or checker request runs. |
| `/compact` | Make at most one tool-free summarization request using the selected model. Preserve the original journal, original user requirements and a recent tail of at least four messages. The command is unavailable for durable goals and bounded delegation. |

Both commands share the active-turn lock. A successful command returns
one `agent_message_chunk` and `stopReason: "end_turn"`. The response
`_meta.soulsteads` names the command and sets `task_completed` to `false`.
Compaction reports the number of messages covered and retained. The
summary itself stays in the private journal. A cancellation after model
dispatch can still consume provider tokens. A short history, an uncertain
effect, a token limit or a summary that does not reduce context can
prevent a checkpoint. Check the error and session record before retrying.
See [context and usage](OPERATIONS.md#context-checkpoints-and-usage) for
the CLI equivalents and accounting limits.

### Retry a Workboard goal

Harness announces `retry` via `session/update` with
`sessionUpdate: "available_commands_update"` after a successful
`session/new`, `session/load` or `session/resume` when foreground Workboard
review is configured. The announcement describes what the backend supports.
Eligibility is checked at invocation time against the session journal and
the current Workboard state. Losing a remote connection while a goal waits for
review stops its local turn. When an exact receipt is already recorded and
effects are known, reconnect and use this command to reattach to the same
goal under its original deadline and cumulative allowance.

Through an authorized ACP connection, attach to the original Harness session
using its original workspace and grants. Then send a `session/prompt` with
exactly one text block containing `/retry`. The command runs under the ordinary
single-active-prompt and `session/cancel` rules. It sends no command text to the
model, and an unconfigured Harness returns an unsupported error. Prompt text
embedding the word or containing other blocks follows ordinary prompt handling.
Other ACP backends define their own commands. Clients should offer this
operator action only when connected to a Harness that announces it and should
preserve the original session ID. See [Retry a Workboard goal](OPERATIONS.md#retry-a-workboard-goal).

### Answer a numbered operator question

On a trusted local stdio connection, enable `[acp] operator_questions = true`
and add `ask_operator` to `grants.tools`. Keep the session workspace separate
from the profile and Harness home. The tool is available in ordinary Plan and
Build turns, including after resume with the same grants. Goal profiles,
remote ACP, and custom transports omit the tool.

The first ACP v1 `initialize` request must advertise
`clientCapabilities.elicitation.form = {}`. Harness acknowledges support in
`agentCapabilities._meta["soulsteads/operator-questions"] = {"version":1}`.
Clients without form support continue with their usual grants. The
operator question is omitted from the model's tools on those connections.

Harness sends the standard ACP `elicitation/create` request with
`mode: "form"`, the active `sessionId`, and the corresponding `toolCallId`.
Its `message` contains the single-line question. The `requestedSchema`
requires a single string property named `choice`. Its `oneOf` contains
numbered string constants and titles for the two to four available choices.
The question is at most 280 UTF-8 bytes. Each distinct single-line choice
is at most 96 UTF-8 bytes before its numbering prefix. A turn can present
up to four questions within its normal deadline and tool budget.

Return `{"action":"accept","content":{"choice":"2"}}` with the selected
number as a string. The reply supplies only the number to the model. `{"action":"decline"}`
returns no choice and lets the turn continue. `{"action":"cancel"}` cancels
the turn. Dismiss the form if Harness cancels its JSON-RPC request or the
turn ends. A reply belongs to the same outstanding request and cannot be
reused on a later prompt or connection. Never ask for credentials in a
question. The tool accepts only a numbered choice. Each operation that
requires approval still uses its own `session/request_permission`.

### Same-connection corrections

Set `[acp] steering = true` to let an ACP client steer its own active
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

### Foreground goal status

On the first ACP v1 `initialize`, a client can opt in by setting
`clientCapabilities._meta["soulsteads/goal-status"]` to `{"version":1}`.
Harness acknowledges under the same key in `agentCapabilities._meta`.
The capability applies to that connection. It is independent of steering.

While an attached prompt runs a durable goal, `_soulsteads/goal-status`
notifications report bounded verifier facts at goal decision points.
Each notification identifies the session, run and goal. Order them by
the increasing per-run `ordinal`. The durable goal revision, Workboard issue
revision and submission revision track separate changes. The configured
issue and worker are available before the first Workboard observation.
Only accepted observations carry an observation timestamp or submission.
Workboard approval and Harness verification of the approved files appear
as separate fields.

When the run settles, the same terminal view accompanies its response
under `result._meta["soulsteads/goal-status"]` or
`error.data["soulsteads/goal-status"]`. Clients can apply that terminal view
before retiring the turn and ignore a duplicate ordinal. The extension
has no lookup request. For local journal inspection, use
`soulsteads-harness goal-status SESSION`.

## MCP client

Use `[[mcp_servers]]` to attach an operator-configured stdio server or a
Streamable HTTP endpoint. The pinned client accepts MCP 2026-07-28 and
2025-11-25. It exposes bounded `tools/list` and `tools/call` results, with tool
names of the form `mcp__SERVER__TOOL`. Default approval is deny. Tool lists
and schemas are fixed for a connection. The harness has no MCP server,
OAuth, sampling, MCP elicitation, or prompt browsing surface.
On-demand loading checks the advertised definition before dispatch. In eager
mode, set `refresh_before_call = true` to enable this check. The startup
catalog and approval rules stay fixed for the connection. Definition checks
are best-effort because the MCP server can still change between a list and a
call. Use servers you trust to execute their advertised tools.

### On-demand tool schemas

Harness loads MCP tool schemas on demand by default, including for small
catalogs, installed plugins, and ACP client-supplied servers the operator has
allowed. It initially sends one selector, `mcp_discover`, for the deferred
catalog. With a single deferred server explicitly set to `defer_tools = true`,
the selector keeps the existing name `mcp_discover__SERVER`.
Built-in Harness tools are offered as usual. Set `defer_tools = false` on an
operator `[[mcp_servers]]` entry or `[[plugins]]` pin for a workflow that
needs that server's granted schemas on the first request. Search and selection
take extra model turns, which can cost more than eager loading for a small
catalog with short schemas. Explicit `defer_tools = true` also works.

The model can search tool names and descriptions with a short `query` and
optionally filter by configured `server`. Search returns up to eight exact,
qualified names and short untrusted description excerpts, with exact names
ranking above description matches. With no query it lists up to 24 names.
Use `next_offset` with the same filters to page through results. To load one
schema, call the selector again with just `tool` set to its exact qualified
name. The model can call that tool from the next request. Calls guessed before
exposure are refused. A run can load up to eight tool definitions totaling
32 KiB, and a new or resumed run starts with no selections.

The same tool approval and account rules apply. Selection and dispatch
recheck the advertised definition on the configured MCP connection. A removed,
changed, duplicate, or inaccessible definition prevents dispatch. Deferred
calls also validate their arguments locally against the selected input schema
before approval or execution. Reconnect after an intentional catalog change.

The Harness keeps MCP `tools/list` catalog admission separate from
verification. In `[limits]`, `mcp_max_tools_per_server` defaults to 64.
The Harness admits at most that many permitted definitions from the initial
pages through the page that first exceeds that advertised count. Raise the
admission limit for a trusted server when you need eligible tools beyond
those initial pages. A terminal catalog can advertise more than 64 entries
and still serve the default admitted subset.

On-demand loading and eager mode with `refresh_before_call = true` scan
through the terminal page to confirm uniqueness and the exact definition.
Later pages can disqualify a duplicate and never grant another tool.
`mcp_max_list_pages` in `[limits]` bounds each scan to 16 pages by default.
If startup fails after the server returns its first catalog page, the
affected guarded server's tools stay unavailable and other connected servers
can still serve tools. A failure on the first `tools/list` request aborts
startup before model inference.
Discovery and the CLI report the affected server and whether to check access,
fix pagination, or adjust the relevant scan limit before reconnecting.
Selection and dispatch also refuse if a server stops returning a complete
catalog. The provider continues to receive only the selector and selected
schemas for deferred tools.

### Experimental inline file upload (operator-only)

This narrow opt-in follows the frozen experimental draft
`io.modelcontextprotocol/files` at commit
`8a859b8f2689`; it is not a stable MCP File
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

Only the `mcp-upload` connection advertises the Files extension. Model and
ACP sessions and plugins cannot dispatch inline uploads. `ask` still requires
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
before polling. OAuth-qualified slots cannot enable Tasks. On Streamable HTTP,
the existing transport starts each
foreground `tools/call`, `tasks/get`, and best-effort `tasks/cancel` at the
configured endpoint with the configured authorization and modern request
metadata. `tasks/get` and `tasks/cancel` route through `Mcp-Name: <taskId>`.

For one already-authorized `tools/call`, a task handle is kept only in memory
and foreground-polled on the same peer until a terminal result or the existing
call/parent deadline. The opaque task ID, status messages, and task errors are
never exposed or journaled. Each poll must echo the original task ID before its
interval, state, or terminal result is accepted. Completed results must decode
as the original `tools/call` result before ordinary tool-result mapping. Failed
or cancelled tasks are ordinary tool failures. Unexpected response types after
dispatch on an opted-in connection keep the effect unknown. For `input_required`,
Harness sends no input, requests best-effort `tasks/cancel`, and retains the
unknown-effect attempt. Acknowledgement records only a request to stop the
remote work. A parent cancellation or deadline can drop the polling future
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
literal loopback `address` or [HTTPS URL](#a2a-over-https) and a bearer
`token_env` reference. A send needs
operator approval and carries one short text brief (up to 2048 UTF-8 bytes).
It does not inherit the coordinator's conversation or tools. A successful
response contains a task ID, a peer-reported state, a peer-context hash for
reconciliation and optional bounded untrusted text. With `return_immediately = true`,
the coordinator can return while the peer is still working. If a blocking send
receives a correlated `BLOCKING_WAIT_TIMEOUT` from a Harness peer, `a2a_send`
records a working receipt that `a2a_get_task` or `a2a_wait` can follow.
A lost or unusable receipt means uncertainty. The harness never resends
automatically.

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

To work in parallel while a peer reviews, see [Keep working during an independent review](parallel-review.md). The `a2a parallel-review` command resumes the original conversation when a usable report arrives and previews the two results together.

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
`[a2a] enabled = true`, a bind address and an explicit `token_env`
holding a bearer of at least 32 visible ASCII characters. Run `a2a serve`
with that config. The Agent Card is public to anyone who can reach the listener.
Task requests require the bearer. This is a text-only subset with bounded
send, task read/list, subscription and cancellation. A task is one run in
a server-owned context. Lost working runs can be reported as failed after
restart. They do not resume automatically. Push notifications, extended
cards and other protocol bindings are unsupported.

#### A2A over HTTPS

Plain HTTP stays on loopback. To receive tasks over a private network,
add this table to the receiving agent's config. Replace the example address,
hostname and certificate paths. Restrict network access to trusted peers.
Every token holder acts as the same operator.

```toml
[a2a]
enabled = true
bind = "192.0.2.10:8470"
public_host = "reviewer.example.org"
tls_cert = "tls/chain.pem"
tls_key = "tls/key.pem"
token_env = "REVIEWER_A2A_TOKEN"
```

The certificate must cover the advertised host. Set `public_host` for
a wildcard bind or to advertise a DNS name. Otherwise the bound IP is used.
Supply just the hostname or IP without a port. The listener checks Host
against that name and the bound port. Both PEM paths resolve relative to
the config file and must stay outside the workspace. The private key must
be owned by the listener account, mode 0400 or 0600, with one link.

Set the same high-entropy bearer in each process's named environment
variable. Start the receiver with `soulsteads-harness --config reviewer.toml a2a serve`.
The startup record links to `https://reviewer.example.org:8470/.well-known/agent-card.json`.
Check that its first supported interface has the following URL, then
configure the sending agent with its own grants and this peer entry.

```toml
[a2a_peers.reviewer]
url = "https://reviewer.example.org:8470/a2a"
token_env = "REVIEWER_A2A_TOKEN"
```

Choose exactly one of `address` and `url`. HTTPS verifies the server name
and certificate chain. To use a private CA, set `ca_pem` to a multiline
PEM certificate bundle in the peer table (up to 256 KiB). This replaces
the default roots for that peer. Keep the key on the receiver. Requests
bypass proxies and disable redirects and automatic retries. Changing the
URL or CA changes the peer identity used to check saved task receipts.

#### Workboard-backed delivery

Run a dedicated listener for tasks that must leave submission evidence on
Workboard. In its config, name the existing trusted Workboard MCP server:

```toml
[a2a.workboard]
server = "board"
project = "DEMO"
require_approval = false
```

Use a dedicated, trusted Workboard connection. The current combined command
schema is 35,930 bytes. It exceeds both the default 16 KiB schema limit and
the separate 32 KiB budget for on-demand tools. Set the schema limit in the
existing `[limits]` table and opt only the Workboard server into eager loading.
For a local stdio server, use absolute paths and supply the worker's key
through the environment.

```toml
[limits]
mcp_max_schema_bytes = 65536

[[mcp_servers]]
name = "board"
transport = "stdio"
command = "/absolute/path/to/soulsteads-workboard"
args = ["--db", "/absolute/path/to/board.sqlite3", "mcp"]
env_pass = ["WORKBOARD_API_KEY"]
defer_tools = false
default_approval = "deny"
tools = { workboard_execute = "allow" }
```

This sends the full command schema on the first model request. Review the
worker's Workboard permissions before allowing calls without approval.
The verifier issues only `issue_get`. It cannot claim, submit, approve, or
transition an issue. The delivery check itself grants no tools.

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

Set `[skills] roots` to explicit local directories. To read existing grouped
libraries directly, choose `format = "openclaw"` or `format = "hermes"`.
For mixed libraries, each root can specify its own `path` and `format`.
See [native skill libraries](NATIVE-SKILLS.md) for configuration, package
filters and invocation rules.

By default the portable parser reads immediate subdirectories. Each valid
package contains a `SKILL.md` with supported frontmatter and a matching
ASCII name. The portable parser accepts `metadata.hermes` and the top-level
Hermes annotations
`version`, `author`, `platforms`, `tags`, `related_skills`, and `requires_toolsets`.
These annotations are inert in portable mode.
The harness offers a bounded catalog and read-only activation and resource
tools. Select one eligible local skill for a turn with `run --skill NAME TASK`,
`/skill NAME TASK` in chat or the [local ACP picker](#choose-a-local-skill-for-one-prompt).
All require effective `allow` for `skill_activate`.
Use `[skills] approval = "deny"` to disable skills or `"ask"` to require
approval. Invalid or changed packages cannot be used silently. Roots must be
outside the writable workspace. Skill content is untrusted context.
`allowed-tools` carries metadata and neither grants tools nor bypasses
approval. Bundled scripts are never executed by skill activation.

These supported paths are narrower than full protocol conformance. Check the
source tests for specific compatibility and limits.

## A2A task list pagination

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
