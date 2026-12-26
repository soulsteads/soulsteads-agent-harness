# Publish and verify Workboard team artifacts

Use this example when two assigned workers produce small contributions for a
durable lead. The helper publishes exact bytes from each worker, reads back each
owning receipt, and stages the approved implementation for the lead. A reviewer
can check both contribution references and the lead’s current file before making
a revision-specific decision in Workboard. A newline change is a byte change.

The operator runs the stages alongside existing Harness commands. Each worker
has a separate native session, Workboard identity and workspace. Harness owns
the lead’s [durable goal](../../docs/WORKBOARD-GOALS.md) and same-session
recovery. This example uses separate assignments, with no embedded delegation,
persistent process, automatic approval, or new Workboard interface.

## The team workflow

| Who | Responsibility | Recorded handoff |
| --- | --- | --- |
| Implementation worker | Produce only its assigned implementation artifact | Exact pending submission receipt |
| Testing worker | Produce separate expected values or test evidence | Its own exact pending receipt |
| Independent reviewer | Review each current child before the lead stages the contribution, then evaluate the parent | Revision-specific Workboard decisions |
| Lead | Read approved child receipts and submit its own current artifact under the durable goal | Parent submission and approved evidence |

The helper stages and checks bytes; the independent reviewer still owns
the evaluator and decisions. No one shares a session, workspace or tool
credential.

## Set up a disposable job

1. Use Python 3.9 or later on a Unix system with ordinary file permissions and
   installed Harness and Workboard. Use an authorized Workboard over HTTPS or
   numeric loopback HTTP. Create one epic assigned to a lead and two direct
   child tasks assigned to distinct workers. Move the epic to in progress and
   the child tasks to ready. Keep an independent fourth actor for review.
2. Copy [plan.example.json](plan.example.json) into a private operator
   directory, then fill in your origin, keys, actors and numeric issue
   `created_at` values from authenticated Workboard issue details. Set up
   the three disjoint artifact directories relative to the plan. Give each
   native worker only its own workspace and Workboard MCP credential.
   Keep the plan and later receipt files outside the model workspaces.
3. Load the separate role and reviewer keys into the environment variables
   named by the plan. Pass only a role’s own credential to its native launch.
   In the helper process, use the environment expected by the chosen stage.
   The lead uses the separate viewer and writer credentials in the existing
   durable-goal guide. Workboard keys carry the existing coordination
   privileges of their registered actors. Keep them and lease tokens out of
   plans, prompts, command arguments and transcripts.

Only publish material already authorized for anyone who can view the board.
The helper uses Workboard’s evidence summary to carry one UTF-8 file up to
2 KiB per role and checks a 4 KiB aggregate limit. It rejects symbolic links,
hard-linked sources, traversal and overwrites. Use the example with stable,
operator-controlled directories. Use a separately authorized artifact
transport for private or larger artifacts.

## Publish, stage, and review

### 1. Run the workers and publish the receipts

Launch each worker with a separate Harness profile and state home. Ask it to
claim its specific ready issue using Workboard, produce only the configured
file and stop. Wait for the worker to finish. The publisher will submit the
file, so the worker does not issue its own submission. For a synthetic
exercise, use an implementation task to draft a fixed arithmetic function and a
test task to produce independent expected values.

From the operator directory, set `TEAM_TOOL` to the absolute path of
`examples/workboard-team/team.py`. Use each child’s exact current claim revision,
here shown as 3. In this shell recipe, successful receipts are installed
exclusively in the private operator directory. Keep them through parent review,
and choose a fresh filename for each superseding publication.

```sh
save_receipt() (
    umask 077
    receipt=$1
    shift
    case "$receipt" in ''|.|..|*/*) exit 1 ;; esac
    if [ -e "$receipt" ] || [ -L "$receipt" ]; then
        printf 'Receipt already exists: %s\n' "$receipt" >&2
        exit 1
    fi
    tmp=$(mktemp ./.team-receipt.XXXXXXXX) || exit 1
    trap 'rm -f -- "$tmp"' EXIT
    python3 "$TEAM_TOOL" --plan plan.json "$@" > "$tmp" &&
        python3 -c 'import os, sys; os.link(sys.argv[1], sys.argv[2])' "$tmp" "./$receipt"
)

save_receipt implementation-receipt.json publish implementation --revision 3 &&
    save_receipt testing-receipt.json publish testing --revision 3
```

