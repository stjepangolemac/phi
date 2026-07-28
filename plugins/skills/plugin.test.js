import {
  discoverSkills,
  findProjectRoot,
  parseSkillMetadata,
  renderCatalog,
} from "./plugin.js";

function assert(condition, message = "assertion failed") {
  if (!condition) throw new Error(message);
}

async function writeSkill(path, name, description = "A useful skill.") {
  await Deno.mkdir(path, { recursive: true });
  await Deno.writeTextFile(
    `${path}/SKILL.md`,
    `---\nname: ${name}\ndescription: ${description}\n---\n\n# ${name}\n`,
  );
}

Deno.test("parses conventional skill metadata", () => {
  const parsed = parseSkillMetadata(
    '---\r\nname: "review"\r\ndescription: Review code carefully.\r\n---\r\nbody',
  );
  assert(parsed?.name === "review");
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
    parseSkillMetadata("---\nname: x\ndescription: okay\n---trailing\n") ===
      undefined,
  );
  assert(
    parseSkillMetadata("---\nname: x\nname: y\ndescription: okay\n---") ===
      undefined,
  );
  assert(
    parseSkillMetadata("---\nname: 7\ndescription: okay\n---") === undefined,
  );
  assert(
    parseSkillMetadata(
      "---\nname: x\ndescription: okay\nmetadata:\n  nested: value\n---",
    ) === undefined,
  );
  assert(
    parseSkillMetadata(
      "---\nname: x\ndescription: okay\ntags: [one, two]\n---",
    ) === undefined,
  );
  for (
    const invalid of [
      "name: - item",
      "description: # comment",
      "tags: - item",
      "license: # comment",
      "metadata: value: nested",
    ]
  ) {
    assert(
      parseSkillMetadata(
        `---\nname: x\ndescription: okay\n${invalid}\n---`,
      ) === undefined,
      invalid,
    );
  }
  assert(
    parseSkillMetadata(
      "---\nname: x\ndescription: okay\nnot yaml\n---",
    ) === undefined,
  );
  assert(
    parseSkillMetadata(
      "---\n# comment\nname: x\ndescription: okay\nlicense: MIT\n---",
    )?.name === "x",
  );
  assert(
    parseSkillMetadata("\uFEFF---\nname: unicode\ndescription: okay\n---")
      ?.name ===
      "unicode",
  );
  assert(
    parseSkillMetadata("---\nname: 'bad'name'\ndescription: okay\n---") ===
      undefined,
  );
  assert(
    parseSkillMetadata(
      "---\nname: 'author''s-review'\ndescription: okay\n---",
    )?.name === "author's-review",
  );
  assert(
    parseSkillMetadata(
      "---\nname: 'author''s-review' # comment\ndescription: okay\n---",
    )?.name === "author's-review",
  );
  assert(
    parseSkillMetadata(
      '---\nname: "review" # comment\ndescription: okay\n---',
    )?.name === "review",
  );
  assert(
    parseSkillMetadata("---\nname: 7 # comment\ndescription: okay\n---") ===
      undefined,
  );
  assert(
    parseSkillMetadata(
      "---\nname: Don't panic # comment\ndescription: okay\n---",
    )?.name === "Don't panic",
  );
  assert(
    parseSkillMetadata(
      "---\nname: x\ndescription: Don't panic # comment\n---",
    )?.description === "Don't panic",
  );
  for (
    const implicit of [
      "null",
      "TRUE",
      "0",
      "012",
      "0o17",
      "0x10",
      "1e3",
      "-2.5E-2",
      ".inf",
      "-.Inf",
      ".nan",
      "1_000",
    ]
  ) {
    assert(
      parseSkillMetadata(
        `---\nname: ${implicit}\ndescription: okay\n---`,
      ) === undefined,
      implicit,
    );
    assert(
      parseSkillMetadata(
        `---\nname: "${implicit}"\ndescription: okay\n---`,
      )?.name === implicit,
      `quoted ${implicit}`,
    );
  }
});

