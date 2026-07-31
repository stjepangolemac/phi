# Phi

Phi is a JavaScript code-mode agent harness built around one idea: **use model inference for judgment and code for deterministic work**. The model resolves ambiguity into sufficiently explicit intent and criteria; JavaScript composes capabilities to carry that intent through to a verified result.

The model sees three computation lifecycle tools:

```js
compute({ code: "return await files.read({ path: 'README.md' });" })
compute({ path: "/path/to/reusable.js", input: { target: "main" } })
compute_poll({ jobId: "compute-...", waitMs: 5000 })
compute_cancel({ jobId: "compute-..." })
```

Each call runs as an async JavaScript function body in a fresh embedded V8 isolate powered by `deno_core`. The isolate has modern JavaScript and promises, but no imports, filesystem, network, subprocess, environment, or other ambient runtime APIs. It receives only frozen capability globals, usually namespace objects such as `files` and `search`, registered by the active plugins. Intermediate data stays in the isolate and only a JSON-compatible result returns to the model. Serialized results are limited to 64 KiB; oversized results become small structured errors before Phi persists them.

Rust owns the CLI, TUI, isolate lifecycle, cancellation, sessions, and durable events. One long-lived trusted `deno -A` process loads all JavaScript plugins and performs provider, filesystem, search, patch, process, and other capability work over versioned JSONL RPC.

## Design ethos

- **Reason at uncertainty boundaries.** Use inference for interpretation, semantic judgment, synthesis, planning, and other choices whose rules are not yet explicit. Inference does not guarantee certainty; it makes intent and criteria sufficiently explicit to continue safely.
- **Codify resolved intent.** Once the objective and criteria are clear enough, express repeatable continuation as JavaScript rather than spending more inference on mechanical steps.
- **Compose capabilities through code.** Capabilities provide external access and enforcement. JavaScript provides sequencing, branching, iteration, parallelism, transformation, validation, mutation, and verification.
- **Keep data near computation.** Keep raw machine-readable intermediates inside the isolate and cross the model boundary only with compact evidence that needs judgment or communication.
- **Optimize for completed outcomes.** Prefer the shortest safe path from operator intent to a verified result over a transcript of isolated capability calls.
- **Preserve judgment, authorization, and safety.** Return to the model or operator when interpretation, permission, or material uncertainty remains instead of forcing a brittle deterministic rule.

This ethos is also a design lens. A feature should help inference resolve genuine uncertainty, help code execute resolved intent more safely, or supply external access, persistence, enforcement, trust boundaries, or runtime guarantees that isolate JavaScript cannot provide. Avoid specialized workflow abstractions JavaScript already expresses adequately, especially when they move deterministic data processing back across the model boundary.

## Install from source

