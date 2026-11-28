# Recorded qualification and preview limits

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
- Independent A2A peers use named loopback connections and explicit send
  approval. The operator recovers receipts and reads known task IDs.
  Automatic coordinator readback remains blocked on an isolated authority
  boundary for send receipts. Real-model delegated teams and integrated
  long-context recovery remain outside the recorded live qualification.

## Pinned web

An installed run with a scripted model retrieved public CPython documentation.
The citations were checked against independent HTTPS downloads. See the
[pinned-web guide](PINNED_WEB.md) for the loopback and public-source fixture commands.
