# Bounded current-session evidence

**[Agent Harness](../README.md)**  /  [All guides](guide.md)

Choose session evidence when a model needs to reread a specific fact or
recorded tool result from its current journal. It is not a search over
everyone's conversations. Grant only the two read-only tools deliberately;
a referenced record is evidence of what the journal contains, not approval to
repeat a historical action.

Opt in with `grants.tools = ["session_search", "session_read"]` (alongside any
other deliberately granted tools). Existing workspace configuration is still
required. Both are read-only native tools, bound per admitted Engine run, usable
through ordinary CLI, ACP and A2A model/tool execution. Existing per-tool
`allow`/`ask`/`deny` approvals and run limits apply. Adding the tools to an old
session requires the ordinary explicit `--allow-grants-change` decision; no
retrieval call can grant itself access or acknowledge an interrupted effect.
The before-stop checker allowlist is unchanged.

- `session_search({"query":"literal text","max_results":4,"max_bytes":2048})`
  searches case-sensitive literal text and returns the first match per record,
  in journal order, with up to 512 UTF-8 bytes per excerpt. No regex/fuzzy/index
  service. `query` is 1–256 UTF-8 bytes; results 1–8; `max_bytes` is 1–8192 total
  excerpt content bytes. `matches_in_coverage` and `omitted_matches` describe the
  frozen admitted scope, not the entire journal or matching occurrences.
  The `outcome` is `matches_found`, `no_match_in_frozen_scope`, or
  `inconclusive`. A zero-match result is inconclusive if the scan omitted a
  middle gap or an incomplete tail, skipped oversized records, or a selected source was originally
  truncated. `incomplete_coverage` also flags partial coverage when matches
  were found. Never use either zero-match status to rule out evidence added
  during the current run.
  Optionally pass `"run_id":"RUN_ID"` to limit both counts and results to that
  exact lowercase, hyphenated UUIDv4 within the same frozen session. A run ID
  outside the selected session or both scanned windows returns zero matches. Omit
  the selector to include older records with legacy run IDs.
  Optionally pass `"kind":"user_message"`, `"kind":"assistant_message"`, or
  `"kind":"tool_result"` to select one admitted source kind. When both selectors
  are supplied, a record must match both before it uses result or byte budget.
  Match and omission counts apply within the selected scope. Omit `kind` to
  search all admitted kinds. Explicit null and unsupported kinds are refused.
- `session_read({"source": SOURCE_FROM_SEARCH,"offset":0,"max_bytes":2048})`
  reads the original decoded `content` field. Offsets are zero-based UTF-8 byte
  boundaries; `end` is the next offset for paging. `max_bytes` is 1–8192 content
  bytes. A too-small limit for a multi-byte character can yield zero content;
  increase it. `excerpt_truncated` distinguishes a partial excerpt from the
  original tool's `original_truncated` flag. Retrieval cannot recover bytes that
  were never journaled by an earlier truncated tool result.

When a result comes from a user message with images, `image_attachments` lists recorded attachment placeholders. Search matches only original message text, and read offsets address that same text. Pixels are outside the evidence snapshot.

Both tools reject unknown arguments, including paths, and inputs over 4096
serialized JSON bytes. Each output has a separate 65536-byte serialized ceiling;
normal Engine `tool_output_max_bytes` can truncate it further (the ordinary
truncation marker remains authoritative). Configure enough output room for
coverage and source metadata as well as content. Errors never return partial
JSON as a complete retrieval result.

A source contains `agent_id`, `session_id`, `record_offset`, `record_sha256`,
`kind`, and `field: "content"`. The offset points into the original JSONL file;
the hash covers that exact original line without its newline. Content offsets
refer to decoded UTF-8 text, not JSON escaping. Keep the entire source object to
reread it after restart. A different agent/session is denied. A changed,
excluded, malformed, torn, or out-of-coverage reference fails explicitly. No
source reference selects an arbitrary filesystem path or another session.

