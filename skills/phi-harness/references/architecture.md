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

Each model `compute` call receives a fresh V8 context with modern JavaScript and promises. Source may be inline or one core-loaded UTF-8 file snapshot, with optional JSON `input`; file paths are source names, not modules. The isolate has no module loader or ambient filesystem, network, environment, or subprocess API. Frozen namespaced globals plus direct core `agent()`, `phi.session()`, and shell `exec()` call one internal async Rust op. Only JSON-compatible results cross back, with a 64 KiB serialized limit.

One persistent `deno -A` process per Phi process loads all configured plugins. Plugins are fully trusted and have normal user authority. Rust does not sandbox them, proxy their network calls, or manage their secrets.

## Turn lifecycle

1. Materialize the versioned JS host, official plugins, and import map under `$PHI_HOME/builtins/<version>`.
2. Load current `config.js`, perform protocol version handshake, validate plugins and bounded prompt instructions, reject capability/model collisions, and publish the registry.
3. Build compact instructions from all registered capability metadata and send normalized history to the selected provider.
4. The provider streams frontend-neutral text deltas and may request `compute`, `compute_poll`, or `compute_cancel`. Provider and plugin events cannot introduce other top-level tools.
5. Create a fresh isolate, expose the registry as globals, run the JavaScript async function body, and route its internal capability promises through Rust to Deno.
6. Persist provider items and bounded lifecycle results, then continue until the provider emits an explicit final-answer message. Detached jobs remain alive in memory and wake their owning session on completion.

Cancellation terminates synchronous infinite V8 execution and propagates an `AbortSignal` to pending plugin calls. Host death fails every in-flight call. The runtime may restart the host once, rebuild the registry, and never replays an uncertain operation.

The Rust dispatcher owns `agent()`. It bypasses plugin capability dispatch and runs a re-entrant child provider/compute loop with a new ephemeral ID, empty history, inherited working directory, and a registry cloned from the parent with `agent.run` removed. Children inherit exact parent model settings unless an operator-configured profile atomically supplies model, reasoning, and service tier. Explicit child output may enter the parent capability's bounded visible-output tail, but hidden reasoning never does. Labels are observability metadata only.

OpenAI server-managed compaction is provider behavior. Phi does not run a local context compactor.
