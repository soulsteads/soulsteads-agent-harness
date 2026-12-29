# Working-model reasoning effort

If your working endpoint explicitly supports reasoning effort, you can
choose a fixed level or a bounded adaptive escalation. This setting changes
requests to the configured model; it is not automatic model selection or an
increase to the run's authorization and resource limits.

Reasoning effort is opt-in for the configured Chat Completions or
Responses working model. Leave out `[provider.reasoning]` to keep the existing
request shape.

## Fixed effort

Use the **exact configured model name or alias** and declare only levels that
its endpoint supports. The harness supports `low`, `medium`, and `high` as
typed levels. The declaration is not a capability probe. In this example,
replace the placeholder with the same value as `provider.model`.

```toml
[provider.reasoning]
model = "YOUR_EXACT_MODEL_OR_ROUTER_ALIAS"
supported_levels = ["low", "medium", "high"]
mode = "fixed"
baseline = "medium"
```

Fixed mode requests that level on each working-model request, including tool
follow-ups. Chat Completions sends `reasoning_effort` and uses
`max_completion_tokens` for capped requests. Checker and compaction calls
omit `reasoning_effort`. An unsupported or missing level, mismatched model, or static
`extra_body.reasoning_effort`, `reasoning`, `max_tokens`,
`max_completion_tokens`, or `n` conflicts fail before a request. Remove
conflicting extras; use `provider.max_tokens` and existing limits for bounds.

## Responses

Set `kind = "openai-responses"` and `responses_encrypted_replay = true` under
`[provider]`. Use a model ID the endpoint returns exactly. The adapter sends
the declared level as `reasoning.effort` on working requests and caps
generation with `max_output_tokens`. The same-run
[encrypted continuation limits](OPERATIONS.md#opt-in-responses-encrypted-tool-continuation)
apply across tool follow-ups.

Completion checks and compaction send plain JSON requests without reasoning
parameters or retained opaque history. If you enable those workflows,
qualify that the endpoint returns the supported plain result for those
requests, including with the endpoint's default effort.

## Adaptive effort

To opt into adaptive mode, use:

```toml
[provider.reasoning]
model = "YOUR_EXACT_MODEL_OR_ROUTER_ALIAS"
supported_levels = ["low", "high"]
mode = "adaptive"
baseline = "low"
elevated = "high"
max_escalations = 1

[hooks.before_stop]
enabled = true
prompt = "Check the evidence against the task acceptance criteria."
```

The working model starts at baseline. When an enabled completion check returns
an accepted `continue` decision, the next admitted working request uses the
elevated level, then returns to baseline on further requests. The ceiling is
one elevated request per accepted continuation and `max_escalations` per run
(1–16). Run/session budgets still decide whether another request is allowed.
Blocked decisions, tool denials, provider refusals, canceled work, and history
from prior runs do not request extra effort. An interrupted stream is not
retried when typed effort is configured, because that could send the same
escalation without knowing whether the original request was billed.

## Check the actual request

On working-model dispatch the JSON event exposes `requested_reasoning_effort`
and `reasoning_effort_reason` when configured. These report what the harness
requested, not what the backend used. The loopback CLI regression captures
the outgoing REST payload for fixed, adaptive, and omitted modes. Before
declaring good support for a real deployment, repeat with its authorized
account and exact model/adapter, confirm the provider accepts the requested
fields across tool follow-ups, and separately check the provider's usage
reporting.
