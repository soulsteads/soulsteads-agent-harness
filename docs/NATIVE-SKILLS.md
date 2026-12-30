# Use OpenClaw and Hermes skills directly

**[Agent Harness](../README.md) / [Guides](guide.md)**

In a source build with `skills.format`, point Harness at an existing skill
library. Each agent chooses the libraries and their order. No conversion or
installation is required. A skill adds untrusted instructions and read-only
access to its package. All other tool grants and approvals still come from
the Harness config.

## Back up and update a library with Skillstore

This is optional. Use a current source build of Harness and either the
Python or the Rust Skillstore CLI with `auto-sync` support. In Skillstore,
open **Agent skills → Set up an agent** and select **Soulsteads Agent
Harness**. Use the same ID in both places. Create a dedicated agent token
on the registry host and put it in a private file owned by the Harness
user with mode 0600 or 0400. Never put the token itself in TOML.

Merge these keys into the trusted agent configuration. Keep the existing
provider and grants. Create the profile directory first and use a separate
one for each agent. Set `root_index` to the zero-based position of the
directory to sync, which must end in `/skills`. Other libraries are read
normally. Choose a dedicated root so a native plugin and Harness do not
compete for the same journal.

```toml
[agent]
id = "atlas"

[skills]
roots = ["/srv/atlas/skills"]

[skills.sync]
root_index = 0
registry = "https://skills.example.org"
executable = "/usr/local/bin/soulsteads-skillstore"
token_file = "/etc/skillstore/atlas.token"
backup = true
catalog_updates = true
groups = ["docs"]
on_start = true
required = false
timeout_secs = 25
request_timeout_secs = 10
```

```sh
soulsteads-harness --config agent.toml skill-sync --check
soulsteads-harness --config agent.toml skill-sync
```

The first command checks paths, permissions and policy locally. The second
performs one pass and prints counts. Neither needs a model. Inspect the
agent library for the latest report and pending approvals.

- Enable only the directions you want. All three default to off. Backup
  captures eligible existing, new and changed portable packages, including
  supporting files. Check the entire library for sensitive material first.
  Backups are private and never delete local packages.
- To limit all sync actions on this agent, add `include = ["handbook", "write-docs"]`
  or `exclude = ["private-drafts"]` under `[skills.sync]`. Choose one list
  with 1–128 distinct skill names, or omit both for all eligible names.
  The helper receives the names locally. The registry report includes only
  the filter type and counts. Removing a name from sync leaves its files
  and earlier revisions in place.
- Catalog updates apply only to clean installations managed by the same
  registry. To install a first release use Skillstore's
  `--harness soulsteads-harness --scope profile --root /srv/atlas` target.
  A registered installation session, local edits or a rollback can block updates.
- Enter up to 16 group IDs configured by the registry operator. The
  publisher must also enable backup. The publisher submits new revisions for
  review. Recipients allow approved first installs and subsequent updates
  for those exact groups. Use `groups = []` to disable group delivery.
  Approvals confer no Harness tool grants.
- When configured, `on_start` defaults to true. A fresh run, chat or
  background task syncs before building the runtime. ACP and A2A sync once
  on local server launch. Incoming requests, CLI session resumes,
  inspection, previews and workflows do not launch sync. Restart a long-lived
  runtime to discover new packages. A change to pinned skills still requires
  the usual grants review on resume.
- Use `on_start = false` for manual passes only. A failed or blocked pass
  warns by default. `required = true` stops startup on a sync error,
  blocked action or unconfirmed report. A pending review may still wait.
  `timeout_secs` limits the entire pass to 25 seconds by default (1–300).
  `request_timeout_secs` controls how long Skillstore waits for a registry
  request, defaulting to 10 seconds (1–60). For a busy registry, increase
  the request timeout and leave enough time for several calls in one pass.
  On timeout or runtime cancellation, Harness stops the direct helper and
  waits up to two additional seconds to confirm it has exited. It reports an
  incomplete pass if that cannot be confirmed. Harness does not supervise
  separately launched descendants; use a trusted CLI that manages them.
  Setting `skills.approval = "deny"` disables sync. Use a separate ordinary
  profile for sync outside trusted launch, goal runs, and protected ACP Plan
  profiles (`acp.planning_mode = true`), where sync configuration is refused.

Treat the CLI like any executable running as your user. Use an absolute
path to a trusted installation. Keep the executable, token, configuration,
skill roots and sibling `skillstore-sync` journal out of tool workspaces
and command write grants. Commands with unrestricted access and external
MCP servers are still trusted. Use HTTPS except for local loopback. The
CLI reads the credential directly, and Harness passes only the file path.
Do not reuse a journal for a different registry, owner or runtime. If a
remote revision changes outside this profile, inspect it in Skillstore
before reconciling. The CLI does not replace private local work with a
remote backup.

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

### Use several formats in one conversation

Give each library its own `path` and `format` in the same ordered array.
For example, a reviewer can use a Hermes meeting skill to extract actions
and an OpenClaw skill to check dashboard instructions in the same session.

```toml
[skills]
roots = [
  { path = "/home/alex/.hermes/skills", format = "hermes" },
  { path = "/home/alex/.openclaw/workspace/skills", format = "openclaw" },
  "shared/skills",
]
```

A string path uses `skills.format`, which defaults to `portable`. In this
example `shared/skills` uses the portable parser and immediate-directory
discovery. A table requires both `path` and `format`. Use `portable`,
`openclaw` or `hermes`. Harness applies one parser to each directory.
It rejects overlapping roots with different formats, including nested
directories and aliases of the same directory. Skills over MCP always use
the portable frontmatter checks.

