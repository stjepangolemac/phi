import {
  discoverSkills,
  findProjectRoot,
  parseSkillMetadata,
  renderCatalog,
} from "./plugin.js";
import skillsPlugin from "./plugin.js";

function assert(condition, message = "assertion failed") {
  if (!condition) throw new Error(message);
}

async function writeSkill(
  path,
  name,
  description = "A useful skill.",
  extra = "",
) {
  await Deno.mkdir(path, { recursive: true });
  await Deno.writeTextFile(
    `${path}/SKILL.md`,
    `---\nname: ${name}\ndescription: ${description}\n${extra}---\n\n# body-for-${name}\n`,
  );
}

Deno.test("parses the documented tolerant frontmatter subset", () => {
  const parsed = parseSkillMetadata(
    `---\r\nname: "security-review"\r\ndescription: Review   code carefully.\r\nlicense: MIT\r\nmetadata:\r\n  owner: team\r\ntags: [one, two]\r\nnot yaml but optional\r\n---\r\nbody`,
  );
  assert(parsed?.name === "security-review");
  assert(parsed?.description === "Review code carefully.");
  assert(parseSkillMetadata("# no frontmatter") === undefined);
  assert(
    parseSkillMetadata("---\nname: missing-description\n---") === undefined,
  );
  assert(
    parseSkillMetadata("---\nname: x\ndescription: >\n  folded\n---") ===
      undefined,
  );
  assert(
    parseSkillMetadata("---\nname: x\nname: y\ndescription: okay\n---") ===
      undefined,
  );
  assert(
    parseSkillMetadata(
      "---\nname: x\ndescription: okay\ndescription: again\n---",
    ) === undefined,
  );
  assert(
    parseSkillMetadata("---\nname: x\ndescription: okay\n---trailing") ===
      undefined,
  );
  assert(
    parseSkillMetadata("\uFEFF---\nname: unicode\ndescription: okay\n---")
      ?.name === "unicode",
  );
  assert(
    parseSkillMetadata(
      "---\nname: 'quoted-name'\ndescription: 'quoted value'\n---",
    )?.description === "quoted value",
  );
  assert(
    parseSkillMetadata(
      '---\nname: "quoted-name "\ndescription: okay\n---',
    ) === undefined,
  );
});

Deno.test("enforces standard skill identifiers and description bounds", () => {
  for (
    const name of [
      "Uppercase",
      "under_score",
      "has space",
      "-leading",
      "trailing-",
      "two--hyphens",
      "x".repeat(65),
    ]
  ) {
    assert(
      parseSkillMetadata(`---\nname: ${name}\ndescription: okay\n---`) ===
        undefined,
      name,
    );
  }
  assert(
    parseSkillMetadata("---\nname: a-1\ndescription: okay\n---")?.name ===
      "a-1",
  );
  assert(
    parseSkillMetadata(
      `---\nname: x\ndescription: ${"d".repeat(1025)}\n---`,
    ) === undefined,
  );
  assert(
    parseSkillMetadata(
      `---\nname: x\ndescription: ${"😀".repeat(1024)}\n---`,
    )?.description === "😀".repeat(1024),
  );
  assert(
    parseSkillMetadata(
      `---\nname: x\ndescription: ${"😀".repeat(1025)}\n---`,
    ) === undefined,
  );
});

