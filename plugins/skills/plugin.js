const PROJECT_SOURCES = [
  { directory: ".phi/skills", priority: 0 },
  { directory: ".agents/skills", priority: 1 },
  { directory: ".codex/skills", priority: 2 },
  { directory: ".claude/skills", priority: 3 },
];
const MAX_SKILLS = 128;
const MAX_CATALOG_BYTES = 32 * 1024;
const MAX_TRAVERSAL_ENTRIES = 4096;
const MAX_CANDIDATES = 512;
const MAX_FRONTMATTER_BYTES = 16 * 1024;
const MAX_WARNINGS = 20;
const encoder = new TextEncoder();

function portable(path) {
  const normalized = path.replaceAll("\\", "/");
  return normalized.length > 1 ? normalized.replace(/\/$/, "") : normalized;
}

function compare(left, right) {
  return left < right ? -1 : left > right ? 1 : 0;
}

function join(root, relative) {
  const normalized = portable(root);
  return normalized === "/" ? `/${relative}` : `${normalized}/${relative}`;
}

function parent(path) {
  const normalized = portable(path);
  const index = normalized.lastIndexOf("/");
  return index <= 0
    ? normalized.slice(0, index + 1) || "/"
    : normalized.slice(0, index);
}

function within(path, boundary) {
  let candidate = portable(path);
  let root = portable(boundary);
  if (Deno.build.os === "windows") {
    candidate = candidate.toLowerCase();
    root = root.toLowerCase();
  }
  return candidate === root || candidate.startsWith(`${root}/`);
}

function warnings() {
  let emitted = 0;
  let suppressed = 0;
  return {
    warn(message) {
      if (emitted < MAX_WARNINGS) {
        console.warn(message);
        emitted += 1;
      } else {
        suppressed += 1;
      }
    },
    finish() {
      if (suppressed > 0) {
        console.warn(`suppressed ${suppressed} additional skill warnings`);
      }
    },
  };
}

async function exists(path) {
  try {
    await Deno.lstat(path);
    return true;
  } catch (error) {
    if (error instanceof Deno.errors.NotFound) return false;
    throw error;
  }
}

export async function findProjectRoot(cwd) {
  const starting = portable(await Deno.realPath(cwd));
  let current = starting;
  while (true) {
    if (await exists(join(current, ".git"))) return current;
    const next = parent(current);
    if (next === current || !next) return starting;
    current = next;
  }
}

async function skillFiles(root, boundary, reporter) {
  if (!(await exists(root))) return [];
  let canonicalBoundary;
  try {
    canonicalBoundary = portable(await Deno.realPath(boundary));
  } catch (error) {
    reporter.warn(
      `cannot resolve skill boundary ${boundary}: ${error.message}`,
    );
    return [];
  }
  const pending = [root];
  const visitedDirectories = new Set();
  const files = new Set();
  let inspected = 0;
  while (pending.length > 0 && inspected < MAX_TRAVERSAL_ENTRIES) {
    const candidate = pending.shift();
    let canonical;
    try {
      canonical = portable(await Deno.realPath(candidate));
    } catch (error) {
      reporter.warn(`cannot resolve skill path ${candidate}: ${error.message}`);
      continue;
    }
    if (!within(canonical, canonicalBoundary)) {
      reporter.warn(
        `skill path escapes its discovery boundary: ${candidate} -> ${canonical}`,
      );
      continue;
    }
    let stat;
    try {
      stat = await Deno.stat(canonical);
    } catch (error) {
      reporter.warn(`cannot inspect skill path ${canonical}: ${error.message}`);
      continue;
    }
    if (!stat.isDirectory || visitedDirectories.has(canonical)) continue;
    visitedDirectories.add(canonical);
    const entries = [];
    const remaining = MAX_TRAVERSAL_ENTRIES - inspected;
    let oversized = false;
    try {
      for (const entry of Deno.readDirSync(canonical)) {
        entries.push(entry);
        if (entries.length > remaining) {
          oversized = true;
          break;
        }
      }
    } catch (error) {
      reporter.warn(
        `cannot read skill directory ${canonical}: ${error.message}`,
      );
      continue;
    }
    if (oversized) {
      reporter.warn(
        `skill directory exceeds the remaining traversal budget and was skipped: ${canonical}`,
      );
      inspected = MAX_TRAVERSAL_ENTRIES;
      break;
    }
    entries.sort((a, b) => compare(a.name, b.name));
    for (const entry of entries) {
      inspected += 1;
      const path = join(canonical, entry.name);
      let resolved;
      try {
        resolved = portable(await Deno.realPath(path));
      } catch (error) {
        reporter.warn(`cannot resolve skill entry ${path}: ${error.message}`);
        continue;
      }
      if (!within(resolved, canonicalBoundary)) {
        reporter.warn(
          `skill entry escapes its discovery boundary: ${path} -> ${resolved}`,
        );
        continue;
      }
      let entryStat;
      try {
        entryStat = await Deno.stat(resolved);
      } catch (error) {
        reporter.warn(
          `cannot inspect skill entry ${resolved}: ${error.message}`,
        );
        continue;
      }
      if (entryStat.isDirectory) pending.push(resolved);
      else if (entryStat.isFile && entry.name === "SKILL.md") {
        files.add(resolved);
      }
      if (files.size >= MAX_CANDIDATES) break;
    }
    if (files.size >= MAX_CANDIDATES) break;
  }
  if (inspected >= MAX_TRAVERSAL_ENTRIES) {
    reporter.warn(
      `skill traversal reached its ${MAX_TRAVERSAL_ENTRIES}-entry limit at ${root}`,
    );
  }
  if (files.size >= MAX_CANDIDATES) {
    reporter.warn(
      `skill discovery reached its ${MAX_CANDIDATES}-candidate limit at ${root}`,
    );
  }
  return [...files].sort(compare);
}

