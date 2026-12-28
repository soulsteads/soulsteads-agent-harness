# Team-scoped native session receipt (test-only reference)

A managed assistant should retain the identity of an admitted task and its native session without giving a remote caller authority to open arbitrary local journals, expand tool grants, choose a working directory or relaunch an uncertain delegated effect. This proposal tests a small metadata boundary. It is **not a distributed Harness runtime, authentication implementation, sandbox, production journal change or database migration**.

## Existing published and source behavior

Source audited at `b3b12b67696069a66247c0c8cb556d9a767a2ad2` and official [Harness v0.3.0](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.3.0) tag commit `83362bfecdc0f75c77616d772f115a5956c30812`. The native source files below and existing delegation tests are byte-identical between these snapshots. The current documentation has been reorganized separately.

| Existing native mechanism | Scope and limits |
| --- | --- |
| [Session journal](../../src/journal.rs) | Local per-agent JSONL with per-record fsync, exact session identity, recorded workspace/tool grants, unknown effects and torn-tail checks (lines 1–19, 326–347, 549–649). A missing outcome is not permission to repeat a tool. |
| [Offline child inspection](../../src/journal/children.rs) | Parent journal establishes child evidence, not arbitrary path authority (lines 1, 397–551). Missing records, uncertain runs or an unconfirmed completion remain unknown (594–642). |
| [Delegation](../../src/engine/delegation.rs) | Operator chooses child profile, paths and narrowed tool grants; task-only delegate input cannot expand grants or select authority (61–167, 443–448). Existing [delegation tests](../delegation.rs) exercise uncertain process loss without relaunching (454 onward). |
| [Durable goal](../../src/engine/durable_goal.rs) | Blocks unknown effect; exact `/retry` eligibility after transport interruption requires recorded submission receipt and known effects (294–319, 334–417). [Goal verification](../../src/goal.rs) reconstructs authority from exact receipt evidence, not browser observation (580–611, 691 onward). |
| [Goal worker](../../src/goal_worker.rs) | Explicitly enrolls an existing waiting goal, private journal check, owner/control locks, pinned policy and workspace identity, no automated recovery of ambiguous effects (149–188, 300 onward). |
| [Workboard team goal](../../src/goal/team.rs) | Native writer scope is restricted to exact assigned epic and permitted operations; readback verifies the exact revision/effect, not an unconfirmed write (450–540). |

The [published personal vertical fixture](https://github.com/nullbog/soulsteads-test-plan/pull/4) demonstrated real Messaging/Harness/Workboard behavior after an authenticated HTTP client disconnect: explicitly configured goal, reviewed artifact and one completed result. That fixture did not qualify live ACP loss, automatic job dispatch, named human accounts, or cross-workspace native session authority.

These existing file and execution boundaries stay host-local. A future team control plane can carry **opaque metadata**, not raw transcript paths, configuration, credentials, a tool grant or remote execution authority. The future host must verify the actual parent backlink and native session reference using current host-approved identity, working-directory and tool policy. Never infer that this test grants such permissions.

## Run the reference tests

The standalone Rust test uses only the standard library and exclusively owns a disposable private temporary directory and a tiny fixture-only event file. It does not import the Harness runtime, open real Harness sessions, launch a child, use a provider, open a listener, execute a tool or command, acquire credentials, or create a production schema. No dependencies were added; direct compilation avoids building the native application. Use a Rust toolchain and Linux or macOS:

```sh
(
  test_dir=$(mktemp -d) || exit 1
  trap 'rm -rf -- "$test_dir"' EXIT
  rustc --edition=2021 --test -D warnings tests/team_session_receipt_contract.rs \
    -o "$test_dir/team-receipt-test" &&
  "$test_dir/team-receipt-test"
)
```

The file is also a normal Cargo integration-test target, but this change was qualified with the direct compiler only. Do not treat that as a full Cargo/native integration run.

## Proposed contract and acceptance cases

- A synthetic verified worker scope is workspace + worker + generation. A separate synthetic operator-approved reference fixes host, parent, child native session, working-directory reference and tool-policy reference. An exact task/goal binding must match both. The test uses opaque nonzero integer IDs to represent metadata; production IDs, verification and lifecycle are separate design work.
- Same task/goal labels in different workspaces do not alias. A sibling worker cannot read a task, and a mismatched parent, child, host, directory or policy cannot recover it. The same host-local child or attempt/receipt ID cannot attach to a different task; a parent may own multiple children only within its workspace.
- Record the attempt before the pure test counter increment. Exact confirmed and known-no-effect receipts are terminal. Missing or ambiguous observations are Unknown, never automatic retry. Reconciliation requires the exact binding and attempt and explicit known evidence; a different task or receipt cannot substitute.
- Close and reopen the actual fixture event file, fsync each metadata record, and compare state. Reopening with pending attempts first requires explicit stopped-owner recovery; a stale acknowledgment cannot confirm one. The Rust mutable ownership boundary prevents simultaneous open ledgers **within this fixture only**. An actual inter-process stop/lock/fencing protocol must be verified separately before production recovery. Recovery changes unresolved attempts to Unknown without launching anything. Preflight capacity for all markers, retain the recovery-pending gate until they all persist, and poison the in-process reference on a write failure. Actual bounded-capacity and injected second-marker failure negatives preserve the pending gate; a stopped reopen records each remaining unknown marker without replay.
- Revoked generation cannot read, recover, reserve, complete or relaunch old work after the same synthetic worker is reenrolled. A fresh grant, new task and new approved native reference provide the positive control. Previously committed effects are not erased. Torn fixture metadata is rejected without repair.

The actual executed tests use a temporary file and pure integer effect counter; they are Rust **reference-contract** coverage, not actual session/agent/tool reattachment, live-process interruption, power-loss testing, multiuser authentication, secure remote access, Workboard goal dispatch, distributed recovery, provider confirmation, or external exactly-once proof. Before any integration, validate the existing native journal and Workboard receipt under the real host's scoped authority, require safe ownership before recovery, and keep local same-UID trust distinct from genuine team/tenant isolation. No mandatory PostgreSQL or migration is proposed.
