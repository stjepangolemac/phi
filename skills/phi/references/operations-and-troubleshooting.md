# Operations and troubleshooting

Use inspect → cause → correct → verify. Start with same-context `phi --json status` when home initialization is authorized: every CLI invocation can initialize/materialize home and default configuration or migrate it. For pre-mutation inspection, use authorized safe filesystem metadata or make an authorized backup first. Preserve explicit `PHI_HOME`, `--config PATH`, and `--cwd WORKSPACE` on every follow-up: for example, `PHI_HOME=HOME phi --config PATH --cwd WORKSPACE doctor` or `phi --config PATH --cwd WORKSPACE check-config` when the default home is confirmed. Bare commands are safe only after confirming defaults. `check-config` loads and composes the registry, verifies the default model and full agent profiles, but requires catalog comparison and subsequent-turn verification for top-level reasoning/tier and typed interface selections.

| Symptom | Inspect/cause | Correct/verify |
| --- | --- | --- |
| Wrong workspace, home, or config | Compare status with intent; check `PHI_HOME`, `--cwd`, and `--config`. | Start in intended context; rerun status. |
| Config fails | Run same-context `check-config`; isolate changed import, plugin, selection, or syntax. | Correct or restore it without secrets; rerun same-context check. |
| Provider/model unavailable | Inspect status and documented authentication; distinguish credentials, model, reasoning, and tier. | Use safe sign-in or supported selection; validate and test a new turn. |
| Capability absent/fails | Inspect active config, generated catalog, plugin trust, and session cwd. | Repair trusted configuration; validate and retry a minimal authorized operation. |
| Skill missing/wrong | Check skills support, root, directory/name/frontmatter, precedence, symlink containment. | Correct canonical definition, validate, verify fresh chat. |
| Resume/reload surprises | Separate durable messages, current registry/plugins/instructions, saved selection, and preferences; inspect safe metadata. | Fix config and check it in the same context; `/reload` only schedules the next-turn load, so confirm that turn with `phi.session()`. |
| Work interrupted | Identify computation or use interface cancellation. | Cancel; inspect external targets for residual effects. |
| Need diagnostics | Use an access-controlled file path: `PHI_LOG=/safe/path/phi.jsonl phi`; add `PHI_RUNTIME_EVENTS=1` only when sanitized runtime-event teeing is needed. | Keep logs private and bounded; `PHI_LOG=-` writes stdout, so never combine it with JSON or RPC output. |
| Plugin host exited | Inspect affected targets and the host error before another operation; the interrupted call has uncertain effect. | Do not replay blindly. Phi restarts the host once and rebuilds its registry; after a second exit, restart Phi before retrying. |

Prefer status, doctor, validation, bounded logs, and minimal reproduction over speculative edits. Keep private session/log paths out of shared reports when they reveal user details. If configuration, plugin, credentials, or session targets are ambiguous, stop for authorization. An edit succeeds only after exact runtime context and user-visible behavior are verified.
