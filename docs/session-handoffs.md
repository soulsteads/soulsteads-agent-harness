# Take a reviewed conversation to a fresh installation

**[Agent Harness](../README.md)** / [All guides](guide.md)

Use `sessions export` and `sessions import` to give a second local agent
the text of a completed conversation. Each command previews the document
before it changes anything. Both work offline. The receiving agent starts
with a new session ID and its own model, project, instructions and permissions.

Use a [conversation fork](conversation-forks.md) for a branch within one home.
Use [model continuation](START-HERE.md#continue-a-conversation-with-another-model) when switching
profiles in the same home.

## Choose what to share

By default the file contains only the format and the completed turn count.

```json
{"format":"soulsteads-handoff-v1","completed_turns":1}
```

Metadata alone cannot start a conversation. Add `--include-chat` to include
the public prompt and final assistant reply from each completed turn.
The export omits the source title, IDs, provider, project, grants, instructions,
intermediate tool calls, tool responses and approvals.

**Read every turn before confirming.** Chat is plain text. People and models
can repeat private information in it, including facts from a tool response.
Harness checks for attachment markers and known local paths, including the
configured and resolved absolute paths of the workspace, profile directory,
home and skill roots. If a turn contains one of these paths, you can still
export the turn count without `--include-chat`. Harness cannot identify every
secret or every possible alias. Anyone with access to the file can read it.

## Example with two homes

Suppose a warehouse agent used `read_file` to look up a parcel code in a
private ledger. A dispatch agent needs just the code and the question it
answered. Use existing local profiles and substitute the paths below.
In this example the dispatch profile has no tools.

```sh
warehouse="$HOME/.local/share/warehouse"
dispatch="$HOME/.local/share/dispatch"
source_config="$HOME/.config/warehouse/agent.toml"
destination_config="$HOME/.config/dispatch/agent.toml"
exchange=$(mktemp -d)
file="$exchange/parcel.json"

soulsteads-harness --config "$source_config" --home "$warehouse" sessions list
```

Select the completed session ID. If it ran under a narrower `--workspace`,
repeat that selection when listing, reviewing and exporting.

```sh
session=SOURCE_SESSION_ID
soulsteads-harness --config "$source_config" --home "$warehouse" \
  sessions export "$session" --output "$file" --include-chat
```

Inspect `handoff.chat`, `destination.file` and the warning. Check that neither
the private ledger notes nor any other unintended text appear. To confirm,
repeat the command with the exact `confirmation` value from this review.

```sh
soulsteads-harness --config "$source_config" --home "$warehouse" \
  sessions export "$session" --output "$file" --include-chat \
  --confirm EXPORT_REVIEW_DIGEST
```

The new file is private and existing files are never overwritten. Keep it
outside both session stores, in a directory you own that other users cannot
write. For another installation, transfer it privately and give the receiving
operator a local, owner-only copy with a single link. Only local files are
accepted. Compare `file_sha256` with the sender's receipt.

```sh
soulsteads-harness --config "$destination_config" --home "$dispatch" \
  sessions import "$file"
```

Review the full text again. Verify `destination.agent`, `home`, `project` and
`model`. To use a subdirectory permitted by the receiving profile, add
`--workspace /absolute/subdirectory` when reviewing, confirming and resuming.
The source cannot select a destination or grant a tool. Only confirm a
handoff from a known source. The digest checks for changes between preview
and confirmation. It does not authenticate a sender.

```sh
soulsteads-harness --config "$destination_config" --home "$dispatch" \
  sessions import "$file" --confirm IMPORT_REVIEW_DIGEST
```

Use the new `session_id` from the import receipt. Use `sessions rename`
to give it a local title. The default title is
`Imported conversation`. The first prompt you send gives the provider the
reviewed chat as a single untrusted reference. The receiving profile's
normal tool policy applies to new work.

```sh
soulsteads-harness --config "$destination_config" --home "$dispatch" \
  run --session NEW_SESSION_ID 'What was the parcel code?'
```

## Bounds and recovery

- A chat handoff contains 1 to 256 complete turns in at most 256 KiB of JSON.
  The source journal is limited to 16 MiB. Model context limits still apply
  when a new prompt is submitted.
- Use ordinary local conversations. A busy or interrupted journal, unresolved
  tool results, failed turns, changed instructions or grants, forked or
  previously imported history, delegation, goals, A2A and MCP profiles are
  outside this path. Chat transfer also excludes attached images, workspace
  excerpts and inline editor selections.
- A changed source, file, profile or destination can invalidate a confirmation.
  Read the new preview before proceeding. If a receipt was lost, inspect
  the output file or the destination session list before retrying.
  Each confirmed import creates a separate local conversation.
- The original journal stays in place. Use its original installation to
  inspect effects, tool evidence, approvals and interrupted work. Keep the
  transfer file only as long as needed.
