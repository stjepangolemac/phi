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

All five metadata strings and `run` are required. Names must be unique and namespaced. Phi exposes every active capability as a frozen isolate global and includes the metadata in token-efficient model instructions.

The handler context contains `signal`, `emit`, `cwd`, `phiHome`, `config`, and `models`. The `AbortSignal` is cancelled with its originating model execute call. Relative paths should resolve from `cwd`; absolute paths may use normal user access.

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
- `toolCalls`: `{callId,name,arguments}` entries. The initial runtime accepts only `execute`.
- `messages`: durable normalized assistant messages and opaque provider items needed on later requests.
- `usage`: provider token counters when available.

Provider stream event names are `model_delta`, `commentary_started`, `commentary_delta`, `reasoning_delta`, and `retry_status`. A commentary-only response does not end the turn; the runtime requests the next provider response. `retry_status` carries bounded retry progress for the activity indicator. Plugins cannot emit top-level tool lifecycle events; the only model-facing tool is `execute`.

Phi itself emits `capability_started` and `capability_completed` around every isolate capability call. These drive the live TUI action list and do not require plugin instrumentation.

`agent(prompt, { label?, output? })` is reserved by core and cannot be registered by a plugin. Providers that set `strictJsonSchemaCapable: true` receive `outputSchema` for child structured-output calls and must enforce that schema natively. Core then parses and validates the final JSON again. Children receive the configured plugin capabilities but not `agent()`, so recursive subagents are unavailable.

The bundled OpenAI provider owns Responses request/stream conversion, ChatGPT credential refresh, opaque reasoning/provider-item preservation, retry policy, and `context_management: [{type:"compaction"}]`. It retries HTTP 5xx and connection failures four times with exponential jittered backoff. It separately retries replay-safe stream failures five times. `web.search` uses the same request path and retry policy.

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

The model-facing `execute` input is `{code: string}`. `code` is always JavaScript parsed as the statements of an async function body, never shell syntax. JavaScript calls `process.exec({ command, backgroundAfterMs? })` when it needs a shell. Commands background after 3000ms by default; zero backgrounds immediately. `process.poll` waits up to 5000ms by default and reads incremental output; the agent can set `waitMs`, including zero for an immediate check. `process.kill` terminates a job. Syntax errors, imports, missing globals, rejected capability promises, cancellation, and non-JSON-compatible return values become execute errors.
