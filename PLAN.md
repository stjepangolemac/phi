# Plan

Add a core-owned `agent()` capability inside generated `execute` JavaScript. Each call runs a fresh child Phi agent with the current model and provider, the full capability set except `agent()` itself, isolated conversation state, parent cancellation, and optional strict structured output.

## Scope

- In: `agent(prompt, { label?, output? })`; fresh child session; current model, reasoning, service tier, provider, working directory, and configured capabilities; multi-turn child tool use; no recursive subagents; string or schema-validated JSON results; cancellation; stable errors; tracing metadata.
- Out: plugin-owned orchestration; inherited parent messages or provider items; recursive `agent()` calls; child activity in the parent transcript; sending `label` to the model; support for providers that cannot produce strict structured output.

## Action items

[x] Define the core contract and stable error categories for provider failure, cancellation, refusal, invalid schema, invalid JSON, schema validation failure, and incomplete response.

[x] Add a core capability dispatcher so `agent.run` bypasses the plugin host while using the same generated-isolate bridge and lifecycle events as other capabilities.

[x] Refactor the runtime into a reusable re-entrant agent runner that accepts an isolated initial prompt, inherited runtime configuration, an allowed-capability registry, an optional output schema, and the parent cancellation token.

[x] Build each child registry from the parent registry, remove `agent.run`, keep all other core and plugin capabilities, and start the child with no parent conversation, tools, provider items, or durable session history.

[x] Run the child through the normal provider and `execute` loop until it emits a final answer, while keeping child commentary, reasoning, and nested capability activity out of the parent transcript.

[x] Pass `output` to the provider as its native strict JSON schema, reject unsupported providers before execution, parse the final JSON, validate it locally against the supported schema subset, and return the parsed value; return final text when `output` is absent.

[x] Keep `label` as optional local tracing metadata, record parent-child relationships for observability, and do not include the label in model input or render it in the initial UI.

[x] Propagate parent cancellation through the child provider request, generated isolate, plugin capabilities, and process cleanup; ensure child completion cannot outlive or resume a cancelled parent call.

[x] Add unit and integration tests for plain text, structured output, child tool use, multiple child tool turns, capability filtering, isolation from parent context, recursive-call rejection, cancellation, refusals, malformed output, unsupported schemas/providers, and concurrent sibling agents.

[x] Update `README.md` and the bundled `phi-harness` skill, run formatting, workspace tests, and clippy, then reinstall Phi and prove `agent()` with both a tool-using child and a strict structured result.

## Open questions

- None.