function withoutComment(value) {
  const leading = value.trimStart();
  const quote = leading[0];
  if (quote !== "'" && quote !== '"') {
    for (let index = 0; index < leading.length; index += 1) {
      if (
        leading[index] === "#" && index > 0 && /\s/.test(leading[index - 1])
      ) {
        return leading.slice(0, index).trim();
      }
    }
    return leading.trim();
  }
  for (let index = 1; index < leading.length; index += 1) {
    const character = leading[index];
    if (quote === "'") {
      if (character !== "'") continue;
      if (leading[index + 1] === "'") {
        index += 1;
        continue;
      }
    } else {
      if (character === "\\") {
        index += 1;
        continue;
      }
      if (character !== '"') continue;
    }
    const remainder = leading.slice(index + 1).trim();
    return !remainder || remainder.startsWith("#")
      ? leading.slice(0, index + 1)
      : leading.trim();
  }
  return leading.trim();
}

function isImplicitNonString(value) {
  if (/^(?:null|true|false|~)$/i.test(value)) return true;
  return /^[+-]?(?:0o[0-7_]+|0x[0-9a-f_]+|(?:\d[\d_]*)(?:\.[\d_]*)?(?:e[+-]?[\d_]+)?|\.[\d_]+(?:e[+-]?[\d_]+)?|\.inf|\.nan)$/i
    .test(value);
}

