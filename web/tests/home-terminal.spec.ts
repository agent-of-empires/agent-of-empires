// The home terminal opens from pages without a Session: a panel on desktop, a full page on a phone. How its tabs share
// the store with the Sessions' docks: paneLayout.test.ts; who may open it: src/server/api/home_terminal.rs, auth.rs.

import type { Page, WebSocketRoute } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import { mockTerminalApis } from "./helpers/terminal-mocks";

async function boot(
  page: Page,
  path: string,
  running: number[] = [],
  terminals: Parameters<typeof mockTerminalApis>[1] = {},
) {
  // Its empty session list gives way to the other mock's.
  await mockSettingsApis(page);
  await mockTerminalApis(page, terminals);
  const calls: string[] = [];
  // The panes the live sockets asked for, in order. A mocked pane is its index and how often that was started.
  const shown: string[] = [];
  const starts = new Map<string, number>();
  const sockets = new Map<string, WebSocketRoute>();
  const list = { fails: false };
  // Requests of a method wait for its entry here.
  const held: Record<string, Promise<void>> = {};
  await page.route(/\/api\/home-terminal(\?.*)?$/, async (r) => {
    const method = r.request().method();
    const { search } = new URL(r.request().url());
    calls.push(method + search + (method === "DELETE" ? r.request().postData() : ""));
    await held[method];
    if (method === "GET") return list.fails ? r.fulfill({ status: 500 }) : r.fulfill({ json: { running } });
    if (method === "DELETE") return r.fulfill({ status: 204, body: "" });
    starts.set(search, (starts.get(search) ?? 0) + 1);
    return r.fulfill({ json: { input_pane: `${search}#${starts.get(search)}` } });
  });
  const inputs: string[] = [];
  await page.routeWebSocket(/\/api\/home-terminal\/live-ws/, (ws) => {
    const query = new URL(ws.url()).searchParams;
    const search = `?index=${query.get("index")}`;
    sockets.set(search, ws);
    shown.push(query.get("pane")!);
    ws.onMessage((m) => {
      if (Buffer.isBuffer(m)) inputs.push(search + m.toString());
      else ws.send(JSON.stringify({ type: "size_owner", is_owner: true }));
    });
  });
  await page.goto(path);
  return { calls, inputs, sockets, shown, list, held, running };
}

test("Ctrl+` and the top bar open This computer on a page without a Session, and + starts a free shell", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  // Shell 1 was left running by another browser.
  const { calls, inputs } = await boot(page, "/settings", [1]);
  const toggle = page.getByTestId("pane-toggle-terminal");
  await expect(toggle).toHaveAttribute("aria-pressed", "false");
  await page.keyboard.press("ControlOrMeta+Backquote");
  const first = page.getByTestId("pane-tab-terminal:home:0");
  await expect(first).toHaveText("This computer");
  await expect(toggle).toHaveAttribute("aria-pressed", "true");
  await expect(page).toHaveURL(/\/settings/);

  const input = page.locator("[data-page-terminal-panel] textarea");
  await expect(input).toBeFocused();
  await expect(async () => {
    await page.keyboard.type("l");
    expect(inputs).toContain("?index=0l");
  }).toPass();
  await page.keyboard.press("ControlOrMeta+Backquote");
  await expect(first).toHaveCount(0);
  await expect(toggle).toBeFocused();
  await page.keyboard.press("ControlOrMeta+Backquote");
  await expect(input).toBeFocused();

  await page.getByRole("button", { name: "New terminal for This computer" }).click();
  await expect(page.getByTestId("pane-tab-terminal:home:2")).toHaveText("This computer · 3");
  await page.getByRole("button", { name: "Close this computer · 3" }).press("Enter");
  await expect(page.getByTestId("pane-tab-terminal:home:2")).toHaveCount(0);
  await expect(first).toBeFocused();
  expect(calls).toContain('DELETE?index=2{"input_pane":"?index=2#1"}');

  await toggle.click();
  await expect(first).toHaveCount(0);
  await toggle.click();
  await expect(first).toBeVisible();
  // Shell 0 only hides: the TUI shows it too.
  await page.getByRole("button", { name: "Close this computer", exact: true }).press("Enter");
  await expect(first).toHaveCount(0);
  await expect(toggle).toBeFocused();
  expect(calls.filter((c) => c.startsWith("DELETE?index=0"))).toEqual([]);
});

test("a tab whose shell ended shows and ends no newer one, and the switcher asks which shells run", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const { calls, sockets, shown, running } = await boot(page, "/settings");
  await page.getByTestId("pane-toggle-terminal").click();
  await page.getByRole("button", { name: "New terminal for This computer" }).click();
  await expect.poll(() => sockets.has("?index=1")).toBe(true);
  await sockets.get("?index=1")!.close({ code: 4001, reason: "pty_dead" });
  await expect(page.getByText("Shell ended")).toBeVisible();

  // Another browser takes the free number meanwhile. The redial asks for the shell this tab had.
  running.push(1, 4);
  sockets.delete("?index=1");
  await page.evaluate(() => window.dispatchEvent(new Event("online")));
  await expect.poll(() => sockets.has("?index=1")).toBe(true);
  expect(shown.slice(-2)).toEqual(['"?index=1#1"', '"?index=1#1"']);
  await page.getByRole("button", { name: "Close this computer · 2" }).click();
  await expect(page.getByTestId("pane-tab-terminal:home:1")).toHaveCount(0);
  await page.getByTestId("terminal-switcher-toggle").click();
  await expect(page.getByTestId("terminal-switcher-item-home-4-host")).toBeVisible();
  expect(calls.filter((c) => c.startsWith("DELETE"))).toEqual(['DELETE?index=1{"input_pane":"?index=1#1"}']);
});

