# Verify one local artifact

**Before starting:** pick one existing regular file under the workspace
root and an independently produced, trusted reference digest. This route is
useful for deterministic artifacts; it is not a general-purpose test runner
or semantic correctness check. The steps below show how to configure it and
how to verify again after an interruption without reopening completed work.

A local artifact goal lets Harness finish only when a workspace file matches
bytes you approved independently. It does not need Workboard, a Soulsteads
Agent Home installation, or a background worker. The model cannot submit
its own passing test or change the expected digest through a tool.

1. Run a trusted regression on a reference copy outside the agent workspace.
   Obtain the SHA-256 of the exact artifact that passed. On Linux use
   `sha256sum FILE`; on macOS use `shasum -a 256 FILE`.
2. Keep the Harness config and its session home outside the work directory.
   Use a provider and a small, scoped set of file tools as usual. Add the
   following to the config (replace the example digest):

   ```toml
   [goal]
   artifact = "greeting.json"
   sha256 = "REPLACE_WITH_VERIFIED_SHA256"
   ```

   For long tasks, you can [set a goal checkpoint policy](OPERATIONS.md#bound-context-for-a-durable-goal)
   before starting. Each tool-free summary spends one of the original
   model requests. Only a fresh artifact read can satisfy this goal.

3. Start a run with your task. Save its session ID from the events. After a
   process interruption, reattach explicitly without entering the task again:

   ```sh
   soulsteads-harness --config agent.toml run --session SESSION_ID --resume-goal
   ```

## Interpret the verification result

A matching file completes readback without a model request. A previously
verified artifact can be checked again after the original work deadline. This
uses the current invocation's bounded read timeout, does not append to the
session journal, and never reopens work or its budget. A mismatch before
completion gives the model a correction against its existing session history,
within the original limits and approvals. An unresolved tool effect still
blocks recovery. If a completed file changes, fresh readback reports it no
longer verifies and does not rerun work. `goal-status` is a journal read, not a
fresh artifact check. `goal-status SESSION_ID --format text` (or `--format
html`) reports the historical verifier scope after a recorded local digest
observation. The report does not expose the path or digest, recheck present
file bytes, start a new run, or require Workboard. Use the explicit
`--resume-goal` readback above for a fresh check of a completed goal.

The verifier reads one existing regular file, at most 1 MiB, under the same
workspace root as the file tools. It refuses symbolic links, hard links,
special files and unstable reads. It does not run shell commands, compute
semantic equivalence or certify what happens after the observation. Keep
the selected artifact and reference test independently controlled.
