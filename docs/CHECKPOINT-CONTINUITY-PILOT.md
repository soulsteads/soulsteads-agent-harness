# Checkpoint continuity: one local-model pilot

The fixture compares an unchanged session history with two explicit,
real-model checkpoints. The initial journal is seeded through the actual
CLI with a scripted provider, then copied. Both arms get the same latest
correction, exact evidence tools, output policy, and per-run limits. A third
checkpoint in the checkpoint arm is held at the transport and its owner is
killed. A fresh CLI process runs the final task. Neither arm contacts an
external model or runs generated code.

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
harness checks.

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