Deno.test("finds a git project root from a nested directory", async () => {
  const root = await Deno.makeTempDir();
  try {
    await Deno.writeTextFile(`${root}/.git`, "gitdir: elsewhere");
    await Deno.mkdir(`${root}/a/b`, { recursive: true });
    assert(await findProjectRoot(`${root}/a/b`) === await Deno.realPath(root));
  } finally {
    await Deno.remove(root, { recursive: true });
  }
});

Deno.test("uses the starting directory outside git and discovers global skills", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/nested`);
    await writeSkill(`${home}/skills/global-only`, "global-only");
    assert(
      await findProjectRoot(`${root}/nested`) ===
        await Deno.realPath(`${root}/nested`),
    );
    const skills = await discoverSkills({
      cwd: `${root}/nested`,
      phiHome: home,
    });
    assert(skills.length === 1);
    assert(skills[0].scope === "global");
    assert(skills[0].name === "global-only");
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("discovers, deduplicates, and applies project precedence", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    await writeSkill(`${root}/shared`, "shared");
    await Deno.mkdir(`${root}/.claude/skills`, { recursive: true });
    await Deno.symlink(`${root}/shared`, `${root}/.claude/skills/shared`);
    await Deno.mkdir(`${root}/.codex/skills`, { recursive: true });
    await Deno.symlink(`${root}/shared`, `${root}/.codex/skills/shared`);
    await writeSkill(`${home}/skills/conflict`, "conflict", "global");
    await writeSkill(`${root}/.phi/skills/conflict`, "conflict", "project");
    await writeSkill(`${root}/.agents/skills/other`, "other");

    const skills = await discoverSkills({ cwd: root, phiHome: home });
    assert(skills.length === 3, JSON.stringify(skills));
    assert(
      skills.find((skill) => skill.name === "conflict")?.description ===
        "project",
    );
    assert(skills.filter((skill) => skill.name === "shared").length === 1);
    const catalog = renderCatalog(skills);
    assert(catalog.includes("files.read"));
    assert(catalog.includes("SKILL.md"));
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("rejects escaping symlinks and survives cycles and broken links", async () => {
  const root = await Deno.makeTempDir();
  const outside = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    await writeSkill(`${outside}/escaped`, "escaped");
    await Deno.mkdir(`${root}/.phi/skills`, { recursive: true });
    await Deno.symlink(outside, `${root}/.phi/skills/outside`);
    await Deno.symlink(`${root}/.phi/skills`, `${root}/.phi/skills/cycle`);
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

Deno.test("uses locale-independent deterministic same-source precedence", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    await writeSkill(`${root}/.phi/skills/z-last`, "Café", "loser");
    await writeSkill(`${root}/.phi/skills/a-first`, "Cafe\u0301", "winner");
    const skills = await discoverSkills({ cwd: root, phiHome: home });
    assert(skills.length === 1);
    assert(skills[0].description === "winner");
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("bounds frontmatter reads and catalog entries", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    const skill = `${root}/.phi/skills/oversized`;
    await Deno.mkdir(skill, { recursive: true });
    await Deno.writeTextFile(
      `${skill}/SKILL.md`,
      `---\nname: oversized\ndescription: ${"x".repeat(20 * 1024)}\n---`,
    );
    assert((await discoverSkills({ cwd: root, phiHome: home })).length === 0);
    const catalog = renderCatalog(
      Array.from({ length: 140 }, (_, index) => ({
        name: `skill-${String(index).padStart(3, "0")}`,
        description: "bounded",
        path: `/tmp/skill-${index}/SKILL.md`,
      })),
    );
    assert(
      catalog.split("\n").filter((line) => line.startsWith("- ")).length ===
        128,
    );
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});

Deno.test("rejects a directory larger than the traversal budget", async () => {
  const root = await Deno.makeTempDir();
  const home = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${root}/.git`);
    const skillsRoot = `${root}/.phi/skills`;
    await Deno.mkdir(skillsRoot, { recursive: true });
    for (let index = 0; index < 4097; index += 1) {
      Deno.writeTextFileSync(`${skillsRoot}/entry-${index}`, "");
    }
    assert((await discoverSkills({ cwd: root, phiHome: home })).length === 0);
  } finally {
    await Deno.remove(root, { recursive: true });
    await Deno.remove(home, { recursive: true });
  }
});
