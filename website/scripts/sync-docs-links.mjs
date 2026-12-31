import { lstatSync, mkdirSync, readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fromMarkdown } from "mdast-util-from-markdown";
import { parseFragment } from "parse5";

const GITHUB_BASE =
  "https://github.com/agent-of-empires/agent-of-empires/blob/main/";

// Split before percent decoding: %23 and %3F can be part of a filename.
function splitTarget(url) {
  const boundary = url.search(/[?#]/);
  return boundary < 0 ? url : url.slice(0, boundary);
}

function rawPathEnd(raw, markdown) {
  const tokens = markdown
    ? /\\[!-/:-@\[-`{-~]|&#(?:x[\da-f]+|\d+);?|&[a-z][a-z\d]*;|[?#]/gi
    : /&#(?:x[\da-f]+|\d+);?|&[a-z][a-z\d]*;|[?#]/gi;
  for (const match of raw.matchAll(tokens)) {
    const token = match[0];
    const decoded = token.startsWith("\\") ? token.slice(1)
      : token.startsWith("&")
        ? parseFragment(`<a href="${token}">`).childNodes[0].attrs[0].value
        : token;
    if (decoded === "?" || decoded === "#") return match.index;
  }
  return raw.length;
}

// Validate every repository doc, retaining only pages selected for publication.
// Dirent checks deliberately skip symlinks, including symlinked directories.
export function readDocumentation(root, urlMap, assets = new Map()) {
  const pages = new Map();
  const contents = new Map();
  const referencedAssets = new Map();
  function read(source) {
    if (contents.has(source)) return;
    const content = rewriteLinks(readFileSync(join(root, source), "utf8"), source, root, urlMap,
      (resolved, destination) => referencedAssets.set(resolved, destination));
    contents.set(source, content);
    if (Object.hasOwn(urlMap, source)) pages.set(source, content);
  }
  function visit(directory) {
    for (const entry of readdirSync(join(root, directory), { withFileTypes: true })) {
      const source = `${directory}/${entry.name}`;
      if (entry.isDirectory()) visit(source);
      else if (entry.isFile() && entry.name.endsWith(".md")) read(source);
    }
  }
  visit("docs");
  // Map iteration includes newly discovered nested assets, including root assets/.
  for (const [source, destination] of referencedAssets) {
    read(source);
    assets.set(destination, contents.get(source));
  }
  return pages;
}

export function copyDocumentationAssets(assets, publicDirectory) {
  for (const [destination, content] of assets) {
    const path = join(publicDirectory, destination);
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, content);
  }
}

export function rewriteLinks(content, source, root, urlMap, onAsset = () => {}) {
  function resolveTarget(link) {
    if (/^(?:[a-z][a-z\d+.-]*:|\/|#|\?)/i.test(link)) return null;
    const pathname = decodeURIComponent(splitTarget(link));
    const resolved = join(dirname(source), pathname.replace(/\.html$/, ".md"))
      .replace(/\\/g, "/").replace(/^\.\//, "");
    const websiteUrl = urlMap[resolved];
    const asset = /^(?:docs\/)?assets\//.test(resolved)
      ? resolved.replace(/^docs\//, "") : null;
    const markdown = pathname.endsWith(".md");
    if (pathname.endsWith(".html") && !websiteUrl) return null;
    if (!markdown && !(pathname.endsWith(".html") && websiteUrl)) {
      return asset ? `/${asset.split("/").map(encodeURIComponent).join("/")}` : null;
    }
    if (!statSync(join(root, resolved), { throwIfNoEntry: false })?.isFile()) {
      throw new Error(
        `Broken documentation link "${link}" in ${source}: ${resolved} is not a file`,
      );
    }
    if (asset && markdown) {
      const segments = resolved.split("/");
      if (segments[0] === ".." || segments.some((_, index) =>
        lstatSync(join(root, ...segments.slice(0, index + 1))).isSymbolicLink())) {
        throw new Error(`Unsafe documentation asset "${link}" in ${source}: asset must stay inside the repository without symlinks`);
      }
      onAsset(resolved, asset);
    }
    return asset ? `/${asset.split("/").map(encodeURIComponent).join("/")}`
      : websiteUrl ?? GITHUB_BASE + resolved.split("/").map(encodeURIComponent).join("/");
  }
  return transformLinks(content, resolveTarget);
}

export function remapLinks(content, urlMap) {
  return transformLinks(content, (url) => urlMap[splitTarget(url)] ?? null);
}

function transformLinks(content, resolveTarget) {
  const destinations = new WeakMap();
  const tree = fromMarkdown(content, {
    mdastExtensions: [{
      beforeEnter(token) {
        if (token.type === "resourceDestinationString" ||
            token.type === "definitionDestinationString") {
          destinations.set(this.stack.at(-1), token);
        }
      },
    }],
  });
  const edits = [];
  function replaceDestination(url, start, end, markdown) {
    const replacement = resolveTarget(url);
    if (replacement !== null) {
      edits.push({ start, end: start + rawPathEnd(content.slice(start, end), markdown), replacement });
    }
  }
  function visitHtml(node, start, markdownText) {
    for (const attr of node.attrs ?? []) {
      if (attr.name !== "href") continue;
      if (markdownText) {
        let tagStart = start + node.sourceCodeLocation.startOffset;
        let escapes = 0;
        while (content[--tagStart] === "\\") escapes++;
        if (escapes % 2) continue;
      }
      const location = node.sourceCodeLocation?.attrs?.[attr.name];
      if (!location) continue;
      const raw = content.slice(start + location.startOffset, start + location.endOffset);
      // parse5 owns HTML recognition; this only locates the value inside its span.
      const value = /^[^=]+=[\t\n\f\r ]*(["']?)/.exec(raw);
      if (!value) continue;
      const valueStart = start + location.startOffset + value[0].length;
      replaceDestination(attr.value, valueStart,
        start + location.endOffset - (value[1] ? 1 : 0), false);
    }
    for (const child of node.childNodes ?? []) visitHtml(child, start, markdownText);
    if (node.content) visitHtml(node.content, start, markdownText);
  }
  function visit(node) {
    if (node.type === "link" || node.type === "image" || node.type === "definition") {
      const destination = destinations.get(node);
      if (destination) replaceDestination(node.url, destination.start.offset, destination.end.offset, true);
    } else if (node.type === "html" || (node.type === "text" && node.value.includes("<"))) {
      const start = node.position.start.offset;
      visitHtml(parseFragment(content.slice(start, node.position.end.offset), { sourceCodeLocationInfo: true }), start, node.type === "text");
    }
    for (const child of node.children ?? []) visit(child);
  }
  visit(tree);

  edits.sort((a, b) => a.start - b.start);
  const parts = [];
  let offset = 0;
  for (const edit of edits) {
    parts.push(content.slice(offset, edit.start), edit.replacement);
    offset = edit.end;
  }
  parts.push(content.slice(offset));
  return parts.join("");
}
