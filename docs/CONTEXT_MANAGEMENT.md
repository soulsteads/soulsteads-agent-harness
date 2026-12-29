# Context management for long-running work

This page records the design and measurement method for context
management. It is for people evaluating a context policy, not for treating
the offline estimate as an exact token count. The operational controls are
described in [Context, checkpoints and usage](OPERATIONS.md#context-checkpoints-and-usage).

Harness should keep the working context small without losing information it
will need later. Optimize for correct task completion and recovery first, then
compare tokens, cache reuse, latency, and cost.

## Delivery order

1. **Measure the request.** Use the selected model's declared window and output
   reserve. Share estimates between checkpoint thresholds and offline preview.
   Count system instructions, tool schemas, and framing. Distinguish these
   estimates from provider counts and the hard message-byte limit. When using
   deferred tools, count the schemas sent on that model call, not every tool
   the agent is allowed to discover.
   A working request's output reserve never increases an existing narrower
   provider or extra-body cap. A bounded tool-free summary cannot carry a
   working tool choice.
2. **Keep raw evidence recoverable.** Give the model short, useful excerpts
   and references for older large results. Reload exact evidence only when
   needed, subject to the same session ownership and tool permissions. Keep
   recent messages, newer corrections, and complete tool exchanges intact.
3. **Checkpoint completed work.** Keep the journal and approval state
   authoritative. Never use a summary as proof of a completed action. Compare
   bounded background segment summaries to the current checkpoint path only
   after recovery and evidence recall work. Reuse a stable prompt prefix when
   the model and authorization allow it.
4. **Qualify each entrypoint.** Exercise CLI, ACP, A2A, and owned children with
   the same context policy and their existing admission rules. Charge child
   work to the shared budget without copying the full parent transcript.
   Leave automatic checkpointing for durable goals disabled until specifically
   qualified.

## Benchmark

Run paired trials on the same repository and model with the existing and
candidate policies. Include a short task, a task with large tool results and
dependent follow-ups, and a task that crosses at least two checkpoints.
Interrupt checkpoint creation, restart, and require the latest correction,
exact older evidence on demand, no split tool exchanges, no repeated completed
write, and no bypassed approval. Separate deterministic transport fixtures
from installed local-model results.

Record task completion, recovery correctness, provider context rejections,
checkpoint/refetch counts, end-to-end time, and reported cached and uncached
usage. Report unavailable usage as unknown. A policy that saves tokens but
fails a correctness gate is not an improvement.

### Local calibration, not a tokenizer guarantee

With a disposable local Qwen2.5-0.5B-Instruct Q4_K_M server, these were the
offline estimated / provider-reported input token counts for the same
planned and sent requests:

| Fixture | Estimated | Provider-reported |
| --- | ---: | ---: |
| Short, no tools | 453 | 84 |
| Longer, no tools | 1,343 | 301 |
| Short, scoped read/list schemas | 2,124 | 579 |

The estimate was deliberately conservative for these samples. It can
trigger a checkpoint early and is not a calibrated count for every model,
language, or payload. An observed multiplier is not a reason to lower
all estimates.

To repeat with the local CLI and an existing OpenAI-compatible,
literal IPv4 loopback server exposing alias `local`:

```sh
python3 -B tests/fixtures/context_estimate_calibration.py \
  /path/to/soulsteads-harness http://127.0.0.1:18097/v1
```

The sample used llama.cpp b13411 and [Qwen's published GGUF](https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct-GGUF)
at revision `9217f5db79a2`
(SHA-256 `74a4da8c9fdb…`).
The fixture's preview requests are local; the three working requests use
only the supplied loopback server. No token savings or model quality gain
is asserted.

[Full verification digests](../verification-digests.tsv) are indexed by the prefixes shown here.
