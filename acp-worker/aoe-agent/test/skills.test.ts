import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test, { after } from "node:test";
import {
  discoverSkills,
  readSkill,
  readUnderRoots,
  skillRoots,
} from "../src/skills.ts";

const roots: string[] = [];

function tempRoot(): string {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "aoe-agent-skills-"));
  roots.push(root);
  return root;
}

after(() => {
  for (const root of roots) fs.rmSync(root, { recursive: true, force: true });
});

function writeSkill(
  root: string,
  directory: string,
  frontmatter: string,
  body = "body text\n",
): string {
  const dir = path.join(root, directory);
  fs.mkdirSync(dir, { recursive: true });
  const file = path.join(dir, "SKILL.md");
  fs.writeFileSync(file, `---\n${frontmatter}\n---\n${body}`);
  return file;
}

test("discovers skills under their frontmatter name", () => {
  const root = tempRoot();
  const review = writeSkill(
    root,
    "review-dir",
    "name: review\ndescription: Review a diff",
  );
  writeSkill(root, "second", "name: second\ndescription: Does second things");

  const found = discoverSkills([root]);
  assert.deepEqual(
    found.map((skill) => skill.name),
    ["review", "second"],
  );
  const entry = found.find((skill) => skill.name === "review");
  assert.equal(entry?.description, "Review a diff");
  assert.equal(entry?.path, review);
});

test("skips a directory without SKILL.md, a file without frontmatter, and an empty name", () => {
  const root = tempRoot();
  fs.mkdirSync(path.join(root, "no-skill-md"));
  fs.writeFileSync(path.join(root, "no-skill-md", "notes.md"), "nothing\n");
  const broken = path.join(root, "broken");
  fs.mkdirSync(broken);
  fs.writeFileSync(path.join(broken, "SKILL.md"), "name: broken\n");
  writeSkill(root, "empty-name", "name: \"\"\ndescription: Nameless");
  writeSkill(root, "good", "name: good\ndescription: Fine");

  const found = discoverSkills([root]);
  assert.deepEqual(
    found.map((skill) => skill.name),
    ["good"],
  );
});

test("parses quoted and folded descriptions without throwing", () => {
  const root = tempRoot();
  writeSkill(
    root,
    "quoted",
    'name: quoted\ndescription: "Has: a colon and \\"quotes\\""',
  );
  writeSkill(
    root,
    "folded",
    "name: folded\ndescription: >-\n  First folded line\n  second line",
  );

  const found = discoverSkills([root]);
  assert.equal(found.length, 2);
  const quoted = found.find((skill) => skill.name === "quoted");
  assert.equal(quoted?.description, 'Has: a colon and "quotes"');
  const folded = found.find((skill) => skill.name === "folded");
  assert.equal(folded?.description, "First folded line second line");
});

test("honours AOE_AGENT_SKILLS_DIR with several roots and ignores a missing one", () => {
  const first = tempRoot();
  const second = tempRoot();
  writeSkill(first, "one", "name: one\ndescription: From the first root");
  writeSkill(second, "two", "name: two\ndescription: From the second root");

  const roots = skillRoots({
    AOE_AGENT_SKILLS_DIR: `${first}:${second}`,
  } as NodeJS.ProcessEnv);
  assert.deepEqual(roots, [first, second]);
  assert.deepEqual(
    discoverSkills(roots).map((skill) => skill.name),
    ["one", "two"],
  );

  const missing = path.join(first, "does-not-exist");
  assert.deepEqual(discoverSkills([missing]), []);
});

test("defaults to ~/.agents/skills and ignores an empty override", () => {
  const expected = [path.join(os.homedir(), ".agents", "skills")];
  assert.deepEqual(skillRoots({} as NodeJS.ProcessEnv), expected);
  assert.deepEqual(
    skillRoots({ AOE_AGENT_SKILLS_DIR: "" } as NodeJS.ProcessEnv),
    expected,
  );
});

