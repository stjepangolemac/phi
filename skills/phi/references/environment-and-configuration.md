# Environment and configuration

Run `phi --json status` first. It reports active workspace, Phi home, selected configuration path, and selection; do not infer these from checkout paths or shell history.

`PHI_HOME` selects Phi's home and otherwise defaults to `~/.phi`. Phi reads `$PHI_HOME/config.js` unless started with `--config PATH`; it does not search for or merge project configuration. `--cwd PATH` selects the starting directory for relative plugin paths and process work. A source checkout is only a directory until explicitly used as working directory or configuration source.

Configuration is JavaScript imports followed by one default-export object: required selection keys are `model`, `reasoning`, and `serviceTier`; `agentProfiles` is optional; `plugins` contains imported plugin factory calls. Minimal shape: `import openai from "phi:openai"; export default { model: "…", reasoning: "…", serviceTier: "…", plugins: [openai()] };` Use catalog-supported values and add only trusted, documented imports; never put credentials in this file.

Inspect configuration structurally before editing: imports, default selection, plugins, and agent profiles—not secret values or unrelated private data. Make the smallest requested edit and keep a recovery copy outside the active path when needed. JavaScript imports and configured plugins are trusted code; review origin and privileges before adding them. Put credentials only in the provider or plugin's documented mechanism, never in skills, commands, repositories, or diagnostics.

Run `phi check-config` after every edit. If it fails, correct or restore the smallest change and rerun it. Use `/reload` to validate and adopt a valid edit for the next open-conversation turn; new and resumed turns use current configuration. Recheck status and the affected behavior. If status identifies another configuration, stop and resolve home, explicit configuration, or process-context mismatch.