The first eligible package of each name wins. All roots share the skill
count, catalog byte limit, availability declarations and approval policy.
The directory entry limit applies to each root. If reordering libraries
changes the selected native package, review the changed grants before
continuing a saved conversation.

## Inspect and use skills

```sh
soulsteads-harness --config agent.toml --home ./private-state capabilities
soulsteads-harness --config agent.toml --home ./private-state run \
  --skill meeting-action-items 'Read meeting.md and list decisions with owners and timestamps.'
soulsteads-harness --config agent.toml --home ./private-state chat
```

For a native format, inspect `protocols.agent_skills.packages` for the
relative package paths and the user and model invocation flags. Check
`protocols.agent_skills.diagnostics` for skipped packages. These fields
describe the local selection and contain no package bodies. Mixed
libraries report `format = "mixed"`, `root_formats` in search order and
the selected `format` on each package.

Give the agent a separate workspace with a `read_file` grant to read the
meeting notes. Use `-` as the task to read instructions from stdin. Add
`--session SESSION_ID` to continue a conversation. In chat, use
`/skill meeting-action-items Read meeting.md and list the decisions.`

In a trusted local editor, use the [opt-in ACP picker](EDITORS.md#choose-a-skill-for-one-prompt).
Each method supplies the selected instructions to the model for one turn.
The journal keeps the task without the added instructions. Model answers
and tool results can still contain skill text. The model can also choose
from the visible catalog with `skill_activate` and request individual
resources with `skill_read`.

Supply a single local name and a nonempty task. Run separately from image
input, remote skill selection, goal recovery and review waits. If a session
reports changed grants, start a new session or review the changes before
accepting them in a separate `run --session SESSION_ID --allow-grants-change` turn.

The default skill approval mode is `allow`. With `approval = "ask"`,
model calls need approval. Manual selection requires effective `allow`
for `skill_activate`, even with `--approve-ask`. Use `approval = "deny"` to
disable discovery and both tools.

## OpenClaw behavior

- Invoke a workspace skill by its declared `name`. For example, a package at
  `ops/checkout/SKILL.md` with `name: review-ledger` is selected with
  `/skill review-ledger`. When the name is missing, use the folder name
  (`checkout`). A folder and its path do not create additional aliases.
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
  Both invocation flags accept booleans and the case-insensitive strings
  `true`/`false`, `yes`/`no`, `on`/`off` or `"1"`/`"0"`. Invalid flags
  skip the package. The nested `always` flag requires a boolean.
- Harness expands `{baseDir}` in a verified body. `skill_read` accepts the
  expanded path or a path relative to the package. Both go through the same
  bounded, descriptor-relative reader. Scripts are never executed.
- `os` checks the local platform. `macos` and `darwin` both select macOS.
  `always: true` skips the other requirement checks. Otherwise every
  `requires.bins` entry and at least one listed `requires.anyBins` must be
  available. Harness checks executable filenames on absolute directories
  in `PATH` without starting programs. Operators can also declare available
  binary names. For `os` and each requirement, supply an array of strings
  or a comma-separated string such as `bins: "git, jq"`. Each list accepts
  up to 128 nonempty names. Array items are never split on commas.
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
name with `run --skill`, `/skill`, `skill_activate` and `skill_read`.
Declared names take priority over aliases. The aliases only select admitted packages.
Dependencies and setup instructions in frontmatter do not install or
execute anything.

In a verified Hermes `SKILL.md` body, Harness replaces
`${HERMES_SKILL_DIR}` with the absolute package directory and
`${HERMES_SESSION_ID}` with the current Harness conversation ID. This works
for `run --skill`, `/skill` and `skill_activate`. Outside a conversation,
the session token stays literal. Expansion runs once, leaves other
variables alone and never evaluates shell snippets or reads environment values.

Use `skill_read` with a relative path or the expanded absolute path inside
the selected package. For example, a skill can point to
`${HERMES_SKILL_DIR}/references/walkthrough.md`. A read verifies the pinned
entry and returns the file as stored, without expanding tokens in it.

Use the declarations below to match `environments` (any),
`requires_apps` (all), and the Hermes `requires_tools`, `requires_toolsets`,
`fallback_for_tools`, `fallback_for_toolsets` and `session_platforms`
conditions. Harness trims surrounding spaces from condition names in the
skill header. Environment and session platform tags ignore ASCII case.
App, tool and toolset names are case-sensitive.
A fallback is hidden when any primary is present. Omitting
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
directory name. OpenClaw uses the portable slug rules. Only portable skills
require matching names and folders. Hermes accepts 1–64 ASCII letters,
digits, underscores and hyphens.

The default limits allow six category levels, 256 entries across the
categories in each root, 256 entries within a package, 64 skills, an 8 KiB
visible catalog and 64 KiB per entry or resource. The entry limit also
bounds the expanded body. Framed tool output defaults to 32 KiB. Manual
activation refuses an oversized result before a model request. For larger
reviewed libraries, allow room for framing beyond the largest entry or
resource. For example, these limits accommodate a 72 KiB skill and a
67 KiB reference.

```toml
[limits]
skills_max_root_entries = 1024
skills_max_skills = 256
skills_max_catalog_bytes = 65536
skills_max_skill_md_bytes = 131072
skills_max_resource_bytes = 131072
tool_output_max_bytes = 196608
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