test("readSkill returns the body without the frontmatter", () => {
  const root = tempRoot();
  writeSkill(root, "body", "name: body\ndescription: Has a body", "# Heading\n\ntext\n");
  const [entry] = discoverSkills([root]);
  assert.ok(entry);
  assert.equal(readSkill(entry), "# Heading\n\ntext\n");
});

test("readSkill returns null when the file is gone", () => {
  const root = tempRoot();
  const file = writeSkill(root, "gone", "name: gone\ndescription: Goes away");
  const [entry] = discoverSkills([root]);
  assert.ok(entry);
  fs.rmSync(path.dirname(file), { recursive: true });
  assert.equal(readSkill(entry), null);
});

test("drops an inline comment from a plain value", () => {
  const root = tempRoot();
  writeSkill(root, "commented", "name: commented # the name\ndescription: Fine");
  const [entry] = discoverSkills([root]);
  assert.equal(entry?.name, "commented");
});

test("keeps a multiline description and reads a CRLF file", () => {
  const root = tempRoot();
  const dir = path.join(root, "multi");
  fs.mkdirSync(dir, { recursive: true });
  const frontmatter = [
    "name: multi",
    "description: |",
    "  First line.",
    "  Second line.",
  ].join("\r\n");
  fs.writeFileSync(
    path.join(dir, "SKILL.md"),
    `---\r\n${frontmatter}\r\n---\r\nbody\r\n`,
  );

  const [entry] = discoverSkills([root]);
  assert.equal(entry?.name, "multi");
  assert.equal(entry?.description, "First line.\nSecond line.");
  // CRLF is normalised, so no `\r` reaches the model.
  assert.equal(readSkill(entry), "body\n");
});

test("reads a file only under a skill root", () => {
  const root = tempRoot();
  const file = writeSkill(root, "with-refs", "name: with-refs\ndescription: Has refs");
  const refs = path.join(path.dirname(file), "references", "notes.md");
  fs.mkdirSync(path.dirname(refs), { recursive: true });
  fs.writeFileSync(refs, "reference text\n");

  assert.equal(readUnderRoots([root], refs), "reference text\n");
  // Outside the roots, and a sibling that only shares a name prefix.
  assert.equal(readUnderRoots([root], path.join(os.tmpdir(), "elsewhere.md")), null);
  assert.equal(readUnderRoots([root], `${root}-other/x.md`), null);
});

test("rejects a symlink that escapes a skill root", () => {
  const root = tempRoot();
  const file = writeSkill(root, "with-refs", "name: with-refs\ndescription: Has refs");
  const outside = path.join(tempRoot(), "private.md");
  fs.writeFileSync(outside, "secret\n");
  const link = path.join(path.dirname(file), "references", "key");
  fs.mkdirSync(path.dirname(link), { recursive: true });
  fs.symlinkSync(outside, link);

  assert.equal(readUnderRoots([root], link), null);
  assert.equal(readSkill({ ...discoverSkills([root])[0], path: link, root }), null);

  const escapingDir = path.join(root, "escaping");
  fs.mkdirSync(escapingDir, { recursive: true });
  fs.symlinkSync(outside, path.join(escapingDir, "SKILL.md"));
  assert.equal(
    discoverSkills([root]).some((skill) => skill.path.includes("escaping")),
    false,
  );
});

test("keeps blank lines in a literal description and joins a plain multiline one", () => {
  const root = tempRoot();
  const literal = path.join(root, "literal");
  fs.mkdirSync(literal, { recursive: true });
  fs.writeFileSync(
    path.join(literal, "SKILL.md"),
    "---\nname: literal\ndescription: |\n\n  First paragraph.\n\n  Second paragraph.\n---\nbody\n",
  );
  writeSkill(
    root,
    "plain",
    "name: plain\ndescription: Use this when the user\n  asks for a PDF",
  );

  const found = discoverSkills([root]);
  const literalEntry = found.find((skill) => skill.name === "literal");
  assert.equal(
    literalEntry?.description,
    "First paragraph.\n\nSecond paragraph.",
  );
  const plain = found.find((skill) => skill.name === "plain");
  assert.equal(plain?.description, "Use this when the user asks for a PDF");
});
