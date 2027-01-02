import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { copyDocumentationAssets, readDocumentation, remapLinks, rewriteLinks } from "./sync-docs-links.mjs";

function fixture(t, extraDocs = []) {
  const root = mkdtempSync(join(tmpdir(), "aoe-doc-links-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "docs", "guides"), { recursive: true });
  writeFileSync(join(root, "docs", "published.md"), "# Published\n");
  writeFileSync(join(root, "docs", "unpublished.md"), "# Unpublished\n");
  mkdirSync(join(root, "docs", "assets"), { recursive: true });
  writeFileSync(join(root, "docs", "assets", "example.md"), "# Asset\n");
  writeFileSync(join(root, "docs", "encoded #?.md"), "# Encoded\n");
  for (const name of extraDocs) writeFileSync(join(root, "docs", name), "# Extra\n");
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
  const entityEscaped = '> - &lt;a href="../missing.md">Literal&lt;/a>';
  assert.equal(rewrite(entityEscaped), entityEscaped);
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

test("rejects padded missing HTML hrefs", (t) => {
  const rewrite = fixture(t);
  for (const href of ["../missing.md ", " ../missing.md?raw=1#part\t", "../missing.md&#32;"]) {
    assert.throws(() => rewrite(`<a href="${href}">Missing</a>`), /missing\.md is not a file/);
  }
});

test("leaves padded external HTML hrefs unchanged", (t) => {
  const rewrite = fixture(t);
  for (const href of [" https://example.com/manual.md", "\t//example.com/manual.md ", "&#32;https://example.com/manual.md"]) {
    const input = `<a href="${href}">External</a>`;
    assert.equal(rewrite(input), input);
  }
});

test("rewrites padded HTML hrefs without changing query, fragment or literal padding", (t) => {
  const rewrite = fixture(t);
  for (const suffix of ["", "?raw=1&amp;x=2#part"]) {
    const input = `<a href=' \t../published.md${suffix}\f '>Published</a>`;
    const rewritten = rewrite(input);
    assert.equal(rewritten, input.replace("../published.md", "/docs/published/"));
    assert.equal(remapLinks(rewritten, { "/docs/published/": "/docs/published.md" }),
      input.replace("../published.md", "/docs/published.md"));
  }
});

test("normalizes decoded tabs and line breaks in HTML hrefs without rewriting the suffix", (t) => {
  const rewrite = fixture(t);
  const suffix = "&#63;raw=1&amp;x=2#part";
  for (const path of ["../pub\tlis\r\nhed.m\nd", "../pub&#9;lis&#13;hed.m&NewLine;d"]) {
    const input = `<a href=' ${path}${suffix} '>Published</a>`;
    assert.equal(rewrite(input), input.replace(path, "/docs/published/"));
  }
  const external = '<a href="ht&#9;tps://example.com/manual.md">External</a>';
  assert.equal(rewrite(external), external);
  const remapInput = `<a href='/docs/pub&#9;lished/${suffix}'>Published</a>`;
  assert.equal(remapLinks(remapInput, { "/docs/published/": "/docs/published.md" }),
    `<a href='/docs/published.md${suffix}'>Published</a>`);
});

test("reports missing Markdown when the HTML href splits the extension", (t) => {
  const rewrite = fixture(t);
  for (const path of ["../miss\ting.m\nd", "../miss&NewLine;ing.m&#9;d"]) {
    assert.throws(() => rewrite(`<a href="${path}?raw=1">Missing</a>`), /missing\.md is not a file/);
  }
});

test("rewrites and validates links in indented GFM footnotes", (t) => {
  const rewrite = fixture(t);
  const path = "../pub%6Cished.md";
  const input = `See the note[^details].\n\n[^details]: Context.\n\n    [Published](${path}?raw=1&amp;x=2#part)\n`;
  const rewritten = rewrite(input);
  assert.equal(rewritten, input.replace(path, "/docs/published/"));
  assert.equal(remapLinks(rewritten, { "/docs/published/": "/docs/published.md" }),
    input.replace(path, "/docs/published.md"));
  assert.throws(() => rewrite(input.replace(path, "../missing.md")), /missing\.md is not a file/);
});

test("rewrites and validates qualified hrefs in inline SVG", (t) => {
  const rewrite = fixture(t);
  const path = "../pub&#9;lished.md";
  const link = `<a XLINK:HREF=' \t${path}&#63;raw=1&amp;x=2#part '>Published</a>`;
  for (const input of [`See <svg>${link}</svg>.`, `<svg>\n${link}\n</svg>\n`]) {
    const rewritten = rewrite(input);
    assert.equal(rewritten, input.replace(path, "/docs/published/"));
    assert.equal(remapLinks(rewritten, { "/docs/published/": "/docs/published.md" }),
      input.replace(path, "/docs/published.md"));
    assert.throws(() => rewrite(input.replace(path, "../miss&#9;ing.md")), /missing\.md is not a file/);
  }
});

test("rewrites multiline HTML blocks and inline tags inside Markdown containers", (t) => {
  const rewrite = fixture(t);
  const block = [
    "> - <div>",
    ">   <a",
    ">     data-label='example'",
    ">     HREF =",
    ">       '../published.md&#63;raw=1&amp;x=2#part'>Published</a>",
    ">   <a href='../published.html#other'>Other</a>",
    ">   </div>",
  ].join("\r\n");
  assert.equal(rewrite(block), block.replace("../published.md", "/docs/published/")
    .replace("../published.html", "/docs/published/"));

  const splitPath = block.replace("../published.md&#63;", "../pub\r\n>   lished.md\r\n>   &#63;");
  assert.equal(rewrite(splitPath), block.replace("../published.md", "/docs/published/")
    .replace("../published.html", "/docs/published/"));

  const inline = [
    "> - See <a",
    ">     HREF=",
    '>       "../unpublished.md?raw=1&amp;x=2',
    '>       #part">this</a>.',
  ].join("\n");
  const github = "https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/unpublished.md";
  const rewritten = rewrite(inline);
  assert.equal(rewritten, inline.replace("../unpublished.md", github));
  assert.equal(remapLinks(rewritten, { [github]: "/docs/unpublished.md" }),
    inline.replace("../unpublished.md", "/docs/unpublished.md"));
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

test("decodes valid UTF-8 beside literal percent signs and preserves invalid percent bytes", (t) => {
  const rewrite = fixture(t, ["café 🚀 50% ready.md", "literal%FF space.md", "literal%20.md"]);
  const github = "https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/";
  for (const [input, encoded] of [
    ["caf%C3%A9%20%F0%9F%9A%80%2050%%20ready.md", "caf%C3%A9%20%F0%9F%9A%80%2050%25%20ready.md"],
    ["literal%FF%20space.md", "literal%25FF%20space.md"],
    ["literal%2520.md", "literal%2520.md"],
  ]) {
    assert.equal(rewrite(`[Doc](../${input}#part%zz)`), `[Doc](${github}${encoded}#part%zz)`);
  }
  assert.equal(rewrite("![Unrelated](../50%.png) ![Asset](../assets/50%.png?raw=%)"),
    "![Unrelated](../50%.png) ![Asset](/assets/50%25.png?raw=%)");
});

test("escapes RFC3986 path segments in Markdown and HTML without changing suffixes", (t) => {
  const rewrite = fixture(t, ["guide(draft)!*.md", "author's guide.md"]);
  const github = "https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/";
  const suffix = String.raw`?x=a\)&amp;y=%21#part\)`;
  assert.equal(rewrite(String.raw`[Doc](../guide\(draft\)!*.md${suffix})`),
    `[Doc](${github}guide%28draft%29%21%2A.md${suffix})`);
  const html = "<a href='../author%27s%20guide.md&#63;x=%21&amp;y=2#part'>Doc</a>";
  assert.equal(rewrite(html), html.replace("../author", `${github}author`));
  const asset = "<a href='../assets/author%27s%20guide.png?raw=1&amp;x=2'>Image</a>";
  assert.equal(rewrite(asset), asset.replace("../assets/", "/assets/"));
});

test("copies referenced Markdown assets and their nested references to public assets", (t) => {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "aoe-doc-assets-")));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "docs", "assets", "nested"), { recursive: true });
  mkdirSync(join(root, "assets", "nested"), { recursive: true });
  writeFileSync(join(root, "docs", "published.md"), [
    String.raw`[Asset](.\assets\example.md?raw=1#part)`,
    "[Again](assets/example.md)",
    "[Root](../assets/root.md)",
    "",
  ].join("\n"));
  writeFileSync(join(root, "docs", "assets", "example.md"), "[Nested](nested/encoded%20%23%3F.md?raw=1&amp;x=2#part)\n");
  writeFileSync(join(root, "docs", "assets", "nested", "encoded #?.md"), "# Nested\n");
  writeFileSync(join(root, "assets", "root.md"), "[Nested](nested/root-child.md)\n");
  writeFileSync(join(root, "assets", "nested", "root-child.md"), "# Root child\n");
  const assets = new Map();
  const pages = readDocumentation(root, { "docs/published.md": "/docs/published/" }, assets);
  const publicDirectory = join(root, "website", "public");
  assert.equal(existsSync(publicDirectory), false);
  assert.equal(pages.get("docs/published.md"), "[Asset](/assets/example.md?raw=1#part)\n[Again](/assets/example.md)\n[Root](/assets/root.md)\n");
  assets.set(String.raw`assets\nested\extra.md`, "# Extra\n");
  copyDocumentationAssets(assets, publicDirectory);
  assert.equal(readFileSync(join(publicDirectory, "assets", "nested", "extra.md"), "utf8"), "# Extra\n");
  assert.equal(readFileSync(join(publicDirectory, "assets", "example.md"), "utf8"), "[Nested](/assets/nested/encoded%20%23%3F.md?raw=1&amp;x=2#part)\n");
  assert.equal(readFileSync(join(publicDirectory, "assets", "nested", "encoded #?.md"), "utf8"), "# Nested\n");
  assert.equal(readFileSync(join(publicDirectory, "assets", "nested", "root-child.md"), "utf8"), "# Root child\n");
  rmSync(join(root, "docs", "assets", "nested", "encoded #?.md"));
  assert.throws(() => readDocumentation(root, {}), /is not a file/);
});

test("rejects colliding Markdown assets before handing off any assets for output", (t) => {
  const root = mkdtempSync(join(tmpdir(), "aoe-doc-assets-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "docs", "assets"), { recursive: true });
  mkdirSync(join(root, "assets"));
  writeFileSync(join(root, "docs", "published.md"), "[Docs](assets/shared.md)\n[Root](../assets/root.md)\n");
  writeFileSync(join(root, "docs", "assets", "shared.md"), "# Docs shared\n");
  writeFileSync(join(root, "assets", "root.md"), "[Root shared](shared.md)\n");
  writeFileSync(join(root, "assets", "shared.md"), "# Root shared\n");
  const assets = new Map();
  assert.throws(() => readDocumentation(root, {}, assets), {
    message: 'Documentation asset destination collision at "assets/shared.md": "docs/assets/shared.md" and "assets/shared.md"',
  });
  assert.deepEqual([...assets], []);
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
