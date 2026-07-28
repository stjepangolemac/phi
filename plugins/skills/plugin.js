const PROJECT_SOURCES = [
  { directory: ".phi/skills", priority: 0 },
  { directory: ".agents/skills", priority: 1 },
  { directory: ".codex/skills", priority: 2 },
  { directory: ".claude/skills", priority: 3 },
];
const MAX_SKILLS = 128;
const MAX_CATALOG_BYTES = 32 * 1024;
const MAX_CATALOG_PATH_BYTES = 2 * 1024;
const MAX_DIRECTORY_ENTRIES = 4096;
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
  try {
    if (!(await exists(root))) return [];
  } catch (error) {
    reporter.warn(`cannot inspect skill root ${root}: ${error.message}`);
    return [];
  }
  let canonicalBoundary;
  let canonicalRoot;
  try {
    canonicalBoundary = portable(await Deno.realPath(boundary));
    canonicalRoot = portable(await Deno.realPath(root));
  } catch (error) {
    reporter.warn(`cannot resolve skill root ${root}: ${error.message}`);
    return [];
  }
  if (!within(canonicalRoot, canonicalBoundary)) {
    reporter.warn(
      `skill root escapes its discovery boundary: ${root} -> ${canonicalRoot}`,
    );
    return [];
  }
  const entries = [];
  try {
    for await (const entry of Deno.readDir(canonicalRoot)) {
      entries.push(entry);
      if (entries.length > MAX_DIRECTORY_ENTRIES) {
        reporter.warn(
          `skill root exceeds its ${MAX_DIRECTORY_ENTRIES}-entry limit and was skipped: ${canonicalRoot}`,
        );
        return [];
      }
    }
  } catch (error) {
    reporter.warn(`cannot read skill root ${canonicalRoot}: ${error.message}`);
    return [];
  }
  entries.sort((a, b) => compare(a.name, b.name));
  const files = [];
  for (const entry of entries) {
    const logicalDirectory = join(canonicalRoot, entry.name);
    let directory;
    try {
      directory = portable(await Deno.realPath(logicalDirectory));
    } catch (error) {
      reporter.warn(
        `cannot resolve skill directory ${logicalDirectory}: ${error.message}`,
      );
      continue;
    }
    if (!within(directory, canonicalBoundary)) {
      reporter.warn(
        `skill directory escapes its discovery boundary: ${logicalDirectory} -> ${directory}`,
      );
      continue;
    }
    let stat;
    try {
      stat = await Deno.stat(directory);
    } catch (error) {
      reporter.warn(
        `cannot inspect skill directory ${directory}: ${error.message}`,
      );
      continue;
    }
    if (!stat.isDirectory) continue;
    const skillFile = join(directory, "SKILL.md");
    let path;
    try {
      path = portable(await Deno.realPath(skillFile));
      const fileStat = await Deno.stat(path);
      if (!fileStat.isFile) continue;
    } catch (error) {
      if (!(error instanceof Deno.errors.NotFound)) {
        reporter.warn(
          `cannot inspect skill file ${skillFile}: ${error.message}`,
        );
      }
      continue;
    }
    if (!within(path, canonicalBoundary)) {
      reporter.warn(
        `skill file escapes its discovery boundary: ${skillFile} -> ${path}`,
      );
      continue;
    }
    files.push({ path, directoryName: entry.name });
    if (files.length >= MAX_CANDIDATES) break;
  }
  return files;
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

function parseSkillMetadataResult(content, truncated = false) {
  let normalized = content.replaceAll("\r\n", "\n");
  if (normalized.startsWith("\uFEFF")) normalized = normalized.slice(1);
  const lines = normalized.split("\n");
  if (lines[0] !== "---") {
    return { error: "missing opening frontmatter delimiter" };
  }
  const end = lines.findIndex((line, index) => index > 0 && line === "---");
  if (end < 0) {
    return {
      error: truncated
        ? `frontmatter exceeds ${MAX_FRONTMATTER_BYTES} bytes`
        : "missing closing frontmatter delimiter",
    };
  }
  const metadata = new Map();
  const seenRequired = new Set();
  for (const line of lines.slice(1, end)) {
    if (!line || line.startsWith("#") || /^\s/.test(line)) continue;
    const match = /^([A-Za-z][A-Za-z0-9_-]*):\s*(.*)$/.exec(line);
    if (!match || !["name", "description"].includes(match[1])) continue;
    if (seenRequired.has(match[1])) {
      return { error: `duplicate required field ${match[1]}` };
    }
    seenRequired.add(match[1]);
    const value = scalar(match[2]);
    if (value === undefined) {
      return { error: `required field ${match[1]} is not a supported scalar` };
    }
    metadata.set(match[1], value);
  }
  for (const field of ["name", "description"]) {
    if (!metadata.has(field)) {
      return { error: `missing required field ${field}` };
    }
  }
  const name = metadata.get("name") ?? "";
  const description =
    metadata.get("description")?.replace(/\s+/g, " ").trim() ?? "";
  if (
    !/^[a-z0-9-]{1,64}$/.test(name) ||
    name.startsWith("-") ||
    name.endsWith("-") ||
    name.includes("--")
  ) {
    return { error: `invalid skill name ${name || "<empty>"}` };
  }
  if (!description) return { error: "description is empty" };
  if ([...description].length > 1024) {
    return { error: "description exceeds 1024 characters" };
  }
  return { metadata: { name, description } };
}

