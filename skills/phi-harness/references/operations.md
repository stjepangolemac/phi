# Operations

## Inspect and validate

```sh
phi status
phi --json status
phi doctor
phi check-config
```

`doctor` verifies the active JS config handshake and Deno installation. `check-config` starts the trusted host, loads every configured plugin, validates the registry, and exits. Missing Deno errors include `brew install deno`.

Use `--cwd PATH` to change the starting directory and `--config PATH` to select a non-default JS configuration. No workspace file is loaded implicitly.

## Run

```sh
phi
phi run "prompt"
phi resume
phi resume SESSION_ID "prompt"
phi rpc
```

`phi resume` opens a newest-first interactive session picker. The explicit session-and-prompt form remains available for scripts and direct access.

TUI commands are `/new`, `/model MODEL [REASONING] [SERVICE_TIER]`, `/reasoning LEVEL`, `/service-tier TIER`, and `/reload`. The picker supplies all three model settings together. Background processes are managed by the agent through `process.exec`, `process.poll`, and `process.kill`; completion is appended as a developer notification and automatically starts a continuation turn without waiting for user input. Completions received during an active turn are appended at the next generation opportunity. There is no approval mode, manual compaction, workflow, PTY, or skill command; discovered skills are selected from the generated prompt catalog and read with `files.read`. The catalog is regenerated with the active configuration, so later turns and resumed sessions can observe skill-file changes.

Model, reasoning, and service-tier commands save their selections in `$PHI_HOME/preferences.json`. New sessions use these selections before the defaults from `config.js`. Invalid or unavailable saved selections fall back to the active model defaults.

During a turn, configured capability calls appear immediately beneath a live `Working` block. Concurrent calls stay in start order and update in place with status and duration. Completed action lists are restored from session state; intermediate capability results are not shown.

Ctrl+C externally cancels an active turn. Cancellation terminates infinite generated JavaScript and aborts pending provider/capability operations. A plugin must pass its supplied `signal` to fetches, commands, and other cancellable work.

## Observability

```sh
PHI_LOG=~/.phi/phi.jsonl phi
PHI_LOG=~/.phi/phi.jsonl PHI_RUNTIME_EVENTS=1 phi
```

`PHI_LOG` accepts an append-only path or `-`. Runtime-event teeing writes sanitized delivery-order events to the active session's `runtime.jsonl`. Headers, secrets, arguments, results, process output, and conversation/provider payloads are redacted or represented by byte counts. Avoid `PHI_LOG=-` with JSON or RPC stdout.

## Verify changes

```sh
phi check-config
cargo fmt --all
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo install --path crates/phi-cli --force
phi run "Read two files concurrently and return one compact result."
```

Update `README.md` and this skill whenever paths, commands, plugin/RPC contracts, or source rules change.
