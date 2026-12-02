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

/** `"/a/" + id + "/b"` and `"/a/" + id` become template literals so one pass covers both styles. */
const sources = productionSources().map((path) =>
  readFileSync(path, "utf8")
    .replace(/["'`]\s*\+\s*[\w.$]+(?:\([^()]*\))?\s*\+\s*["'`]/g, "${}")
    .replace(/["'`]\s*\+\s*[\w.$]+(?:\([^()]*\))?(?=\s*[,)])/g, '${}"'),
);

/** Segment lists with `{}` for any interpolation, query strings dropped. */
function webPaths(): Set<string> {
  const paths = new Set<string>();
  const literal = /(?<=[`"'}])(\/(?:api|sessions)\/(?:\$\{[^}]*\}|[^`"'\s$])*)/g;
  for (const source of sources) {
    for (const [, raw] of source.matchAll(literal)) {
      const path = raw
        .replace(/\$\{([^}]*)\}/g, (_, expr: string) => (/^(action|path|wsPath)$|["']/.test(expr) ? "{act}" : "{}"))
        .replace(/([^/])\{act\}/g, "$1")
        .replace(/\?.*$/, "")
        .replace(/([^/])\{\}$/, "$1")
        .replace(/\/$/, "");
      if (path !== "/api") paths.add(path);
    }
  }
  return paths;
}

function routeTemplates(): string[] {
  const router = rust("src/server/router.rs").split("#[cfg(test)]")[0];
  return [...router.matchAll(/\.route\(\s*"(\/[^"]*)"/g)].map((m) => m[1]);
}

/**
 * A web `{}` is an interpolated id and `{act}` an interpolated action name. Static extraction
 * cannot tell which action a call passes, so `{act}` only proves a route of that shape exists.
 */
function matches(template: string, path: string): boolean {
  const t = template.split("/");
  const p = path.split("/");
  for (let i = 0; i < t.length; i++) {
    if (t[i].startsWith("{*")) return p.length > i;
    if (i >= p.length) return false;
    const param = t[i].startsWith("{");
    if (p[i] === "{act}" || (p[i] === "{}" ? param : !param && t[i] === p[i])) continue;
    return false;
  }
  return t.length === p.length;
}

describe("Rust contracts the dashboard hand-mirrors", () => {
  it("every /api and /sessions path the dashboard calls matches a router.rs route", () => {
    const templates = routeTemplates();
    expect(templates.length).toBeGreaterThan(100);
    expect(webPaths().size).toBeGreaterThan(100);
    const unmatched = [...webPaths()].filter((path) => !templates.some((t) => matches(t, path)));
    expect(unmatched).toEqual([]);
  });

  it("every aoe-error-code the dashboard branches on is an ApiErrorCode string", () => {
    const error = rust("aoe-daemon-client/src/error.rs");
    const between = (from: string, to: string) => {
      const start = error.indexOf(from);
      return error.slice(start, error.indexOf(to, start));
    };
    const wire = [
      between("impl ApiErrorCode {", "pub const fn status"),
      between("impl TerminalSwitchReason {", "#[cfg(test)]"),
    ].join("\n");
    const rustCodes = new Set([...wire.matchAll(/=> "([a-z_]+)",/g)].map((m) => m[1]));
    expect(rustCodes.has("creation_trust_changed")).toBe(true);
    expect(rustCodes.has("wrapper_contract_required")).toBe(false);
    // Header codes are compared inline and on the `code` that api.ts returns from the header to
    // these two dialogs; isStartRefusal compares the same strings from a JSON body. Other `code`
    // fields come from JSON bodies the Rust code names elsewhere.
    const dialogs = ["components/sidebar/NewGroupDialog.tsx", "components/SwitchViewDialog.tsx"];
    const literals = (text: string, pattern: RegExp) => [...text.matchAll(pattern)].map((m) => m[1]);
    const compared = [
      ...sources.flatMap((s) => literals(s, /get\("aoe-error-code"\)\s*===\s*"([a-z_]+)"/gi)),
      ...literals(readFileSync(join(WEB_SRC, "lib/api.ts"), "utf8").match(/isStartRefusal = .*/)![0], /"([a-z_]+)"/g),
      ...dialogs.flatMap((file) =>
        literals(readFileSync(join(WEB_SRC, file), "utf8"), /result\.code === "([a-z_]+)"/g),
      ),
    ];
    expect(compared).toEqual(expect.arrayContaining(["creation_trust_changed", "session_trashed", "plan_changed"]));
    expect(compared.filter((code) => !rustCodes.has(code))).toEqual([]);
  });
});