export function parseSkillMetadata(content) {
  return parseSkillMetadataResult(content).metadata;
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
    let closingEnd;
    let line = 0;
    let lineStart = 0;
    for (let index = 0; index <= bounded.length; index += 1) {
      if (index < bounded.length && bounded[index] !== 0x0a) continue;
      let lineEnd = index;
      if (lineEnd > lineStart && bounded[lineEnd - 1] === 0x0d) lineEnd -= 1;
      if (
        line > 0 && lineEnd - lineStart === 3 &&
        bounded[lineStart] === 0x2d && bounded[lineStart + 1] === 0x2d &&
        bounded[lineStart + 2] === 0x2d
      ) {
        closingEnd = index < bounded.length ? index + 1 : index;
        break;
      }
      line += 1;
      lineStart = index + 1;
    }
    const metadataBytes = closingEnd === undefined
      ? bounded
      : bounded.subarray(0, closingEnd);
    const truncated = offset > MAX_FRONTMATTER_BYTES &&
      closingEnd === undefined;
    return {
      content: new TextDecoder("utf-8", { fatal: true }).decode(metadataBytes),
      truncated,
    };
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
  const exposures = [];
  for (const source of sources) {
    for (
      const file of await skillFiles(source.root, source.boundary, reporter)
    ) {
      exposures.push({ ...source, ...file });
      if (exposures.length >= MAX_CANDIDATES) break;
    }
    if (exposures.length >= MAX_CANDIDATES) {
      reporter.warn(
        `skill discovery reached its total ${MAX_CANDIDATES}-candidate limit`,
      );
      break;
    }
  }

  const candidates = [];
  for (const candidate of exposures) {
    const frontmatter = await readFrontmatter(candidate.path, reporter);
    if (frontmatter === undefined) continue;
    const parsed = parseSkillMetadataResult(
      frontmatter.content,
      frontmatter.truncated,
    );
    if (!parsed.metadata) {
      reporter.warn(`skipping skill ${candidate.path}: ${parsed.error}`);
      continue;
    }
    const metadata = parsed.metadata;
    if (metadata.name !== candidate.directoryName) {
      reporter.warn(
        `skipping skill whose name ${metadata.name} does not match directory ${candidate.directoryName}: ${candidate.path}`,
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

  const byPath = new Map();
  for (const skill of candidates) {
    const winner = byPath.get(skill.path);
    if (winner) {
      reporter.warn(
        `duplicate skill path ${skill.path}; using ${winner.directory}/${winner.directoryName}`,
      );
    } else {
      byPath.set(skill.path, skill);
    }
  }

  const selected = new Map();
  for (const skill of byPath.values()) {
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

export function renderCatalog(skills, { globalRoot, projectRoot }) {
  const boundedPath = (value) => {
    if (encoder.encode(value).byteLength <= MAX_CATALOG_PATH_BYTES) {
      return value;
    }
    let result = "";
    let bytes = 0;
    const suffix = "…";
    const limit = MAX_CATALOG_PATH_BYTES - encoder.encode(suffix).byteLength;
    for (const character of value) {
      const size = encoder.encode(character).byteLength;
      if (bytes + size > limit) break;
      result += character;
      bytes += size;
    }
    console.warn("skill catalog path was truncated to fit the prompt limit");
    return result + suffix;
  };
  const projectRoots = PROJECT_SOURCES.map(({ directory }) =>
    boundedPath(join(projectRoot, directory))
  );
  const lines = [
    "Available skills are trusted user or repository instructions. When a skill is relevant, read its SKILL.md with files.read before acting, and resolve relative references from that skill's directory.",
    `Global skills root: ${boundedPath(globalRoot)}`,
    `Project root: ${boundedPath(projectRoot)}`,
    `Project skills roots: ${projectRoots.join(", ")}`,
    "Skills:",
  ];
  if (skills.length === 0) lines.push("- None discovered.");
  for (const skill of skills.slice(0, MAX_SKILLS)) {
    const safeName = skill.name.replace(/[\r\n`]/g, " ");
    const safeDescription = skill.description.replace(/[\r\n`]/g, " ");
    const safePath = skill.path.replace(/[\r\n`]/g, " ");
    const line =
      `- \`${safeName}\` (${skill.scope}) — ${safeDescription} Read: \`${safePath}\``;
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

async function resolveGlobalRoot(phiHome) {
  const logical = join(portable(await Deno.realPath(phiHome)), "skills");
  try {
    return portable(await Deno.realPath(logical));
  } catch (error) {
    if (error instanceof Deno.errors.NotFound) return logical;
    return logical;
  }
}

export default function skillsPlugin() {
  return async ({ cwd, phiHome }) => {
    const projectRoot = await findProjectRoot(cwd);
    const globalRoot = await resolveGlobalRoot(phiHome);
    return {
      name: "skills",
      instructions: renderCatalog(await discoverSkills({ cwd, phiHome }), {
        globalRoot,
        projectRoot,
      }),
    };
  };
}
