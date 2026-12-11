import { describe, expect, it } from "vitest";

const sources: Record<string, string> = import.meta.glob(
  ["../../**/*.{ts,tsx}", "!**/__tests__/**", "!**/generated/**", "!**/*.test.*", "!**/*.spec.*"],
  { query: "?raw", import: "default", eager: true },
);

const OPAQUE = "\u0000";
const SIZE = /^text-(?:xs|sm|base|lg|xl|[2-9]xl|meta|body|\[[\d.]+(?:px|rem|em|%)?\])$/;
const LAYOUT = /^text-(?:left|center|right|justify|start|end|wrap|nowrap|balance|pretty|ellipsis|clip)$/;
const ALLOWED_COLOR = "text-text-on-brand";
const ALLOWED_HOVER = "hover:bg-brand-500";

function extractLiterals(src: string): string[] {
  const out: string[] = [];
  const n = src.length;

  function quoted(start: number): number {
    const quote = src[start];
    let text = "";
    let i = start + 1;
    while (i < n && src[i] !== quote && src[i] !== "\n") {
      if (src[i] === "\\") {
        text += " ";
        i += 2;
        continue;
      }
      text += src[i++];
    }
    out.push(text);
    return i + 1;
  }

  function template(start: number): number {
    let text = "";
    let i = start;
    while (i < n) {
      const c = src[i];
      if (c === "\\") {
        text += " ";
        i += 2;
      } else if (c === "`") {
        out.push(text);
        return i + 1;
      } else if (c === "$" && src[i + 1] === "{") {
        text += OPAQUE;
        i = scan(i + 2, true);
      } else {
        text += c;
        i++;
      }
    }
    return i;
  }

  function scan(start: number, untilBrace: boolean): number {
    let depth = 1;
    let i = start;
    while (i < n) {
      const c = src[i];
      if (c === "/" && src[i + 1] === "/") {
        while (i < n && src[i] !== "\n") i++;
      } else if (c === "/" && src[i + 1] === "*") {
        const end = src.indexOf("*/", i + 2);
        i = end < 0 ? n : end + 2;
      } else if (c === '"' || c === "'") {
        i = quoted(i);
      } else if (c === "`") {
        i = template(i + 1);
      } else if (untilBrace && c === "{") {
        depth++;
        i++;
      } else if (untilBrace && c === "}") {
        depth--;
        i++;
        if (depth === 0) return i;
      } else {
        i++;
      }
    }
    return i;
  }

  scan(0, false);
  return out;
}

function brandFillViolations(literal: string): string[] {
  const tokens = literal.split(/\s+/).filter((t) => t && !t.includes(OPAQUE));
  if (!tokens.includes("bg-brand-600")) return [];

  const violations: string[] = [];
  for (const token of tokens) {
    if (/^text-/.test(token) && !SIZE.test(token) && !LAYOUT.test(token) && token !== ALLOWED_COLOR) {
      violations.push(`${token} (use ${ALLOWED_COLOR})`);
    }
    if (/^hover:bg-brand-/.test(token) && token !== ALLOWED_HOVER) {
      violations.push(`${token} (use ${ALLOWED_HOVER})`);
    }
  }
  return violations;
}

const fromSrcRoot = (path: string) => (path.startsWith("../../") ? path.slice(6) : `lib/${path.slice(3)}`);

function violationsInLiterals(src: string): string[] {
  return extractLiterals(src).flatMap(brandFillViolations);
}

describe("labels on a solid bg-brand-600 fill", () => {
  it.each<[string, string, string[]]>([
    ["white label", '"bg-brand-600 text-white"', ["text-white"]],
    ["black label", "'bg-brand-600 text-black'", ["text-black"]],
    ["arbitrary colour label", '"bg-brand-600 text-[#fff]"', ["text-[#fff]"]],
    [
      "page-background label in a template literal with interpolation",
      "const c = `${x} bg-brand-600 text-surface-950`;",
      ["text-surface-950"],
    ],
    ["darker hover fill", '"bg-brand-600 text-text-on-brand hover:bg-brand-700"', ["hover:bg-brand-700"]],
    ["label-less toggle track", '"bg-brand-600"', []],
    [
      "sizes, variant-prefixed text and the 500 hover",
      '"bg-brand-600 text-text-on-brand text-xs md:text-meta text-[13px] hover:bg-brand-500"',
      [],
    ],
    ["translucent fill", '"bg-brand-600/20 text-text-primary"', []],
    ["hover-only fill", '"hover:bg-brand-600 text-text-primary"', []],
    ["disabled hover fill", '"bg-brand-600 text-text-on-brand hover:bg-brand-500 disabled:hover:bg-brand-600"', []],
    [
      "interpolated token and nested literal",
      "const c = `bg-brand-600 text-${tone} ${on ? 'text-text-on-brand' : ''}`;",
      [],
    ],
  ])("flags only non-token labels and hovers: %s", (_name, snippet, expected) => {
    const found = violationsInLiterals(snippet).map((v) => v.split(" ")[0]);
    expect(found).toEqual(expected);
  });

  it("is applied to every production literal with text-text-on-brand as the only label colour", () => {
    const paths = Object.keys(sources);
    expect(paths).toContain("../surfaces.ts");
    expect(paths.some((p) => p.includes("__tests__"))).toBe(false);

    const offenders = Object.entries(sources).flatMap(([path, src]) =>
      extractLiterals(src).flatMap((literal) => {
        const violations = brandFillViolations(literal);
        if (violations.length === 0) return [];
        const excerpt = literal.replaceAll(OPAQUE, "${}").replace(/\s+/g, " ").trim().slice(0, 100);
        return [`${fromSrcRoot(path)}: ${excerpt} -> ${violations.join(", ")}`];
      }),
    );

    expect(offenders.sort()).toEqual([]);
  });
});
