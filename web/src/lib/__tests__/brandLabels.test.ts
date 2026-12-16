import ts from "typescript";
import { describe, expect, it } from "vitest";

const sources: Record<string, string> = import.meta.glob(
  ["../../**/*.{ts,tsx}", "!**/__tests__/**", "!**/generated/**", "!**/*.test.*", "!**/*.spec.*"],
  { query: "?raw", import: "default", eager: true },
);

const OPAQUE = "\u0000";
const DISABLED_HOVER = "disabled:hover:bg-brand-600";
const VARIANT = /^(?:(?:[\w\-/@]+|\[[^\]]*\]):)*/;
const SIZE = /^text-(?:xs|sm|base|lg|xl|[2-9]xl|meta|body|\[[\d.]+(?:px|rem|em|%)?\])$/;
const LAYOUT = /^text-(?:left|center|right|justify|start|end|wrap|nowrap|balance|pretty|ellipsis|clip)$/;

function literals(path: string, src: string): string[] {
  const kind = path.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
  const out: string[] = [];
  const visit = (node: ts.Node): void => {
    if (ts.isStringLiteral(node) || ts.isNoSubstitutionTemplateLiteral(node)) {
      out.push(node.text);
    } else if (ts.isTemplateExpression(node)) {
      out.push([node.head.text, ...node.templateSpans.map((span) => span.literal.text)].join(OPAQUE));
    }
    ts.forEachChild(node, visit);
  };
  visit(ts.createSourceFile(path, src, ts.ScriptTarget.Latest, true, kind));
  return out;
}

function brandFillViolations(literal: string): string[] {
  const tokens = literal.split(/\s+/).filter((t) => t && !t.includes(OPAQUE));
  if (!tokens.includes("bg-brand-600")) return [];

  return tokens.flatMap((token) => {
    const variant = VARIANT.exec(token)![0];
    const utility = token.slice(variant.length);
    if (
      utility.startsWith("text-") &&
      !SIZE.test(utility) &&
      !LAYOUT.test(utility) &&
      utility !== "text-text-on-brand"
    ) {
      return [`${token} (use ${variant}text-text-on-brand)`];
    }
    if (variant && utility.startsWith("bg-brand-") && utility !== "bg-brand-hover" && token !== DISABLED_HOVER) {
      return [`${token} (use ${variant}bg-brand-hover)`];
    }
    return [];
  });
}

describe("labels on a solid bg-brand-600 fill", () => {
  it.each<[string, string, string[]]>([
    ["white label", '"bg-brand-600 text-white"', ["text-white (use text-text-on-brand)"]],
    ["black label", "'bg-brand-600 text-black'", ["text-black (use text-text-on-brand)"]],
    ["arbitrary colour label", '"bg-brand-600 text-[#fff]"', ["text-[#fff] (use text-text-on-brand)"]],
    [
      "page-background label in a template literal with interpolation",
      "const c = `${x} bg-brand-600 text-surface-950`;",
      ["text-surface-950 (use text-text-on-brand)"],
    ],
    [
      "hover fill the label is not picked for",
      '"bg-brand-600 text-text-on-brand hover:bg-brand-500"',
      ["hover:bg-brand-500 (use hover:bg-brand-hover)"],
    ],
    [
      "variant label colour and variant fill",
      '"bg-brand-600 text-text-on-brand group-hover:text-white active:bg-brand-700"',
      [
        "group-hover:text-white (use group-hover:text-text-on-brand)",
        "active:bg-brand-700 (use active:bg-brand-hover)",
      ],
    ],
    [
      "label after an apostrophe in JSX text",
      'const a = <p>Don\'t <b className="bg-brand-600 text-white">x</b></p>;',
      ["text-white (use text-text-on-brand)"],
    ],
    [
      "label after a quote in a regex literal",
      'const r = /"/; const c = "bg-brand-600 text-white";',
      ["text-white (use text-text-on-brand)"],
    ],
    ["label-less toggle track", '"bg-brand-600"', []],
    [
      "sizes, alignment, variant sizes and the brand-hover fill",
      '"bg-brand-600 text-text-on-brand text-xs text-center md:text-meta text-[13px] hover:bg-brand-hover"',
      [],
    ],
    ["translucent fill", '"bg-brand-600/20 text-text-primary"', []],
    ["hover-only fill", '"hover:bg-brand-600 text-text-primary"', []],
    ["disabled hover fill", '"bg-brand-600 text-text-on-brand hover:bg-brand-hover disabled:hover:bg-brand-600"', []],
    [
      "interpolated token and nested literal",
      "const c = `bg-brand-600 text-${tone} ${on ? 'text-text-on-brand' : ''}`;",
      [],
    ],
  ])("flags only non-token labels and fills: %s", (_name, snippet, expected) => {
    expect(literals("snippet.tsx", snippet).flatMap(brandFillViolations)).toEqual(expected);
  });

  it("is applied to every production literal with text-text-on-brand as the only label colour", () => {
    expect(Object.keys(sources)).toContain("../surfaces.ts");

    const filled = Object.entries(sources).filter(([, src]) => src.includes("bg-brand-600"));
    const offenders = filled.flatMap(([path, src]) =>
      literals(path, src).flatMap((literal) => {
        const violations = brandFillViolations(literal);
        if (violations.length === 0) return [];
        const excerpt = literal.replaceAll(OPAQUE, "${}").replace(/\s+/g, " ").trim().slice(0, 100);
        return [`${path}: ${excerpt} -> ${violations.join(", ")}`];
      }),
    );

    expect(offenders.sort()).toEqual([]);
  });
});
