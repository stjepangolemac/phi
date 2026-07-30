# Agents, scripts, and skills

An **agent** is a fresh isolated child conversation; a **script** is saved JavaScript run by `compute({ path, input })`; a **skill** is trusted instruction and supporting material discovered for an agent; a **capability** is a configured operation callable from compute.

Children receive their prompt, parent working directory, and configured capabilities, but not parent messages, provider items, durable history, or recursive child creation. They inherit exact selection unless given a configured profile. Parent cancellation cancels child work. Use strict structured output when a later step needs machine-checked data.

Saved scripts need no registry, extension, or special directory. Phi snapshots a readable UTF-8 regular file when invoked; later edits affect later calls. Scripts have the same restricted environment, capabilities, cancellation, and cwd path resolution as inline code. Package one beside a skill only when reuse and documented input/output justify it; location grants no privilege.

Global discovery checks `$PHI_HOME/skills/<name>/SKILL.md`. Project discovery checks direct children of `.phi/skills`, `.agents/skills`, `.codex/skills`, and `.claude/skills` at the Git/worktree root (or cwd outside Git), in that precedence before global skills. Supporting files may nest; discovery does not recurse into skill directories. Directory and lowercase hyphenated frontmatter `name` must match, with a scalar `description`. Earlier roots shadow later roots. Canonical paths deduplicate aliases; project symlinks must target inside the project and global symlinks inside global skills root. Invalid or shadowed skills are skipped with bounded diagnostics.

The skills plugin provides discovery metadata, not a capability. Bodies and references are read progressively. To install this skill globally, copy this complete `phi` directory unchanged to `$PHI_HOME/skills/phi`; do not merge it with an old skill. Ensure skills support is configured, run `phi check-config`, and verify activation in a fresh chat. For a missing skill, check root, name, frontmatter, precedence, then symlink containment.
