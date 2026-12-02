import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";

const WEB_SRC = join(__dirname, "..", "..");
const REPO = join(WEB_SRC, "..", "..");
const rust = (path: string) => readFileSync(join(REPO, path), "utf8");

function productionSources(dir = WEB_SRC): string[] {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) {
      return entry.name === "__tests__" || entry.name === "generated" ? [] : productionSources(path);
    }
    return /\.tsx?$/.test(entry.name) && !/\.(test|spec)\.tsx?$/.test(entry.name) ? [path] : [];
  });
}

const sources = productionSources().map((path) => readFileSync(path, "utf8"));

/** Segment lists with `{}` for any interpolation, query strings dropped. */
function webPaths(): Set<string> {
  const paths = new Set<string>();
  const literal = /[`"'](\/api\/(?:\$\{[^}]*\}|[^`"'\s$])*)/g;
  for (const source of sources) {
    for (const [, raw] of source.matchAll(literal)) {
      const path = raw
        .replace(/\$\{[^}]*\}/g, "{}")
        .replace(/\?.*$/, "")
        .replace(/([^/])\{\}$/, "$1")
        .replace(/\/$/, "");
      if (path !== "/api") paths.add(path);
    }
  }
  return paths;
}

function routeTemplates(): string[] {
  const router = rust("src/server/router.rs");
  return [...router.matchAll(/\.route\(\s*"(\/[^"]*)"/g)].map((m) => m[1]);
}

function matches(template: string, path: string): boolean {
  const t = template.split("/");
  const p = path.split("/");
  for (let i = 0; i < t.length; i++) {
    if (t[i].startsWith("{*")) return p.length > i;
    if (i >= p.length) return false;
    if (t[i].startsWith("{") || p[i] === "{}") continue;
    if (t[i] !== p[i]) return false;
  }
  return t.length === p.length;
}

describe("Rust contracts the dashboard hand-mirrors", () => {
  it("every /api path the dashboard calls matches a router.rs route", () => {
    const templates = routeTemplates();
    expect(templates.length).toBeGreaterThan(100);
    const unmatched = [...webPaths()].filter((path) => !templates.some((t) => matches(t, path)));
    expect(unmatched).toEqual([]);
  });

  it("every aoe-error-code the dashboard branches on is an ApiErrorCode string", () => {
    const rustCodes = new Set(
      [...rust("aoe-daemon-client/src/error.rs").matchAll(/=> "([a-z_]+)",/g)].map((m) => m[1]),
    );
    expect(rustCodes.has("creation_trust_changed")).toBe(true);
    const compared = sources.flatMap((source) =>
      [...source.matchAll(/get\("aoe-error-code"\)\s*===\s*"([a-z_]+)"/g)].map((m) => m[1]),
    );
    expect(compared.length).toBeGreaterThan(0);
    expect(compared.filter((code) => !rustCodes.has(code))).toEqual([]);
  });
});
