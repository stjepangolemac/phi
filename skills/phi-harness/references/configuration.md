# Configuration

Run `phi --json status` to see the active home, starting directory, and configuration path.

`PHI_HOME` defaults to `~/.phi`. Phi uses `$PHI_HOME/config.js` unless `--config PATH` is explicit. There is no workspace configuration or precedence chain.

The bundled skills plugin discovers global skills only from `$PHI_HOME/skills/**/SKILL.md`. Project skills are discovered from `.phi/skills`, `.agents/skills`, `.codex/skills`, and `.claude/skills` at the Git/worktree root, with project Phi definitions taking precedence and canonical paths deduplicating symlinks. Project symlink targets must remain inside the canonical project root; global targets remain inside the canonical global skills root. Traversal, candidate count, metadata reads, warnings, catalog entries, and catalog bytes are bounded.

Initialization migrates only the byte-for-byte unmodified previous default config to add `phi:skills`. Customized existing configs are preserved and must explicitly import `skills` from `phi:skills` and include `skills()` in their plugin array.

```text
$PHI_HOME/
  config.js
  deno.lock
  builtins/<version>/
    host.js
    import_map.json
    plugins/*/plugin.js
  sessions/<id>/{meta.json,events.jsonl,state.json}
```

`config.js` default-exports:

```js
export default {
  model: "gpt-5.6-luna",
  reasoning: "low",
  serviceTier: "default",
  plugins: [pluginFactory(), anotherPlugin()],
};
```

Use standard Deno local, JSR, npm, or HTTPS imports. Deno owns its cache and `$PHI_HOME/deno.lock`; Phi has no installer, updater, revision lock, or installed-plugin directory. The materialized import map supplies the official `phi:*` aliases used by the default config.

All plugins load into one trusted `deno -A` host. They may use filesystem, environment, network, subprocess, and Deno APIs without restrictions. Core does not manage secrets. A plugin may document credential files in `$PHI_HOME`; the OpenAI plugin intentionally reads only `~/.codex/auth.json`.

Every new turn, including a resumed session, reloads the current configuration. Sessions retain normalized conversation/provider state, not configuration or plugin snapshots. `/reload` announces that current config will be used on the next turn. A failed host reload fails the turn rather than silently using an older composition.

There are no initial source, CPU, wall-time, memory, stack, output, call-count, or concurrency limits. This is intentional and must remain clearly documented if configuration grows limit settings later.
