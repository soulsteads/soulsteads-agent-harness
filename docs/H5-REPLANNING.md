# H5: compare replanning at the same budget

This controlled developer comparison measures whether a replanning
instruction repairs an artifact under the same budgets and permissions.
Judge it using the external JSON oracle and measured provider requests,
rather than a more persuasive sounding plan.

The runner tests Harness at its native CLI entry point. It starts each arm
with the same incorrect artifact and the same concrete failure message. A
neutral continuation instruction is compared with a prompt that asks the
model to diagnose the mismatch and adjust its next step. Both get the same
model, grants, two tool calls, three requests, 192 generated tokens per
request, and time limit. The loopback recorder counts actual requests and
usage; it does not treat a longer response or plan rewrite as progress.

An independent oracle reads the resulting JSON outside the Harness session.
It checks both the repair and all unaffected fields, including JSON value
types, and rejects duplicate keys at any depth. No model-generated code is
executed. Fixture files, journal,
and tools are confined to disposable directories. The test records a
normal CLI completion with an incorrect artifact separately from a verified
repair; ordinary Harness does not promise an independent grader.

## Deterministic controls

Run against an installed or freshly built Harness binary:

```sh
python3 tests/fixtures/h5_replanning.py \
  --harness "$(command -v soulsteads-harness)" \
  --output /tmp/h5-control.json
```

The scripted peer intentionally leaves the original bug in the continuation
arm and fixes it in the replanning arm. Both say they are done. The expected
0/3 versus 3/3 proves the oracle distinguishes them and counts unsuccessful
completions; it is not evidence that replanning helps a model.

Run the negative controls against the same real CLI:

```sh
H5_HARNESS="$(command -v soulsteads-harness)" python3 -B tests/fixtures/test_h5_replanning.py
```

They check that an ambiguous artifact cannot pass and that an unsuccessful
write is not counted as applied.

## Local model comparison

Start your own OpenAI-compatible tool-calling model on IPv4 loopback,
freeze its server version, model digest, prompt template and seed, and pass
only its local port and model alias:

```sh
python3 tests/fixtures/h5_replanning.py \
  --harness "$(command -v soulsteads-harness)" \
  --backend-port 8715 --model h5-local --output /tmp/h5-local.json
```

The fixture connects only to literal loopback, not a cloud provider, and does
not take credentials. The report records the binary and fixture digests,
per-case independent verdict, CLI outcome, write attempts, applied writes, elapsed time, and
per-request usage (unknown if omitted). The server/model should not itself
forward requests upstream.

An applied write requires a successful journal result for the same run and
attempt. The independent artifact verdict is separate from both counts.

This pilot measures **prompt-directed replanning** on three cases, not
adaptive reasoning effort. The main binary used for the pilot lacks #82's
adaptive effort configuration; even a requested effort field does not show
that a server honors it. Before calling H5 qualified, use a candidate that
supports the bounded #82 wire policy and a locally validated backend, then
compare fixed and adaptive effort on a separate held-out corpus at an equal
total budget. Track verified completions, false successes, repeated effects,
nudges, escalations, and actual latency/usage; do not tune the policy on the
qualification cases. Keep the three-case pilot as an oracle regression.

## First pilot result

**Recorded build:** Harness source
`d1751abfb3c301ec539f807ad28710ab11b0c326`, local Qwen 1.5B GGUF.

| Metric | Simple continuation | Targeted replanning |
| --- | ---: | ---: |
| Model requests | 6 | 6 |
| Hidden checks passed | 0/3 | 0/3 |
| Ordinary CLI runs marked completed | 3/3 | 3/3 |
| Recorded write attempts | 1 | 1 |
| Generated tokens | 266 | 370 |

The original pilot did not separately count successful writes. Neither
arm produced a verified gain. The arms were interleaved at the same caps,
but cache reuse makes elapsed times unsuitable as a speed comparison.

Artifact pins for this run (SHA-256):

- Harness binary: `4897252ad87be64af677a8897afc497533c82a45e1c4c0a8871bba912bbac728`
- Qwen GGUF: `6a1a2eb6d15622bf3c96857206351ba97e1af16c30d7a74ee38970e434e9407e`
- llama-server b13411: `8dc3db711811faea25a880f30e41da3999694bfe89fd47ae4bd9e91ca02eb058`
