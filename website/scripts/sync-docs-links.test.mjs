import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { readDocumentation, rewriteLinks } from "./sync-docs-links.mjs";

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), "aoe-doc-links-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "docs", "guides"), { recursive: true });
  writeFileSync(join(root, "docs", "published.md"), "# Published\n");
  writeFileSync(join(root, "docs", "unpublished.md"), "# Unpublished\n");
  mkdirSync(join(root, "docs", "directory.md"));
  const urls = {
    "docs/published.md": "/docs/published/",
    "docs/missing-published.md": "/docs/missing-published/",
    "docs/directory.md": "/docs/directory/",
  };
  return (content) => rewriteLinks(content, "docs/guides/source.md", root, urls);
}

test("rewrites existing docs while preserving anchors and non-repository URLs", (t) => {
  const rewrite = fixture(t);
  const cases = [
    ["[Published](../published.md#section)", "[Published](/docs/published/#section)"],
    ['[Published](../published.md#section "A title")', '[Published](/docs/published/#section "A title")'],
    ["[Published](<../published.md> 'A title')", "[Published](</docs/published/> 'A title')"],
    ["[Published](../published.md (A title))", "[Published](/docs/published/ (A title))"],
    ['<a href="../published.md#section">', '<a href="/docs/published/#section">'],
    ['<a href="../published.html#section">', '<a href="/docs/published/#section">'],
    [
      "[Other](../unpublished.md#section)",
      "[Other](https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/unpublished.md#section)",
    ],
    ['<a href="../unpublished.md#section">', '<a href="../unpublished.md#section">'],
    ['<a href="installation.html">', '<a href="installation.html">'],
    ["![Asset](../assets/image.png)", "![Asset](/assets/image.png)"],
    ["[Published](../pub&#108;ished.md#part&amp;more)", "[Published](/docs/published/#part&amp;more)"],
    ["[Asset](../assets/example.md#section)", "[Asset](/assets/example.md#section)"],
  ];
  for (const [input, expected] of cases) assert.equal(rewrite(input), expected);
  for (const link of [
    "#section", "#file.md", "/docs/published/", "/docs/published.md",
    "https://example.com/doc.md#section", "http://example.com/doc.md",
    "//example.com/doc.md", "ftp://example.com/doc.md",
  ]) {
    const input = `[Link](${link}) <a href="${link}">`;
    assert.equal(rewrite(input), input);
  }
});

test("rejects missing docs and directories before using published URLs or GitHub", (t) => {
  const rewrite = fixture(t);
  for (const link of ["../missing.md#section", "../missing-published.md", "../directory.md"]) {
    for (const input of [
      `[Link](${link})`, `[Link](${link} "A title")`,
      `[Link](<${link}> 'A title')`, `[Link](${link} (A title))`,
      `[Link][id]\n\n[id]: ${link} "A title"`, `<a href="${link}">`,
    ]) {
      assert.throws(() => rewrite(input), /Broken documentation link .* in docs\/guides\/source\.md: docs\/.* is not a file/);
    }
  }
  assert.throws(() => rewrite('<a href="../missing-published.html">'), /is not a file/);
});

test("rewrites only reference destinations, preserving identifiers, titles and layout", (t) => {
  const rewrite = fixture(t);
  const input = [
    "[Published][Mixed Case] and [Other][] and ![Asset][picture]",
    "",
    '  [Mixed Case]: <../published.md#section>  "Published title"',
    "[Other]: ../unpublished.md\n  'Other title'",
    "[picture]: ../assets/image.png 'Image title'",
  ].join("\n");
  const expected = [
    "[Published][Mixed Case] and [Other][] and ![Asset][picture]",
    "",
    '  [Mixed Case]: </docs/published/#section>  "Published title"',
    "[Other]: https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/unpublished.md\n  'Other title'",
    "[picture]: /assets/image.png 'Image title'",
  ].join("\n");
  assert.equal(rewrite(input), expected);
});

test("preserves raw fragments in regular, angle and reference destinations", (t) => {
  const rewrite = fixture(t);
  for (const fragment of [String.raw`#part\)`, String.raw`\#part\)`, "#part&amp;more", "&#35;part&amp;more", "&num;part&#41;"]) {
    for (const [path, rewritten] of [
      ["../published.md", "/docs/published/"],
      ["../unpublished.md", "https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/unpublished.md"],
    ]) {
      for (const destination of [`${path}${fragment}`, `<${path}${fragment}>`]) {
        for (const title of ["", ' "A title"']) {
          const expected = destination.replace(path, rewritten);
          assert.equal(rewrite(`[Link](${destination}${title})`), `[Link](${expected}${title})`);
          assert.equal(
            rewrite(`[Link][id]\n\n[id]: ${destination}${title}`),
            `[Link][id]\n\n[id]: ${expected}${title}`,
          );
        }
      }
    }
  }
});

test("sync input rejects a missing Markdown link in an unpublished nested ADR", (t) => {
  const root = mkdtempSync(join(tmpdir(), "aoe-doc-tree-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "docs", "adr", "nested"), { recursive: true });
  writeFileSync(join(root, "docs", "published.md"), "# Published\n");
  writeFileSync(join(root, "docs", "adr", "nested", "decision.md"), "[Missing](missing.md)\n");
  assert.throws(
    () => readDocumentation(root, { "docs/published.md": "/docs/published/" }),
    /Broken documentation link "missing.md" in docs\/adr\/nested\/decision\.md: docs\/adr\/nested\/missing\.md is not a file/,
  );
});

test("sync input validates unpublished docs without publishing them or following symlinks", (t) => {
  const root = mkdtempSync(join(tmpdir(), "aoe-doc-tree-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "docs", "adr", "nested"), { recursive: true });
  writeFileSync(join(root, "docs", "published.md"), "[Decision](adr/nested/decision.md)\n");
  writeFileSync(join(root, "docs", "adr", "nested", "decision.md"), "[Published](../../published.md)\n");
  writeFileSync(join(root, "broken.md"), "[Missing](missing.md)\n");
  symlinkSync(join(root, "broken.md"), join(root, "docs", "linked.md"));
  symlinkSync(join(root, "docs"), join(root, "docs", "loop"), "dir");
  assert.deepEqual(
    [...readDocumentation(root, { "docs/published.md": "/docs/published/" })],
    [["docs/published.md", "[Decision](https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/adr/nested/decision.md)\n"]],
  );
});

test("ignores Markdown and HTML examples inside inline, fenced and indented code", (t) => {
  const rewrite = fixture(t);
  const examples = [
    '[Missing](../missing.md "A title")',
    '[Published](../published.md)',
    '[Example][id]\n\n[id]: ../missing.md "A title"',
    '<a href="../missing.md">Example</a>',
    '<a href="../published.html">Published</a>',
    '![Asset](../assets/image.png)',
  ];
  for (const example of examples) {
    for (const input of [
      `\`\`${example.replaceAll("\n", " ")}\`\``,
      `\`\`\`markdown\n${example}\n\`\`\``,
      `~~~markdown\n${example}\n~~~`,
      example.split("\n").map((line) => `    ${line}`).join("\n"),
    ]) {
      assert.equal(rewrite(input), input);
    }
  }
  assert.equal(
    rewrite('`[Example](../missing.md)` and [Published](../published.md "Title")'),
    '`[Example](../missing.md)` and [Published](/docs/published/ "Title")',
  );
});
