# Checkpoint continuity: one local-model pilot

This is a recorded experiment, not a feature guarantee for every provider
or workload. It asks whether a local model can retain a correction and exact
older evidence after checkpoint creation and owner loss. Keep the recorded
build, model, limits and outcomes together when interpreting the results.

## Controlled comparison

1. Seed the journal through the actual CLI with a scripted provider, then
   copy it into two disposable arms.
2. Compare unchanged history with two explicit, real-model checkpoints.
   Both arms use the same correction, exact evidence tools, output policy,
   and per-run limits.
3. Hold a third checkpoint in the checkpoint arm at the transport and kill
   its owner. Start a fresh CLI process for the final task.

Neither arm contacts an external model or runs generated code.

Recorded with main `d1751abfb3c301ec539f807ad28710ab11b0c326`, a staged
Linux x86-64 debug CLI, and Qwen2.5-1.5B-Instruct Q4_K_M in llama.cpp b13411:

| Result | Full history | Two checkpoints after interruption |
| --- | --- | --- |
| Independently correct manifest | No: tool-call limit reached | No: completed reply omitted the exact route |
| Initial recovery input tokens | 5,246 | 3,431 |
| Total recovery prompt tokens | 24,368 | 12,007 |
| Total recovery completion tokens | 564 | 310 |
| Provider-reported cached input tokens | 17,666 | 8,633 |
| Model HTTP time during recovery | 131.9 s | 61.9 s |
| Successful writes in entire journal | 1 (before recovery) | 1 (before recovery) |
| Exact archived evidence available to a separate CLI reader | Yes | Yes |

The two checkpoint requests themselves used 3,523 prompt and 280 completion
tokens, with 120 cached prompt tokens reported, and took 45.9 s of model HTTP
time. The interrupted third request was not forwarded. No length-stop was
observed. No paid cost was measured. Reported token and cache counts are from
this local server; cache and timing are not controlled measurements.

The fresh process selected the last committed checkpoint, and the original
receipt and evidence stayed intact. That was **not** enough for a correct
answer. A successful run status, fewer input tokens, and even a successful
evidence read do not prove the model used that evidence. This single pilot is
not a quality comparison and does not qualify checkpoints for durable goals,
ACP, A2A or child sessions. Test a stronger model and separate held-out tasks
before choosing a policy on this evidence.

## Reproduce

Start the exact local model and point the fixture at the literal loopback
endpoint. Exit 1 indicates that at least one arm did not produce a correct
manifest; it still prints both measurements after successfully completing the
harness checks. Each recovery starts with its own workspace copy of the same
seed bytes. The checkpoint arm must record the expected selection for the
final run's first request, and the captured first request must carry that
recorded summary; earlier selections do not count. The pilot results in this
document predate these additional controls.

Run the deterministic controls with a real CLI without a model server:

```sh
CHECKPOINT_HARNESS=/path/to/soulsteads-harness \
  python3 -B tests/fixtures/test_checkpoint_continuity.py
```

For a real-model reproduction:

```sh
llama-server --model model15.gguf --alias local --host 127.0.0.1 --port 18092 \
  --threads 4 --ctx-size 12288 --parallel 1 --jinja \
  --temp 0.4 --repeat-penalty 1.18 --dry-multiplier 0.8 --seed 42
python3 -B tests/fixtures/real_checkpoint_continuity.py \
  /path/to/soulsteads-harness http://127.0.0.1:18092/v1
```

- GGUF revision: `91cad51170dc346986eccefdc2dd33a9da36ead9`; SHA-256:
  `6a1a2eb6d15622bf3c96857206351ba97e1af16c30d7a74ee38970e434e9407e`.
- llama.cpp Ubuntu archive SHA-256:
  `8e847516eed1f63fdb10921594470212d9c62cedcbeda764b3d0e4914c559dd9`.
- Staged CLI SHA-256:
  `df7a982aae58a45a8d2f163f78ffba0b8695fecf9a7cdcaf6b1a2c5c3e20e8c7`.
- Fixture SHA-256:
  `838fb1f988f6c3cb9eb7140736cf52ac841d7c91afb1e3cf9311e631a5107df2`.

## Follow-up: read-only recovery

Run the same fixture with `--read-only-recovery` to narrow both recovery
arms to `session_search` and `session_read`. The scripted seed can still
record the one original write. This controls whether access to write tools
was distracting the model without granting new authority on resume.

The same binary, model, and server settings produced these measurements:

| Result | Full history | Two checkpoints after interruption |
| --- | --- | --- |
| Independently correct manifest | No: reply did not contain a manifest | No: route was empty |
| Initial recovery input tokens | 4,821 | 3,003 |
| Total recovery prompt tokens | 9,746 | 10,579 |
| Total recovery completion tokens | 175 | 261 |
| Successful or attempted writes during recovery | 0 | 0 |

The two checkpoints cost 3,523 additional prompt and 280 completion tokens.
Both runs reported ordinary completion despite the wrong result; verified
source bytes remained readable without model inference in both arms. Even
with the smaller *first* prompt, the checkpoint arm used more recovery input
over the whole turn. This is another negative pilot, not proof that narrower
tools or checkpoints improve effectiveness. The updated fixture hash is
`213d6b8beaadd3076720b9373de5db91ef271f84244b75c029691c4b951f1fe0`.

## Stronger model: one positive read-only run

With Qwen3-4B Q4_K_M on the same read-only recovery case, **both arms produced
the exact expected manifest**. The checkpoint arm did not initially receive
the route in its prompt; it fetched the original evidence and used the
corrected ceiling of 17. A fresh CLI reused the latest committed checkpoint
after the earlier owner was killed during the third attempt. Offline
readback still matched byte-for-byte, and neither arm attempted or applied
another write.

| Result | Full history | Two checkpoints after interruption |
| --- | --- | --- |
| Exact manifest | Pass | Pass |
| Recovery model calls | 3 | 3 |
| Initial recovery prompt tokens | 4,814 | 3,184 |
| All recovery prompt tokens | 16,032 | 11,136 |
| Recovery completion tokens | 237 | 237 |
| Provider-reported cached recovery input | 10,130 | 7,559 |
| Recovery model HTTP time | 189.0 s | 118.5 s |

The two checkpoint requests additionally used 3,752 prompt and 662
completion tokens (120 cached input tokens), and 139.2 s of model HTTP
time. Included in the totals, checkpoints used 14,888 versus 16,032 prompt
tokens, but added generation and took longer overall (257.7 versus 189.0
seconds). These times are observations on one host, not controlled latency
or cost claims. No length-stop was observed in the measured requests.

The model was the official [Qwen3-4B GGUF](https://huggingface.co/Qwen/Qwen3-4B-GGUF)
revision `bc640142c66e1fdd12af0bd68f40445458f3869b`, file SHA-256
`7485fe6f11af29433bc51cab58009521f205840f5b4ae3a32fa7f92e8534fdf5`.
Use the same archived llama.cpp and staged CLI as above. The observed
server run used six threads, the `--read-only-recovery` arm setting, and
`--reasoning-budget 0 --chat-template-kwargs '{"enable_thinking":false}'`.
The fixture was unchanged apart from extending the three time bounds for
CPU-only inference: provider timeout 145→285, run deadline 160→310, CLI
subprocess wait 170→320 seconds. That derived fixture SHA-256 was
`5ee363b1b154ac7446fb0b28cf1051fdf2a3de85e6daac7ba5ae2c9c4b622591`.

This proves recovery for one controlled fixture on this model, not a
general gain or readiness to enable durable-goal compaction. Use separate
held-out tasks and measure total cost against accuracy before promotion.
