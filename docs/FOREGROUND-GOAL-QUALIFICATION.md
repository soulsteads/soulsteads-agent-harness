# Qualify a foreground Workboard goal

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

The fixture arms a single correction before waiting. A disposable independent
Workboard reviewer makes the child actionable, verifies the written bytes and
approves the exact current submission. The same Harness session has no stdin
and must finish after fresh readback. The provider transport holds one real
model response so the review timing is repeatable; it does not fabricate a
model response or force a tool choice. This qualifies foreground follow-through
only, not restart of the follower, unattended services or upstream Codex.
