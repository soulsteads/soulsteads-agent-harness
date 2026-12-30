# Neovim through ACP

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

**You need:** an installed Harness and valid private configuration, a
working model endpoint, and the tested Neovim/CodeCompanion versions below.
The editor starts a local ACP subprocess. The first success is seeing an agent
reply in the editor, not merely loading the plugin. No network ACP listener
or background service is required.

This is opt-in. Installing Harness does not change your Neovim configuration.
CodeCompanion starts Harness over ACP when you open its chat; no background
service or network bridge is needed.

1. [Install Harness](../README.md#install-from-source) and install
   [CodeCompanion.nvim and its dependencies](https://github.com/olimorris/codecompanion.nvim/blob/v20.2.0/doc/installation.md#requirements).
   Pin CodeCompanion to `v20.2.0` in your plugin manager, overriding any version
   shown in its examples. The setup below was tested with Neovim 0.12.6.
2. Prepare a [Harness agent config](../README.md#run-a-read-only-task) for your
   project. Start with read-only grants. Set the provider's required environment
   variables before launching Neovim; don't put credentials in the Lua snippet.
3. Paste the snippet below into your Neovim configuration. If you already call
   `require("codecompanion").setup(...)`, add only the `nativeHarness` entry to
   its `adapters.acp` table. Don't run a second `setup()` call.

### Copy-paste configuration

```lua
require("codecompanion").setup({
  adapters = {
    acp = {
      nativeHarness = function()
        local binary = vim.env.SOULSTEADS_HARNESS_BIN or vim.fn.exepath("soulsteads-harness")
        local config = vim.env.SOULSTEADS_HARNESS_CONFIG
          or vim.fn.expand("~/.soulsteads/harness/agent.toml")
        local data = vim.env.XDG_DATA_HOME
        if not data or data == "" then data = vim.fn.expand("~/.local/share") end
        local home = vim.env.SOULSTEADS_HARNESS_HOME or data .. "/soulsteads-harness"
        assert(vim.fn.executable(binary) == 1, "Soulsteads Harness executable not found; check Neovim's PATH")
        assert(vim.fn.filereadable(config) == 1, "Cannot read Harness agent config: " .. config)
        return require("codecompanion.adapters.acp").extend({
          name = "nativeHarness",
          formatted_name = "Soulsteads Native Harness",
          type = "acp",
          roles = { llm = "assistant", user = "user" },
          opts = { vision = false },
          commands = {
            default = { binary, "--config", config, "--home", home, "acp" },
          },
          defaults = {
            mcpServers = {},
            timeout = 200000,
            system_prompt = false,
          },
          env = {},
          parameters = {
            protocolVersion = 1,
            clientCapabilities = { session = { configOptions = vim.empty_dict() } },
            clientInfo = { name = "CodeCompanion.nvim", version = "20.2.0" },
          },
          handlers = {
            lifecycle = { setup = function() return true end },
            request = {
              build_messages = require("codecompanion.adapters.acp.helpers").build_messages,
            },
          },
        })
      end,
    },
  },
  interactions = {
    background = { chat = { opts = { enabled = false } } },
  },
})
```

### Open your first chat

```sh
soulsteads-harness --config ./agent.toml --home ./state neovim
```

This opens Neovim in `[grants].workspace` (or your current directory if the
agent has no workspace grant) and selects the Harness chat. The launcher
passes the same binary, config and state home to the ACP adapter. It doesn't
install plugins, change editor settings, or start a service.

If Neovim is already open, run `:CodeCompanionChat adapter=nativeHarness` from
the granted workspace. In a directly started editor, the snippet uses the
environment values shown above or the default paths; edit the fallback paths
if your config and state live elsewhere. Neither route changes your default
chat adapter.

Enter a read-only prompt and press Enter in normal mode to submit it. Later
messages in that chat continue the same session. Tool calls and results appear
in the chat. Quit the editor when finished to close its agent connection.

### Plan before editing

For a protected read-only starting mode in a trusted local editor, add
`planning_mode = true` to the agent's `[acp]` table. Use the `clientCapabilities` line above and open a **new**
chat. Keep the old config for earlier conversations.

1. In **Plan**, ask the agent to inspect a file and suggest a change.
   Only configured workspace reads are available.
2. In insert mode, type `/acp`, complete `/acp_session_options` and choose
   **Mode** → **Build (configured permissions)**. Ask for the edit. The
   agent still needs the tool grant and any required approval. Keep
   CodeCompanion in its default **ask** approval mode for manual review.
3. Choose **Plan (workspace reads only)** again to review the result.
   Switching to Plan clears any queued skill. Reopening the session starts
   in Plan.

See [the protected Plan attachment policy](PROTOCOLS.md#start-every-trusted-editor-attachment-in-plan).

### Choose a skill for one prompt

Only enable this in an agent config used by a **trusted local editor**.
Any client that launches that config over stdio can request manual skills,
including OpenClaw packages hidden from the model. First configure the
[local skill roots](NATIVE-SKILLS.md). Add the following switch to the
agent config, reusing the existing `[acp]` table if present.

```toml
[acp]
local_skill_picker = true
```

Use the `clientCapabilities` line in the snippet above and reopen the chat.
In insert mode, type `/acp`, complete `/acp_session_options` and accept it.
Choose **Skill for next prompt**, select a skill and send one plain text
message. For example, select `meeting-action-items` and ask the agent to
read the meeting notes and list owners. Select **No skill** to clear the
choice before submitting. Dismissing the menu leaves the current choice in place.

After submission, opening the picker again should show **No skill**.
Typing `/skill` in ACP sends ordinary text. If the picker is absent, check
the [eligibility rules](PROTOCOLS.md#choose-a-local-skill-for-one-prompt).

### If the chat doesn't start

- `:echo exepath('soulsteads-harness')` should show the binary. If it is empty,
  fix the PATH Neovim inherits when starting it directly. The Harness launcher
  passes the binary path explicitly.
- If `CodeCompanionChat` isn't an editor command, check that CodeCompanion is
  installed and enabled (`:checkhealth codecompanion`).
- `:pwd` should be the configured workspace or a directory inside it.
  Harness rejects ACP sessions that request a directory outside that grant.
- If the first prompt fails, try the same config and state home with
  `soulsteads-harness --config /path/to/agent.toml --home /path/to/state chat`
  from the same shell. This isolates provider and Harness configuration from
  the editor adapter. Don't copy environment values into bug reports.

The adapter sends no client-supplied MCP servers. Leave it that way unless
you deliberately authorize [client MCP](PROTOCOLS.md#mcp-client). An editor
cancel returns control to the user even if its UI temporarily retains a tool
progress indicator. Use the harness's local session inspection to confirm
terminal state. When an editor opens an earlier session, ACP `session/load`
replays historical updates and `session/resume` attaches silently. Editor
support for those methods varies by client version.

Other ACP clients may send [selected text](PROTOCOLS.md#send-selected-text-from-an-editor)
directly from an unsaved buffer. This requires no file grant. The editor
decides whether it sends text, a link or an inline resource. Check its
attachment preview before including private material.
