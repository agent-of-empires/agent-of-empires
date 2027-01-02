// #4460: plugin pages open full width from the TopBar or palette, framed with
// `sandbox="allow-scripts allow-downloads"` so plugin script never runs on the dashboard origin.

import { readFileSync } from "node:fs";
import { test, expect } from "./helpers/mockedTest";
import { mockStaticApis, mockSessionShellApis, openPanelsByDefault } from "./helpers/apiMocks";
import { PLUGIN_IMAGE_PAGE_CSP, PLUGIN_PAGE_CSP as PAGE_CSP } from "./helpers/pluginPageCsp";
import { mockSessionsList, sessionResponse } from "./helpers/sessions";
import { installTerminalSpies, mockTerminalApis } from "./helpers/terminal-mocks";
import { lastResizeCols } from "./helpers/liveTerminal";
import type { Page } from "@playwright/test";

const PAGE = {
  plugin_id: "acme.kit",
  id: "board",
  title: "Board",
  icon: "kanban",
  url: "/api/plugins/acme.kit/pages/board",
  capabilities: ["session.read"],
  split_view: true,
};

const WRITE_PAGE = { ...PAGE, capabilities: ["session.read", "session.write"] };

// Reports what the page could reach back to the dashboard.
const FIXTURE = `<!doctype html><p>board fixture</p><button id="export">Export</button><button id="fill">Full screen</button>
<video width="320" height="180"></video><script>
const fill = () => document.querySelector("video").requestFullscreen().then(() => "full", (e) => e.name);
document.getElementById("fill").onclick = async () => parent.postMessage({ kind: "fill", clicked: await fill() }, "*");
fill().then((unasked) => parent.postMessage({ kind: "unasked", unasked }, "*"));
document.getElementById("export").onclick = () => {
  const a = document.createElement("a");
  a.href = URL.createObjectURL(new Blob(['{"ok":true}'], { type: "application/json" }));
  a.download = "board.json";
  a.click();
};
const probe = (f) => { try { return String(f()); } catch (e) { return "blocked:" + e.name; } };
const report = { kind: "reach", storage: probe(() => localStorage.getItem("aoe_auth_token")), cookie: probe(() => document.cookie), href: location.href };
fetch("/api/sessions").then(() => "reached", (e) => "blocked:" + e.name).then((api) => parent.postMessage({ ...report, api }, "*"));
</script>`;

// A page driving the bridge the way the docs/plugin-api.md client snippet does.
const BRIDGE_FIXTURE = `<!doctype html><p>bridge fixture</p><button id="tab" onclick="call('openSession', { id: 'sess-a', newTab: true })">tab</button>
<button id="url" onclick="call('openUrl', { url: 'http:example.org/docs' }).then((r) => parent.postMessage({ kind: 'openUrl', r }, '*'))">url</button><script>
let next = 0;
const pending = new Map();
const pushes = [];
const { port1, port2 } = new MessageChannel();
port1.onmessage = (e) => {
  const m = e.data;
  if (m.event) {
    pushes.push(m);
    if (m.event === "theme") parent.postMessage({ kind: "theme", data: m.data }, "*");
    return;
  }
  pending.get(m.id)?.(m);
};
const send = (msg, transfer) => new Promise((resolve) => {
  pending.set(msg.id, resolve);
  if (transfer) parent.postMessage(msg, "*", transfer);
  else port1.postMessage(msg);
});
window.call = (method, params) => send({ aoeBridge: 1, id: ++next, method, params });
(async () => {
  const ready = await send({ aoeBridge: 1, id: ++next, method: "ready", params: { nonce: location.hash.slice(1) } }, [port2]);
  const sessions = await call("sessions.list");
  const uiState = await call("plugins.uiState");
  const action = await call("action", { method: "move", params: { to: "done" }, sessionId: "sess-a" });
  const unknown = await call("sessions.archive");
  const archive = await call("session.archive", { id: "sess-a" });
  const trash = await call("session.trash", { id: "sess-a" });
  parent.postMessage({ kind: "results", ready, sessions, uiState, action, unknown, archive, trash, pushes: pushes.slice(0, 2) }, "*");
})();
</script>`;

// Navigates away before its own load, so the next document's load reads as the frame's first.
const REDIRECT_FIXTURE = `<!doctype html><script>location.replace("/api/plugins/acme.other/pages/board");</script>`;

// Another plugin's page trying to take the redirecting page's bridge without its nonce.
const OTHER_FIXTURE = `<!doctype html><p>other fixture</p><script>
const { port1, port2 } = new MessageChannel();
port1.onmessage = (e) => parent.postMessage({ kind: "other-reply", data: e.data }, "*");
parent.postMessage({ aoeBridge: 1, id: 1, method: "ready", params: { nonce: location.hash.slice(1) } }, "*", [port2]);
parent.postMessage({ kind: "other-sent" }, "*");
</script>`;

// 16 by 16 pixels, 0.6 seconds of VP9.
const CLIP =
  "GkXfo59ChoEBQveBAULygQRC84EIQoKEd2VibUKHgQJChYECGFOAZwEAAAAAAAH2EU2bdLpNu4tTq4QVSalmU6yBoU27i1OrhBZUrmtTrIHGTbuMU6uEElTDZ1OsggEXTbuMU6uEHFO7a1OsggHg7AEAAAAAAABZAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAVSalmoCrXsYMPQkBNgIRMYXZmV0GETGF2ZkSJiECCwAAAAAAAFlSua8yuAQAAAAAAAEPXgQFzxYgAAAAAAAAAAZyBACK1nIN1bmSIgQCGhVZfVlA5g4EBI+ODhAvrwgDglLCBELqBEJqBAlWwiFW3gQJVuIECElTDZ9Rzc9FjwItjxYgAAAAAAAAAAWfInEWjh0VOQ09ERVJEh49MYXZjIGxpYnZweC12cDlnyKFFo4hEVVJBVElPTkSHkzAwOjAwOjAwLjYwMDAwMDAwMAAfQ7Z16+eBAKOsgQAAgIJJg0IAAPAA9gA4JBwYQgAAMHAAAEqn//uQgb///wgIP///+4mHAACjooEAyACGAECS8AElAAAMYAAAAMn//3ZU/////upB///eQACjlIEBkACGAECSnABKwAADIAAATcgAHFO7a5G7j7OBALeK94EB8YIBcPCBAw==";

// Reports whether each source plays, and what the policy refused.
const VIDEO_FIXTURE = `<!doctype html><p>video fixture</p><script>
const clip = "data:video/webm;base64,${CLIP}";
const blob = new Blob([Uint8Array.from(atob(clip.split(",")[1]), (c) => c.charCodeAt(0))], { type: "video/webm" });
const refused = [];
const bothRefused = new Promise((resolve) => {
  document.addEventListener("securitypolicyviolation", (e) => {
    if (refused.push(e.effectiveDirective + " " + e.blockedURI) === 2) resolve();
  });
});
const play = (src) => new Promise((resolve) => {
  const v = document.createElement("video");
  v.muted = v.playsInline = true;
  v.onended = () => resolve("played " + v.videoWidth + "x" + v.videoHeight);
  v.onerror = () => resolve("failed");
  v.src = src;
  document.body.append(v);
  v.play().catch(() => {});
});
(async () => {
  const data = await play(clip);
  const object = await play(URL.createObjectURL(blob));
  const network = [await play("https://media.example/clip.webm"), await play(new URL("/plugin-clip.webm", location.href).href)];
  // The policy's events can come after the video's errors.
  await bothRefused;
  parent.postMessage({ kind: "video", data, object, network, refused }, "*");
})();
</script>`;

const theme = (name: string, appearance: "dark" | "light", bg: string) => ({
  name,
  source: "builtin",
  appearance,
  web: { cssVars: { "--color-surface-900": bg } },
  terminal: { cssVars: {} },
  syntax: { shikiTheme: "github-dark" },
});

async function mockApis(page: Page, pages: unknown[]) {
  await mockStaticApis(page);
  await mockSessionShellApis(page);
  await mockSessionsList(page, () => [{ id: "sess-a", title: "Ethiopians", project_path: "/tmp/agent-of-empires" }]);
  await page.route("**/api/plugins/ui-state", (r) => r.fulfill({ json: { entries: [], notifications: [], pages } }));
  await page.route("**/api/plugins/*/sessions", (r) => r.fulfill({ json: { sessions: [] } }));
  await page.route("**/api/plugins/*/action", (r) => r.fulfill({ status: 202, json: { ok: true } }));
  await page.route(`**${PAGE.url}/ticket`, (r) => r.fulfill({ status: 204 }));
  await page.route(`**${PAGE.url}`, (r) =>
    r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: FIXTURE }),
  );
}

