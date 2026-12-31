import { readFileSync, readdirSync, statSync } from "node:fs";
import { dirname, join } from "node:path";
import { fromMarkdown } from "mdast-util-from-markdown";

const GITHUB_BASE =
  "https://github.com/agent-of-empires/agent-of-empires/blob/main/";

// Validate every repository doc, retaining only pages selected for publication.
// Dirent checks deliberately skip symlinks, including symlinked directories.
export function readDocumentation(root, urlMap) {
  const pages = new Map();
  function visit(directory) {
    for (const entry of readdirSync(join(root, directory), { withFileTypes: true })) {
      const source = `${directory}/${entry.name}`;
      if (entry.isDirectory()) {
        visit(source);
      } else if (entry.isFile() && entry.name.endsWith(".md")) {
        const content = rewriteLinks(readFileSync(join(root, source), "utf8"), source, root, urlMap);
        if (Object.hasOwn(urlMap, source)) pages.set(source, content);
      }
    }
  }
  visit("docs");
  return pages;
}

export function rewriteLinks(content, source, root, urlMap) {
  function resolveTarget(link) {
    if (/^(?:[a-z][a-z\d+.-]*:|\/|#)/i.test(link)) return null;

    const hashIdx = link.indexOf("#");
    const targetFile = hashIdx >= 0 ? link.slice(0, hashIdx) : link;
    const anchor = hashIdx >= 0 ? link.slice(hashIdx) : "";
    const resolved = join(dirname(source), targetFile.replace(/\.html$/, ".md"))
      .replace(/\\/g, "/")
      .replace(/^\.\//, "");
    const websiteUrl = urlMap[resolved];

    // Unmapped HTML links may target website-only pages, not repository docs.
    if (targetFile.endsWith(".html") && !websiteUrl) return null;
    if (!statSync(join(root, resolved), { throwIfNoEntry: false })?.isFile()) {
      throw new Error(
        `Broken documentation link "${link}" in ${source}: ${resolved} is not a file`,
      );
    }
    return { resolved, anchor, websiteUrl };
  }

  const destinations = new WeakMap();
  const tree = fromMarkdown(content, {
    mdastExtensions: [{
      // mdast nodes span labels and titles too. Retain the parser's exact
      // destination span so everything outside the URL remains byte-for-byte.
      beforeEnter(token) {
        if (token.type === "resourceDestinationString" ||
            token.type === "definitionDestinationString") {
          destinations.set(this.stack.at(-1), token);
        }
      },
    }],
  });
  const edits = [];
  function visit(node) {
    if (node.type === "link" || node.type === "image" || node.type === "definition") {
      const destination = destinations.get(node);
      let replacement;
      let pathOnly = false;
      if (/^(?:\.\.\/)*assets\//.test(node.url)) {
        // Assets at any docs depth are copied to the website's /assets/ directory.
        replacement = node.url.replace(/^(?:\.\.\/)*assets\//, "/assets/");
      } else if (/\.md(?:#.*)?$/.test(node.url)) {
        const target = resolveTarget(node.url);
        if (target) {
          replacement = target.websiteUrl ?? GITHUB_BASE + target.resolved;
          pathOnly = true;
        }
      }
      if (replacement !== undefined && destination) {
        const start = destination.start.offset;
        let end = destination.end.offset;
        if (pathOnly) {
          // mdast decodes escapes and entities. Replace only the path, leaving
          // the fragment's original source (and its Markdown escaping) intact.
          const raw = content.slice(start, end);
          for (const match of raw.matchAll(/\\#|&(?:#x[\da-f]+|#\d+|[a-z][a-z\d]*);|#/gi)) {
            // Consume whole entities so a path's &#...; is not a literal #.
            if (/^(?:\\?#|&(?:#(?:0*35|x0*23)|num);)$/i.test(match[0])) {
              end = start + match.index;
              break;
            }
          }
        }
        edits.push({ start, end, replacement });
      }
    } else if (node.type === "html") {
      const start = node.position.start.offset;
      const html = content.slice(start, node.position.end.offset);
      for (const match of html.matchAll(/href="([^"]+\.(?:md|html)(?:#[^"]*)?)"/g)) {
        const target = resolveTarget(match[1]);
        if (target?.websiteUrl) {
          const offset = start + match.index + 'href="'.length;
          edits.push({ start: offset, end: offset + match[1].length,
            replacement: `${target.websiteUrl}${target.anchor}` });
        }
      }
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
