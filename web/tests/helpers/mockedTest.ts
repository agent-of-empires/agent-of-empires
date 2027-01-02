// Playwright `test` wrapper for the mocked suite under `web/tests/`.
//
// The page fixture records browser-side request publication and response-body
// completion for causal negative assertions. It also starts V8 coverage and writes
// it after, so the merged-LCOV pipeline picks up coverage from the mocked
// specs the same way it does from live specs.
//
// Specs do:
//
//   import { test, expect } from "./helpers/mockedTest";
//
// `vite preview` serves the production bundle (built with inline sourcemaps
// when `AOE_COVERAGE=1`). Without that env var, coverage collection is a
// no-op and the override is invisible.

import { test as base, expect, type BrowserContext, type Page } from "@playwright/test";
import { collectPageErrors } from "./pageErrors";
import { startCoverage, stopAndWriteCoverage } from "./coverageCapture";

// Unmocked /api requests per context; installDefaultMocks drops those recorded while it runs.
const unmockedByContext = new WeakMap<BrowserContext, string[]>();

/** Default answers for the shell's boot calls. Call again on an extra page. Re-route over these rather than calling
 *  `page.unrouteAll()` on a live page: polls in the gap reach the catch-all and fail the test. */
export async function installDefaultMocks(page: Page) {
  const reset = unmockedByContext.get(page.context())?.length ?? 0;
  // Inert, real-shaped answers for the endpoints the shell polls on every boot. A spec that wants another
  // answer routes it itself (later routes win).
  const inert = (path: string | RegExp, json: unknown, headers?: Record<string, string>) =>
    page.route(
      (url) => (typeof path === "string" ? url.pathname === path : path.test(url.pathname)),
      (r) => (r.request().method() === "GET" ? r.fulfill({ json, headers }) : r.fallback()),
    );
  await inert("/api/plugins/ui-state", { entries: [], notifications: [] });
  await inert("/api/plugins/commands", { commands: [] });
  await inert("/api/plugins", { plugins: [], load_errors: [] });
  await inert("/api/plugins/updates/cached", { updates: [], pending: [], checked_at: null });
  await inert("/api/speech", { connection: null, local_server: null, cloud_providers: [] });
  await inert("/api/plugins/agent-extensions/offer", { offer: null });
  await inert("/api/push/status", { enabled: false });
  // The Daemon answers 404 for a create it has not registered; specs that show progress route it themselves.
  await page.route(
    (url) => url.pathname.startsWith("/api/sessions/create-progress/"),
    (r) => (r.request().method() === "GET" ? r.fulfill({ status: 404, body: "" }) : r.fallback()),
  );
  // A Creating row with no key asks whether its create is still running; it is, until a spec says not.
  await page.route(
    (url) => /^\/api\/sessions\/[^/]+\/creation$/.test(url.pathname),
    (r) => (r.request().method() === "GET" ? r.fulfill({ status: 204, body: "" }) : r.fallback()),
  );
  await inert("/api/tips", { enabled: false, tips: [] });
  await inert("/api/projects", []);
  await inert("/api/home-terminal", { running: [] });
  await inert("/api/suggestions/presets", { presets: [] });
  await inert("/api/theme/current", {
    name: "empire",
    source: "builtin",
    appearance: "dark",
    web: { cssVars: {} },
    terminal: { cssVars: {} },
    syntax: { shikiTheme: "github-dark" },
  });
  await inert("/api/system/update-status", {
    update_check_mode: "off",
    current_version: "0.0.0",
    latest_version: null,
    update_available: false,
    release_url: null,
    error: null,
    dismissed_version: null,
  });
  await inert("/api/setup", {
    finished: true,
    deferred: false,
    agent_installed: true,
  });
  await inert("/api/sandbox/image-status", {
    state: "unknown",
    reason: "checks_off",
    image: "",
    dismissed: false,
    checks_enabled: false,
    sandbox_in_use: false,
    pull: { state: "idle" },
    pull_blocked: null,
    pull_command: "",
    runtime: "docker",
  });
  await inert("/api/login/status", { required: false, authenticated: true });
  await inert("/api/settings", {});
  await inert("/api/settings/schema", []);
  await inert("/api/skills", { skills: [], roots: [] });
  await inert("/api/git/is-repo", { is_git_repo: true });
  await inert(
    "/api/sessions",
    { sessions: [], workspace_ordering: [] },
    { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
  );
  for (const list of ["agents", "profiles", "groups", "devices", "themes"]) await inert(`/api/${list}`, []);
  await inert("/api/recent-projects", { projects: [] });
  await inert("/api/filesystem/home", { path: "/home/user" });
  await inert("/api/filesystem/browse", { entries: [], has_more: false });
  await inert("/api/git/branches", []);
  await inert("/api/git/worktrees", []);
  await inert("/api/sessions/search", { results: [] });
  await inert(/^\/api\/sessions\/[^/]+\/account-targets$/, { targets: [] });
  await inert("/api/docker/status", {});
  await inert("/api/mcp/toggles", { rows: [], plugins: [] });
  await inert("/api/mcp/auth", { logins: [] });
  await page.route("**/api/sessions/*/ensure", (r) =>
    r.request().method() === "POST" ? r.fulfill({ json: { ok: true } }) : r.fallback(),
  );
  await inert("/api/mcp/toggles", { rows: [], plugins: [], layers_unreadable: false });
  await inert("/api/sandbox/login", { status: { state: "not_applicable" }, running: null, held_sessions: 0 });
  await inert(/^\/api\/sessions\/[^/]+\/queue$/, []);
  // Both surfaces, so the dashboard draws the session's own view whatever it is. A spec that wants a
  // document with no feed, or a worker runtime, routes this itself (later routes win).
  await inert(/^\/api\/sessions\/[^/]+\/surfaces$/, {
    runtime: "pane",
    terminal: { keys: true, live_send: "single", attachment: "many" },
    structured: { transcript: "plugin", prompt: "none", plan: "none", approvals: "none", keys: false },
  });
  await inert(/^\/api\/sessions\/[^/]+\/diff\/files$/, { files: [], per_repo_bases: [], warning: null });
  await page.route(
    (url) => url.pathname === "/api/app-state/web-ui-state",
    (r) => (r.request().method() === "GET" ? r.fulfill({ json: {} }) : r.fulfill({ status: 204 })),
  );
  // Fire-and-forget writes whose result the shell never reads.
  await page.route(
    (url) => url.pathname === "/api/client-log" || url.pathname === "/api/sidebar-view",
    (r) => r.fulfill({ status: 204 }),
  );
  await page.route(
    (url) => url.pathname.startsWith("/api/telemetry/") || url.pathname === "/api/presence",
    (r) => r.fulfill({ status: 204 }),
  );
  // A writable Daemon's answer. The dashboard hides write actions while /api/about has no answer, so a spec
  // that wants that state, or another answer, routes it itself (later routes take precedence).
  await page.route("**/api/about", (r) => r.fulfill({ json: { read_only: false } }));
  // No suggestions, shown nowhere: Home shows its own error when this endpoint fails.
  await page.route("**/api/suggestions", (r) =>
    r.fulfill({
      json: {
        providers: [],
        items: [],
        prefs: { homepage: false, sidebar: false, refresh_minutes: 15, show_source_ref: true, provider_order: [] },
      },
    }),
  );
  // A healthy status stream that never moves, so the header's delayed notice stays away. A spec that wants a
  // failing stream routes it itself.
  await page.routeWebSocket(/\/api\/sessions\/status\/ws$/, () => {});
  // Requests polled while routes were being reset hit the catch-all; they are not the spec's.
  unmockedByContext.get(page.context())?.splice(reset);
}

export const test = base.extend<{ allowUnmockedApi: boolean }>({
  // Opt out per spec with `test.use({ allowUnmockedApi: true })` when /api calls are deliberately left unmocked.
  allowUnmockedApi: [false, { option: true }],
  page: async ({ page, allowUnmockedApi }, use, testInfo) => {
    const pageErrors = collectPageErrors(page);
    const unmocked: string[] = [];
    unmockedByContext.set(page.context(), unmocked);
    // Context level: page routes win over it, and it survives `page.unrouteAll()` and extra pages.
    await page.context().route("**/api/**", (r) => {
      unmocked.push(`${r.request().method()} ${new URL(r.request().url()).pathname}`);
      return r.fulfill({ status: 404, json: { error: "unmocked" } });
    });
    await page.addInitScript(() => {
      const state = window as typeof window & {
        __mockedRequests: Array<{ path: string; method: string }>;
        __mockedBodies: string[];
        __mockedFailures: string[];
      };
      state.__mockedRequests = [];
      state.__mockedBodies = [];
      state.__mockedFailures = [];
      const originalFetch = window.fetch;
      window.fetch = async (...args) => {
        const [input, init] = args;
        const url = input instanceof Request ? input.url : String(input);
        const path = new URL(url, location.href).pathname;
        state.__mockedRequests.push({
          path,
          method: init?.method ?? (input instanceof Request ? input.method : "GET"),
        });
        const response = await originalFetch(...args);
        if (!response.ok) setTimeout(() => state.__mockedFailures.push(path), 0);
        const json = response.json.bind(response);
        response.json = async () => {
          const body = await json();
          // The following task runs after the caller's response microtasks.
          setTimeout(() => state.__mockedBodies.push(path), 0);
          return body;
        };
        return response;
      };
    });
    await installDefaultMocks(page);
    const started = await startCoverage(page);
    await use(page);
    await stopAndWriteCoverage(page, testInfo.titlePath.join(" > "), started);
    expect(pageErrors, "uncaught page errors").toEqual([]);
    if (!allowUnmockedApi) expect(unmocked, "unmocked /api requests").toEqual([]);
  },
});

export { expect };

export async function waitForResponseBody(page: Page, path: string) {
  await expect
    .poll(() =>
      page.evaluate(
        (path) => (window as typeof window & { __mockedBodies: string[] }).__mockedBodies.includes(path),
        path,
      ),
    )
    .toBe(true);
}

/**
 * Press a global shortcut once its listener is attached; an early key is silently lost.
 * Does not click first: a click at the viewport centre can land on a pane button.
 */
export async function pressShortcut(page: Page, key: string) {
  await expect(page.locator("html[data-shortcuts-ready]")).toBeAttached();
  await page.keyboard.press(key);
}

export function publishedRequests(page: Page, path: string, method: string) {
  return page.evaluate(
    ({ path, method }) =>
      (window as typeof window & { __mockedRequests: Array<{ path: string; method: string }> }).__mockedRequests.filter(
        (request) => request.path === path && request.method === method,
      ),
    { path, method },
  );
}

/** Sample a negative contract for its original browser observation interval. */
export async function observeFor(page: Page, milliseconds: number, assertion: () => Promise<void>) {
  const end = Date.now() + milliseconds;
  do {
    await assertion();
    await page.waitForTimeout(Math.min(16, Math.max(0, end - Date.now())));
  } while (Date.now() < end);
  await assertion();
}