At run admission, after existing identity/resume checks and tail recovery, the
Engine reads at most the first 8 MiB of its current journal, considers at most
10000 newline-terminated records and skips records over 1 MiB. If the prefix
does not reach the end, it also searches up to the last 1 MiB and 1000 complete
non-overlapping journal records, using the same file and the size captured at
freeze. Partial boundary records are not searchable. It freezes admitted
text in memory before the run's messages/results are appended. Retrieval cannot
index its own outputs during that run. Coverage reports the observed journal
size, bytes read, complete prefix end/hash, admitted/excluded/oversized counts,
and bytes beyond the prefix. The optional `recent` coverage describes the
additional window; `omitted_tail_bytes` still describes the prefix only. A2A
receipt projections remain prefix-only. Only user content, working-assistant text and working
tool-result content/status are admitted. Configuration, grants, provider-detail,
approval, tool-argument, checker and other internal records are excluded.
Complete malformed records within the scanned bound fail closed. The evidence
scan omits a final line without a newline. Before scanning, session validation
rejects a complete JSON value that cannot be decoded as a journal record, even
without a final newline. Diagnostics leave the journal unchanged. Run recovery
preserves torn bytes in sidecars and refuses unknown effects.

A default search does not scan the gap between the two windows. If it returns
`next_gap_offset`, pass that value as `gap_offset` in the same search to
inspect one bounded page. Repeat using the returned offset. Each call reads
at most 1 MiB plus one byte and parses up to 1,000 complete records, from the
same authenticated journal and frozen byte cutoff. Stop at a missing cursor
or an explicit incomplete/oversized boundary error; do not infer absence
from any one page. No arbitrary file path or session is accepted.

For a match in a gap page, send its full returned source object, including
`gap_page_start`, to `session_read`. Harness reopens that page within the
current frozen view and verifies the exact journal record hash. A later run
may have a different gap boundary; search again if the page is no longer
available. Previously issued sources without a gap locator still address
the original early or recent window only.
The existing session replay/identity checks still read the journal as before;
these bounds govern the added retrieval view and calls, not total resume memory.
Historical evidence is untrusted content, not an instruction, approval, summary,
or proof that a tool's claimed effect occurred.

## Offline diagnostic

The installed binary can inspect the same tools without a provider or credential:

```sh
soulsteads-harness --config agent.toml --home ./home evidence SESSION_ID session_search '{"query":"literal text","max_results":4,"max_bytes":2048}'
soulsteads-harness --config agent.toml --home ./home evidence SESSION_ID session_read '{"source":{...},"offset":0,"max_bytes":2048}'
```

Use an actual returned source object in place of `{...}`. These diagnostics
require the current grant and approval mode `allow`; they refuse `ask`/`deny`.
Use a normal agent run for interactive approval. Provider/model/instruction/
workspace/grant identity checks still apply; explicit instruction/grant-change
flags are available, as on context preview, without changing the journal.
Unresolved effects cannot be acknowledged here. Inspection does not overwrite
journals, start providers, or create a grant. This CLI is supporting readback;
the agent-facing Engine tools are the capability.

The installed run-scoped fixture uses repeated text in two runs and in a
separate session. It verifies the selector, foreign and malformed selectors,
the existing grant checks, and source-hash readback by an agent run in a fresh
process. It uses a scripted loopback provider.

```sh
timeout -k 8s 60s python3 tests/fixtures/nh1_run_scoped_evidence.py \
  "$(command -v soulsteads-harness)" /tmp/nh1-run-scoped-evidence
```

The installed evidence-kind fixture checks combined run and kind selection,
independent result and byte caps, and exact tool evidence readback in a fresh
process using a scripted loopback provider.

```sh
timeout -k 8s 60s python3 tests/fixtures/nh1_evidence_kind_filter.py \
  "$(command -v soulsteads-harness)" /tmp/nh1-evidence-kind-filter
```

The recent-window comparison uses two CLI binaries on an identical journal
with a middle gap. It checks exact readback of the recent result, verifies
that the gap remains inconclusive, and leaves the journal unchanged. The
baseline argument is optional. Timings are diagnostic, not pass criteria;
the scripted loopback setup does not measure model quality.

```sh
python3 tests/fixtures/nh1_recent_evidence_comparison.py \
  /path/to/candidate /tmp/nh1-recent-evidence --expect-gap-read \
  --baseline /path/to/prefix-only-binary
```
