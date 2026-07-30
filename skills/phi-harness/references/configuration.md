# Configuration

Run `phi --json status` to see the active home, starting directory, and configuration path.

`PHI_HOME` defaults to `~/.phi`. Phi uses `$PHI_HOME/config.js` unless `--config PATH` is explicit. There is no workspace configuration or precedence chain.

The bundled skills plugin discovers direct children at `$PHI_HOME/skills/<name>/SKILL.md` and at `.phi/skills`, `.agents/skills`, `.codex/skills`, and `.claude/skills` under the Git/worktree root. It does not recursively discover nested skill directories. Project precedence follows that listed order before global skills, and canonical paths deduplicate aliases. Project symlink targets must remain inside the canonical project root; global targets remain inside the canonical global skills root. Root entries, candidate count, metadata reads, warnings, catalog entries, and catalog bytes are bounded.

Required frontmatter is a supported top-level scalar `name` and `description`. Names use 1–64 lowercase ASCII letters, digits, and hyphens, without edge or consecutive hyphens, and match the skill directory. Unknown scalar fields and unsupported optional metadata are ignored when required fields remain unambiguous. Optional `license`, `compatibility`, `metadata`, and `allowed-tools` fields have no runtime semantics; Phi does not enforce `allowed-tools`. Invalid skills warn and are skipped without failing configuration. The generated catalog always identifies the resolved roots and contains metadata and `SKILL.md` paths only.

Initialization migrates only byte-for-byte unmodified earlier default configs to the current defaults. Customized existing configs are preserved and opt into later defaults explicitly.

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
  agentProfiles: [
    { name: "fast", description: "Simple bounded work.", model: "gpt-5.6-luna", reasoning: "low", serviceTier: "default" },
  ],
  plugins: [pluginFactory(), anotherPlugin()],
};
```

`agentProfiles` is optional and ordered. Each entry requires a unique arbitrary name, a short description, and model, reasoning, and service-tier values supported by the active model catalog. Loading and reload validate all entries. The generated `agent()` documentation lists configured names and descriptions in array order. Omission or `[]` removes `profile` from that documentation and makes every child inherit its parent's model settings.

Use standard Deno local, JSR, npm, or HTTPS imports. Deno owns its cache and `$PHI_HOME/deno.lock`; Phi has no installer, updater, revision lock, or installed-plugin directory. The materialized import map supplies the official `phi:*` aliases used by the default config.

All plugins load into one trusted `deno -A` host. They may use filesystem, environment, network, subprocess, and Deno APIs without restrictions. Core does not manage secrets. A plugin may document credential files in `$PHI_HOME`; the OpenAI plugin intentionally reads only `~/.codex/auth.json`.

Every new turn, including a resumed session, reloads the current configuration. Sessions retain normalized conversation/provider state, not configuration or plugin snapshots. `/reload` announces that current config will be used on the next turn. A failed host reload fails the turn rather than silently using an older composition.

Skill discovery follows that same lifecycle. Later turns and resumed sessions can observe skill additions, edits, removals, and configuration changes; Phi does not store immutable skill-catalog snapshots in sessions.

Reusable compute scripts have no registry or required location. They may be packaged beside a skill or stored anywhere else readable. A skill can document a script path and its expected JSON input; `compute({ path, input })` snapshots and runs that async-function-body source without granting it additional privileges.

Compute results, poll envelopes, and retained capability output are each limited to 64 KiB. There are no source, CPU, wall-time, memory, stack, call-count, or concurrency limits.