Phi currently supports macOS and Linux. It requires
[rustup](https://rustup.rs/), Deno 2.9.3, and
[ripgrep](https://github.com/BurntSushi/ripgrep) on `PATH`. The process
capability also requires `/bin/sh`. The bootstrap command requires `curl`
and Git.

Run the bootstrap installer:

```sh
curl -fsSL https://raw.githubusercontent.com/stjepangolemac/phi/main/bootstrap.sh | sh
```

It creates a temporary checkout, installs the binary with the committed
dependency lockfile, installs Phi's operator skill under
`$PHI_HOME/skills/phi` (default: `~/.phi/skills/phi`), then removes the
checkout.

To inspect the source before installation, clone the repository and run the
same installer directly:

```sh
git clone https://github.com/stjepangolemac/phi.git
cd phi
./install.sh
phi doctor
```

The installer updates a skill that it previously managed. It refuses to replace
a different, user-managed `phi` skill. Move that skill aside or use
`./install.sh --force-skill` from a checkout when replacement is intentional.
Reinstalling replaces local changes inside a skill previously managed by the
script. You can still install only the binary with
`cargo install --path crates/phi-cli --locked --force`.

This installs the commit currently checked out. To reproduce a specific
installation, check out its full commit ID before running `./install.sh`.
The repository pins Rust 1.92.0 in `rust-toolchain.toml`; rustup installs it
when needed. Install Deno 2.9.3 and ripgrep with their platform instructions
before running the commands above. Prebuilt Phi binaries are not published yet.

## Run

```sh
phi
phi run "Summarize this repository"
phi resume
phi resume SESSION_ID "Continue"
phi --cwd /path/to/project run "Run the tests and explain failures"
phi --config /path/to/config.js run "Hello"
phi --json status
phi check-config
```

The default starting directory is the process current directory. It is used for relative plugin paths and `exec`; absolute paths are unrestricted. `phi resume` opens a newest-first session picker; the explicit session-and-prompt form remains available for scripts. The TUI supports steering, cancellation, durable resume, model/reasoning/service-tier selection, and mouse transcript copy. Drag with the left mouse button; releasing it sends up to 64 KiB of selected plain text to the terminal with OSC 52. The terminal must allow OSC 52 clipboard writes, and a terminal multiplexer must pass the sequence through. Phi reports copy, truncation, and terminal-write failures in the status line. Initial execution is full-auto: there is no approval or permission mode.

## Configuration

`PHI_HOME` defaults to `~/.phi`. Phi reads only `$PHI_HOME/config.js` unless `--config PATH` is supplied; it never loads implicit project configuration.

```text
~/.phi/
  config.js
  preferences.json
  skills/<skill-name>/SKILL.md
  scripts/<name>.js
  deno.lock
  builtins/<phi-version>/
    host.js
    import_map.json
    plugins/*/plugin.js
  sessions/<session-id>/
    meta.json
    events.jsonl
    state.json
```

The default `config.js` is:

```js
import openai from "phi:openai";
import files from "phi:files";
import search from "phi:search";
import patch from "phi:patch";
import process from "phi:process";
import skills from "phi:skills";

export default {
  model: "gpt-5.6-luna",
  reasoning: "low",
  serviceTier: "default",
  agentProfiles: [
    { name: "fast", description: "Simple, bounded, primarily mechanical work.", model: "gpt-5.6-luna", reasoning: "low", serviceTier: "default" },
    { name: "balanced", description: "Ordinary investigation and implementation.", model: "gpt-5.6-terra", reasoning: "medium", serviceTier: "default" },
    { name: "deep", description: "Difficult, ambiguous, high-consequence, or adversarial reasoning.", model: "gpt-5.6-sol", reasoning: "high", serviceTier: "default" },
  ],
  plugins: [openai(), files(), search(), patch(), process(), skills()],
};
```

Configuration may use normal local, JSR, npm, or HTTPS Deno imports. Deno owns dependency fetching and caching; `$PHI_HOME/deno.lock` is its lockfile. There is no Phi plugin installer, plugin lock, update command, source-precedence system, or workspace override.

On upgrade, Phi migrates only byte-for-byte unmodified earlier default configurations to the current defaults. Customized existing configurations are never rewritten; they may opt into skills and agent profiles explicitly.

`agentProfiles` is an optional ordered array of operator-defined child-agent presets. Each entry has an arbitrary unique `name`, a short `description`, and a complete `model`, `reasoning`, and `serviceTier` selection. Configuration loading and reload validate every selection against the active model catalog. Up to 64 profiles are allowed; names are at most 64 UTF-8 bytes and descriptions at most 256, both non-empty single-line text. Omit the array or use `[]` to offer no profiles.

`preferences.json` stores the last model, reasoning effort, and service tier selected with `/model`, `/reasoning`, or `/service-tier`. These selections override the `config.js` defaults for new sessions. Phi ignores invalid or unavailable saved selections and uses the active model defaults.

New turns and resumed sessions use the current configuration. `/reload` validates and adopts it before the next turn; conversations do not retain source snapshots.

## Plugins

A plugin module default-exports a factory. The configured factory result is declarative except for its trusted handler functions:

```js
export default function example() {
  return {
    name: "example",
    instructions: "Optional bounded text appended to the generated system prompt.",
    capabilities: [{
      name: "example.lookup",
      signature: "example.lookup({ id })",
      description: "Look up one record.",
      returns: "{ id, value }.",
      errors: "Fails when the record does not exist.",
      async run({ id }, { signal, cwd, phiHome, config, models, emit }) {
        return { id, value: await lookup(id, { signal }) };
      },
    }],
    providers: [{
      name: "example-provider",
      async generate(request, context) {
        // Stream with context.emit(name, value), then return normalized output.
      },
    }],
    models: [{
      id: "example-model",
      label: "example-model",
      description: "Example model.",
      provider: "example-provider",
      contextWindow: 100000,
      defaultReasoning: "medium",
      reasoning: ["low", "medium", "high"],
      defaultServiceTier: "default",
      serviceTiers: ["default"],
    }],
  };
}
```

Capability names must be unique and have exactly one namespace separator, such as `files.read`. The `exec`, `process`, `agent`, and `phi` namespaces are reserved for core and bundled direct-exec behavior. Phi exposes all configured capabilities as collision-checked frozen globals and generates compact model instructions containing every signature, purpose, return shape, and material error.

Plugins are fully trusted. The shared Deno host runs with `-A`, so plugins may read and write any user-accessible path, access the network and environment, and start processes. Phi does not proxy plugin network traffic, manage plugin secrets, or sandbox plugins. Plugins may document their own credential files under `$PHI_HOME`.

The model-generated isolate is a different trust boundary: it has no module loader or ambient Deno APIs and can reach the outside world only through registered capabilities.

The model-facing compute input accepts exactly one source: inline `{ code, input?, detachAfterMs?, inspect? }` or saved `{ path, input?, detachAfterMs?, inspect? }`. Both sources contain JavaScript async-function-body statements, never shell syntax or modules. `input` may be any JSON value and is available as a lexical binding; omission yields `undefined`. Omit `detachAfterMs` to wait, use zero to detach immediately, or use a positive threshold to wait briefly before detaching. Set `inspect: true` on a foreground call to return the completed job envelope instead of only its result. The envelope contains the stable `jobId`, bounded invocation manifest, and result, so a later `compute_poll` can retrieve one invocation's output. JavaScript can compose any registered capability and calls the direct frozen global `exec({ command, stdin?, label? })` only when it needs a shell. There is no `process` global.

Saved scripts may live at any readable location. The canonical convention for reusable user-global scripts is `$PHI_HOME/scripts/`; create it as needed. This directory is not a registry or discovery mechanism, and it grants no additional privilege. Relative paths resolve from the session working directory, while absolute paths and symlinks follow Phi's unrestricted filesystem policy. Phi performs no tilde or environment expansion, so global scripts should be invoked with their resolved absolute path. Before starting or detaching a job, core resolves a regular file and reads one UTF-8 source snapshot. Later edits affect only later invocations, and capability paths inside the script still resolve from the session working directory rather than the script directory. Path-backed syntax and runtime diagnostics use the resolved script path as their source name. Saved scripts run in the same restricted isolate with the same capabilities, tracing, cancellation, detachment, result bounds, and resource policy as inline code.

`compute_poll({ jobId, waitMs?, output? })` checks immediately by default; positive `waitMs` waits at most 30 seconds and larger values are rejected. Detached jobs are event-driven: when no useful independent work remains, the model ends its current response instead of polling merely to wait. Phi keeps the session open, injects `compute.completed` with the default terminal poll payload when the job reaches a terminal state, and invokes the model again to continue without a poll roundtrip. In the TUI, `Enter` sends guidance to a run that is waiting for detached work and resumes model generation immediately; explicit run cancellation still cancels its detached jobs and their nested work. A pre-notification poll is reserved for an immediate decision, capability-output inspection, or one bounded in-turn wait when completion is expected immediately. Normal polls and completion notifications return compact status and at most 64 recent capability invocation records without output, plus total/running counts and an omission count. To inspect one invocation, pass `output: { capabilityId, bytes? }`; `bytes` defaults to 4096, must be positive, and is capped below the 64 KiB tool-result boundary. This targeted response contains only job status, the selected invocation metadata, and its output. It does not resend the computation result or unrelated invocation records. Each invocation retains at most 64 KiB total across stdout and stderr as a rolling UTF-8-safe tail. Output snapshots report whether older data was overwritten and whether the byte selection omitted retained data. Polling has no cursor and is intentionally lossy. Terminal results are bounded against the complete normal poll envelope, so every retained terminal representation remains retrievable.

`RuntimeEvent::Finished` marks an assistant response boundary, not necessarily the end of a run. Runtime consumers track detached work as a set: `ComputeDetached` adds a job ID and the matching `ComputeCompleted` removes it. A `Finished` event is terminal only when that set is empty. This keeps intermediate responses visible while the same run continues waiting or resumes. Serialized CLI and RPC event shapes are unchanged.

`compute_cancel({ jobId })` deterministically returns the terminal computation state after propagating cancellation through the isolate and active plugin, child-provider, agent, and shell work. Completed jobs retain only their bounded serialized result or stable error; completed V8 isolates are released.

### Programmable orchestration

Treat `compute` as a JavaScript orchestration environment, not as a wrapper around one capability call. Spend inference where uncertainty or judgment remains. Once inference turns ambiguity into explicit criteria, keep the deterministically implied continuation in one script when practical: gather state, normalize it, select by explicit rules, perform already-authorized actions, verify the result, and return a compact summary. Scripts can sequence dependent calls, branch, iterate, transform data, and use `Promise.all` for independent calls.

For example, non-destructively read several files in parallel, filter their lines with deterministic criteria, and return only matches:

```js
const paths = ["README.md", "Cargo.toml"];
const filesByPath = await Promise.all(paths.map((path) => files.read({ path })));
return filesByPath.flatMap(({ path, content }) =>
  content.split("\n").flatMap((line, index) =>
    line.includes("Phi") ? [{ path, line: index + 1, text: line.trim() }] : []
  )
);
```

Avoid a fragmented cleanup that lists branches, returns them to the model, checks merge status in another call, mechanically filters in the model, deletes in another call, and verifies in yet another. After the model establishes explicit merged-status and keep/delete criteria and the operator authorizes deletion, prefer one script that discovers current and protected branches; checks every candidate's eligibility; excludes ambiguous, failed, current, and protected candidates; handles capability and command failures; deletes only eligible branches; verifies final state; and returns compact `deleted`, `skipped`, and `failed` summaries.

Mutation still requires a clear authorization boundary. Inspect non-destructively first; validate targets and preconditions; sequence dependent mutations conservatively; stop on ambiguity, failed preconditions, unexpected results, or safety boundaries; and verify postconditions when practical. Return to the model or operator whenever semantic judgment or authorization is still required. Additional computations are appropriate at those genuine boundaries—the number of calls is not itself the goal.

The provider message phase controls turn completion. Commentary remains progress output and Phi continues the provider loop. Only an explicit final-answer message finishes the turn. The model contract reserves final answers for completed objectives or concrete blockers that require user input. It also prohibits delegating work by launching another agent harness through `exec`.

## Bundled capabilities

- `files.read({ path, offset?, limit? })`: unrestricted UTF-8 file reading.
- `search.text({ pattern, paths?, glob?, hidden? })`: ripgrep content search.
- `search.files({ pattern?, glob?, hidden? })`: ripgrep file discovery.
- `patch.apply({ patch })`: Codex-style `*** Begin Patch` edits.
- `exec({ command, stdin?, label? })`: run through `$SHELL -lc` to completion, incrementally publishing visible stdout/stderr while retaining `{ success, exitCode, stdout, stderr }` as its result.
- `web.search({ query })`: a separate OpenAI Responses request with hosted web search.
- `phi.session()`: current session identifier, starting directory, model, reasoning effort, and service tier.
- `agent(prompt, { label?, output?, profile? })`: run a fresh isolated child Phi agent with the current working directory and configured capabilities. Omitting `profile` inherits the parent's exact model settings. A configured profile atomically selects its model, reasoning, and service tier for that child only. The generated capability documentation lists active profile names and descriptions in configuration order; when none exist, `profile` and the catalog are omitted. The child cannot call `agent()` recursively. It returns final text, or parsed schema-validated JSON when `output` is a strict JSON Schema. `label` is local tracing metadata and is never sent to the model.

Child agents start with only their prompt: they do not inherit parent messages, provider items, or durable session history, and their commentary, reasoning, and tool activity do not enter the parent transcript. They use the same child-scoped `compute`/`compute_poll`/`compute_cancel` lifecycle, including detach thresholds, bounded polls and output selection. Parent cancellation aborts all child jobs plus provider, isolate, plugin, and shell work. Structured output is rejected before execution when the selected provider does not support native strict schemas. Stable failures use `[agent.CODE]` prefixes: `invalid_profile`, `provider_failure`, `cancelled`, `refusal`, `invalid_schema`, `invalid_json`, `schema_validation_failed`, `incomplete_response`, `unsupported_provider`, and `recursive_call`.

Detached computation completion wakes the active session, allowing the agent to poll final output even after its previous turn finished. Jobs are session-scoped and live only while Phi remains open. PTYs, workflows, and planning are intentionally absent; `agent()` is the sole core-owned child orchestration primitive.

## Skills

The bundled discovery-only skills plugin adds no capability or provider-visible tool. It contributes a compact catalog to the generated system prompt; the agent reads a selected `SKILL.md` with the existing `files.read` capability and uses ordinary capabilities for referenced files or scripts.

When an agent is asked to use a stored compute script, it first reads the relevant skill and any references or supporting files that the skill names. If the skill does not identify an applicable packaged script, it resolves `$PHI_HOME` from the active runtime and inspects `$PHI_HOME/scripts/` for the requested global script. If no unique script is found, the agent returns for clarification rather than guessing.

Global discovery checks direct children at `$PHI_HOME/skills/<name>/SKILL.md`. Project discovery starts at the Git or worktree root (or Phi's starting directory outside Git) and checks direct children of `.phi/skills`, `.agents/skills`, `.codex/skills`, and `.claude/skills`, in that precedence order, before global skills. Discovery does not recurse below a skill root; supporting files inside a discovered skill may be nested freely. Canonical real paths deduplicate skills symlinked into several harness directories. Project symlinks may target only paths inside the project, and global symlinks stay inside the canonical global skills root. Shadowed or rejected definitions are logged with bounded warnings.

Each skill uses a deliberately small frontmatter subset with top-level scalar `name` and `description` fields. Names use 1–64 lowercase ASCII letters, digits, or hyphens, with no edge or repeated hyphens, and must match the direct-child directory. Unknown scalar fields and unsupported optional metadata are ignored when the required fields remain unambiguous; fields such as `license`, `compatibility`, `metadata`, and `allowed-tools` have no Phi runtime semantics. In particular, Phi does not enforce `allowed-tools`. Invalid required metadata excludes only that skill and never prevents startup. Discovery is bounded to 4,096 entries per root, 512 candidates, a 16 KiB metadata prefix per skill, 20 detailed discovery warnings plus one suppression summary, 128 catalog entries, and 32 KiB of catalog text. Separate bounded diagnostics report catalog truncation.

The catalog always identifies the resolved global and project roots, even when no skills are found, but includes no skill bodies or supporting files. Global skills are trusted user instructions and project skills are trusted repository instructions. Skill bodies and references are read only when relevant. A skill may package a reusable async-function-body script and tell the agent to invoke it with `compute({ path, input })`; scripts may equally live anywhere else readable and receive no extra privilege. Other referenced programs run through ordinary configured capabilities such as `exec`. Skills follow Phi's current-configuration lifecycle: later turns and resumed sessions may observe additions, edits, removals, or configuration changes, while durable conversation messages are not rewritten.

## OpenAI

The bundled OpenAI plugin registers:

- `gpt-5.6-luna` (default)
- `gpt-5.6-terra`
- `gpt-5.6-sol`

It uses the existing ChatGPT subscription credentials in `~/.codex/auth.json` only. Sign in with Codex when Phi reports a missing, incomplete, expired, or rejected login. There is no API-key fallback and Rust never reads or stores the credentials.

The OpenAI plugin retries transient HTTP 5xx and connection failures four times with exponential jittered backoff. It separately retries transient stream failures five times and shows reconnect progress in the activity status. Each attempt buffers model, commentary, and reasoning deltas until its stream completes; failed-attempt deltas are discarded before retry, while successful deltas retain their provider order. Provider results and tool calls use the same successful-attempt commit boundary. Model generation and `web.search` share this policy. Authentication, invalid-request, quota, context, policy, incomplete-response, and capacity failures are not retried.

Provider requests use the Responses streaming endpoint and identify the wire contract with Codex's `version: 0.146.0` header. They preserve provider items needed across turns, expose exactly the `compute`, `compute_poll`, and `compute_cancel` function tools, and opt into OpenAI server-managed compaction with `context_management: [{ type: "compaction" }]`. Phi has no local compactor or threshold.

No plugin or hosted provider operation can surface as another model-facing tool. Capabilities such as `web.search` run only when JavaScript inside `compute` calls them, and appear live as actions nested under that execution.

## RPC and recovery

The trusted host protocol is newline-delimited JSON with protocol version `1`:

- request: `{type:"request", version, id, method, params}`
- event: `{type:"event", id, name, value}`
- notification: `{type:"notification", name, value}`
- response: `{type:"response", id, result}`
- error: `{type:"error", id, message}`
- cancellation: `{type:"cancel", version, id}`

IDs multiplex concurrent calls. The host gives each call an `AbortController`; plugin logs go to stderr so stdout stays protocol-only. If the host exits, all in-flight calls fail. Phi may restart the host once and rebuild the registry, but never replays an uncertain call.

The TUI traces every isolate capability call automatically. Calls appear immediately under the current computation's live `Working` block, remain in start order during concurrent execution, and update with success, failure, cancellation, and duration. Argument previews are bounded and sensitive-looking fields are redacted; intermediate results are not displayed.

## Resource policy

Compute results, poll envelopes, and retained capability output are each limited to 64 KiB. There are no source, wall-time, CPU, heap, stack, capability-call-count, or concurrency limits. External cancellation still terminates infinite generated-code loops and aborts pending plugin calls. The isolate executor and RPC boundary are the insertion points for future V8 and host-call limits without changing plugin or model-facing contracts. There is no OS sandbox.

## Sessions and observability

Sessions are durable under `$PHI_HOME/sessions`. `state.json` stores normalized messages, capability lifecycle records, and current model selection; `events.jsonl` records user, compute, and capability events. Resume loads that conversation with the current `config.js` and reconstructs completed action lists.

Runtime logging is opt-in:

```sh
PHI_LOG=~/.phi/phi.jsonl phi
PHI_LOG=~/.phi/phi.jsonl PHI_RUNTIME_EVENTS=1 phi
```

`PHI_LOG=-` writes structured logs to stdout and should not be combined with JSON/RPC output. Runtime-event teeing writes sanitized events to the session without secrets, arguments, results, or conversation payloads.

## Verify

```sh
phi check-config
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo run --locked -p phi-runtime --example code_mode_benchmark
deno test -A plugins/skills/plugin.test.js tests/openai_plugin_test.js tests/process_plugin_test.js
deno fmt --check plugins/openai/plugin.js plugins/skills/plugin.js plugins/skills/plugin.test.js tests/openai_plugin_test.js
cargo install --path crates/phi-cli --locked --force
phi run "Read README.md and Cargo.toml concurrently and return their first lines."
```
