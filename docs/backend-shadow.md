# Compare eligible agent backends

Use `backend-shadow` to compare named runners before a task. This command reads one JSON object on stdin and prints a decision record. It never dispatches work, grants access, selects a model endpoint or writes session state. Existing sessions and manual runner choices are unchanged.

From a source checkout with the CLI installed, try the offline example.

```sh
soulsteads-harness backend-shadow < examples/backend-shadow.json
```

Expect `local-fast` with reason `cost_then_latency`. The remote profile is excluded for privacy. The baseline picks the cheapest qualifying profile, breaking ties by lower latency and then ID. Costs use millionths of one common currency per task. These are operator estimates. Keep actual spending limits in the execution layer.

## Supply a trusted snapshot

Use the [example](../examples/backend-shadow.json) as the input contract. The caller owns the data and its freshness. Keep task text, credentials and user content out of this record. Use at most 12 profiles and 64 KiB. Profile IDs and revisions use 1–80 ASCII letters, digits, dots, underscores or hyphens. Use a revision that changes whenever the profile or its authority changes.

- Set `stage` to `profile`, `plan`, `diagnose`, `review` or `retest`. The profile’s complexity ceiling must cover the request at `routine`, `standard` or `difficult`, in that order.
- Use `required` to select from `structured_output`, `tool_use`, `mcp_tools`, `session_correlation` and `browser`. Set `available` to false when health is unknown or stale.
- Set `local_only` only when all data destinations, including Router retries, stay local. Cloud candidates require explicit `allow_cloud`. The operator must enforce that policy separately at dispatch.
- To evaluate a manual choice, add `"manual": "local-review"`. For an existing session, pass its previously stored recommendation as `"pin": {"id":"local-review","revision":"r2"}`. A blocked choice, conflicting override or changed pin returns a null recommendation. The caller supplies the pin on every continuation.

## Compare local model advice

Optionally pass `--vela-port PORT` for an operator-approved Vela loopback listener. With multiple eligible profiles and no override or pin, Harness sends only anonymous categorical and numeric features. No profile IDs or revisions are sent. Platform checks the listener’s reported deployment readiness and compatibility and validates its response; this is not independent attestation of the model artifact. Unavailable services, malformed responses and uncertain decisions produce no recommendation. Compare the result with the offline baseline. The command never retries via a cloud service.

Invalid input exits unsuccessfully. A valid record with a null recommendation is a completed observation. Keep the decision alongside the actual assignment and its result. Recheck permissions and profile revision at dispatch before using any advice.