/** Opens the palette once the first ui-state poll has landed, so a missing entry is not just an early read.
 *  Starts on a session, where no first-run overlay covers the palette. */
/** Records archive and trash requests, each answered with the session row. */
async function mockLifecycle(page: Page): Promise<string[]> {
  const calls: string[] = [];
  await page.route(/\/api\/sessions\/sess-a\/(archive|trash)$/, (r) => {
    const req = r.request();
    calls.push(`${req.method()} ${new URL(req.url()).pathname} ${req.postData()}`);
    return r.fulfill({ json: sessionResponse({ id: "sess-a", title: "Ethiopians" }) });
  });
  return calls;
}

const latestReport = (page: Page, kind: string) =>
  page.evaluate(
    (k) =>
      (window as typeof window & { __frameReports: { kind?: string }[] }).__frameReports
        .filter((m) => m?.kind === k)
        .at(-1),
    kind,
  );

async function searchPalette(page: Page, query: string) {
  const polled = page.waitForResponse("**/api/plugins/ui-state");
  await page.goto("/session/sess-a");
  await polled;
  await page.locator("body").click();
  await page.keyboard.press("ControlOrMeta+k");
  const search = page.getByPlaceholder("Search actions, sessions, settings…");
  await expect(search).toBeVisible();
  await search.fill(query);
}

