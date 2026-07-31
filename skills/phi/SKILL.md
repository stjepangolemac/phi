---
name: phi
description: "Operate an installed Phi safely: inspect active runtime, configuration, models, capabilities, skills, and sessions; make narrow changes; validate and adopt them."
---

# Phi operator

Use this skill to operate an installed Phi, not to develop Phi itself. **Normally begin** an investigation or change with `phi --json status` (or the same command with the explicitly intended `PHI_HOME`, `--config PATH`, and `--cwd WORKSPACE`). Its workspace, home, and configuration path are active runtime facts; its model, reasoning, and tier are new-session preference candidates, not active-conversation authority. Use `phi.session()` for an active conversation’s selection. **Any CLI invocation can initialize/materialize home and default configuration or migrate it.** For pre-mutation inspection, inspect authorized safe filesystem metadata, or make an authorized backup first.

Workflow: **inspect** status and the smallest safe metadata; **change** one explicitly selected configuration, preference, skill, or session input narrowly; **validate** configuration in the same invocation context (for example, `PHI_HOME=HOME phi --config PATH --cwd WORKSPACE check-config`); **schedule adoption** with `/reload`, then make the next open-conversation turn (which loads and can fail), or start a new session; then **verify** status and the affected behavior. `/reload` records the reminder only; it does not validate or adopt. Bare commands are safe only after confirming the default home, config, and cwd. Never expose credentials or copy secret-bearing files into prompts, logs, or commits.

Keep the installed runtime/home, source checkout, session working directory, persistent configuration, saved preferences, and durable session messages distinct. Phi does not implicitly load project configuration.

For reusable user-global saved compute scripts, use the canonical `$PHI_HOME/scripts/` directory; create it as needed. When the user asks to use a stored compute script, first read the relevant skill and any references or supporting files it names, and use an applicable skill-packaged script when one is documented. If the skill does not identify an applicable script, resolve the active home from `phi --json status` and inspect `$PHI_HOME/scripts/` for the requested global script. Invoke the selected file with its absolute path because Phi does not expand `~` or environment variables. If there is no unique match, ask for clarification instead of guessing. This directory is a convention, not a registry, and its location grants no additional privilege.

Read only the needed reference: [environment and configuration](references/environment-and-configuration.md), [models, providers, and selection](references/models-providers-and-selection.md), [capabilities, execution, and trust](references/capabilities-execution-and-trust.md), [agents, scripts, and skills](references/agents-scripts-and-skills.md), [sessions, state, and lifecycle](references/sessions-state-and-lifecycle.md), or [operations and troubleshooting](references/operations-and-troubleshooting.md).
