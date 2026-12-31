# Get a second opinion before applying a patch

Use a source build of Harness to check a proposed `edit_files` batch in
isolation. You decide twice. First you authorize sending the affected files
to a reviewer. Then you decide whether to apply the approved patch.

## Choose a reviewer

The author's profile needs a workspace, `edit_files` and permission to use
`read_file` without prompting. Keep both profiles and the private Harness
home outside that workspace.

Save a separate `reviewer.toml` with a different agent ID. Use your own model
and endpoint. This example uses a local Chat Completions endpoint.

```toml
[agent]
id = "reviewer"
instructions = "Check the requested behavior and flag unrelated changes."

[provider]
base_url = "http://127.0.0.1:8000/v1"
model = "review-model"
```

Use a tool-free profile with inline instructions, no workspace, no external
context or MCP servers, and a non-streaming provider without `extra_body`.
Remote endpoints require HTTPS. HTTP works on a literal loopback address.
You can use the same underlying model as the author. A different model can
give you another perspective.

## Select the proposal

When an agent asks to edit files, decline the batch to leave the working
tree unchanged. After the run ends, find its `attempt_id` in the matching
run's `tool_outcomes` under `show`. Look for `edit_files` with status `denied`.

```bash
soulsteads-harness --config author.toml --home STATE_DIR show SESSION
```

Replace the capitalized placeholders below with your home, session and
attempt IDs. Set the criteria to match your task. This shell function keeps
the same inputs for all three steps.

```bash
review_proposed_edit() {
  soulsteads-harness --config author.toml --home STATE_DIR workspace-edit verify \
    --session SESSION --attempt ATTEMPT --reviewer reviewer.toml \
    --criteria "Rename the setting and preserve all existing defaults." "$@"
}
review_proposed_edit
```

If you already have a [JSON edit request](OPERATIONS.md), replace
`--session SESSION --attempt ATTEMPT` with `--edits request.json`. Add
`--workspace /absolute/project` if the original run used a narrower project.

The **offline preview** shows the resolved reviewer base URL (including its path),
model, system instructions,
criteria and **complete before and after contents** of every touched file.
A new file has a null `before`. Check for sensitive text outside the changed
lines too. No model has received this preview. Stop here to keep it local.

## Request one review

Use the preview's `confirmation` value in place of `PREVIEW_CODE`.

```bash
review_proposed_edit --confirm PREVIEW_CODE
```

Harness copies only the affected inputs into a private temporary workspace,
applies the patch there, checks every resulting file against the preview
and removes the temporary workspace. Only a matching rehearsal proceeds to
one model request. The reviewer gets the previewed messages in a fresh
context with no tools. The author’s conversation and other files stay local.

Read the per-file findings and the exact edits. Treat the findings as model
output. If any file needs work, the command returns `changes_requested` and
exits unsuccessfully. Missing, duplicate, malformed or truncated decisions
also stop the review. No live files have changed.

## Accept or leave the patch unapplied

Only a unanimous `reviewed` result supplies an `acceptance` code. To apply
the reviewed bytes, use that value in place of `ACCEPTANCE_CODE`.

```bash
review_proposed_edit --accept ACCEPTANCE_CODE
```

Acceptance runs locally and consumes the receipt once. The review ID doubles
as the recovery ID. The normal [edit recovery and undo](OPERATIONS.md#undo-a-reviewed-edit)
rules apply. A multi-file write can be incomplete. Inspect the recovery
record after an interruption before deciding what to do next.

The receipt binds the edit and original file identities, both profiles,
resolved destination, criteria, home and any selected session snapshot.
Changed inputs require a fresh review. Harness never resumes the author’s
session or changes its original decision. It refuses executed calls, policy
denials, uncertain effects and open or incomplete session journals.

This opt-in CLI workflow leaves ordinary edit approvals unchanged. It checks
the exact patch and asks for a model opinion. It does not execute project
code, run tests, commit files or establish correctness. Review messages are
limited to 256 KiB or a lower configured context byte limit. Oversized inputs
are refused in full. Keep the home private and outside untrusted write access.