Deno.test("diagnostics identify invalid required metadata without aborting discovery", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  const messages = [];
  const originalWarn = console.warn;
  console.warn = (message) => messages.push(String(message));
  try {
    await Deno.mkdir(`${root}/.git`);
    const missing = `${home}/skills/missing`;
    await Deno.mkdir(missing, { recursive: true });
    await Deno.writeTextFile(`${missing}/SKILL.md`, "---\nname: missing\n---");
    const oversized = `${home}/skills/oversized`;
    await Deno.mkdir(oversized, { recursive: true });
    await Deno.writeTextFile(
      `${oversized}/SKILL.md`,
      `---\nname: oversized\ndescription: ${"x".repeat(20 * 1024)}`,
    );
    const invalidUtf8 = `${home}/skills/invalid-utf8`;
    await Deno.mkdir(invalidUtf8, { recursive: true });
    await Deno.writeFile(
      `${invalidUtf8}/SKILL.md`,
      new Uint8Array([0xff, 0xfe, 0xfd]),
    );
    assert((await discoverSkills({ cwd: root, phiHome: home })).length === 0);
    assert(
      messages.some((message) =>
        message.includes("missing required field description")
      ),
    );
    assert(
      messages.some((message) =>
        message.includes("frontmatter exceeds 16384 bytes")
      ),
    );
    assert(
      messages.some((message) => message.includes("invalid-utf8/SKILL.md")),
    );
  } finally {
    console.warn = originalWarn;
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("valid frontmatter ignores a split multibyte character in the body", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    const skill = `${home}/skills/unicode-body`;
    await Deno.mkdir(skill, { recursive: true });
    const frontmatter =
      "---\nname: unicode-body\ndescription: valid metadata\n---\n";
    const prefix = new TextEncoder().encode(frontmatter);
    const padding = new Uint8Array(16 * 1024 - 1 - prefix.length).fill(0x78);
    const emoji = new TextEncoder().encode("😀");
    const content = new Uint8Array(
      prefix.length + padding.length + emoji.length,
    );
    content.set(prefix);
    content.set(padding, prefix.length);
    content.set(emoji, prefix.length + padding.length);
    await Deno.writeFile(`${skill}/SKILL.md`, content);
    const skills = await discoverSkills({ cwd: root, phiHome: home });
    assert(skills.map((entry) => entry.name).join(",") === "unicode-body");
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("finds the git root and uses the starting directory outside git", async () => {
  const root = await Deno.makeTempDir();
  const outside = await Deno.makeTempDir();
  try {
    await Deno.writeTextFile(`${root}/.git`, "gitdir: elsewhere");
    await Deno.mkdir(`${root}/a/b`, { recursive: true });
    await Deno.mkdir(`${outside}/nested`);
    assert(await findProjectRoot(`${root}/a/b`) === await Deno.realPath(root));
    assert(
      await findProjectRoot(`${outside}/nested`) ===
        await Deno.realPath(`${outside}/nested`),
    );
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(outside, { recursive: true });
  }
});

Deno.test("discovers global and all project roots but not nested skills", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    await writeSkill(`${home}/skills/global-only`, "global-only");
    await writeSkill(`${home}/skills/team/nested`, "nested");
    const roots = [".phi", ".agents", ".codex", ".claude"];
    for (const [index, source] of roots.entries()) {
      const name = `project-${index}`;
      await writeSkill(`${root}/${source}/skills/${name}`, name);
    }
    await writeSkill(`${root}/.phi/skills/team/deep`, "deep");
    const skills = await discoverSkills({ cwd: root, phiHome: home });
    assert(
      skills.map((skill) => skill.name).join(",") ===
        "global-only,project-0,project-1,project-2,project-3",
      JSON.stringify(skills),
    );
    assert(
      skills.find((skill) => skill.name === "global-only")?.scope === "global",
    );
    assert(skills.filter((skill) => skill.scope === "project").length === 4);
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("enforces directory names, precedence, and canonical deduplication", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    await writeSkill(`${home}/skills/conflict`, "conflict", "global");
    await writeSkill(`${root}/.claude/skills/conflict`, "conflict", "claude");
    await writeSkill(`${root}/.phi/skills/conflict`, "conflict", "phi");
    await writeSkill(`${root}/.phi/skills/wrong-directory`, "different-name");
    await writeSkill(`${root}/shared`, "shared");
    await Deno.mkdir(`${root}/.agents/skills`, { recursive: true });
    await Deno.mkdir(`${root}/.codex/skills`, { recursive: true });
    await Deno.symlink(`${root}/shared`, `${root}/.agents/skills/shared`);
    await Deno.symlink(`${root}/shared`, `${root}/.codex/skills/shared`);
    const skills = await discoverSkills({ cwd: root, phiHome: home });
    assert(
      skills.find((skill) => skill.name === "conflict")?.description === "phi",
    );
    assert(skills.filter((skill) => skill.name === "shared").length === 1);
    assert(!skills.some((skill) => skill.name === "different-name"));

    await writeSkill(`${root}/alias-target`, "valid-alias");
    await Deno.symlink(
      `${root}/alias-target`,
      `${root}/.phi/skills/invalid-alias`,
    );
    await Deno.symlink(
      `${root}/alias-target`,
      `${root}/.agents/skills/valid-alias`,
    );
    const aliases = await discoverSkills({ cwd: root, phiHome: home });
    assert(aliases.some((skill) => skill.name === "valid-alias"));
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("silently deduplicates skills exposed through aliased roots", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  const messages = [];
  const originalWarn = console.warn;
  console.warn = (message) => messages.push(String(message));
  try {
    await Deno.mkdir(`${root}/.git`);
    await writeSkill(`${root}/.skills/example`, "example");
    await Deno.mkdir(`${root}/.codex`, { recursive: true });
    await Deno.mkdir(`${root}/.claude`, { recursive: true });
    await Deno.symlink(`${root}/.skills`, `${root}/.codex/skills`);
    await Deno.symlink(`${root}/.skills`, `${root}/.claude/skills`);
    await writeSkill(`${root}/.phi/skills/conflict`, "conflict", "phi");
    await writeSkill(`${root}/.agents/skills/conflict`, "conflict", "agents");

    const skills = await discoverSkills({ cwd: root, phiHome: home });
    assert(skills.map((skill) => skill.name).join(",") === "conflict,example");
    assert(messages.length === 1, JSON.stringify(messages));
    assert(messages[0].startsWith("shadowed skill conflict:"), messages[0]);
  } finally {
    console.warn = originalWarn;
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("rejects escaping and broken direct-child symlinks", async () => {
  const root = await Deno.makeTempDir();
  const outside = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    await writeSkill(`${outside}/escaped`, "escaped");
    await Deno.mkdir(`${root}/.phi/skills`, { recursive: true });
    await Deno.symlink(`${outside}/escaped`, `${root}/.phi/skills/escaped`);
    await Deno.symlink(`${root}/missing`, `${root}/.phi/skills/broken`);
    await writeSkill(`${root}/.phi/skills/inside`, "inside");
    const skills = await discoverSkills({ cwd: root, phiHome: home });
    assert(skills.map((skill) => skill.name).join(",") === "inside");
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(outside, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("renders roots when empty and keeps skill bodies out of the catalog", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    const empty = await skillsPlugin()({ cwd: root, phiHome: home });
    const canonicalHome = await Deno.realPath(home);
    const canonicalRoot = await Deno.realPath(root);
    assert(
      empty.instructions.includes(
        `Global skills root: ${canonicalHome}/skills`,
      ),
    );
    assert(empty.instructions.includes(`Project root: ${canonicalRoot}`));
    assert(empty.instructions.includes("None discovered"));
    await writeSkill(
      `${home}/skills/review`,
      "review",
      "Review code.",
      "metadata:\n  ignored: true\nallowed-tools: files.read\n",
    );
    await Deno.writeTextFile(
      `${home}/skills/review/references.md`,
      "SECRET-BODY",
    );
    const configured = await skillsPlugin()({ cwd: root, phiHome: home });
    assert(configured.instructions.includes("review"));
    assert(configured.instructions.includes("(global)"));
    assert(configured.instructions.includes(`${home}/skills/review/SKILL.md`));
    assert(!configured.instructions.includes("body-for-review"));
    assert(!configured.instructions.includes("SECRET-BODY"));
    assert(!configured.instructions.includes("allowed-tools"));
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("advertises the canonical global root when skills is a symlink", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  const actual = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    await Deno.symlink(actual, `${home}/skills`);
    await writeSkill(`${actual}/linked`, "linked");
    const configured = await skillsPlugin()({ cwd: root, phiHome: home });
    assert(
      configured.instructions.includes(
        `Global skills root: ${await Deno.realPath(actual)}`,
      ),
    );
    assert(
      configured.instructions.includes(
        `${await Deno.realPath(actual)}/linked/SKILL.md`,
      ),
    );
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
    await Deno.remove(actual, { recursive: true });
  }
});

Deno.test("a cyclic global root is fail-soft", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    await Deno.symlink("skills", `${home}/skills`);
    const configured = await skillsPlugin()({ cwd: root, phiHome: home });
    assert(configured.instructions.includes("None discovered"));
    assert(
      configured.instructions.includes(
        `Global skills root: ${await Deno.realPath(home)}/skills`,
      ),
    );
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("fresh discovery observes additions, edits, and removals", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    assert((await discoverSkills({ cwd: root, phiHome: home })).length === 0);
    await writeSkill(`${home}/skills/live`, "live", "first");
    assert(
      (await discoverSkills({ cwd: root, phiHome: home }))[0].description ===
        "first",
    );
    await writeSkill(`${home}/skills/live`, "live", "second");
    assert(
      (await discoverSkills({ cwd: root, phiHome: home }))[0].description ===
        "second",
    );
    await Deno.remove(`${home}/skills/live`, { recursive: true });
    assert((await discoverSkills({ cwd: root, phiHome: home })).length === 0);
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("bounds metadata, root entries, and catalog entries", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    await writeSkill(
      `${root}/.phi/skills/oversized`,
      "oversized",
      "x".repeat(20 * 1024),
    );
    assert((await discoverSkills({ cwd: root, phiHome: home })).length === 0);
    const crowded = `${root}/.agents/skills`;
    await Deno.mkdir(crowded, { recursive: true });
    for (let index = 0; index < 4097; index += 1) {
      Deno.writeTextFileSync(`${crowded}/entry-${index}`, "");
    }
    assert((await discoverSkills({ cwd: root, phiHome: home })).length === 0);
    const catalog = renderCatalog(
      Array.from({ length: 140 }, (_, index) => ({
        name: `skill-${String(index).padStart(3, "0")}`,
        description: "bounded",
        scope: "global",
        path: `/tmp/skill-${index}/SKILL.md`,
      })),
      { globalRoot: "/tmp/home/skills", projectRoot: "/tmp/project" },
    );
    assert(
      catalog.split("\n").filter((line) => line.startsWith("-")).length === 128,
    );
    const longCatalog = renderCatalog([], {
      globalRoot: `/tmp/${"g".repeat(40 * 1024)}`,
      projectRoot: `/tmp/${"p".repeat(40 * 1024)}`,
    });
    assert(new TextEncoder().encode(longCatalog).byteLength <= 32 * 1024);
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});
