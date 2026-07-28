# Architecture

Phi is a Rust-hosted JavaScript code-mode harness.

## Ownership

- `phi-cli`: installed CLI, TUI launch, status, doctor, config validation, run/resume, and RPC.
- `phi-core`: Phi home, atomic storage, and durable sessions.
- `phi-js`: trusted Deno-host supervision, JSONL RPC, fresh `deno_core` isolates, capability bridging, and external cancellation.
- `phi-protocol`: frontend command and model metadata.
- `phi-runtime`: provider-neutral agent loop, normalized history, host registry, steering, events, and model selection.
- `phi-tui`: Ratatui frontend and transcript rendering.
- `plugins/`: bundled trusted JavaScript plugins.

## Trust boundaries

Each model `execute` call receives a fresh V8 context with modern JavaScript and promises. It has no module loader or ambient filesystem, network, environment, or subprocess API. Frozen namespaced globals call one internal async Rust op, which routes registered capabilities to the trusted plugin host. Only JSON-compatible results cross back. Serialized results are limited to 64 KiB; oversized results become small structured errors before Phi persists them.

One persistent `deno -A` process per Phi process loads all configured plugins. Plugins are fully trusted and have normal user authority. Rust does not sandbox them, proxy their network calls, or manage their secrets.

## Turn lifecycle

1. Materialize the versioned JS host, official plugins, and import map under `$PHI_HOME/builtins/<version>`.
2. Load current `config.js`, perform protocol version handshake, validate plugins and bounded prompt instructions, reject capability/model collisions, and publish the registry.
3. Build compact instructions from all registered capability metadata and send normalized history to the selected provider.
4. The provider streams frontend-neutral text deltas and may request the single `execute` tool. Provider and plugin events cannot introduce other top-level tools.
5. Create a fresh isolate, expose the registry as globals, run the JavaScript async function body, and route its internal capability promises through Rust to Deno.
6. Persist the provider items, execute call, and result, then continue until the provider emits an explicit final-answer message. Commentary-only responses do not finish the turn. The model contract reserves final answers for completed objectives or concrete blockers and prohibits subprocess delegation to another agent harness.

Cancellation terminates synchronous infinite V8 execution and propagates an `AbortSignal` to pending plugin calls. Host death fails every in-flight call. The runtime may restart the host once, rebuild the registry, and never replays an uncertain operation.

The Rust dispatcher owns `agent()`. It bypasses plugin capability dispatch and runs a re-entrant child provider/execute loop with a new ephemeral ID, empty history, inherited model settings and working directory, and a registry cloned from the parent with `agent.run` removed. Child streaming and nested capability events stay out of the durable parent transcript; only the returned text or JSON becomes the parent execute result. Labels are observability metadata only.

OpenAI server-managed compaction is provider behavior. Phi does not run a local context compactor.
