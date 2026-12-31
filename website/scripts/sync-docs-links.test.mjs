import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { copyDocumentationAssets, readDocumentation, remapLinks, rewriteLinks } from "./sync-docs-links.mjs";

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), "aoe-doc-links-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "docs", "guides"), { recursive: true });
  writeFileSync(join(root, "docs", "published.md"), "# Published\n");
  writeFileSync(join(root, "docs", "unpublished.md"), "# Unpublished\n");
  mkdirSync(join(root, "docs", "assets"), { recursive: true });
  writeFileSync(join(root, "docs", "assets", "example.md"), "# Asset\n");
  writeFileSync(join(root, "docs", "encoded #?.md"), "# Encoded\n");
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
    ['<a href="../unpublished.md#section">', '<a href="https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/unpublished.md#section">'],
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
  for (const link of ["../missing.md#section", "../missing.md?raw=1#section", "../missing%20file.md?raw=1#section", "../assets/missing.md?raw=1#section", "../missing-published.md", "../directory.md"]) {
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
  for (const fragment of [String.raw`#part\)`, String.raw`\#part\)`, "#part&amp;more", "&#35;part&amp;more", "&num;part&#41;", String.raw`?q=one\)&amp;two=2#part\)`, "&#63;q=one&amp;two=2&#35;part", "&quest;q=1#part"]) {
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
  assert.equal(rewrite(String.raw`\<a href=../missing.md>Example</a>`), String.raw`\<a href=../missing.md>Example</a>`);
  assert.equal(
    rewrite('`[Example](../missing.md)` and [Published](../published.md "Title")'),
    '`[Example](../missing.md)` and [Published](/docs/published/ "Title")',
  );
});

test("rewrites HTML attribute forms with raw suffixes and unpublished fallback", (t) => {
  const rewrite = fixture(t);
  for (const [path, destination] of [
    ["../published.md", "/docs/published/"],
    ["../published.html", "/docs/published/"],
    ["../unpublished.md", "https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/unpublished.md"],
    ["../encoded%20%23%3F.md", "https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/encoded%20%23%3F.md"],
  ]) {
    for (const suffix of ["?raw&#61;1&amp;mode&#61;2#part&#41;", "&#63;raw&#61;1&#35;part", "&quest;raw&#61;1&num;part"]) {
      for (const attribute of [`href="${path}${suffix}"`, `HREF = '${path}${suffix}'`, `HrEf = ${path}${suffix}`]) {
        const input = `<a ${attribute}>Link</a>`;
        assert.equal(rewrite(input), input.replace(path, destination));
      }
    }
  }
  for (const quote of ['"', "'"]) {
    const input = `<a HREF = ${quote}../encoded%20%23%3F.md?x=1&amp;y=2#part${quote}>Link</a>`;
    assert.equal(rewrite(input), input.replace("../encoded%20%23%3F.md", "https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/encoded%20%23%3F.md"));
  }
  for (const path of ["../missing%20file.md?raw=1#part", "../assets/missing.md?raw=1#part"]) {
    assert.throws(() => rewrite(`<a HREF = '${path}'>Link</a>`), /is not a file/);
  }
  for (const path of ["https://example.com/a.md?raw=1&amp;b=2#part", "//example.com/a.md?raw=1", "/assets/a.md?raw=1", "installation.html?raw=1#part"]) {
    const input = `<a HREF = '${path}'>Link</a>`;
    assert.equal(rewrite(input), input);
  }
});

test("decodes percent pathnames without decoding their query or fragment", (t) => {
  const rewrite = fixture(t);
  const suffix = String.raw`?file=missing.md&amp;q=%23%3F\)#part\)`;
  for (const [path, destination] of [
    ["../pub%6Cished.md", "/docs/published/"],
    ["../encoded%20%23%3F.md", "https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/encoded%20%23%3F.md"],
  ]) {
    assert.equal(rewrite(`[Link](${path}${suffix})`), `[Link](${destination}${suffix})`);
  }
  assert.equal(remapLinks('[Doc](/docs/published/?raw=1&amp;x=2#part) <a HREF = "/docs/published/?raw=1#part">', {
    "/docs/published/": "/docs/published.md",
  }), '[Doc](/docs/published.md?raw=1&amp;x=2#part) <a HREF = "/docs/published.md?raw=1#part">');
});

test("copies referenced Markdown assets and their nested references to public assets", (t) => {
  const root = mkdtempSync(join(tmpdir(), "aoe-doc-assets-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "docs", "assets", "nested"), { recursive: true });
  mkdirSync(join(root, "assets", "nested"), { recursive: true });
  writeFileSync(join(root, "docs", "published.md"), "[Asset](assets/example.md?raw=1#part)\n[Root](../assets/root.md)\n");
  writeFileSync(join(root, "docs", "assets", "example.md"), "[Nested](nested/encoded%20%23%3F.md?raw=1&amp;x=2#part)\n");
  writeFileSync(join(root, "docs", "assets", "nested", "encoded #?.md"), "# Nested\n");
  writeFileSync(join(root, "assets", "root.md"), "[Nested](nested/root-child.md)\n");
  writeFileSync(join(root, "assets", "nested", "root-child.md"), "# Root child\n");
  const assets = new Map();
  const pages = readDocumentation(root, { "docs/published.md": "/docs/published/" }, assets);
  const publicDirectory = join(root, "website", "public");
  assert.equal(existsSync(publicDirectory), false);
  assert.equal(pages.get("docs/published.md"), "[Asset](/assets/example.md?raw=1#part)\n[Root](/assets/root.md)\n");
  copyDocumentationAssets(assets, publicDirectory);
  assert.equal(readFileSync(join(publicDirectory, "assets", "example.md"), "utf8"), "[Nested](/assets/nested/encoded%20%23%3F.md?raw=1&amp;x=2#part)\n");
  assert.equal(readFileSync(join(publicDirectory, "assets", "nested", "encoded #?.md"), "utf8"), "# Nested\n");
  assert.equal(readFileSync(join(publicDirectory, "assets", "nested", "root-child.md"), "utf8"), "# Root child\n");
  rmSync(join(root, "docs", "assets", "nested", "encoded #?.md"));
  assert.throws(() => readDocumentation(root, {}), /is not a file/);
});

test("does not publish Markdown assets reached through symlinks", (t) => {
  const root = mkdtempSync(join(tmpdir(), "aoe-doc-assets-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "docs", "assets"), { recursive: true });
  mkdirSync(join(root, "private"));
  writeFileSync(join(root, "private", "secret.md"), "secret");
  symlinkSync(join(root, "private"), join(root, "docs", "assets", "linked"), "dir");
  writeFileSync(join(root, "docs", "published.md"), "[Asset](assets/linked/secret.md)");
  assert.throws(() => readDocumentation(root, {}), /Unsafe documentation asset/);
  symlinkSync(join(root, "private", "secret.md"), join(root, "docs", "assets", "secret.md"));
  assert.throws(() => rewriteLinks("[Asset](assets/secret.md)", "docs/published.md", root, {}), /Unsafe documentation asset/);
});