function scalar(value) {
  const trimmed = withoutComment(value);
  if (!trimmed) return undefined;
  if (trimmed.startsWith('"')) {
    if (!trimmed.endsWith('"')) return undefined;
    try {
      const parsed = JSON.parse(trimmed);
      return typeof parsed === "string" ? parsed : undefined;
    } catch {
      return undefined;
    }
  }
  if (trimmed.startsWith("'")) {
    if (!trimmed.endsWith("'")) return undefined;
    const inner = trimmed.slice(1, -1);
    for (let index = 0; index < inner.length; index += 1) {
      if (inner[index] !== "'") continue;
      if (inner[index + 1] !== "'") return undefined;
      index += 1;
    }
    return inner.replaceAll("''", "'");
  }
  if (/^[,[\]{}#&*!|>'"%@`]/.test(trimmed)) return undefined;
  if (/^[-?:](?:\s|$)/.test(trimmed) || /:\s/.test(trimmed)) return undefined;
  if (isImplicitNonString(trimmed)) return undefined;
  for (const character of trimmed) {
    if (character.charCodeAt(0) < 0x20) return undefined;
  }
  return trimmed;
}

export function parseSkillMetadata(content) {
  let normalized = content.replaceAll("\r\n", "\n");
  if (normalized.startsWith("\uFEFF")) normalized = normalized.slice(1);
  const lines = normalized.split("\n");
  if (lines[0] !== "---") return undefined;
  const end = lines.findIndex((line, index) => index > 0 && line === "---");
  if (end < 0) return undefined;
  const metadata = new Map();
  const seen = new Set();
  for (const line of lines.slice(1, end)) {
    if (!line || line.startsWith("#")) continue;
    if (/^\s/.test(line)) return undefined;
    const match = /^([A-Za-z][A-Za-z0-9_-]*):\s*(.*)$/.exec(line);
    if (!match || seen.has(match[1])) return undefined;
    seen.add(match[1]);
    const value = scalar(match[2]);
    if (value === undefined) return undefined;
    if (["name", "description"].includes(match[1])) {
      metadata.set(match[1], value);
    }
  }
  const name = metadata.get("name")?.trim() ?? "";
  const description =
    metadata.get("description")?.replace(/\s+/g, " ").trim() ?? "";
  if (!name || name.length > 128 || !description || description.length > 1024) {
    return undefined;
  }
  return { name, description: description.slice(0, 300) };
}

async function readFrontmatter(path, reporter) {
  let file;
  try {
    file = await Deno.open(path, { read: true });
    const bytes = new Uint8Array(MAX_FRONTMATTER_BYTES + 1);
    let offset = 0;
    while (offset < bytes.length) {
      const count = await file.read(bytes.subarray(offset));
      if (count === null) break;
      offset += count;
    }
    const bounded = bytes.subarray(0, Math.min(offset, MAX_FRONTMATTER_BYTES));
    return new TextDecoder().decode(bounded);
  } catch (error) {
    reporter.warn(`cannot read skill metadata ${path}: ${error.message}`);
    return undefined;
  } finally {
    file?.close();
  }
}

function normalizedName(name) {
  return name.normalize("NFKC").trim().toLowerCase();
}

export async function discoverSkills({ cwd, phiHome }) {
  const projectRoot = await findProjectRoot(cwd);
  const sources = PROJECT_SOURCES.map((source) => ({
    ...source,
    scope: "project",
    root: join(projectRoot, source.directory),
    boundary: projectRoot,
  }));
  const globalRoot = join(phiHome, "skills");
  sources.push({
    directory: "$PHI_HOME/skills",
    priority: PROJECT_SOURCES.length,
    scope: "global",
    root: globalRoot,
    boundary: globalRoot,
  });

  const reporter = warnings();
  const byPath = new Map();
  for (const source of sources) {
    for (
      const path of await skillFiles(source.root, source.boundary, reporter)
    ) {
      const existing = byPath.get(path);
      if (!existing || source.priority < existing.priority) {
        byPath.set(path, { ...source, path });
      }
      if (byPath.size >= MAX_CANDIDATES) break;
    }
    if (byPath.size >= MAX_CANDIDATES) {
      reporter.warn(
        `skill discovery reached its total ${MAX_CANDIDATES}-candidate limit`,
      );
      break;
    }
  }

  const candidates = [];
  for (const candidate of byPath.values()) {
    const content = await readFrontmatter(candidate.path, reporter);
    if (content === undefined) continue;
    const metadata = parseSkillMetadata(content);
    if (!metadata) {
      reporter.warn(
        `skipping malformed or oversized skill metadata ${candidate.path}`,
      );
      continue;
    }
    candidates.push({
      ...candidate,
      ...metadata,
      key: normalizedName(metadata.name),
    });
  }
  candidates.sort((a, b) => a.priority - b.priority || compare(a.path, b.path));

  const selected = new Map();
  for (const skill of candidates) {
    const winner = selected.get(skill.key);
    if (winner) {
      reporter.warn(
        `shadowed skill ${skill.name}: ${skill.path}; using ${winner.path}`,
      );
    } else {
      selected.set(skill.key, skill);
    }
  }
  reporter.finish();
  return [...selected.values()].sort((a, b) =>
    compare(a.key, b.key) || compare(a.path, b.path)
  );
}

export function renderCatalog(skills) {
  if (skills.length === 0) return undefined;
  const header =
    "Available skills are trusted user or repository instructions. When a skill is relevant, read its SKILL.md with files.read before acting, and resolve relative references from that skill's directory.\n\nSkills:";
  const lines = [header];
  for (const skill of skills.slice(0, MAX_SKILLS)) {
    const safeName = skill.name.replace(/[\r\n`]/g, " ");
    const safeDescription = skill.description.replace(/[\r\n`]/g, " ");
    const safePath = skill.path.replace(/[\r\n`]/g, " ");
    const line = "- `" + safeName + "` — " + safeDescription + " Read: `" +
      safePath + "`";
    if (
      encoder.encode(`${lines.join("\n")}\n${line}`).byteLength >
        MAX_CATALOG_BYTES
    ) {
      console.warn(
        "skill catalog reached its prompt-size limit; remaining skills were omitted",
      );
      break;
    }
    lines.push(line);
  }
  if (skills.length > MAX_SKILLS) {
    console.warn(`skill catalog is limited to ${MAX_SKILLS} entries`);
  }
  return lines.join("\n");
}

export default function skillsPlugin() {
  return async ({ cwd, phiHome }) => ({
    name: "skills",
    instructions: renderCatalog(await discoverSkills({ cwd, phiHome })),
  });
}
