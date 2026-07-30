# Capabilities, execution, and trust

Phi gives model code a restricted JavaScript async-function-body environment: no ambient module loader, Deno APIs, or `process` global. It reaches files, search, patches, processes, web search, and other services only through frozen configured capability globals. The generated catalog is authoritative for current availability.

`compute` accepts inline JavaScript statements or a readable saved path plus JSON input. It is not shell syntax; use frozen `exec` only for a shell command. Relative paths resolve from the session working directory, not a saved script's directory. `phi.session()` reports active session identity, cwd, and selection.

Configured plugins are trusted local code with broad user-level filesystem, network, environment, and process access. Review source, origin, and credential behavior before enabling one. Capability arguments reach the local plugin; provider-visible capabilities can send them away under provider terms. Keep secrets and unnecessary sensitive data out of prompts and arguments unless explicitly authorized.

Inspect before mutation, define target and success criteria, act conservatively, and verify afterward. Use `Promise.all` only for independent work. `compute_poll` inspects detached work and `compute_cancel` cancels a known job. Cancellation propagates through active work but cannot prove external effects rolled back; inspect targets afterward. Jobs are session-scoped and exist only while Phi is open.
