import { lstatSync, mkdirSync, readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { dirname, isAbsolute, join, posix, relative, resolve, sep } from "node:path";
import { fromMarkdown } from "mdast-util-from-markdown";
import { gfmFootnoteFromMarkdown } from "mdast-util-gfm-footnote";
import { gfmFootnote } from "micromark-extension-gfm-footnote";
import { parseFragment } from "parse5";

const GITHUB_BASE =
  "https://github.com/agent-of-empires/agent-of-empires/blob/main/";

// Split before percent decoding: %23 and %3F can be part of a filename.
function splitTarget(url) {
  const boundary = url.search(/[?#]/);
  return boundary < 0 ? url : url.slice(0, boundary);
}

function decodePathname(pathname) {
  // Decode one escaped UTF-8 character at a time so an unrelated literal `%`
  // or invalid UTF-8 byte does not prevent neighboring escapes from decoding.
  return pathname.replace(/%(?:[0-7][\da-f]|[cd][\da-f]%[89ab][\da-f]|e[\da-f](?:%[89ab][\da-f]){2}|f[0-4](?:%[89ab][\da-f]){3})/gi, (escaped) => {
    try {
      return decodeURIComponent(escaped);
    } catch (error) {
      if (!(error instanceof URIError)) throw error;
      return escaped;
    }
  });
}

function encodePathname(pathname) {
  return pathname.split("/").map((segment) => encodeURIComponent(segment)
    .replace(/[!'()*]/g, (char) => `%${char.charCodeAt(0).toString(16).toUpperCase()}`)).join("/");
}

function normalizeSeparators(pathname) {
  return pathname.replaceAll("\\", "/");
}

function isDescendant(directory, path) {
  const child = relative(directory, path);
  return child !== "" && child !== ".." && !child.startsWith(`..${sep}`) && !isAbsolute(child);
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
      (resolved, destination) => {
        const previous = referencedAssets.get(destination);
        if (previous !== undefined && previous !== resolved) {
          throw new Error(`Documentation asset destination collision at "${destination}": "${previous}" and "${resolved}"`);
        }
        referencedAssets.set(destination, resolved);
      });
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
  for (const source of referencedAssets.values()) read(source);
  for (const [destination, source] of referencedAssets) assets.set(destination, contents.get(source));
  return pages;
}

export function copyDocumentationAssets(assets, publicDirectory) {
  const publicRoot = resolve(publicDirectory);
  const checkedDirectories = new Set();
  function checkDirectory(directory) {
    if (checkedDirectories.has(directory)) return;
    const parent = dirname(directory);
    if (parent !== directory) checkDirectory(parent);
    const entry = lstatSync(directory, { throwIfNoEntry: false });
    if (entry && !entry.isDirectory()) {
      throw new Error(`Unsafe documentation asset output: "${directory}" must be a directory without symlinks`);
    }
    checkedDirectories.add(directory);
  }
  // Preflight every destination before creating directories or writing files.
  const outputs = [];
  for (const [destination, content] of assets) {
    const path = resolve(publicRoot, normalizeSeparators(destination));
    if (!isDescendant(publicRoot, path)) {
      throw new Error(`Unsafe documentation asset output "${destination}": destination must stay inside "${publicRoot}"`);
    }
    const directory = dirname(path);
    checkDirectory(directory);
    const entry = lstatSync(path, { throwIfNoEntry: false });
    if (entry && !entry.isFile()) {
      throw new Error(`Unsafe documentation asset output: "${path}" must be a regular file without symlinks`);
    }
    outputs.push({ directory, path, content });
  }
  for (const { directory, path, content } of outputs) {
    mkdirSync(directory, { recursive: true });
    writeFileSync(path, content);
  }
}

export function rewriteLinks(content, source, root, urlMap, onAsset = () => {}) {
  const repository = resolve(root);
  const sourceDirectory = posix.dirname(normalizeSeparators(source));
  function resolveTarget(link) {
    if (/^(?:[a-z][a-z\d+.-]*:|\/|#|\?)/i.test(link)) return null;
    const pathname = normalizeSeparators(decodePathname(splitTarget(link)));
    if (pathname.startsWith("/")) return null;
    const html = pathname.endsWith(".html");
    const resolved = posix.join(sourceDirectory, html ? pathname.slice(0, -5) + ".md" : pathname);
    const websiteUrl = urlMap[resolved];
    const asset = /^(?:docs\/)?assets\//.test(resolved)
      ? resolved.replace(/^docs\//, "") : null;
    const markdown = pathname.endsWith(".md");
    if (html && !websiteUrl) return null;
    if (!markdown && !html) return asset ? `/${encodePathname(asset)}` : null;

    const path = resolve(repository, resolved);
    if (!isDescendant(repository, path)) {
      throw new Error(`Unsafe documentation link "${link}" in ${source}: target must stay inside the repository`);
    }
    let file;
    if (asset && markdown) {
      const segments = relative(repository, path).split(sep);
      let current = repository;
      for (const [index, segment] of segments.entries()) {
        current = join(current, segment);
        const entry = lstatSync(current, { throwIfNoEntry: false });
        if (entry?.isSymbolicLink()) {
          throw new Error(`Unsafe documentation asset "${link}" in ${source}: asset must stay inside the repository without symlinks`);
        }
        if (index === segments.length - 1) file = entry;
        else if (!entry?.isDirectory()) break;
      }
    } else {
      file = statSync(path, { throwIfNoEntry: false });
    }
    if (!file?.isFile()) {
      throw new Error(
        `Broken documentation link "${link}" in ${source}: ${resolved} is not a file`,
      );
    }
    if (asset && markdown) onAsset(resolved, asset);
    return asset ? `/${encodePathname(asset)}` : websiteUrl ?? GITHUB_BASE + encodePathname(resolved);
  }
  return transformLinks(content, resolveTarget);
}

export function remapLinks(content, urlMap) {
  return transformLinks(content, (url) => urlMap[splitTarget(url)] ?? null);
}

// Locate the source character for a parse5 offset in the normalized HTML.
function htmlSourceOffset(spans, offset) {
  let first = 0;
  let last = spans.length;
  while (first < last) {
    const middle = Math.floor((first + last) / 2);
    if (offset < spans[middle].end) last = middle;
    else first = middle + 1;
  }
  const { end, sourceStart, sourceEnd } = spans[first];
  // A partially consumed indentation tab can contribute virtual leading spaces.
  return Math.max(sourceStart, sourceEnd - (end - offset));
}

function transformLinks(content, resolveTarget) {
  const destinations = new WeakMap();
  const htmlSpans = new WeakMap();
  const sourceBase = content.charCodeAt(0) === 0xfeff ? 1 : 0; // micromark skips a BOM.
  const tree = fromMarkdown(content, {
    // Astro renders indented GFM footnote bodies as Markdown, not code.
    extensions: [gfmFootnote()],
    mdastExtensions: [gfmFootnoteFromMarkdown(), {
      beforeEnter(token) {
        if (token.type === "resourceDestinationString" ||
            token.type === "definitionDestinationString") {
          destinations.set(this.stack.at(-1), token);
        } else if (token.type === "htmlFlowData" || token.type === "htmlTextData" || token.type === "lineEnding") {
          // mdast builds html.value from these tokens in an HTML node's buffer.
          // Their offsets already account for Markdown container prefixes.
          const html = this.stack.at(-2);
          if (html?.type !== "html") return;
          const size = this.sliceSerialize(token).length;
          if (size === 0) return;
          let spans = htmlSpans.get(html);
          if (!spans) htmlSpans.set(html, spans = []);
          const sourceStart = sourceBase + token.start.offset;
          spans.push({
            end: (spans.at(-1)?.end ?? 0) + size,
            sourceStart,
            // A line ending token's end offset may already include the next line's prefix.
            sourceEnd: token.type === "lineEnding" ? sourceStart + size : sourceBase + token.end.offset,
          });
        }
      },
    }],
  });
  const edits = [];
  function replaceDestination(url, input, start, end, markdown, sourceOffset) {
    const replacement = resolveTarget(url);
    if (replacement === null) return;
    const length = rawPathEnd(input.slice(start, end), markdown);
    const originalStart = sourceOffset ? sourceOffset(start) : start;
    let originalEnd = originalStart + length;
    if (sourceOffset && length > 0) {
      // When joining lines, consume any Markdown prefix before the suffix.
      originalEnd = start + length < end ? sourceOffset(start + length)
        : sourceOffset(start + length - 1) + 1;
    }
    edits.push({ start: originalStart, end: originalEnd, replacement });
  }
  function visitHtml(node, input, sourceOffset, markdownText) {
    for (const attr of node.attrs ?? []) {
      // parse5 keeps the prefix separate inside SVG, but not on an isolated tag.
      const name = attr.prefix ? `${attr.prefix}:${attr.name}` : attr.name;
      if (name !== "href" && name !== "xlink:href") continue;
      const location = node.sourceCodeLocation?.attrs?.[name];
      if (!location) continue;
      if (markdownText) {
        let tagStart = sourceOffset(node.sourceCodeLocation.startOffset);
        let escapes = 0;
        while (content[--tagStart] === "\\") escapes++;
        if (escapes % 2) continue;
      }
      const raw = input.slice(location.startOffset, location.endOffset);
      // parse5 owns HTML recognition; this only locates the value inside its span.
      const value = /^[^=]+=[\t\n\f\r ]*(["']?)/.exec(raw);
      if (!value) continue;
      const trimmed = attr.value.replace(/^[\t\n\f\r ]+|[\t\n\f\r ]+$/g, "");
      // URL parsing discards decoded tabs and line breaks, not percent escapes.
      const url = trimmed.replace(/[\t\n\r]/g, "");
      if (!url) continue;
      let valueStart = location.startOffset + value[0].length;
      let valueEnd = location.endOffset - (value[1] ? 1 : 0);
      if (trimmed !== attr.value) {
        // Leave literal padding in the source.
        const rawValue = input.slice(valueStart, valueEnd);
        valueStart += /^[\t\n\f\r ]*/.exec(rawValue)[0].length;
        valueEnd -= /[\t\n\f\r ]*$/.exec(rawValue)[0].length;
      }
      replaceDestination(url, input, valueStart, valueEnd, false, sourceOffset);
    }
    for (const child of node.childNodes ?? []) visitHtml(child, input, sourceOffset, markdownText);
    if (node.content) visitHtml(node.content, input, sourceOffset, markdownText);
  }
  function visit(node) {
    if (node.type === "link" || node.type === "image" || node.type === "definition") {
      const destination = destinations.get(node);
      if (destination) replaceDestination(node.url, content, sourceBase + destination.start.offset,
        sourceBase + destination.end.offset, true);
    } else if (node.type === "html") {
      const spans = htmlSpans.get(node);
      visitHtml(parseFragment(node.value, { sourceCodeLocationInfo: true }), node.value,
        (offset) => htmlSourceOffset(spans, offset), false);
    } else if (node.type === "text" && node.value.includes("<")) {
      // Use raw text here so entity-escaped HTML stays literal.
      const start = sourceBase + node.position.start.offset;
      const raw = content.slice(start, sourceBase + node.position.end.offset);
      visitHtml(parseFragment(raw, { sourceCodeLocationInfo: true }), raw, (offset) => start + offset, true);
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