test("two quick clicks on + start two shells, and none starts while the running ones are unknown", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const { calls, list, held } = await boot(page, "/settings");
  await page.getByTestId("pane-toggle-terminal").click();
  const tabs = page.locator('[data-testid^="pane-tab-terminal:home:"]');
  await expect(tabs).toHaveCount(1);
  // The first shell's start asks for the list once more, which must not count as a click's.
  const started = () => calls.indexOf("POST?index=0");
  await expect.poll(() => started() >= 0 && calls.includes("GET", started())).toBe(true);
  const lists = () => calls.filter((c) => c === "GET").length;
  const before = lists();
  const answer = Promise.withResolvers<void>();
  held.GET = answer.promise;
  await page.getByRole("button", { name: "New terminal for This computer" }).dblclick();
  // Both clicks choose from the same answer.
  await expect.poll(lists).toBe(before + 2);
  answer.resolve();
  await expect(tabs).toHaveCount(3);
  // A tab starts its shell once it is shown.
  for (const index of [1, 2]) {
    await page.getByTestId(`pane-tab-terminal:home:${index}`).click();
    await expect.poll(() => calls).toContain(`POST?index=${index}`);
  }
  list.fails = true;
  await page.getByRole("button", { name: "New terminal for This computer" }).click();
  await expect(page.getByRole("button", { name: /Could not open a new terminal/ })).toBeVisible();
  await expect(tabs).toHaveCount(3);
});

test("focus put back into a closing shell moves to the tab that takes its place", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const { calls, held } = await boot(page, "/settings");
  await page.getByTestId("pane-toggle-terminal").click();
  const tab = (index: number) => page.getByTestId(`pane-tab-terminal:home:${index}`);
  for (const index of [1, 2, 3]) {
    await page.getByRole("button", { name: "New terminal for This computer" }).click();
    await expect(tab(index)).toBeVisible();
  }
  await tab(1).click();
  const answer = Promise.withResolvers<void>();
  held.DELETE = answer.promise;
  await page.getByRole("button", { name: "Close this computer · 2" }).click();
  await expect.poll(() => calls.some((c) => c.startsWith("DELETE"))).toBe(true);
  await page.locator("[data-page-terminal-panel] textarea").focus();
  answer.resolve();
  await expect(tab(1)).toHaveCount(0);
  await expect(tab(2)).toBeFocused();
});

test("a shell that is still starting leaves the focus where the user moved it", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const { held, sockets } = await boot(page, "/settings");
  const answer = Promise.withResolvers<void>();
  held.POST = answer.promise;
  await page.getByTestId("pane-toggle-terminal").click();
  await expect(page.getByText("Starting terminal...")).toBeVisible();
  const search = page.getByPlaceholder("Search settings...");
  await search.click();
  answer.resolve();
  // The socket opens after the terminal had its chance to take the focus.
  await expect.poll(() => sockets.size).toBe(1);
  await expect(page.locator("[data-page-terminal-panel] textarea")).toBeAttached();
  await expect(search).toBeFocused();
});

test("picking the other mode of the shell on screen leaves it ready to type", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const auxiliary = ["host", "container"].map((kind) => ({ target: { kind, index: 0 }, state: "alive" }));
  await boot(page, "/settings", [], { sessionFields: { is_sandboxed: true, auxiliary } });
  await page.getByTestId("pane-toggle-terminal").click();
  for (const mode of ["host", "container"]) {
    await page.getByTestId("terminal-switcher-toggle").click();
    await page.getByTestId(`terminal-switcher-item-pinch-test-0-${mode}`).click();
    await expect(page.getByTestId(`shell-mode-${mode}`)).toHaveAttribute("aria-pressed", "true");
    await expect(page.locator("[data-page-terminal-panel] textarea")).toBeFocused();
  }
});

test.describe("phone", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });

  test("the header's menu opens it full screen, ready to type", async ({ page }) => {
    const { calls } = await boot(page, "/");
    await page.getByRole("banner").getByRole("button", { name: "More options" }).click();
    await page.getByRole("menuitem", { name: "Terminal" }).click();
    await expect(page).toHaveURL(/\/terminal/);
    await expect(page.getByRole("heading", { name: "This computer" })).toBeVisible();
    await expect(page.getByRole("button", { name: /Type in terminal/ })).toBeVisible();
    expect(calls).toContain("POST?index=0");
    const back = page.getByRole("button", { name: "Back" });
    await back.focus();
    await page.setViewportSize({ width: 1280, height: 800 });
    await expect(page.getByRole("banner").getByRole("button", { name: "Back" })).toBeFocused();
    await back.click();
    await expect(page).not.toHaveURL(/\/terminal/);
  });
});