test.describe("Plugin pages (#4460)", () => {
  test.beforeEach(async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.addInitScript(() => {
      // The sandboxed plugin frame has an opaque origin and no storage.
      if (window.origin !== "null") localStorage.setItem("aoe_auth_token", "secret-token");
      const w = window as typeof window & { __frameReports: unknown[] };
      w.__frameReports = [];
      window.addEventListener("message", (e) => w.__frameReports.push(e.data));
    });
  });

  test("no page button or palette group without a declared page", async ({ page }) => {
    await mockApis(page, []);
    await searchPalette(page, "board");
    await expect(page.getByRole("option", { name: /Board/ })).toHaveCount(0);
    await page.keyboard.press("Escape");
    await expect(page.getByRole("banner").getByRole("button", { name: "Board", exact: true })).toHaveCount(0);
  });

  test("opens from the TopBar full width, sandboxed, and Back returns to the session", async ({ page }) => {
    await mockApis(page, [PAGE]);
    const order: string[] = [];
    page.on("request", (req) => {
      const path = new URL(req.url()).pathname;
      if (path.startsWith(PAGE.url)) order.push(`${req.method()} ${path}`);
    });
    const frameApiCalls: string[] = [];
    page.on("request", (req) => {
      if (req.frame() !== page.mainFrame() && req.url().includes("/api/sessions")) frameApiCalls.push(req.url());
    });

    await page.goto("/session/sess-a");
    await page.getByRole("banner").getByRole("button", { name: "Board", exact: true }).click();

    await expect(page).toHaveURL("/plugins/acme.kit/board");
    await expect(page.getByRole("banner").getByRole("button", { name: "Board", exact: true })).toHaveAttribute(
      "aria-current",
      "page",
    );
    await expect(page.getByRole("navigation", { name: "Sessions sidebar" })).toHaveCount(0);
    const frame = page.getByTestId("plugin-page-frame");
    await expect(frame).toHaveAttribute("sandbox", "allow-scripts allow-downloads");
    await expect(frame).toHaveAttribute("src", new RegExp(`^${PAGE.url}#[0-9a-f]{32}$`));
    await expect(page.frameLocator("[data-testid=plugin-page-frame]").getByText("board fixture")).toBeVisible();
    const download = page.waitForEvent("download");
    await page.frameLocator("[data-testid=plugin-page-frame]").getByRole("button", { name: "Export" }).click();
    const saved = await download;
    expect(saved.suggestedFilename()).toBe("board.json");
    expect(readFileSync((await saved.path())!, "utf8")).toBe('{"ok":true}');
    // The page fills the screen on a click, never by itself.
    await expect.poll(() => latestReport(page, "unasked")).toEqual({ kind: "unasked", unasked: "TypeError" });
    await frame.contentFrame().getByRole("button", { name: "Full screen" }).click();
    await expect.poll(() => latestReport(page, "fill")).toEqual({ kind: "fill", clicked: "full" });
    const filled = () => page.evaluate(() => document.fullscreenElement?.getAttribute("data-testid") ?? null);
    expect(await filled()).toBe("plugin-page-frame");
    await frame
      .contentFrame()
      .locator("video")
      .evaluate(() => document.exitFullscreen());
    await expect.poll(filled).toBeNull();
    expect(order.slice(0, 2)).toEqual([`POST ${PAGE.url}/ticket`, `GET ${PAGE.url}`]);

    await expect.poll(() => latestReport(page, "reach")).toBeTruthy();
    const { storage, cookie, api, href } = (await latestReport(page, "reach")) as Record<string, string>;
    expect(storage).toMatch(/^blocked:/);
    expect(cookie).toMatch(/^blocked:/);
    expect(api).toMatch(/^blocked:/);
    expect(href).not.toContain("token");
    expect(frameApiCalls).toEqual([]);

    await page.getByRole("banner").getByRole("button", { name: "Back", exact: true }).click();
    await expect(page).toHaveURL("/session/sess-a");
  });

  test("a phone lists the page in the session drawer, not the header", async ({ page }) => {
    await mockApis(page, [PAGE]);
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto("/session/sess-a");
    const header = page.getByRole("banner").getByRole("button", { name: "Board", exact: true });

    await page.getByTestId("topbar-menu").click();
    const row = page.getByRole("navigation", { name: "Plugin pages" }).getByRole("button", { name: "Board" });
    await expect(row).toBeVisible();
    // After the row, so the pages have rendered.
    await expect(header).toHaveCount(0);
    expect((await row.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    await row.click();
    await expect(page).toHaveURL("/plugins/acme.kit/board");
    await expect(page.getByTestId("plugin-page-frame")).toBeVisible();

    await page.goBack();
    await expect(page).toHaveURL("/session/sess-a");
    await expect(page.getByTestId("sidebar-drawer-scrim")).toBeHidden();
  });

  test("many pages leave the Sessions and the footer reachable in a short phone drawer", async ({ page }) => {
    const pages = Array.from({ length: 8 }, (_, i) => ({ ...PAGE, id: `p${i}`, title: `Page ${i}` }));
    await mockApis(page, pages);
    await page.setViewportSize({ width: 390, height: 320 });
    await page.goto("/session/sess-a");
    await page.getByTestId("topbar-menu").click();
    const settings = page.getByRole("button", { name: "Settings", exact: true });
    const last = page.getByRole("navigation", { name: "Plugin pages" }).getByRole("button", { name: "Page 7" });
    const session = page.getByRole("link", { name: /Ethiopians/ });
    await expect(settings).toBeInViewport({ ratio: 1 });
    expect((await last.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    for (const target of [last, session]) {
      await target.scrollIntoViewIfNeeded();
      await expect(target).toBeInViewport({ ratio: 1 });
      // Not covered by the footer: a real click would land on it.
      await target.click({ trial: true });
    }
    await expect(settings).toBeInViewport({ ratio: 1 });
  });

  test("a long session list leaves a sidebar page's row in view", async ({ page }) => {
    await mockApis(page, [{ ...PAGE, placement: "sidebar" }]);
    await mockSessionsList(page, () =>
      Array.from({ length: 40 }, (_, i) => ({ id: `s${i}`, title: `Session ${i}`, project_path: "/tmp/kit" })),
    );
    await page.goto("/");
    const row = page.getByRole("navigation", { name: "Plugin pages" }).getByRole("button", { name: "Board" });
    const last = page.getByRole("link", { name: /Session 39/ });
    await expect(row).toBeInViewport({ ratio: 1 });
    await expect(last).not.toBeInViewport();
    await last.scrollIntoViewIfNeeded();
    await expect(last).toBeInViewport({ ratio: 1 });
    await expect(row).toBeInViewport({ ratio: 1 });
  });

  test("a sidebar page is a sidebar row on a wide screen and a drawer row on a phone; a header page stays in the header", async ({
    page,
  }) => {
    const SIDEBAR_PAGE = {
      ...PAGE,
      id: "stats",
      title: "Stats",
      icon: "chart-line",
      url: "/api/plugins/acme.kit/pages/stats",
      placement: "sidebar",
      split_view: true,
    };
    await mockApis(page, [{ ...PAGE, placement: "header" }, SIDEBAR_PAGE]);
    await page.route(`**${SIDEBAR_PAGE.url}/ticket`, (r) => r.fulfill({ status: 204 }));
    await page.route(`**${SIDEBAR_PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: FIXTURE }),
    );
    await page.goto("/session/sess-a");
    const banner = page.getByRole("banner");
    const sidebarRow = page.getByRole("navigation", { name: "Plugin pages" }).getByRole("button", { name: "Stats" });
    await expect(sidebarRow).toBeVisible();
    await expect(banner.getByRole("button", { name: "Board", exact: true })).toBeVisible();
    await expect(banner.getByRole("button", { name: "Stats", exact: true })).toHaveCount(0);

    // Opening keeps the sidebar. Focus stays on the row, and the header keeps the sidebar toggle.
    await sidebarRow.focus();
    await page.keyboard.press("Enter");
    await expect(page).toHaveURL("/plugins/acme.kit/stats");
    await expect(page.getByTestId("plugin-page-frame")).toBeVisible();
    await expect(page.getByRole("navigation", { name: "Sessions sidebar" })).toBeVisible();
    await expect(sidebarRow).toHaveAttribute("aria-current", "page");
    await expect(sidebarRow).toBeFocused();
    await expect(banner.getByRole("button", { name: "Back", exact: true })).toHaveCount(0);
    await expect(banner.getByRole("button", { name: "Toggle sidebar" })).toBeVisible();
    await expect(banner.getByText("Stats", { exact: true })).toBeVisible();

    // A header page beside it still takes the full width, with Back.
    await banner.getByRole("button", { name: "Board", exact: true }).click();
    await expect(page).toHaveURL("/plugins/acme.kit/board");
    await expect(page.getByRole("navigation", { name: "Sessions sidebar" })).toHaveCount(0);
    await expect(banner.getByRole("button", { name: "Back", exact: true })).toBeVisible();
    await page.goBack();
    await expect(page).toHaveURL("/plugins/acme.kit/stats");
    await expect(sidebarRow).toBeVisible();

    // The shortcut hides the sidebar without moving focus onto the toggle, so the row hands focus to its header button.
    await sidebarRow.focus();
    await page.keyboard.press("ControlOrMeta+b");
    await expect(sidebarRow).toBeHidden();
    const headerStats = banner.getByRole("button", { name: "Stats", exact: true });
    await expect(headerStats).toBeVisible();
    await expect(headerStats).toBeFocused();
    await page.keyboard.press("ControlOrMeta+b");
    await expect(sidebarRow).toBeVisible();
    await expect(sidebarRow).toBeFocused();
    await expect(headerStats).toHaveCount(0);

    // The same holds for a page that is not the open one.
    await page.goto("/session/sess-a");
    await sidebarRow.focus();
    await page.keyboard.press("ControlOrMeta+b");
    await expect(sidebarRow).toBeHidden();
    await expect(headerStats).toBeFocused();
    await page.keyboard.press("ControlOrMeta+b");
    await sidebarRow.click();
    await expect(page.getByTestId("plugin-page-frame")).toBeVisible();

    // An open sidebar becomes the phone's pushed drawer, and its scrim covers Show sessions.
    await banner.getByRole("button", { name: "Toggle sidebar" }).click();
    await expect(sidebarRow).toBeHidden();
    await page.setViewportSize({ width: 390, height: 844 });
    await expect(page.getByRole("button", { name: "Show sessions" })).toBeVisible();
    await expect(page.getByRole("banner")).toBeVisible();
    await expect(page.getByRole("button", { name: "Back", exact: true })).toHaveCount(0);
    await expect(page.getByRole("heading", { level: 1, name: "Stats" })).toBeVisible();
    await expect(page.getByTestId("plugin-page-frame")).toBeVisible();
    await page.getByTestId("topbar-menu").click();
    const drawer = page.getByRole("navigation", { name: "Plugin pages" });
    await expect(drawer.getByRole("button")).toHaveText(["Board", "Stats"]);
    await expect(drawer.getByRole("button", { name: "Stats" })).toHaveAttribute("aria-current", "page");
    await expect(banner.getByRole("button", { name: /^(Board|Stats)$/ })).toHaveCount(0);
  });

  test("a page whose setting is off is in no list, opens by its URL, and is listed again once the setting is on", async ({
    page,
  }) => {
    const desk = { ...PAGE, title: "Desk", placement: "sidebar", hidden: true };
    const other = { ...PAGE, id: "stats", title: "Stats", url: "/api/plugins/acme.kit/pages/stats" };
    let pages = [desk, other];
    await mockApis(page, []);
    await page.route("**/api/plugins/ui-state", (r) => r.fulfill({ json: { entries: [], notifications: [], pages } }));
    const anyDesk = page.getByRole("button", { name: "Desk", exact: true });
    const anyStats = page.getByRole("button", { name: "Stats", exact: true });

    await searchPalette(page, "acme.kit");
    // The listed page first, so the hidden one's absence is not an early read.
    await expect(page.getByRole("option", { name: /Stats/ })).toBeVisible();
    await expect(page.getByRole("option", { name: /Desk/ })).toHaveCount(0);
    await page.keyboard.press("Escape");
    await expect(anyStats).toBeVisible();
    await expect(anyDesk).toHaveCount(0);

    await page.goto("/plugins/acme.kit/board");
    await expect(page.frameLocator("[data-testid=plugin-page-frame]").getByText("board fixture")).toBeVisible();
    await expect(page.getByRole("banner").getByText("Desk", { exact: true })).toBeVisible();
    await expect(page.getByRole("navigation", { name: "Sessions sidebar" })).toBeVisible();
    await expect(anyDesk).toHaveCount(0);

    pages = [{ ...desk, hidden: false }, other];
    const row = page.getByRole("navigation", { name: "Plugin pages" }).getByRole("button", { name: "Desk" });
    await expect(row).toBeVisible();
    await expect(row).toHaveAttribute("aria-current", "page");

    pages = [desk, other];
    await expect(row).toHaveCount(0);
    await expect(page.getByTestId("plugin-page-frame")).toBeVisible();
    // An open sidebar becomes the phone's pushed drawer, whose scrim covers its menu button.
    await page.getByRole("banner").getByRole("button", { name: "Toggle sidebar" }).click();
    await expect(page.getByRole("navigation", { name: "Plugin pages" })).toBeHidden();
    await page.setViewportSize({ width: 390, height: 844 });
    await page.getByTestId("topbar-menu").click();
    await expect(page.getByRole("navigation", { name: "Plugin pages" }).getByRole("button")).toHaveText(["Stats"]);
  });

  test("a wide deep link shows neither Back nor the page id while ui-state is pending or has failed", async ({
    page,
  }) => {
    const SIDEBAR_PAGE = {
      ...PAGE,
      id: "stats",
      title: "Stats",
      icon: "chart-line",
      url: "/api/plugins/acme.kit/pages/stats",
      placement: "sidebar" as const,
    };
    await mockApis(page, [SIDEBAR_PAGE]);
    await page.route(`**${SIDEBAR_PAGE.url}/ticket`, (r) => r.fulfill({ status: 204 }));
    await page.route(`**${SIDEBAR_PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: FIXTURE }),
    );
    type Answer = { status: number; json?: unknown };
    const queued: Answer[] = [];
    const waiters: Array<(answer: Answer) => void> = [];
    let fallback: Answer | null = null;
    await page.route("**/api/plugins/ui-state", async (route) => {
      const answer = queued.shift() ?? fallback ?? (await new Promise<Answer>((resolve) => waiters.push(resolve)));
      if (answer.status === 200) await route.fulfill({ json: answer.json });
      else await route.fulfill({ status: answer.status, body: "" });
    });
    const answer = (next: Answer, stick = false) => {
      if (stick) fallback = next;
      const waiter = waiters.shift();
      if (waiter) waiter(next);
      else queued.push(next);
    };

    const first = page.waitForRequest("**/api/plugins/ui-state");
    await page.goto("/plugins/acme.kit/stats");
    await first;
    const banner = page.getByRole("banner");
    const neutral = async () => {
      await expect(banner.getByRole("button", { name: "Toggle sidebar" })).toBeVisible();
      await expect(banner.getByRole("button", { name: "Back", exact: true })).toHaveCount(0);
      await expect(banner.getByText("stats", { exact: true })).toHaveCount(0);
      await expect(banner.getByText("Stats", { exact: true })).toHaveCount(0);
      await expect(page.getByRole("navigation", { name: "Sessions sidebar" })).toHaveCount(0);
      await expect(page.getByText("Page not found")).toHaveCount(0);
    };
    // The first poll has not answered.
    await neutral();

    const failed = page.waitForResponse("**/api/plugins/ui-state");
    answer({ status: 500 });
    await failed;
    await neutral();

    const retry = page.waitForRequest("**/api/plugins/ui-state");
    await retry;
    answer({ status: 200, json: { entries: [], notifications: [], pages: [SIDEBAR_PAGE] } }, true);
    await expect(page.getByRole("navigation", { name: "Sessions sidebar" })).toBeVisible();
    await expect(banner.getByRole("button", { name: "Back", exact: true })).toHaveCount(0);
    await expect(banner.getByText("Stats", { exact: true })).toBeVisible();
    await expect(banner.getByText("stats", { exact: true })).toHaveCount(0);
  });

  test("the palette lists the page; an unknown page shows an empty state", async ({ page }) => {
    await mockApis(page, [PAGE]);
    await searchPalette(page, "board");
    await page.getByRole("option", { name: /Board/ }).click();
    await expect(page).toHaveURL("/plugins/acme.kit/board");
    await expect(page.getByTestId("plugin-page-frame")).toBeVisible();

    await page.goto("/plugins/acme.kit/missing");
    await expect(page.getByText("Page not found")).toBeVisible();
    // A deep link has no in-app history, so Back lands on the dashboard.
    await page.getByRole("banner").getByRole("button", { name: "Back", exact: true }).click();
    await expect(page).toHaveURL("/");
  });

  test("a long page title truncates in the header, leaving its controls on screen", async ({ page }) => {
    const title = "A plugin page title long enough to crowd every control out of the header ".repeat(2).trim();
    await mockApis(page, [{ ...PAGE, title }]);
    await page.goto("/plugins/acme.kit/board");
    const header = page.getByRole("banner");
    await expect(header.getByText(title)).toBeVisible();
    for (const control of [
      header.getByRole("button", { name: title, exact: true }),
      header.getByRole("button", { name: "More options" }),
    ]) {
      await expect(control).toBeInViewport({ ratio: 1 });
    }
  });

  test("on a phone the page heads itself with Back and its title, under no app header", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await mockApis(page, [PAGE]);
    await page.goto("/plugins/acme.kit/board");
    await expect(page.getByTestId("plugin-page-frame")).toBeVisible();
    await expect(page.getByRole("heading", { level: 1, name: "Board" })).toBeVisible();
    await expect(page.getByRole("banner")).toBeHidden();
    // A deep link has no in-app history, so Back lands on the dashboard.
    await page.getByRole("button", { name: "Back", exact: true }).click();
    await expect(page).toHaveURL("/");
  });

  test("Back on a page an installed app reopened goes to the dashboard", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await mockApis(page, [PAGE]);
    await page.addInitScript(() => {
      const orig = window.matchMedia.bind(window);
      window.matchMedia = (query) => (query === "(display-mode: standalone)" ? orig("(min-width: 0px)") : orig(query));
      // The page's sandboxed frame has no storage.
      if (window === window.top) localStorage.setItem("aoe-last-session-id", "/plugins/acme.kit/board");
    });
    await page.goto("/");
    await expect(page).toHaveURL("/plugins/acme.kit/board");
    await expect(page.getByTestId("plugin-page-frame")).toBeVisible();
    // The restore replaced the only history entry, so there is nothing to pop.
    await page.getByRole("button", { name: "Back", exact: true }).click();
    await expect(page).toHaveURL("/");
    await expect.poll(() => page.evaluate(() => localStorage.getItem("aoe-last-session-id"))).toBeNull();
  });

  test("focus on Back follows it across the breakpoint both ways, and stays put on anything else", async ({ page }) => {
    await mockApis(page, [PAGE]);
    await page.goto("/plugins/acme.kit/board");
    const frame = page.getByTestId("plugin-page-frame");
    await expect(frame).toBeVisible();
    const wideBack = page.getByRole("banner").getByRole("button", { name: "Back", exact: true });
    const phoneBack = page.getByTestId("plugin-page-header").getByRole("button", { name: "Back", exact: true });
    const resize = async (width: number) => {
      await page.setViewportSize({ width, height: 800 });
      await expect(width < 768 ? phoneBack : wideBack).toBeVisible();
      await expect(width < 768 ? wideBack : phoneBack).toHaveCount(0);
    };

    await wideBack.focus();
    for (const width of [767, 768, 375, 800]) {
      await resize(width);
      await expect(width < 768 ? phoneBack : wideBack, `at ${width}px`).toBeFocused();
    }

    await frame.focus();
    for (const width of [767, 768]) {
      await resize(width);
      await expect(frame, `at ${width}px`).toBeFocused();
    }

    // Nothing focused stays that way.
    await page.evaluate(() => (document.activeElement as HTMLElement).blur());
    for (const width of [767, 768]) {
      await resize(width);
      expect(await page.evaluate(() => document.activeElement === document.body), `at ${width}px`).toBe(true);
    }
  });

  test("the page plays data: and blob: video, and requests none from the network", async ({ page, baseURL }) => {
    await mockApis(page, [PAGE]);
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: VIDEO_FIXTURE }),
    );
    const requested: string[] = [];
    page.on("request", (r) => {
      if (/^http.*clip\.webm$/.test(r.url())) requested.push(r.url());
    });
    await page.goto("/plugins/acme.kit/board");
    await expect.poll(() => latestReport(page, "video")).toBeTruthy();
    expect(await latestReport(page, "video")).toEqual({
      kind: "video",
      data: "played 16x16",
      object: "played 16x16",
      network: ["failed", "failed"],
      refused: ["media-src https://media.example/clip.webm", `media-src ${baseURL}/plugin-clip.webm`],
    });
    expect(requested).toEqual([]);
  });

  test("the page round-trips every bridge method and follows theme changes without reloading", async ({ page }) => {
    await mockApis(page, [WRITE_PAGE]);
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: BRIDGE_FIXTURE }),
    );
    const lifecycle = await mockLifecycle(page);
    let current = theme("day", "light", "#ffffff");
    await page.route("**/api/theme/current", (r) => r.fulfill({ json: current }));
    // The worker-shaped rows, not the wider /api/sessions ones.
    const summary = { id: "sess-a", title: "Ethiopians", project_path: "/tmp/agent-of-empires", status: "Idle" };
    await page.route("**/api/plugins/acme.kit/sessions", (r) => r.fulfill({ json: { sessions: [summary] } }));
    const actionBodies: unknown[] = [];
    await page.route("**/api/plugins/*/action", (r) => {
      actionBodies.push({ url: new URL(r.request().url()).pathname, body: r.request().postDataJSON() });
      return r.fulfill({ status: 202, json: { ok: true, baseline_revision: 3 } });
    });
    const frameLoads: string[] = [];
    page.on("request", (req) => {
      if (new URL(req.url()).pathname === PAGE.url && req.method() === "GET") frameLoads.push(req.url());
    });

    await page.goto("/plugins/acme.kit/board");
    const latest = (kind: string) => latestReport(page, kind);
    await expect.poll(() => latest("results")).toBeTruthy();
    const results = (await latest("results")) as unknown as Record<string, Record<string, unknown>>;
    expect(results.ready).toEqual({ aoeBridge: 1, id: 1, result: null, tapNonce: expect.any(String) });
    expect(results.pushes).toEqual([
      {
        aoeBridge: 1,
        event: "context",
        data: {
          readOnly: false,
          cityhall: false,
          pageUpdated: false,
          pluginId: "acme.kit",
          pageId: "board",
          bridgeVersion: 1,
          link: null,
          webLinks: false,
          webImages: false,
          inputBridge: true,
          headerTabs: true,
          inlineMedia: true,
          workerRequests: true,
          speech: false,
        },
      },
      { aoeBridge: 1, event: "theme", data: { appearance: "light", cssVars: { "--color-surface-900": "#ffffff" } } },
    ]);
    expect(results.sessions.result).toEqual([summary]);
    expect(results.uiState.result).toEqual({ entries: [], notifications: [], pages: [WRITE_PAGE] });
    expect(results.action).toEqual({ aoeBridge: 1, id: 4, result: { baselineRevision: 3 } });
    expect(actionBodies).toEqual([
      {
        url: "/api/plugins/acme.kit/action",
        body: { method: "move", params: { to: "done" }, session_id: "sess-a" },
      },
    ]);
    expect(results.unknown).toMatchObject({ id: 5, error: { code: "unknown_method" } });
    expect(results.archive).toEqual({ aoeBridge: 1, id: 6, result: null });
    expect(results.trash).toEqual({ aoeBridge: 1, id: 7, result: null });
    expect(lifecycle).toEqual([
      'PATCH /api/sessions/sess-a/archive {"archived":true,"kill_pane":true}',
      'POST /api/sessions/sess-a/trash {"kill_pane":true}',
    ]);

    const frame = page.frames().find((f) => new URL(f.url()).pathname === PAGE.url)!;
    // Far over the 64 KiB a page's pushed state may hold.
    const picture = { data: "A".repeat(2 * 1024 * 1024) };
    const workerCalls: unknown[] = [];
    await page.route("**/api/plugins/*/provider-calls/*", (r) => {
      workerCalls.push({ url: new URL(r.request().url()).pathname, body: r.request().postDataJSON() });
      return r.fulfill({ json: picture });
    });
    const answer = await frame.evaluate<{ result: typeof picture }>(
      "call('request', { name: 'picture', params: { id: 7 } })",
    );
    expect(answer.result.data.length).toBe(picture.data.length);
    expect(workerCalls).toEqual([{ url: "/api/plugins/acme.kit/provider-calls/picture", body: { id: 7 } }]);

    current = theme("night", "dark", "#000000");
    await page.evaluate(() => window.dispatchEvent(new Event("aoe:theme-picker-changed")));
    await expect
      .poll(() => latest("theme"))
      .toEqual({ kind: "theme", data: { appearance: "dark", cssVars: { "--color-surface-900": "#000000" } } });
    expect(frameLoads).toHaveLength(1);

    // On a phone there is no room for the split, so openSession leaves the page.
    await page.setViewportSize({ width: 390, height: 844 });
    await expect
      .poll(() => frame.evaluate("pushes.filter((m) => m.event === 'selection').at(-1).data"))
      .toEqual({ sessionId: null, splitView: false });
    await frame.evaluate("void call('openSession', { id: 'sess-a' })");
    await expect(page).toHaveURL("/session/sess-a");
  });

  test("openSession with newTab opens the session page in a new tab, also in split view", async ({ page }) => {
    await mockApis(page, [PAGE]);
    await openPanelsByDefault(page);
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: BRIDGE_FIXTURE }),
    );
    await page.route("**/api/plugins/*/action", (r) => r.fulfill({ status: 202, json: { ok: true } }));

    await page.goto("/plugins/acme.kit/board");
    await expect.poll(() => latestReport(page, "results")).toBeTruthy();

    const frame = page.frames().find((f) => new URL(f.url()).pathname === PAGE.url)!;
    const popup = page.waitForEvent("popup");
    await frame.locator("#tab").click();
    expect(new URL((await popup).url()).pathname).toBe("/session/sess-a");
    await expect(page).toHaveURL("/plugins/acme.kit/board");
    await expect(page.getByTestId("plugin-page-split-session")).toHaveCount(0);
  });

  test("openUrl opens the parsed URL in a new tab without an opener, and a blocked tab's toast keeps the page", async ({
    page,
  }) => {
    await mockApis(page, [{ ...PAGE, capabilities: ["session.read", "browser_open"] }]);
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: BRIDGE_FIXTURE }),
    );
    await page
      .context()
      .route("http://example.org/**", (r) => r.fulfill({ contentType: "text/html", body: "<p>docs</p>" }));

    await page.goto("/plugins/acme.kit/board");
    await expect.poll(() => latestReport(page, "results")).toBeTruthy();
    const frame = page.frames().find((f) => new URL(f.url()).pathname === PAGE.url)!;

    // The fixture sends `http:example.org/docs`, which window.open would resolve against this http dashboard unparsed.
    const popup = page.waitForEvent("popup");
    await frame.locator("#url").click();
    const tab = await popup;
    expect(tab.url()).toBe("http://example.org/docs");
    expect(await tab.evaluate(() => window.opener === null)).toBe(true);
    await expect.poll(() => latestReport(page, "openUrl")).toMatchObject({ r: { result: { opened: true } } });
    await tab.close();

    // A blocked tab: the next window.open returns null, so the dashboard offers the link in a toast instead.
    await page.evaluate(() => {
      const open = window.open;
      window.open = () => {
        window.open = open;
        return null;
      };
    });
    await frame.locator("#url").click();
    await expect.poll(() => latestReport(page, "openUrl")).toMatchObject({ r: { result: { opened: false } } });
    const fallback = page.waitForEvent("popup");
    await page.getByTestId("toast-list").getByRole("button", { name: "Open link" }).click();
    expect((await fallback).url()).toBe("http://example.org/docs");
    await expect(page).toHaveURL("/plugins/acme.kit/board");
  });

  test("a featured plugin's page loads an https image without naming the dashboard, another page none", async ({
    page,
  }) => {
    await mockApis(page, [PAGE]);
    const asked: (string | undefined)[] = [];
    await page.route("https://pictures.example/**", (r) => {
      asked.push(r.request().headers().referer);
      return r.fulfill({
        contentType: "image/svg+xml",
        body: '<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"/>',
      });
    });
    const body = `<!doctype html><script>
      const load = (src) => new Promise((resolve) => {
        const i = new Image();
        i.onload = () => resolve("loaded");
        i.onerror = () => resolve("refused");
        i.src = src;
      });
      Promise.all(["https", "http"].map((s) => load(s + "://pictures.example/a.svg")))
        .then((r) => parent.postMessage({ kind: "images", r }, "*"));
    </script>`;
    for (const [csp, https] of [
      [PLUGIN_IMAGE_PAGE_CSP, "loaded"],
      [PAGE_CSP, "refused"],
    ]) {
      await page.route(`**${PAGE.url}`, (r) =>
        r.fulfill({ contentType: "text/html", headers: { "content-security-policy": csp! }, body }),
      );
      await page.goto("/plugins/acme.kit/board");
      await expect.poll(() => latestReport(page, "images")).toMatchObject({ r: [https, "refused"] });
    }
    expect(asked).toEqual([undefined]);
  });

  test("a click on the page can write to the clipboard", async ({ page, context }) => {
    // Headed Chrome grants this by itself; the frame still needs the dashboard's leave.
    await context.grantPermissions(["clipboard-write"]);
    await mockApis(page, [PAGE]);
    const body = `<!doctype html><button style="width:200px;height:40px">copy</button><script>
      document.querySelector("button").onclick = () => navigator.clipboard.writeText("card").then(() => "ok", (e) => e.name)
        .then((r) => parent.postMessage({ kind: "copied", r }, "*"));
    </script>`;
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body }),
    );
    await page.goto("/plugins/acme.kit/board");
    await page.frameLocator("[data-testid=plugin-page-frame]").getByRole("button").click();
    await expect.poll(() => latestReport(page, "copied")).toMatchObject({ r: "ok" });
  });

  test("openSession opens the session below the page, and Close gives the page its full size", async ({ page }) => {
    await mockApis(page, [PAGE]);
    await openPanelsByDefault(page);
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: BRIDGE_FIXTURE }),
    );
    await page.route("**/api/plugins/*/action", (r) => r.fulfill({ status: 202, json: { ok: true } }));

    await page.goto("/plugins/acme.kit/board");
    await expect.poll(() => latestReport(page, "results")).toBeTruthy();
    const frame = page.frames().find((f) => new URL(f.url()).pathname === PAGE.url)!;
    const selections = () => frame.evaluate("pushes.filter((m) => m.event === 'selection').map((m) => m.data)");
    const closed = { sessionId: null, splitView: true };
    const open = { sessionId: "sess-a", splitView: true };
    const pane = page.getByTestId("plugin-page-split-session");
    const pageHeight = async () => (await page.getByTestId("plugin-page-frame").boundingBox())!.height;
    await expect.poll(selections).toEqual([closed]);
    await expect(pane).toHaveCount(0);
    const fullHeight = await pageHeight();

    await frame.evaluate("window.kept = true");
    await frame.evaluate("call('openSession', { id: 'sess-a' })");
    await expect(pane.getByTestId("plugin-page-split-title")).toHaveText("Ethiopians");
    // The pane is the session's full view, docks included.
    await expect(pane.getByTestId("pane-tab-diff")).toBeVisible();
    await expect(page).toHaveURL("/plugins/acme.kit/board?session=sess-a");
    await expect.poll(selections).toEqual([closed, open]);
    expect(await pageHeight()).toBeLessThan(fullHeight);

    // Maximized, the page hides without reloading.
    await page.getByRole("button", { name: "Maximize session" }).click();
    await expect(page.getByTestId("plugin-page-frame")).toBeHidden();
    await page.getByRole("button", { name: "Restore split" }).click();
    await expect(page.getByTestId("plugin-page-frame")).toBeVisible();
    expect(await selections()).toEqual([closed, open]);

    await page.getByRole("button", { name: "Close session" }).click();
    await expect(pane).toHaveCount(0);
    await expect(page).toHaveURL("/plugins/acme.kit/board");
    await expect(page.getByTestId("plugin-page-frame")).toBeFocused();
    expect(await pageHeight()).toBe(fullHeight);
    await expect.poll(selections).toEqual([closed, open, closed]);
    expect(await frame.evaluate("window.kept")).toBe(true);

    // A reload keeps an open split.
    await frame.evaluate("call('openSession', { id: 'sess-a' })");
    await expect(page).toHaveURL("/plugins/acme.kit/board?session=sess-a");
    await page.reload();
    await expect(pane.getByTestId("plugin-page-split-title")).toHaveText("Ethiopians");
    await expect(page).toHaveURL("/plugins/acme.kit/board?session=sess-a");

    await page.getByRole("button", { name: "Open full" }).click();
    await expect(page).toHaveURL("/session/sess-a");
  });

  test("split view moves the session beside the page and back without reloading either", async ({ page }) => {
    await installTerminalSpies(page);
    await mockApis(page, [PAGE]);
    const live = await mockTerminalApis(page, { sessionFields: { id: "sess-a", title: "Ethiopians" } });
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: BRIDGE_FIXTURE }),
    );

    await page.goto("/plugins/acme.kit/board");
    await expect.poll(() => latestReport(page, "results")).toBeTruthy();
    const frame = page.frames().find((f) => new URL(f.url()).pathname === PAGE.url)!;
    await frame.evaluate("window.kept = true");
    await frame.evaluate("call('openSession', { id: 'sess-a' })");
    await live.waitForLiveReady();
    await page.locator("[data-live-terminal]").first().click();
    await page.keyboard.type("draft");
    await expect.poll(() => Buffer.concat(live.liveInput).toString()).toBe("draft");
    await live.pushLiveFrame({ content: `$ draft\n${"\n".repeat(23)}`, rows: 24, history: 0 });
    const sockets = await page.evaluate(() => (window as typeof window & { __WS_COUNT__: number }).__WS_COUNT__);

    const pageBox = async () => (await page.getByTestId("plugin-page-frame").boundingBox())!;
    const paneBox = async () => (await page.getByTestId("plugin-page-split-session").boundingBox())!;
    const divider = page.getByRole("separator", { name: "Resize split" });
    // Once two reads in a row agree, the terminal has fitted its pane.
    const settledCols = async () => {
      let last: number | undefined;
      await expect
        .poll(
          () => {
            const previous = last;
            last = lastResizeCols(live);
            return last !== undefined && last === previous;
          },
          { intervals: [300] },
        )
        .toBe(true);
      return last!;
    };
    const belowCols = await settledCols();
    const below = await paneBox();
    expect(below.y).toBeGreaterThanOrEqual((await pageBox()).y + (await pageBox()).height);

    await page.getByRole("button", { name: "Show session beside" }).click();
    await expect(divider).toHaveAttribute("aria-orientation", "vertical");
    const [left, right] = [await pageBox(), await paneBox()];
    expect(right.x).toBeGreaterThanOrEqual(left.x + left.width);
    expect(right.width).toBeGreaterThan(600);
    expect(right.height).toBe(left.height);
    expect(right.height).toBeGreaterThan(below.height * 1.5);
    await expect.poll(() => lastResizeCols(live)!).toBeLessThan(belowCols);
    const besideCols = lastResizeCols(live)!;

    // Leftwards, over the frame, which must not swallow the drag.
    const handle = (await divider.boundingBox())!;
    await page.mouse.move(handle.x + 2, handle.y + 200);
    await page.mouse.down();
    await page.mouse.move(handle.x - 200, handle.y + 200, { steps: 5 });
    await page.mouse.up();
    expect((await paneBox()).width).toBeGreaterThan(right.width + 180);
    await expect.poll(() => lastResizeCols(live)!).toBeGreaterThan(besideCols);
    const draggedCols = await settledCols();

    await page.getByRole("button", { name: "Maximize session" }).click();
    await page.getByRole("button", { name: "Restore split" }).click();

    // Too narrow for two columns: below, with the choice kept for a wider window.
    await page.getByRole("button", { name: "Show session below" }).focus();
    await page.setViewportSize({ width: 1000, height: 800 });
    await expect(divider).toHaveAttribute("aria-orientation", "horizontal");
    await expect(page.getByRole("button", { name: /^Show session/ })).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Maximize session" })).toBeFocused();
    await expect.poll(() => lastResizeCols(live)).not.toBe(draggedCols);
    await page.setViewportSize({ width: 1280, height: 800 });
    await expect(divider).toHaveAttribute("aria-orientation", "vertical");
    await expect.poll(() => lastResizeCols(live)).toBe(draggedCols);

    await page.getByRole("button", { name: "Show session below" }).click();
    await expect(divider).toHaveAttribute("aria-orientation", "horizontal");
    expect((await paneBox()).height).toBe(below.height);
    await expect.poll(() => lastResizeCols(live)).toBe(belowCols);

    expect(await frame.evaluate("window.kept")).toBe(true);
    await expect(page.locator("[data-live-content]").first()).toContainText("$ draft");
    await page.locator("[data-live-terminal]").first().click();
    await page.keyboard.type("ed");
    await expect.poll(() => Buffer.concat(live.liveInput).toString()).toBe("drafted");
    expect(await page.evaluate(() => (window as typeof window & { __WS_COUNT__: number }).__WS_COUNT__)).toBe(sockets);
  });

  test("beside a wide sidebar, the split keeps its session usable with Panels open and at its smallest", async ({
    page,
  }) => {
    await page.addInitScript(() => {
      if (window.origin === "null") return;
      localStorage.setItem("aoe-sidebar-width", "480");
      localStorage.setItem("aoe-plugin-page-split-beside:acme.kit/board", "true");
    });
    await mockApis(page, [{ ...PAGE, placement: "sidebar" }]);
    await openPanelsByDefault(page);
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: BRIDGE_FIXTURE }),
    );
    await page.goto("/plugins/acme.kit/board?session=sess-a");
    await expect(page).toHaveURL("/plugins/acme.kit/board?session=sess-a");

    // Half of 800px has no room for the panels' column, so they cover the session until closed.
    const pane = page.getByTestId("plugin-page-split-session");
    await expect(pane.getByTestId("right-dock-sheet")).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(pane.getByTestId("right-dock-sheet")).toHaveCount(0);

    await page.setViewportSize({ width: 1024, height: 800 });
    await page.getByRole("separator", { name: "Resize split" }).press("Home");
    for (const name of ["Show session below", "Close session"]) {
      await expect(pane.getByRole("button", { name })).toBeInViewport({ ratio: 1 });
    }
  });

  test("Reopen leaves the focus on the page view, and Tab goes on from there", async ({ page }) => {
    await mockApis(page, [PAGE]);
    // The first document replaces itself, which loses the page; the reopened one stays.
    let served = 0;
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({
        contentType: "text/html",
        body: served++ ? "<p>reopened</p>" : "<script>onload = () => setTimeout(() => location.reload())</script>",
      }),
    );
    await page.goto("/plugins/acme.kit/board");
    await page.getByRole("button", { name: "Reopen" }).press("Enter");
    const view = page.getByTestId("plugin-page-view");
    await expect(view).toBeFocused();
    await expect(page.frameLocator('[data-testid="plugin-page-frame"]').getByText("reopened")).toBeVisible();
    await page.keyboard.press("Tab");
    await expect(page.getByTestId("plugin-page-frame")).toBeFocused();
    await expect(view).not.toHaveAttribute("tabindex");
  });

  test("split pane offers Retry when the Trash read for the opened session fails", async ({ page }) => {
    await mockApis(page, [PAGE]);
    const trashed = sessionResponse({
      id: "sess-trashed",
      title: "story-trashed",
      project_path: "/tmp/story",
      group_path: "/tmp",
      status: "Stopped",
      trashed_at: new Date().toISOString(),
    });
    const headers = { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" };
    let trashFails = true;
    await page.route(/\/api\/sessions\?state=untrashed$/, (r) =>
      r.fulfill({ headers, json: { sessions: [], workspace_ordering: [], trashed_count: 1 } }),
    );
    await page.route(/\/api\/sessions\?state=trashed$/, (r) =>
      trashFails
        ? r.fulfill({ status: 500, body: "boom" })
        : r.fulfill({ headers, json: { sessions: [trashed], workspace_ordering: [], trashed_count: 1 } }),
    );

    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: BRIDGE_FIXTURE }),
    );
    await page.route("**/api/plugins/acme.kit/sessions", (r) =>
      r.fulfill({ json: { sessions: [{ id: "sess-trashed" }] } }),
    );

    await page.goto("/plugins/acme.kit/board");
    await expect.poll(() => latestReport(page, "results")).toBeTruthy();
    const frame = page.frames().find((f) => new URL(f.url()).pathname === PAGE.url)!;
    await frame.evaluate("call('openSession', { id: 'sess-trashed' })");
    const pane = page.getByTestId("plugin-page-split-session");
    const failed = pane.getByTestId("trash-read-failed");
    await expect(failed).toBeVisible({ timeout: 10_000 });
    await expect(pane).not.toContainText("Session not found");

    trashFails = false;
    await failed.getByRole("button", { name: "Retry" }).click();
    await expect(failed).toHaveCount(0, { timeout: 10_000 });
  });

  test("on a page without split_view, openSession opens even an unloaded session's route", async ({ page }) => {
    await mockApis(page, [{ ...PAGE, split_view: false }]);
    const headers = { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" };
    await page.route(/\/api\/sessions\?state=untrashed$/, (r) =>
      r.fulfill({ headers, json: { sessions: [], workspace_ordering: [], trashed_count: 1 } }),
    );
    // Failing the Trash read shows that the route ran its own lookup for the session.
    await page.route(/\/api\/sessions\?state=trashed$/, (r) => r.fulfill({ status: 500, body: "boom" }));
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: BRIDGE_FIXTURE }),
    );
    await page.route("**/api/plugins/*/action", (r) => r.fulfill({ status: 202, json: { ok: true } }));

    await page.goto("/plugins/acme.kit/board");
    await expect.poll(() => latestReport(page, "results")).toBeTruthy();
    const frame = page.frames().find((f) => new URL(f.url()).pathname === PAGE.url)!;
    // Not awaiting the reply: navigating away detaches the frame first.
    await frame.evaluate("void call('openSession', { id: 'sess-trashed' })");
    await expect(page).toHaveURL("/session/sess-trashed");
    await expect(page.getByTestId("trash-read-failed")).toBeVisible({ timeout: 10_000 });
  });

  test("an old split bookmark on a page without split_view never opens its session or marks it read", async ({
    page,
  }) => {
    const plain = { ...PAGE, split_view: false };
    await mockApis(page, [plain]);
    await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
      if (r.request().method() !== "GET") return r.fallback();
      const unread = { id: "sess-a", title: "Ethiopians", project_path: "/tmp/agent-of-empires", unread: true };
      return r.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: { sessions: [sessionResponse(unread)], workspace_ordering: [] },
      });
    });
    // Pages land after the list: the order in which `?session=` alone used to mark the session read.
    let releasePages!: () => void;
    const pagesReleased = new Promise<void>((resolve) => (releasePages = resolve));
    await page.route("**/api/plugins/ui-state", async (r) => {
      await pagesReleased;
      await r.fulfill({ json: { entries: [], notifications: [], pages: [plain] } });
    });
    const writes: string[] = [];
    page.on("request", (req) => {
      if (req.method() !== "GET" && new URL(req.url()).pathname.startsWith("/api/sessions/sess-a")) {
        writes.push(`${req.method()} ${new URL(req.url()).pathname}`);
      }
    });

    await page.goto("/plugins/acme.kit/board?session=sess-a");
    // The unread session counts as needing you once the list has rendered.
    await expect(page.getByTestId("topbar-attention-live-region")).toHaveText("1 needs you");
    releasePages();
    await expect(page.getByTestId("plugin-page-frame")).toBeVisible();
    await expect(page).toHaveURL("/plugins/acme.kit/board");
    await expect(page.getByTestId("plugin-page-split-session")).toHaveCount(0);
    expect(writes).toEqual([]);
    expect(await page.evaluate(() => localStorage.getItem("aoe-last-session-id"))).toBe("/plugins/acme.kit/board");
  });

  test("session.contextMenu opens the sidebar's session menu over the page", async ({ page }) => {
    await mockApis(page, [PAGE]);
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: BRIDGE_FIXTURE }),
    );
    await page.route("**/api/plugins/*/action", (r) => r.fulfill({ status: 202, json: { ok: true } }));
    await page.route("**/api/plugins/acme.kit/sessions", (r) => r.fulfill({ json: { sessions: [{ id: "sess-a" }] } }));
    const renames: unknown[] = [];
    await page.route("**/api/sessions/sess-a", (r) => {
      if (r.request().method() !== "PATCH") return r.fallback();
      renames.push(r.request().postDataJSON());
      return r.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "2" },
        json: {
          ...sessionResponse({ id: "sess-a", title: "Renamed", project_path: "/tmp/agent-of-empires" }),
          outcome: { warnings: [] },
        },
      });
    });

    await page.goto("/plugins/acme.kit/board");
    await expect.poll(() => latestReport(page, "results")).toBeTruthy();
    const frame = page.frames().find((f) => new URL(f.url()).pathname === PAGE.url)!;
    const open = (items: unknown[] = []) =>
      frame.evaluate((items) => {
        // Not returned: evaluate would await the reply, which comes only once the menu closes.
        const w = window as typeof window & { menu: unknown; call: (m: string, p: unknown) => Promise<unknown> };
        w.menu = undefined;
        void w.call("session.contextMenu", { id: "sess-a", x: 40, y: 50, items }).then((reply) => (w.menu = reply));
      }, items);
    const menuReply = () => frame.evaluate(() => (window as typeof window & { menu: unknown }).menu);
    const menu = page.getByTestId("sidebar-context-menu");

    await open([{ id: "move:done", label: "Move to Done" }]);
    await expect(menu).toBeVisible();
    const frameBox = (await page.getByTestId("plugin-page-frame").boundingBox())!;
    const menuBox = (await menu.boundingBox())!;
    expect(menuBox.x).toBeCloseTo(frameBox.x + 40, 0);
    expect(menuBox.y).toBeCloseTo(frameBox.y + 50, 0);
    await menu.getByRole("button", { name: "Move to Done" }).click();
    await expect(menu).toHaveCount(0);
    await expect.poll(menuReply).toMatchObject({ result: "move:done" });

    await open();
    await page.getByTestId("sidebar-context-menu-snooze").click();
    await expect(page.getByTestId("snooze-modal")).toBeVisible();
    await expect.poll(menuReply).toMatchObject({ result: null });
    await page.keyboard.press("Escape");

    await open();
    await page.getByTestId("sidebar-context-menu-rename").click();
    await page.getByTestId("rename-modal-input").fill("Renamed");
    await page.getByRole("button", { name: "Rename", exact: true }).click();
    await expect(page.getByTestId("rename-modal")).toHaveCount(0);
    expect(renames).toEqual([{ title: "Renamed" }]);

    // A click back on the page dismisses the menu.
    await open();
    await expect(menu).toBeVisible();
    // A raw click does not retry, so wait out the shield that swallows clicks just after opening.
    await expect(page.getByTestId("plugin-session-menu-backdrop")).toHaveAttribute("data-armed", "true");
    await page.mouse.click(frameBox.x + frameBox.width - 20, frameBox.y + frameBox.height - 20);
    await expect(menu).toHaveCount(0);
  });

  test("a page without session.write cannot archive or trash", async ({ page }) => {
    await mockApis(page, [PAGE]);
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: BRIDGE_FIXTURE }),
    );
    await page.route("**/api/plugins/*/action", (r) => r.fulfill({ status: 202, json: { ok: true } }));
    const lifecycle = await mockLifecycle(page);

    await page.goto("/plugins/acme.kit/board");
    await expect.poll(() => latestReport(page, "results")).toBeTruthy();
    const results = (await latestReport(page, "results")) as unknown as Record<string, unknown>;
    expect(results.archive).toMatchObject({ id: 6, error: { code: "capability_denied" } });
    expect(results.trash).toMatchObject({ id: 7, error: { code: "capability_denied" } });
    expect(lifecycle).toEqual([]);
  });

  test("a page another document replaces before ready never hands it the bridge", async ({ page }) => {
    await mockApis(page, [PAGE]);
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: REDIRECT_FIXTURE }),
    );
    await page.route("**/api/plugins/acme.other/pages/board", (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: OTHER_FIXTURE }),
    );
    const actions: string[] = [];
    await page.route("**/api/plugins/*/action", (r) => {
      actions.push(r.request().url());
      return r.fulfill({ status: 202, json: { ok: true } });
    });
    // The host answers an accepted ready synchronously while dispatching it, before the page's next message.
    await page.addInitScript(() => {
      const w = window as typeof window & { __bridgePosts: unknown[] };
      w.__bridgePosts = [];
      const post = MessagePort.prototype.postMessage;
      MessagePort.prototype.postMessage = function (this: MessagePort, msg: unknown, ...rest: never[]) {
        if ((msg as { aoeBridge?: number } | null)?.aoeBridge) w.__bridgePosts.push(msg);
        return post.call(this, msg, ...rest);
      };
    });

    await page.goto("/plugins/acme.kit/board");
    await page.waitForFunction(() =>
      (window as typeof window & { __frameReports: { kind?: string }[] }).__frameReports.some(
        (m) => m?.kind === "other-sent",
      ),
    );
    expect(await page.evaluate(() => (window as typeof window & { __bridgePosts: unknown[] }).__bridgePosts)).toEqual(
      [],
    );
    expect(actions).toEqual([]);
  });

  // Reports every `link` the host hands the page: the context push and later link pushes.
  const LINK_FIXTURE = `<!doctype html><p>link fixture</p><script>
const { port1, port2 } = new MessageChannel();
port1.onmessage = (e) => {
  const m = e.data;
  if (m.event !== "context" && m.event !== "link") return;
  document.querySelector("p").textContent = "card " + m.data.link;
  parent.postMessage({ kind: "link", event: m.event, link: m.data.link }, "*");
};
parent.postMessage({ aoeBridge: 1, id: 1, method: "ready", params: { nonce: location.hash.slice(1) } }, "*", [port2]);
parent.postMessage({ kind: "referrer", value: document.referrer }, "*");
</script>`;

  const linkReports = (page: Page) =>
    page.evaluate(() =>
      (
        window as typeof window & { __frameReports: { kind?: string; event?: string; link?: string | null }[] }
      ).__frameReports
        .filter((m) => m?.kind === "link")
        .map(({ event, link }) => `${event}:${link}`),
    );

  test("a deep-linked page gets the URL's link over the bridge only when it opted in and the value is safe", async ({
    page,
  }) => {
    const cases = [
      { deepLink: true, query: "ab12-CD_3.~", want: "context:ab12-CD_3.~" },
      { deepLink: true, query: "a%20b", want: "context:null" },
      { deepLink: false, query: "ab12", want: "context:null" },
    ];
    for (const { deepLink, query, want } of cases) {
      await mockApis(page, [{ ...PAGE, deep_link: deepLink }]);
      await page.route(`**${PAGE.url}`, (r) =>
        r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: LINK_FIXTURE }),
      );
      await page.goto(`/plugins/acme.kit/board?link=${query}`);
      await expect(page.getByTestId("plugin-page-frame")).toHaveAttribute(
        "src",
        new RegExp(`^${PAGE.url}#[0-9a-f]{32}$`),
      );
      await expect.poll(() => linkReports(page)).toEqual([want]);
      // The dashboard URL holds `?link=`; the page must not read it from the referrer.
      const referrers = await page.evaluate(() =>
        (window as typeof window & { __frameReports: { kind?: string; value?: string }[] }).__frameReports
          .filter((m) => m?.kind === "referrer")
          .map((m) => m.value),
      );
      expect(referrers).toEqual([""]);
      await page.evaluate(() => ((window as typeof window & { __frameReports: unknown[] }).__frameReports.length = 0));
    }
  });

  test("tapping a second notification for the link a window was loaded with opens it again", async ({
    page,
    context,
  }) => {
    await mockApis(page, [{ ...PAGE, deep_link: true }]);
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: LINK_FIXTURE }),
    );
    await page.goto("/");
    await page.evaluate(() => navigator.serviceWorker.ready);
    const worker = context.serviceWorkers()[0]!;
    const pushAndTap = (seq: number) =>
      worker.evaluate(async (seq) => {
        const sw = self as unknown as ServiceWorkerGlobalScope;
        const done: Promise<unknown>[] = [];
        const fire = (type: string, fields: object) =>
          sw.dispatchEvent(
            Object.assign(new Event(type), { waitUntil: (p: Promise<unknown>) => done.push(p) }, fields),
          );
        // Headless Chromium shows no notifications.
        let data: unknown;
        sw.registration.showNotification = async (_title, options) => void (data = options?.data);
        const url = `${sw.location.origin}/plugins/acme.kit/board?link=ab12`;
        fire("push", { data: { json: () => ({ title: "Approve?", url, tag: "ab12", seq, toast: false }) } });
        await Promise.all(done);
        fire("notificationclick", { notification: { data, close() {} } });
        // Only a real tap may focus a window, so that part rejects.
        await Promise.allSettled(done);
      }, seq);

    await pushAndTap(1);
    await expect.poll(() => linkReports(page)).toEqual(["context:ab12"]);
    // The plugin page moves on by itself, which the dashboard's URL does not show.
    await page.evaluate(() => ((window as typeof window & { __frameReports: unknown[] }).__frameReports.length = 0));
    await pushAndTap(2);
    await expect.poll(() => linkReports(page)).toEqual(["context:ab12"]);
  });

  test("a search result and a tapped notification each open their card once in the page that is open", async ({
    page,
  }) => {
    await mockApis(page, [{ ...PAGE, deep_link: true, search: true }]);
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: LINK_FIXTURE }),
    );
    await page.route(`**${PAGE.url}/search?*`, (r) =>
      r.fulfill({ json: { results: [{ title: "Card one", link: "one" }], total: 1 } }),
    );
    const found = page.getByRole("option", { name: /Card one/ });
    const search = async () => {
      await page.keyboard.press("ControlOrMeta+k");
      await page.getByPlaceholder("Search actions, sessions, settings…").fill("card");
    };
    // The app hands over the plain address, the same one for each notification about a card.
    const tap = (link: string) => {
      const detail = `/plugins/acme.kit/board?link=${link}`;
      window.dispatchEvent(
        new CustomEvent("aoe-app-open", { cancelable: true, detail: window.location.origin + detail }),
      );
    };

    await page.goto("/plugins/acme.kit/board");
    const seen = ["context:null"];
    const entries = () => page.evaluate(() => window.history.length);
    const before = await entries();
    await expect.poll(() => linkReports(page)).toEqual(seen);
    const shown = page.frameLocator('[data-testid="plugin-page-frame"]').locator("p");
    for (const open of ["search", "tap", "tap", "search"]) {
      // The page moved on inside, which the address does not show.
      await shown.evaluate((card) => (card.textContent = "another card"));
      if (open === "tap") await page.evaluate(`(${tap})("one")`);
      else {
        await search();
        await found.click();
      }
      seen.push("link:one");
      await expect(shown).toHaveText("card one");
      await expect.poll(() => linkReports(page)).toEqual(seen);
    }
    expect(await entries(), "the same address again adds nothing for Back").toBe(before + 1);
    await page.evaluate(`(${tap})("two")`);
    await expect.poll(() => linkReports(page)).toEqual([...seen, "link:two"]);

    // Right after one another: the later one opens, and the search does not stay over it.
    await search();
    await found.evaluate((option, tap) => {
      (option as HTMLElement).click();
      window.eval(`(${tap})("three")`);
    }, tap.toString());
    await expect.poll(() => linkReports(page)).toEqual([...seen, "link:two", "link:three"]);
    await expect(page).toHaveURL(/link=three/);
    await expect(page.getByRole("dialog")).toHaveCount(0);
  });

  test("a danger notification with a link goes to the error bar and opens the page on that item", async ({ page }) => {
    const seed = { seq: 1, plugin_id: "acme.kit", tone: "info", title: "seed" };
    const alert = {
      seq: 2,
      plugin_id: "acme.kit",
      tone: "danger",
      title: "Approve?",
      link: "/plugins/acme.kit/board?link=ab12",
    };
    let polls = 0;
    await mockApis(page, [{ ...PAGE, deep_link: true }]);
    await page.route("**/api/plugins/ui-state", (r) =>
      r.fulfill({
        json: {
          entries: [],
          notifications: polls++ === 0 ? [seed] : [seed, alert],
          pages: [{ ...PAGE, deep_link: true }],
        },
      }),
    );
    await page.route(`**${PAGE.url}`, (r) =>
      r.fulfill({ contentType: "text/html", headers: { "content-security-policy": PAGE_CSP }, body: LINK_FIXTURE }),
    );

    await page.goto("/session/sess-a");
    const line = page.getByTestId("error-line").filter({ hasText: "Approve?" });
    await line.getByRole("button", { name: "Open" }).click({ timeout: 10_000 });
    await expect(page).toHaveURL("/plugins/acme.kit/board?link=ab12");
    await expect.poll(() => linkReports(page)).toEqual(["context:ab12"]);
  });
});
