# Qualify a foreground Workboard goal

This developer qualification checks a single waiting owner and a real
independent local Workboard review. You need the exact Harness and Workboard
binaries, a local llama.cpp server binary, a compatible model file, and Python.
It creates disposable state, not a production goal.

## Run the controlled and model-backed checks

Use `cargo test --locked --test goal_boundary` for the controlled readiness,
concurrent admission, revocation, signal and unknown-effect cases. For the
foreground path with real review and a real local model:

```bash
python3 tests/fixtures/real_goal_foreground.py \
  --harness /path/to/soulsteads-harness \
  --workboard /path/to/soulsteads-workboard \
  --llama-server /path/to/llama-server \
  --gguf /path/to/model.gguf
```

## Success criteria

The fixture arms a single correction before waiting. A disposable independent
Workboard reviewer makes the child actionable, verifies the written bytes and
approves the exact current submission. The same Harness session has no stdin
and must finish after fresh readback. The provider transport holds one real
model response so the review timing is repeatable; it does not fabricate a
model response or force a tool choice. This qualifies foreground follow-through
only, not restart of the follower, unattended services or upstream Codex.
