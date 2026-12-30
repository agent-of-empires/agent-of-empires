import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { rewriteLinks } from "./sync-docs-links.mjs";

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
    ['<a href="../published.md#section">', '<a href="/docs/published/#section">'],
    ['<a href="../published.html#section">', '<a href="/docs/published/#section">'],
    [
      "[Other](../unpublished.md#section)",
      "[Other](https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/unpublished.md#section)",
    ],
    ['<a href="../unpublished.md#section">', '<a href="../unpublished.md#section">'],
    ['<a href="installation.html">', '<a href="installation.html">'],
    ["![Asset](../assets/image.png)", "![Asset](/assets/image.png)"],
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
    for (const input of [`[Link](${link})`, `<a href="${link}">`]) {
      assert.throws(() => rewrite(input), /Broken documentation link .* in docs\/guides\/source\.md: docs\/.* is not a file/);
    }
  }
  assert.throws(() => rewrite('<a href="../missing-published.html">'), /is not a file/);
});