### 2. Independently review children and stage the lead's file

A `published_pending_review` receipt identifies the owning Workboard submission.
Complete both receipt saves before reviewing either child. The helper can
recover a publication receipt only while that exact submission remains pending.
The reviewer independently checks and approves each current child, then closes
it using Workboard. The helper requires those actual approvals from the
configured reviewer before staging. Stage once while the lead epic is in
progress and has no submission. The lead file must be absent.

```sh
python3 "$TEAM_TOOL" --plan plan.json stage \
  --implementation-receipt implementation-receipt.json \
  --testing-receipt testing-receipt.json
```

### 3. Run the lead and check its current submission

Start the lead with its normal Harness Workboard goal config and a file grant
for its own workspace. Configure the lead’s artifact manifest to cover the
staged file name, in this example `invoice.py`. Have the lead read each current
child receipt through Workboard and submit the exact digest of its own file.
On Linux, the lead can opt in to [one foreground recovery](../../docs/WORKBOARD-GOALS.md#recover-one-foreground-owner-loss-on-linux)
with `run --recover-once`. Start only the lead in that supervisor. Keep its
file grants scoped to its own workspace and use the native Workboard writer.
The reviewer can supply the digest of exact proposed bytes in a correction
when the lead has no configured hashing tool.
Include one evidence entry per child, with the issue key as `reference` and the
following exact `summary` format, using the actual values from Workboard:

```text
submission 00000000-0000-0000-0000-000000000000 sha256 0000000000000000000000000000000000000000000000000000000000000000
```

For each parent review, use its current submission ID and issue revision.
Run an independent evaluator on the lead’s approved local file and compare its
digest to the helper’s output. Immediately before recording a decision, check
the same exact parent and both current children:

```sh
python3 "$TEAM_TOOL" --plan plan.json check-review \
  --implementation-receipt implementation-receipt.json \
  --testing-receipt testing-receipt.json \
  --submission "$PARENT_SUBMISSION_ID" --revision "$PARENT_REVISION"
```

`checked_review_pending` means the identity, current child approvals and file
digests matched. The helper does not run your evaluator or record a decision.
Use the reviewer account to request changes or approve that exact submission
in Workboard. The child checks and the parent decision are separate operations.
Coordinate board writers and stop for reconciliation if the inputs can change
between them.

### 4. Reconcile a rejection before making a correction

After a rejection, the lead reads the owning epic and confirms that the
rejection still applies to its exact current submission and assignment. Using
the current issue revision, it transitions the epic to `in_progress` once.
It reads Workboard again to confirm the reopen and obtain the new issue
revision. Only then does it apply the correction, hash the updated file and
submit against that confirmed in-progress revision. If a command is refused
or its effect is uncertain, read the current issue and reconcile the result
before making another mutation. Run the evaluator and `check-review` again
with the corrected submission ID and revision before deciding on approval.

## If a stage stops

- **Publication response lost.** Keep the exact role, claim revision, file and
  plan. Preserve any receipt already saved. If no receipt was installed, use
  the same role and claim revision with `--receipt-only` and a fresh filename.
  For example, `save_receipt implementation-recovered.json publish implementation
  --revision 3 --receipt-only` reads and saves an exact pending submission
  without sending another publication. If that read cannot confirm the effect,
  inspect Workboard with the owning actor. An already reviewed or closed
  publication requires operator reconciliation with its owning history.
- **A child is missing, canceled, reassigned or superseded.** Staging and
  pre-review checks stop. Obtain fresh work and a fresh approval for the
  affected child through normal Workboard transitions. Re-pin its receipt and
  submit a new parent revision citing the verified current children.
- **Lead process unexpectedly exits during pending review.** Inspect with
  `goal-status`. A running `--recover-once` supervisor can reattach its one
  eligible owner to the same review wait. Otherwise use the original workspace,
  config and state, and follow
  the existing [same-goal resume](../../docs/WORKBOARD-GOALS.md#resume-the-same-goal)
  instructions. Starting a replacement lead can break ownership and budgets.

The fixed stages can also run inside a reviewed operator-owned one-shot
launcher that chooses the profiles, invokes the independent evaluator and
handles any permitted recovery. Keep the helper and operator inputs outside
model grants. The public example does not start sessions or grant tools.
