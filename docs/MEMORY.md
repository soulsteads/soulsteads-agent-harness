# Scoped local memory

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

By default, Harness does not read or write a memory source. To let one agent
search a curated set of project notes, add `"memory_recall"` to
`grants.tools` and configure the one local source:

```toml
[memory]
file = "project-notes.json"
scope = "project"
provider_endpoint = "http://127.0.0.1:1234/v1"
model = "local-model"
timeout_ms = 250
```

The file must be beside this config and outside the agent workspace. Make it
owner-only (`chmod 600 project-notes.json`); symlinks and files with multiple
hard links are refused. The source is a small JSON document:

```json
{
  "version": 1,
  "principal": "my-agent-id",
  "scope": "project",
  "entries": [
    {"id": "local-test", "text": "The offline verification task is cargo test --locked --offline."}
  ]
}
```

The principal must match `agent.id`; the effective workspace must match the
configured workspace. The recipient URL and model must exactly match the
configured provider identity. This mode connects directly, ignoring ambient
HTTP(S) proxies. It requires HTTPS for remote recipients; plain HTTP is allowed
only at a numeric loopback IP, not a hostname such as `localhost`. If you're
using a hosted model, that provider receives matched excerpts. Only add notes you want sent there. The grant
defaults to per-call approval. Use the normal CLI/ACP approval mechanism;
you can also set the existing `grants.approval.memory_recall` policy
explicitly. No external memory service receives the query.

The model can issue a literal, case-sensitive query (1–128 bytes) but cannot
choose another file, scope, principal, or provider. A read returns up to
three excerpts with record IDs and a source revision digest, bounded by a
2 KiB result cap. The source cap is 32 KiB and 64 entries, with a fixed clock
deadline per call. An unavailable, mismatched, or timed-out source does not
produce any excerpts or switch to another source. Retrieved text is untrusted
data: it cannot grant tools, alter permissions, or constitute approval.
Tool queries follow ordinary Harness logging. Successful raw results are not
stored in event text or the session journal, including compacted-session
working-history snapshots; subsequent requests in the current run may see
them. The snapshot replaces memory tool results with a receipt referring to
the separately recorded outcome. Model and user messages are still normal
session history: anything they quote or summarize may remain in that history. The
model provider may also have its own retention policy. Do not put secrets in
this memory source.

To revoke access, remove `memory_recall` from grants and remove its approval
entry. Resume with the normal `--allow-grants-change` acknowledgement.
Removing/replacing the source also takes effect on the next call, without
changing provider or source. A new process never reads the previous raw
recall payload from the journal; revoking cannot erase statements already
made in the chat or recall bytes already delivered to a model. Stop an
active run if you need it to stop using results immediately.

## Automatic recall and retention: design, not enabled

A separate `automatic_recall` opt-in could admit at most one bounded lookup
per new user turn, through the same source/principal/workspace/recipient
binding, with the same read-only approval floor. It should send a bounded
literal query derived from the current user's explicitly tagged request, not
from tool outputs, past conversations, credentials, or workspace files.
No match, timeout, or revoked scope should leave normal execution unchanged.
A request must not run automatically under an `ask` policy without a fresh
human approval. The live injection should remain typed untrusted context and
durably record only its outcome and source revision, never raw excerpts.

Retention needs a distinct, default-off operator grant for a named write
destination and retention window. If introduced, require separate user
authorization for an exact proposed entry, attach principal/scope/source
provenance, and provide deletion/revocation before enabling any writes.
This implementation has no retention config or tool and never writes a
memory entry.
