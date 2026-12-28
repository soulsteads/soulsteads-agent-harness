# Use OpenClaw and Hermes skills directly

**[Agent Harness](../README.md) / [Guides](guide.md)**

In a source build with `skills.format`, point Harness at an existing skill
library. Each agent chooses its format and search order. No conversion or
installation is required. A skill adds untrusted instructions and read-only
access to its package. All other tool grants and approvals still come from
the Harness config.

## Select a library

For OpenClaw, list the selected agent's workspace skills before shared
skills. Replace the example paths with the directories that belong to this
agent. Paths may also be relative to the Harness config file.

```toml
[skills]
format = "openclaw"
roots = [
  "/home/alex/.openclaw/workspace/skills",
  "/home/alex/.openclaw/skills",
]
```

For Hermes, point at the desired profile's `skills` directory. Categories
like `productivity/meeting-action-items/SKILL.md` are discovered in place.

```toml
[skills]
format = "hermes"
roots = ["/home/alex/.hermes/skills"]
```

Use just one `[skills]` table in a config. Select additional shared,
workshop, project or bundled roots explicitly. Harness does not expand
`~`, import native configuration files or scan every agent on the machine.
Only choose roots you intend to share with this agent. File access is
separate from [profile loading and private memory](AGENT-CONTEXT.md).

Without a format, the existing `portable` parser and immediate-directory
discovery remain in effect. Skills over MCP always use the portable
frontmatter checks.

## Inspect and use skills

```sh
soulsteads-harness --config agent.toml --home ./private-state capabilities
soulsteads-harness --config agent.toml --home ./private-state chat
```

For a native format, inspect `protocols.agent_skills.packages` for the
relative package paths and the user and model invocation flags. Check
`protocols.agent_skills.diagnostics` for skipped packages. These fields
describe the local selection and contain no package bodies.

In chat, use `/skill meeting-action-items Read meeting.md and list the
decisions with owners and timestamps.` Give the agent a separate workspace
with a `read_file` grant if you want it to read those notes. The model can
also choose from the visible catalog with `skill_activate` and read a
package resource on demand with `skill_read`.

The default skill approval mode is `allow`. With `approval = "ask"`,
model calls need approval and manual chat activation is unavailable. Use
`approval = "deny"` to disable discovery and both tools.

## OpenClaw behavior

- `metadata` accepts a YAML mapping or a JSON5 object. JSON5 permits
  comments, unquoted identifiers, single quotes and trailing commas. Put
  multiline objects on indented continuation lines. The surrounding header
  must still be YAML. Tags, anchors, aliases, merge keys and duplicate keys
  are rejected.
- `user-invocable: false` disables manual invocation.
  `disable-model-invocation: true` hides a skill from the model and blocks
  direct calls to its tools. An eligible manual invocation makes the
  selected package's resources available for that turn. The shared engine
  and subsequent runs keep the original visibility rules. A2A cards only
  advertise skills eligible for both user and model invocation.
- Harness expands `{baseDir}` in a verified body. `skill_read` accepts the
  expanded path or a path relative to the package. Both go through the same
  bounded, descriptor-relative reader. Scripts are never executed.
- `os` checks the local platform. `macos` and `darwin` both select macOS.
  `always: true` skips the other requirement checks. Otherwise every
  `requires.bins` entry and at least one listed `requires.anyBins` must be
  available. Harness checks executable filenames on absolute directories
  in `PATH` without starting programs. Operators can also declare available
  binary names. Each requirement list accepts up to 128 names.
- `requires.env` and `requires.config` match explicit declarations. Supply
  **names only**. Harness never reads a provider credential to satisfy a
  skill, parses `openclaw.json` or injects values into commands. Optional
  installer metadata and homepages grant no permissions. Skills requesting
  a native direct tool command are skipped with `unsupported_dispatch`.

```toml
[skills.available]
binaries = ["example-cli"]
environment_variables = ["EXAMPLE_API_KEY"]
enabled_config = ["browser.enabled"]
```

## Hermes behavior

Harness accepts native version, author, tags, triggers, prerequisites,
setup hints and nested `metadata.hermes`. A mismatched `platforms` setting
excludes the package. Other offer filters control automatic discovery.
Operators can still use an eligible skill explicitly for one turn.

A Hermes skill may declare a name different from its folder. Use its
declared name, its exact relative directory path or an unambiguous folder
name with `/skill`, `skill_activate` and `skill_read`. Declared names
take priority over aliases. The aliases only select admitted packages.
Dependencies and setup instructions in frontmatter do not install or
execute anything.

Use the declarations below to match `environments` (any),
`requires_apps` (all), and the Hermes `requires_tools`, `requires_toolsets`,
`fallback_for_tools`, `fallback_for_toolsets` and `session_platforms`
conditions. A fallback is hidden when any primary is present. Omitting
`session_platform` leaves that condition open. These names convey
availability only. They never enable tools, contact apps or authorize
commands.

```toml
[skills.available]
environments = ["kanban"]
apps = ["board"]
tools = ["read_file"]
toolsets = ["terminal"]
session_platform = "cli"
```

## Bounds and recovery

A skill package ends discovery below its own directory. Hidden directories,
Python environments and dependency caches are excluded from native scans.
The first eligible package of a given name wins, in configured root order
and filename order within a root. A missing native name defaults to its
directory name. OpenClaw uses the portable slug and directory-match
rules. Hermes accepts 1–64 ASCII letters, digits, underscores and hyphens.

The default limits allow six category levels, 256 entries across the
categories in each root, 256 entries within a package, 64 skills, an 8 KiB
visible catalog and 64 KiB per entry or resource. For a larger collection,
adjust only the limits you need. For example, these settings accommodate
a larger reviewed library.

```toml
[limits]
skills_max_root_entries = 1024
skills_max_skills = 256
skills_max_catalog_bytes = 65536
tool_output_max_bytes = 131072
```

Keep active roots separate from the tool workspace and command write
paths. The reader does not follow links below the root and requires native
files to have a single hard link. Session pins bind the entry digest,
native format, package path and effective invocation flags. A changed
entry blocks both activation and package resource reads in the running
chat. Restart the chat to discover changes. Start a fresh session or review
the changed grants before resuming. Individual resources may change while
the entry stays the same. Each read reports the digest of the returned bytes.

Consult the [OpenClaw skills guide](https://docs.openclaw.ai/tools/skills)
and [Hermes skill utilities](https://github.com/NousResearch/hermes-agent/blob/main/agent/skill_utils.py)
for the native formats.
