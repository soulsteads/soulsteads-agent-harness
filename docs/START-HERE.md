# Build and run Agent Harness

[Back to Agent Harness](../README.md) · [All guides](guide.md)

Start with the latest stable published CLI, connect it to a model you already use,
and let it read one file from a workspace you choose. You will finish with
a saved session you can reopen. Harness does not install a model, create
a provider account, or need a background service.

| I want to... | Go to |
| --- | --- |
| Install the ready-to-run CLI | [Install a release](#install-a-release) |
| Connect a model and choose a workspace | [Set up your workspace](#set-up-your-workspace) |
| Send a first prompt | [Run a read-only task](#run-a-read-only-task) |
| Use a full-screen chat and guided setup | [Try the full-screen terminal UI](#try-the-full-screen-terminal-ui) |
| Continue after closing the terminal | [Inspect and recover](#inspect-and-recover) |
| Build a reviewed source revision | [Install from source](#install-from-source) |

## Install a release

On a supported Linux or macOS machine, run the Agent Harness Bash installer.
It verifies and installs only the published Harness CLI:

```bash
curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/install.sh | bash
```

The default resolves the latest stable release, verifies the selected archive
against its official checksum manifest, and installs to
`$HOME/.soulsteads/bin/soulsteads-harness`. Run it as your normal user, not
with sudo. If it prints an `export PATH` command, run that in your terminal.
Rerun the installer to update the normal CLI location; identical verified bytes are reused without replacing the executable. Model settings and saved sessions are untouched. The default follows the latest stable release, so pin a newer prerelease explicitly if you want to keep it. Source builds and custom install locations still refuse a differing executable.

From a local checkout, run `bash install.sh --version vX.Y.Z` for an exact
published release or numeric prerelease. To build official main, run
`bash install.sh --source` with the
[documented source build prerequisites](#install-from-source). This checks out
the selected exact main revision, verifies the product's Platform source,
runs its locked build, and installs only the staged CLI. If overriding
`TMPDIR`, select a private physical scratch directory outside a Cargo workspace.

Use `bash install.sh --dry-run` from the checkout to preview the selection
without installing. An unavailable version or
unsupported platform is refused; no source fallback is implicit.

```sh
soulsteads-harness --version
```

Confirm the version matches the installer output (currently the latest stable
is `0.3.0`). If your shell cannot find the command, check the PATH message.
The installer also prints the matching release guide. Alternatively, install
from a [native archive or Debian package](native-releases.md). No background
service is started or needed.

## Set up your workspace

Harness needs the URL and exact model ID of an OpenAI-compatible Chat
Completions server you already use. Choose a model that supports tool calls
for the first read-only task. Harness does not download a model or create a
provider account.

In your terminal, create a private config directory and choose a separate
directory for session data:

```bash
config_dir="$HOME/.soulsteads/harness"
harness_home="${XDG_DATA_HOME:-$HOME/.local/share}/soulsteads-harness"
(umask 077; mkdir -p "$config_dir" "$harness_home")
```

For an explicitly configured system installation, place the profile under
`/etc/soulsteads/harness/` and specify a separate private persistent session
directory (for example `/var/lib/soulsteads/harness/`) with `--home`. The
administrator must prepare appropriate ownership and permissions for the
account that invokes Harness. Debian installs the CLI only; it does not
provision or launch a service. Select the paths explicitly using `--config`
and `--home`; the published v0.3.0 TUI first-profile behavior remains unchanged. In source builds with the new runtime layout, `--system` provides those system configuration and persistent state defaults without installing a service.
Existing files are left untouched.

Use your editor to create `agent.toml` in the config directory. If the file
already exists, keep your settings and review them instead of replacing it.
Replace the model ID and the absolute workspace path with your own:

```toml
[agent]
id = "reader"
instructions = "Inspect the workspace using the granted tools. Cite any file you read."

[provider]
base_url_env = "HARNESS_BASE_URL"
model = "YOUR_MODEL_ID"
# api_key_env = "HARNESS_API_KEY"

[grants]
workspace = "/absolute/path/to/your/workspace"
tools = ["read_file"]
```

In the same terminal, set `HARNESS_BASE_URL` to your server's actual
`/v1` URL and export it. If your provider requires a key, uncomment the
`api_key_env` line and supply the key privately through that environment
variable, not in the config or in shell history.

In a source build, [check the selected server and model](OPERATIONS.md#check-the-model-destination)
before sending a message. This offline preview omits the URL path and
shows the settings declared by the adapter. It sends no prompt.

```bash
soulsteads-harness --config "$config_dir/agent.toml" --home "$harness_home" \
  context preview --destination 'Read README.md and tell me what this project is for.'
```

On Linux, Harness loads system CA roots at startup even for a plain HTTP
endpoint. In a minimal container, install the system CA bundle (for example
`ca-certificates` on Debian) or set `SSL_CERT_FILE` to a readable CA bundle.

## Run a read-only task

Choose a real file in the workspace you're willing to send to your model.
Replace `README.md` below with that file's relative path:

```bash
soulsteads-harness --config "$config_dir/agent.toml" --home "$harness_home" \
  run --format text 'Read README.md and tell me what this project is for. Cite the file you read.'
```

A successful run prints an answer grounded in the file you chose. The
configuration and journal stay in the directories above. Use `chat` instead
of `run` for a conversation or see [inspect and recover](#inspect-and-recover)
to reopen a recorded session. Ctrl+C cancels an active task; there is no
service to stop. See the [annotated configuration](../examples/agent.example.toml)
before granting additional tools.

## Try the full-screen terminal UI

The full-screen UI ships in the published [v0.3.0 packages](native-releases.md).
On v0.2.0, use plain `chat`; it does not support `--tui`.

With the configuration and session data directory from the earlier steps,
launch:

```sh
soulsteads-harness --config "$config_dir/agent.toml" --home "$harness_home" chat --tui
```

The conversation appears above a fixed multiline composer.

| Key | Action |
| --- | --- |
| Enter | Send the prompt |
| Alt+Enter | Add a newline |
| Esc | Cancel the active turn and keep the unsent draft |
| F1 | Open help without losing your draft |
| F2 | Expand tool activity |
| F3 / F4 | Select an older or newer group of calls |
| F5 | Search tool calls and jump to a result |
| F9 | Open draft actions |
| F10 or `/agents` | [Inspect peers and session evidence](AGENT-NETWORK.md) while idle (source build) |
| Page Up / Page Down | Scroll the conversation |
| Ctrl-End | Return to the latest message while scrolled up |

F1, F5 and Ctrl-End require the current source build. The composer and
shortcut hints adjust to the terminal size. If the view asks for more space,
resize the terminal to resume editing.
Use Page Down to review approval arguments, then type `yes` and press Enter to
approve once. Esc declines the request.

The timeline shows tool names and status, not their output. Approval prompts
show complete arguments and ask for a fresh, one-time decision. Plain chat and
piped use do not require `--tui`.

Reopen a saved session with `chat --tui --session SESSION`. The UI shows
recent recorded turns and tool activity before starting a model or MCP
server. Use the session journal for the full record, including unknown tool
effects. Ctrl-P/Ctrl-N recall prompts. Type `/` to see matching commands,
use the arrows to choose one and press Tab to complete it. Use `/copy` for
the latest answer or `/copy code` for its last code block. An answerless turn
does not hide an earlier answer. Copy uses the exact source retained up to
64 KiB per visible turn. Clipboard payloads are limited to 8 KiB.
Clipboard copy requires an OSC 52-capable
terminal and does not include transcript borders or tool activity.

### Inspect a tool call

In a current source build, press **F5** to see calls from the loaded turns
while keeping your draft. Type part of a name or status, or start with
`/tools read_file`. Press **Tab** to show only calls that need attention,
including failed, denied and uncertain calls. Press Tab again to see all
matches. Use the arrows or Page Up and Page Down to select a call. Enter
expands its turn and highlights the call. Esc returns without jumping.
Filtering and jumping stay local and never replay a call.

Each turn retains up to 64 call details in the UI. A partial group has
more in the journal. Icons identify the tool type, and the text gives its
status. Set `SOULSTEADS_HARNESS_NO_EMOJI=1` if your font cannot display
the icons. Set `NO_COLOR=1` to turn off terminal colors.

The turn footer sums input and output tokens reported for that turn,
including completion checks. While a turn is running or its usage cannot
be fully verified, a partial count is a lower bound. The footer shows
`tokens unknown` if usage is missing and no tokens are known. For
session-wide usage including child sessions and compaction, see
[context and usage](OPERATIONS.md#context-checkpoints-and-usage).

### Answer an agent question

In the current source build, grant `ask_operator` to let the model pause an
ordinary `chat --tui` turn for clarification. Use a workspace separate from
the Harness home and configuration file. Keep this grant out of profiles
that should never wait for input.

```toml
[grants]
workspace = "/absolute/path/to/project"
tools = ["read_file", "ask_operator"]
```

When **Agent question** opens, review all choices with Page Down if needed.
Type one displayed number and press Enter. Esc skips the question and lets
the agent continue. Ctrl+C cancels the turn and preserves the draft. Pasting
an answer has no effect. The question can appear at most four times in
one turn and uses the existing deadline.

Only the number goes back as the tool result. The model and the private
journal can see the choices, so keep secrets out of them. File changes
retain their own approval requirements. Plain chat, pipes and goal profiles
do not present this terminal tool. See also [background questions](BACKGROUND.md#answer-an-operator-question)
and [ACP forms](PROTOCOLS.md#answer-a-numbered-operator-question).

### Stash or edit an unsent draft

When chat is idle, press **F9** to open the draft menu.

| Action | What happens |
| --- | --- |
| **S** | Save the composer as a private stash and clear it. If the slot is occupied, the composer stays intact. |
| **R** | Restore the stash into an empty composer. The saved copy stays available after restore or send. |
| **D**, then **Y** | Delete the saved copy. |
| **E** | Open the current composer in your configured terminal editor. |

The stash survives a restart. Each agent has one slot per project in the active
Harness home, plus one slot for chats without a configured project. The file is
local and owner-only. Save explicitly with **S** before leaving if you want to
keep the draft.

Set `SOULSTEADS_HARNESS_EDITOR` before starting Harness. For example, launch
with `SOULSTEADS_HARNESS_EDITOR=nvim soulsteads-harness chat --tui`. The setting
takes one executable name or path. To supply options, point it at a local
wrapper executable that takes the draft filename as its only argument and
runs the editor in the foreground.

**E** gives the editor a temporary private text file. Save and exit successfully
to put the edited text in the composer. For example, use `:wq` in Vim to accept
the file or `:cq` to cancel. An editor error or cancellation keeps the original
composer. Drafts support UTF-8 text up to 64 KiB. Review the restored or edited
text and press **Enter** to send it as a prompt. A leading slash in that text
is treated as prompt content.

### Review a file excerpt before sending

In the current source build, enter `/attach README.md:2-6` in the terminal.
The range includes both endpoints, starting at line 1. Review the model,
endpoint origin, byte count and exact quoted text. Page Down shows the rest
of a long excerpt. Esc cancels. Press `y` at the end to put the reviewed
snapshot into the editable draft. Add a question and press Enter to send.
Later file changes do not change the draft.

To review the same range from the CLI, run

```sh
soulsteads-harness --config "$config_dir/agent.toml" --home "$harness_home" \
  excerpt README.md:2-6
```

Check the JSON `destination` and `attachment`. Replace `REVIEWED_DIGEST`
below with the returned `confirmation` value. A change to the selected
text, agent, workspace, model or endpoint requires a new review.

```sh
soulsteads-harness --config "$config_dir/agent.toml" --home "$harness_home" \
  run --attach README.md:2-6 --confirm-excerpt REVIEWED_DIGEST \
  'Summarize the attached lines.'
```

Review is local. Sending stores the excerpt in the session as part of your
prompt. The JSON text preserves tabs and line endings. Existing tool grants
remain in force, so the model can still request other permitted reads.

Use an ordinary local session with `read_file` granted and effective approval
`allow`. Keep the workspace separate from the Harness home and control files.
Choose a relative filename without a colon, symlinks or additional hard links.
Only UTF-8 text files up to 8 MiB are supported. Select up to 200 complete
lines within `limits.tool_output_max_bytes` and the 64 KiB draft budget,
including JSON escaping and framing. An oversized or incomplete range is
refused in full.

### Find text in the open conversation

Press Ctrl-F to search while keeping your draft, or enter `/find text`.
Search is local and case-insensitive. It shows one matching excerpt per
loaded prompt or reply, starting with the newest. Use Up and Down to move
between results, or Enter for the next one. Esc returns to your draft.
Search does not load older journal records, scan files or call a model.
Use `/help` for the scrollable command list. The arrows and Page Up or
Page Down move through it even in a narrow terminal.

### Search saved conversations

Use `/history release notes` in full-screen chat to search this project's
saved prompts, final answers and titles. The picker shows a short excerpt
from the latest matching turn per conversation. Type to filter those
results, use the arrow keys to select a session and press Enter to open
it, or Esc to return. Opening a match makes no model request. Only the
next message you send continues the selected chat.

The CLI returns session IDs, match sources and journal record numbers.
By default it omits snippets and the query. Add `--snippets` in a private
terminal to see the matching text. Use `-` to read one line of search
text on standard input if you want to keep it out of process arguments.

```sh
soulsteads-harness sessions search 'release notes'
soulsteads-harness sessions search 'build failure' --archived --snippets
soulsteads-harness sessions search 'review results' --all-projects --limit 10
```

Search matches literal text without regard to case. Limit the query to
256 UTF-8 bytes. Results cover completed turns and explicit titles.
Search skips tool arguments and results, checker messages, peer tasks and
imported references. A visible reply may still repeat private information.
It reads local journals directly and creates no index. `--archived` searches
only archived sessions. `--all-projects` explicitly widens search within
the current agent and data home.

The scan considers up to 128 recent journals among at most 4,096 directory
entries, with a 16 MiB per-file limit and 64 MiB total. The CLI returns up
to 20 matches by default and accepts limits from 1 to 64. The terminal
picker returns up to 32. A limited result can mean the scan hit a bound,
a writer was active or a journal could not be read completely.

### Find and switch terminal sessions

Press F6 or enter `/sessions` to browse recent conversations in this agent’s
current project. Type a few words from the title, first prompt, model,
project path or session ID to
filter the list. Use the arrow keys and Enter to open, or Esc to return
to your draft. Use `/resume SESSION_ID` to open a journal directly and
`/new` to start a fresh chat with the current profile.

Opening a saved chat shows its history before submitting a turn. If the
saved model or endpoint differs from the active profile, Harness keeps your
draft in the composer. Press F7 to review a compatible profile for that
session. The next turn still checks the saved workspace and grants.
Changing chats clears pending input and acknowledgements from the previous
conversation. The picker shows up to 64 recent journals. Use `/sessions all`
to include other projects under the same agent and data home. This includes
older conversations with no project recorded. To continue or change a
conversation from another project, reopen its original configuration and
workspace.

Use `/rename New title` to change the current conversation’s title.
`/parent` opens the original conversation of a fork. `/branches` lists direct
forks of the open conversation. `/archive` hides the open conversation from
the default terminal and ACP lists. It stays open and accessible by ID.
Open it from `/sessions archived` or `/branches archived`, then use
`/restore` to list it again. Archive preserves the journal and workspace.
Inspection and management make no model requests.

The CLI offers the same operations. If `grants.workspace` is relative,
start Harness from the same directory you used to create the session.
Add `--workspace /absolute/subdirectory` when the session used a narrower workspace.

```sh
soulsteads-harness sessions list
soulsteads-harness sessions list --all-projects
soulsteads-harness sessions list --branches-of SESSION_ID
soulsteads-harness sessions rename SESSION_ID 'New title'
soulsteads-harness sessions archive SESSION_ID
soulsteads-harness sessions list --archived
soulsteads-harness sessions restore SESSION_ID
```

The original `sessions` command still lists agent-wide IDs, including
archived sessions. `sessions list` includes titles, using a first-prompt
excerpt when needed. A `limited` result indicates the recent inventory
reached a directory, journal, size or result limit. A tool-free chat can
record its configured project without receiving a file grant. Without a
workspace, a [Hermes project](AGENT-CONTEXT.md#find-a-local-conversation)
also scopes new local conversations. Conversations without a recorded
project stay in the unscoped inventory.

### Share a completed conversation

Use [local handoffs](session-handoffs.md) to move reviewed chat between
installations. The CLI previews `sessions export` and `sessions import`
before confirmation. Export defaults to metadata. Choose `--include-chat`
only after deciding to share visible prompts and replies. Import creates a
new conversation using the receiving profile's project and permissions.

### Choose a saved model

The terminal header shows the current model and profile filename. Press F7
or enter `/model` to find private TOML profiles next to the launch config.
Filter by model, profile filename, or endpoint origin. Press Enter to review
the selected model, profile, endpoint origin, API, vision and streaming.
An arrow shows a change from the current setting to the selected one.
A question mark means the current value is unavailable. If only the endpoint
path differs, Harness flags that change while keeping both paths private.
These settings come from local configuration. The picker makes no network
requests to verify server support.

Press `y` to apply the choice. Escape returns to your chat and draft. If a saved chat needs its original model,
choosing a profile with the same model, provider, and endpoint lets you
continue that chat with its draft. Choosing a different model starts a
fresh chat.

Harness sends the next message only when you submit it. To start with a
particular profile after restarting Harness, pass its file with `--config`.
`/profiles` remains an alias for `/model`.

The picker uses the selected provider settings and keeps the active
workspace and approvals. Candidates must match the non-provider
configuration exactly. Named profile files should have mode 0600.
Use `/config save` to create a compatible profile alongside the current one.

### Continue a conversation with another model

In the current source build, use `/continue alternate.toml` to review
moving the latest completed conversation into a new child. Choose the
exact filename of a private profile listed by `/model`. Review the source
record, destination, number of messages, tool results, images and any
checkpoint. Esc cancels. Press `y` to create and open a child with that
history. The next prompt sends the inherited history to the new provider.
Prior tool calls are conversation data only. No tools run during the copy.

To review through the CLI, use the original profile and parent session ID.

```sh
soulsteads-harness --config "$config_dir/agent.toml" --home "$harness_home" \
  continue SESSION --profile alternate.toml
```

Inspect the JSON and repeat the command with `--confirm REVIEWED_DIGEST`,
using the value from `transfer.confirmation`. Open the returned
`transfer.session_id` with the destination profile and `chat --tui --session`.
The original session stays bound to its original model. Use the same
`--workspace` selection for review, confirmation and subsequent work.

This operation is limited to ordinary local conversations with unchanged
instructions and grants. A busy source, unresolved work, a changed profile
or transcript, and incompatible image support all prevent confirmation.
A2A, delegation, pending reviews and durable goals are outside this path.

### Keep or share terminal preferences

Press F8 or enter `/storage` to open **Settings storage**. Choose SQLite
or PostgreSQL and review the result before typing `yes`. SQLite keeps the
preferences on this installation. PostgreSQL prompts for a verified TLS
connection and joins the shared scope if it exists. Use the same database
and scope on other installations. The terminal returns to your current
chat and draft after the review.

The standalone commands use the same `--home` as chat and work without an
agent configuration or a running session:

```bash
soulsteads-harness settings display --show-elapsed false
soulsteads-harness settings storage status
soulsteads-harness settings storage sqlite
soulsteads-harness settings storage postgres
soulsteads-harness settings storage sync
```

Use `--preview` for a terminal preview without an approval prompt, or
`--json` for scripts. Repeat the same command with `--confirm` and the
review code to apply that preview. `--profile` reads a private PostgreSQL
profile file for unattended requests. The dedicated database login is
`soulsteads_harness_settings_owner`. Use `pull` or `publish` to review
conflicting changes in a specific direction.

Only Markdown rendering and elapsed time display are shared. Model profiles,
tool grants, secrets, drafts, and session journals stay on their host. Harness
reads its local preferences on startup. If PostgreSQL is offline, switch to
SQLite to retain those preferences and disconnect the local shared binding.

### Configure an LLM from the terminal

Type `/config` in the native TUI. It displays the current model and endpoint
origin without credentials. You can start with `chat --tui` without a config;
the first profile starts with no tools, workspace grants or MCP servers and
is saved in your Harness data home with the published v0.3.0 binary. Source builds containing the new runtime layout save the default first profile to `~/.soulsteads/harness/llm-profile.toml` (or `/etc/soulsteads/harness/llm-profile.toml` with explicit `--system`), using the existing trusted base and a separate persistent state directory. If you provide a missing `--config` path,
its existing parent directory is used. The TUI also opens if an existing
configuration is missing its model, endpoint or credential environment variable.
Opening the TUI does not launch MCP or model work until a chat turn is submitted. Then enter the setup commands shown in chat:

```
/config endpoint http://127.0.0.1:8000/v1
/config model your-model-id
/config key-env none
/config save
```

For a credentialed server, specify its **environment variable name** instead
of `none` (not the API key itself); export it on the host before restarting.
Credential references require HTTPS or literal HTTP loopback. For the
Responses API, Anthropic Messages, or Gemini generateContent, select
`/config kind openai-responses`, `/config kind anthropic-messages`, or
`/config kind gemini-generate-content` respectively and supply an explicit
environment reference. No existing provider credentials or
provider-specific options are carried across.

`/config cancel` discards the draft. After saving a first profile, review the
model and endpoint in the terminal and enter `/config start`. Enter your first
message when the composer is ready. Later, a bare interactive `chat --tui`
offers the private default for the same review. Use `/config cancel` to
decline or `/config review` to see the currently saved profile again. A file
that changed after review needs a fresh confirmation.

When you create a profile from an existing agent configuration, the wizard
saves a separate file with the same grants. Start a new session with it
using the path shown in the terminal:

```sh
soulsteads-harness --config NEW_PROFILE_PATH --home YOUR_HOME chat --tui
```

Explicit `--config` and `SOULSTEADS_HARNESS_CONFIG` still select the named
profile. A custom default that grants tools or adds agent settings requires
an explicit `--config`. Keep any model or workspace overrides when selecting
the config. For a source build using `--system`, keep that flag and the same
explicit state path. Saved sessions remain pinned to their original endpoint
and model.

## Inspect and recover

After a cancellation or process exit, list sessions and inspect one before
continuing. Use the same config and data home:

```sh
soulsteads-harness --config "$config_dir/agent.toml" --home "$harness_home" sessions
session=REPLACE_WITH_SESSION_ID
soulsteads-harness --config "$config_dir/agent.toml" --home "$harness_home" show --human "$session"
soulsteads-harness --config "$config_dir/agent.toml" --home "$harness_home" \
  run --session "$session" 'Continue from the recorded evidence and check the current files.'
```

Ctrl-C cancels an active run. Completed edits stay on disk. Before continuing,
use the session inspection to decide what is safe:

| What you see | Next step |
| --- | --- |
| The earlier turn ended normally | Continue the same session with the command above. |
| An interrupted attempt has unknown effects | Check the actual files or external state before using `--ack-interrupted ATTEMPT_ID`. |
| A journal error or uncertain mutating task | Stop and read [recovery and operator limits](../docs/OPERATIONS.md#recovery) first. |

The acknowledgement records uncertainty and allows continuation without
replaying the attempt. It is not evidence that the earlier action succeeded.

To start a new conversation from an earlier turn without rerunning tools or
rewinding files, see [Fork a conversation](../docs/conversation-forks.md).

For a session with a durable goal, inspect its recorded decisions, remaining
budget and verification in the terminal or export a private local browser
report. [Inspect a durable goal](../docs/OPERATIONS.md#inspect-a-durable-goal)

After unexpected process loss during a receipt-backed Workboard review, reopen
the original session with `chat --session SESSION_ID` and enter `/retry`.
Harness checks the current review before doing more work. [Retry a Workboard goal](../docs/OPERATIONS.md#retry-a-workboard-goal)

## Install from source

Use Linux or macOS, a current stable Rust toolchain, and a C compiler and linker
for the TLS dependency. The preparation build used Rust and Cargo 1.100.0.
From the extracted source directory:

```bash
./build.sh
# Optional: copy the built CLI to an explicit directory
./build.sh --install-dir "$HOME/.soulsteads/bin"
```

The first command reuses Cargo's build cache and does not install or start
anything. The optional install requires Python 3 and refuses to replace a
different existing binary. For manual offline preparation and installation:

```sh
cargo fetch --locked
cargo build --release --locked --offline --target-dir ../harness-target
(umask 077; mkdir -p "$HOME/.soulsteads/bin")
install -m 755 ../harness-target/release/soulsteads-harness "$HOME/.soulsteads/bin/"
export PATH="$HOME/.soulsteads/bin:$PATH"
soulsteads-harness --version
```

Skip the fetch if you already have the locked dependencies cached. For an
offline build, test and installed smoke check, use the
[Linux verification command](../docs/OPERATIONS.md#verify-on-linux-without-credentials).

On macOS, run the source test suite with `cargo test --locked`. Landlock and
delegated trusted launch require Linux. A configuration that requests either
is refused on macOS. Native read-only and file-tool sessions use the same
workspace grants. Use a Linux environment when you need kernel-confined
command execution.

### What you can download

The [native release guide](native-releases.md) lists tar.gz archives for Linux
amd64 and ARM64 and for Mac Intel and Apple Silicon. Linux also has Debian
packages. Verify the checksum before installing and keep the shipped notice
files with the executable. The original [v0.1.0 prerelease](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0)
remains source-only.

## Optional developer smoke check

The optional `examples/quickstart-smoke.sh` is an isolated developer smoke
check, separate from the root release installer. It uses an already installed Harness, a loopback Chat
Completions test provider with tool support, and a disposable workspace.
From the checkout, run:

```bash
HARNESS_BASE_URL=http://127.0.0.1:8000/v1 bash examples/quickstart-smoke.sh YOUR_FIXTURE_MODEL_ID
```

If the verified executable is only in an unpacked archive, set
`HARNESS_BIN` to its absolute path first. The check cleans up its scratch
session and does not affect your real configuration.

## Operator guides

- [Architecture](../docs/ARCHITECTURE.md)
- [Tools, recovery, approvals, context and usage](../docs/OPERATIONS.md)
- [ACP, MCP, A2A and Agent Skills](../docs/PROTOCOLS.md) and [Neovim setup](../docs/EDITORS.md)
- [Run an authenticated ACP WebSocket listener](../docs/OPERATIONS.md#serve-acp-over-websocket)
- [Installable MCP plugins](../docs/PROTOCOLS.md#installable-mcp-plugins)
- [Owned child tasks](../docs/DELEGATION.md), [session evidence](../docs/SESSION_EVIDENCE.md), and
  [read-only pinned web retrieval](../docs/PINNED_WEB.md)

File tools are confined by workspace path checks. Use the documented command
sandbox settings for subprocesses and run only trusted MCP servers. Keep
the harness home private. Journals can contain prompts, tool output, and
attachment references. For support, share the version and a redacted
diagnostic rather than a raw journal or config.

Licensed under [Apache-2.0](../LICENSE). Third-party components retain their own
licenses and notices. See [distribution notes](../docs/OPERATIONS.md#distribution).
