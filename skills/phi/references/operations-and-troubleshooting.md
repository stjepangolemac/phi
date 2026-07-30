# Operations and troubleshooting

Use inspect → cause → correct → verify. Start with `phi --json status` for active home, workspace, configuration, and selection. Use `phi doctor` for runtime health and `phi check-config` for non-interactive configuration and registry validation.

| Symptom | Inspect/cause | Correct/verify |
| --- | --- | --- |
| Wrong workspace, home, or config | Compare status with intent; check `PHI_HOME`, `--cwd`, and `--config`. | Start in intended context; rerun status. |
| Config fails | Run `phi check-config`; isolate changed import, plugin, selection, or syntax. | Correct or restore it without secrets; rerun check. |
| Provider/model unavailable | Inspect status and documented authentication; distinguish credentials, model, reasoning, and tier. | Use safe sign-in or supported selection; validate and test a new turn. |
| Capability absent/fails | Inspect active config, generated catalog, plugin trust, and session cwd. | Repair trusted configuration; validate and retry a minimal authorized operation. |
| Skill missing/wrong | Check skills support, root, directory/name/frontmatter, precedence, symlink containment. | Correct canonical definition, validate, verify fresh chat. |
| Resume/reload surprises | Separate durable messages, current config, preferences; inspect safe metadata. | Fix config, check it, reload or use intended session, confirm next turn. |
| Work interrupted | Identify computation or use interface cancellation. | Cancel; inspect external targets for residual effects. |
| Need diagnostics | Use an access-controlled file path: `PHI_LOG=/safe/path/phi.jsonl phi`; add `PHI_RUNTIME_EVENTS=1` only when sanitized runtime-event teeing is needed. | Keep logs private and bounded; `PHI_LOG=-` writes stdout, so never combine it with JSON or RPC output. |
| Plugin host exited | Inspect affected targets and the host error before another operation; the interrupted call has uncertain effect. | Do not replay blindly. Phi restarts the host once and rebuilds its registry; after a second exit, restart Phi before retrying. |

Prefer status, doctor, validation, bounded logs, and minimal reproduction over speculative edits. Keep private session/log paths out of shared reports when they reveal user details. If configuration, plugin, credentials, or session targets are ambiguous, stop for authorization. An edit succeeds only after exact runtime context and user-visible behavior are verified.
