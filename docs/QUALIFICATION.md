# Recorded qualification and preview limits

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

This is an evidence index for particular recorded fixtures and local-model
runs. It is not a blanket claim that every combination of editor, model,
platform and recovery path has been validated. Read the observed result and
limit together, then use the matching guide for your intended candidate.

## Installed Linux with real local models

Two distinct local Chat Completions models each ran one synthetic CLI restart
case and one scoped MCP case. A separate A2A case used one model as coordinator
and the other as reviewer. These five cases used 16 requests with a
512-token completion limit per request and no retry or fallback.

| Path | Observed result |
| --- | --- |
| CLI restart continuity | Both models wrote the stock report once. After process interruption, a fresh process resumed the same journal, used the earlier handoff code and wrote one separate dispatch. The shortfalls were 8 and 13. Each journal kept the original prefix and recorded `failed`, then `completed`. |
| Strict stateless MCP | Both models made one scoped read before producing the exact required line. The outputs were `Catalog: Gate D26 opens at 07:14.` and `Catalog: Gate K53 opens at 09:28.` |
| Independent A2A review | One approved send, one reviewer-local read and one correlated operator `GetTask` passed. The reviewer returned `INSPECTOR-R27 DISPOSITION HOLD; expected 52; observed 46.` The required line was `INSPECTOR-R27 HOLD. Expected 52; observed 46.` The strict case remains unqualified, including journal parity across readback. |

The [scripted A2A](../tests/fixtures/independent_a2a.py) and
[scripted MCP](../tests/fixtures/nh4_mcp_read.py) checks cover separate
transport controls. An earlier real-model MCP case delivered the exact
fact and missed the `Catalog:` format. The two cases above used a revised
prompt that specified the required line.

## Preview limits

- The exercised platform is Linux x86-64 with local workspace and state.
  Provider, editor and protocol compatibility is limited to the recorded
  cases and the [documented protocol subset](PROTOCOLS.md).
- Workspace path checks apply to built-in file tools. Command sandboxing
  requires explicit configuration. MCP servers run with their configured
  process authority. See [workspace and command limits](OPERATIONS.md#workspace-and-commands).
- Inspect actual effects before resuming an interrupted mutating task.
  Unknown effects need an explicit acknowledgement. Local usage records
  provide an [admission threshold](OPERATIONS.md#context-checkpoints-and-usage).
- Independent A2A peers use configured loopback addresses or HTTPS URLs and
  explicit send approval. Network transport tests use local certificates and
  synthetic models. The operator can recover receipts and read known task IDs. An
  agent may also be granted explicit `a2a_get_task` or `a2a_wait` tools.
  Real-model delegated teams and integrated long-context recovery remain
  outside the recorded live qualification.

## Pinned web

An installed run with a scripted model retrieved public CPython documentation.
The citations were checked against independent HTTPS downloads. See the
[pinned-web guide](PINNED_WEB.md) for the loopback and public-source fixture commands.

## Real local model and durable Workboard recovery

The optional recovery fixture uses two actual local binaries and a
tool-capable model. It creates a temporary Workboard database and workspace,
allows a single file-writing tool, and terminates the coordinator only
after the write has been recorded. It checks that a new process waits
without inference, only succeeds after independent approval and fresh
Workboard readback, and produces one verified goal journal record.

Run with the locally installed candidate and your chosen model assets:

```bash
python3 tests/fixtures/real_goal_recovery.py \
  --harness /path/to/soulsteads-harness \
  --workboard /path/to/soulsteads-workboard \
  --llama-server /path/to/llama-server \
  --gguf /path/to/model.gguf \
  --source-commit "$(git rev-parse HEAD)"
```

The tested pairing was Workboard v0.4.0 and llama.cpp b13411 running
Qwen2.5-0.5B-Instruct Q4_K_M. The held follow-up transport is a fixture; the
model's first tool call and the Workboard review are real. Nothing remote is
changed and no real account is required. Supply the commit used to build
the binary, not the fixture branch's commit if they differ; the script
reports both the supplied source pin and measured binary/input digests.

To use an existing approved local endpoint, replace the `--llama-server`
and `--gguf` arguments with `--provider-base-url http://127.0.0.1:8000/v1`
and `--model YOUR_MODEL`. Add `--verify-mcp` to check a disposable keyed
Workboard server before the recovery run. That check verifies the default
schema rejection, admission at the measured byte limit, and the absence
of the temporary Workboard key in provider requests. A local synthetic
reply terminates each discovery check. The recovery tool call still uses
the selected real model.

In a real Qwen terminal run, Harness showed Workboard's 35,930-byte schema
above its 16,384-byte limit. At the measured limit, the operator approved
one `issue_get` and checked the synthetic result. The fixture issue
retained its original revision and contents.

Use the JSON receipt as the manual-resume H0 baseline for roadmap #97.
The disposable reviewer hashes the artifact independently and rejects a
same-named, plausible but byte-different file. Workboard rejects a stale
revision of the review before accepting the current one. After the fresh
review marks the issue done, leave the session alone for the observation
window: offline status still says waiting and the journal is unchanged.
Only the explicit resume verifies the result. The receipt distinguishes
provider requests (including the held request), actual model responses,
tool writes, operator interventions, and the bounded observation interval.

This does not prove foreground wake, general artifact correctness, Codex,
a remote reviewer, different models, or the full roadmap. Run
`cargo test --locked --test goal_boundary` alongside it for the ordinary-run,
budget/cancellation, concurrency, and synthetic unknown-effect controls.
