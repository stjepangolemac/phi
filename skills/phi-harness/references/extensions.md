# Extensions

Phi plugins are ordinary trusted JavaScript modules. A module default-exports a factory whose configured result may register capabilities, providers, models, and an optional bounded `instructions` string. Instructions are transported in deterministic plugin order and appended to the generated system prompt; the per-plugin limit is 32 KiB and the combined limit is 64 KiB.

## Capability

```js
{
  name: "namespace.method",
  signature: "namespace.method({ value })",
  description: "What it does.",
  returns: "{ result }.",
  errors: "Material failure behavior.",
  async run(arguments, context) {}
}
```

All five metadata strings and `run` are required. Names must be unique and namespaced. The `exec`, `process`, `agent`, and `phi` namespaces are reserved and cannot be registered by plugins. Phi exposes every active capability as a frozen isolate global and includes the metadata in token-efficient model instructions.

The handler context contains `signal`, `emit`, `cwd`, `phiHome`, `config`, and `models`. The `AbortSignal` is cancelled with its originating computation. Capabilities may publish explicit visible text with `emit("stdout", text)` or `emit("stderr", text)`; Phi retains a rolling 64 KiB total per invocation across both channels. Relative paths should resolve from `cwd`; absolute paths may use normal user access.

## Provider and model

```js
{
  providers: [{
    name: "provider",
    async generate(request, context) {
      context.emit("model_delta", "...");
      return { output, turnComplete, toolCalls, messages, usage };
    },
  }],
  models: [{
    id, label, description, provider, contextWindow,
    defaultReasoning, reasoning,
    defaultServiceTier, serviceTiers,
  }],
}
```

Provider output is normalized:

- `output`: final text.
- `turnComplete`: true only when the model emits an explicit final-answer message.
- `toolCalls`: `{callId,name,arguments}` entries. The runtime accepts exactly `compute`, `compute_poll`, and `compute_cancel`.
- `messages`: durable normalized assistant messages and opaque provider items needed on later requests.
- `usage`: provider token counters when available.

Provider stream event names are `model_delta`, `commentary_started`, `commentary_delta`, `reasoning_delta`, and `retry_status`. A commentary-only response does not end the turn; the runtime requests the next provider response. `retry_status` carries bounded retry progress for the activity indicator. Plugins cannot emit top-level tool lifecycle events; the three model-facing lifecycle tools are core-owned.

Phi itself emits `capability_started` and `capability_completed` around every isolate capability call. These drive the live TUI action list and do not require plugin instrumentation.

`agent(prompt, { label?, output?, profile? })` is reserved by core and cannot be registered by a plugin. Active `agentProfiles` travel in the validated public registry; omission of `profile` inherits parent model settings, while a named profile atomically selects its configured model, reasoning, and service tier for one child. Providers that set `strictJsonSchemaCapable: true` receive `outputSchema` for child structured-output calls and must enforce that schema natively. Core then parses and validates the final JSON again. Children receive the configured plugin capabilities but not `agent()`, so recursive subagents are unavailable.

The bundled OpenAI provider owns Responses request/stream conversion, ChatGPT credential refresh, opaque reasoning/provider-item preservation, retry policy, and `context_management: [{type:"compaction"}]`. Requests identify the compatible Codex wire contract with `version: 0.146.0`; omitting this header can make supported models return `service_unavailable_error`. The provider retries HTTP 5xx and connection failures four times with exponential jittered backoff. It separately retries transient stream failures five times. Model, commentary, and reasoning deltas are buffered per attempt and published in provider order only when that attempt completes; failed-attempt deltas are discarded, and provider results and tool calls share the same commit boundary. Authentication, invalid-request, incomplete-response, and capacity failures are not retried. `web.search` uses the same request path and retry policy.

## Host RPC

Protocol version `1` uses JSON objects separated by newlines:

```text
request  {type:"request", version, id, method, params}
event    {type:"event", id, name, value}
response {type:"response", id, result}
error    {type:"error", id, message}
cancel   {type:"cancel", version, id}
```

Methods are `initialize`, `reload`, `provider.generate`, and `capability.call`. IDs allow concurrent operations. Stdout is protocol-only; plugin console output is redirected to stderr.

The model-facing `compute` input accepts exactly one of `code` or `path`, plus optional JSON-compatible `input` and a non-negative `detachAfterMs`. Inline and UTF-8 file sources are JavaScript async-function bodies, never modules or shell syntax. Relative paths use the session working directory; core snapshots a regular file before job creation and uses its resolved path for diagnostics. The lexical `input` binding is `undefined` when omitted. Omission of `detachAfterMs` waits to completion, zero detaches immediately, and a positive value waits up to that threshold. The bundled process module is the sole exception to the reserved namespaces: its internal `process.exec` capability is exposed only as the direct frozen `exec({ command, stdin?, label? })` global. There is no `process` global. `compute_poll` checks immediately by default, rejects `waitMs` above 30 seconds, returns at most 64 recent invocation records with omission/count metadata, and can select a lossy UTF-8-safe byte tail for one capability invocation. `compute_cancel` propagates cancellation and returns terminal status. Jobs are in-memory and session-scoped, including independent child-agent job maps.
