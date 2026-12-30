import { statSync } from "node:fs";
import { dirname, join } from "node:path";

const GITHUB_BASE =
  "https://github.com/agent-of-empires/agent-of-empires/blob/main/";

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

  content = content.replace(/\]\(([^)]+\.md(?:#[^)]*)?)\)/g, (match, link) => {
    const target = resolveTarget(link);
    if (!target) return match;
    return `](${target.websiteUrl ?? GITHUB_BASE + target.resolved}${target.anchor})`;
  });

  content = content.replace(
    /href="([^"]+\.(?:md|html)(?:#[^"]*)?)"/g,
    (match, link) => {
      const target = resolveTarget(link);
      return target?.websiteUrl
        ? `href="${target.websiteUrl}${target.anchor}"`
        : match;
    },
  );

  // Assets at any docs depth are copied to the website's /assets/ directory.
  return content.replace(/\]\((?:\.\.\/)*assets\//g, "](/assets/");
}
