---
name: phi-harness
description: Inspect, explain, configure, extend, or modify the Phi JavaScript code-mode harness, including its Deno plugins, embedded V8 compute lifecycle, providers, capabilities, sessions, and TUI.
---

# Phi harness

Run `phi --json status` before explaining or changing an installed Phi. Treat that output, its `config.js`, and current session state as authoritative.

Read only the references needed:

- [architecture](references/architecture.md) for crate ownership, trust boundaries, and turn lifecycle.
- [configuration](references/configuration.md) for paths, imports, current-config behavior, and source rules.
- [extensions](references/extensions.md) for JavaScript plugin, capability, provider, model, and RPC contracts.
- [operations](references/operations.md) for validation, observability, cancellation, installation, and troubleshooting.

Keep changes narrow. Validate `config.js` with `phi check-config`, then start a new turn so the persistent host reloads it. Update `README.md` and these references whenever paths, CLI commands, extension contracts, or source rules change.

Generated JavaScript may call `agent(prompt, { label?, output?, profile? })`. Treat it as a core capability, not a plugin: every child gets isolated conversation state and all configured capabilities except `agent()`, inherits the active working directory, and follows parent cancellation. Without `profile` it inherits the parent's exact model settings; a configured profile atomically selects model, reasoning, and service tier for that child only. The optional `output` is a strict JSON Schema and returns locally validated parsed JSON; `label` is tracing-only and must not be added to model input.
