# Neovim through ACP

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

Install [CodeCompanion.nvim](https://github.com/olimorris/codecompanion.nvim)
and its required dependencies. This example uses the ACP adapter interface
from CodeCompanion 20.2.0, exercised with Neovim 0.12.6. The configured
provider and workspace remain owned by the harness.

Prepare the [agent config](../README.md#run-a-read-only-task). Add only the
tools the editor task needs. Use absolute paths for the binary, config,
workspace and data home. Make the provider credential available in the
editor's environment if the config requires it.

Add this to your Neovim configuration, replacing the three absolute paths:

```lua
require("codecompanion").setup({
  adapters = {
    acp = {
      nativeHarness = function()
        return require("codecompanion.adapters.acp").extend({
          name = "nativeHarness",
          formatted_name = "Soulsteads Native Harness",
          type = "acp",
          roles = { llm = "assistant", user = "user" },
          opts = { vision = false },
          commands = {
            default = {
              "/absolute/path/to/soulsteads-harness",
              "--config", "/absolute/path/to/agent.toml",
              "--home", "/absolute/path/to/harness-state",
              "acp",
            },
          },
          defaults = {
            mcpServers = {},
            timeout = 200000,
            system_prompt = false,
          },
          env = {},
          parameters = {
            protocolVersion = 1,
            clientCapabilities = {},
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
    chat = { adapter = "nativeHarness" },
    background = { chat = { opts = { enabled = false } } },
  },
  mcp = { opts = { acp_enabled = false } },
})
```

Start Neovim inside the granted workspace. Run
`:CodeCompanionChat adapter=nativeHarness`, enter a prompt in the chat buffer,
and press Enter in normal mode to submit it. Subsequent messages in that chat
continue the same native session. Tool calls and results appear in the chat;
CodeCompanion refreshes open file buffers when the agent changes them on disk.
Quit the editor when finished to terminate its agent connection.

The adapter sends no client-supplied MCP servers. Leave it that way unless
you deliberately authorize [client MCP](PROTOCOLS.md#mcp-client). An editor
cancel returns control to the user even if its UI temporarily retains a tool
progress indicator. Use the harness's local session inspection to confirm
terminal state. When an editor opens an earlier session, ACP `session/load`
replays historical updates and `session/resume` attaches silently. Editor
support for those methods varies by client version.
