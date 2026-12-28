// Lazy plugin panes: the worker pushes only a stub, and the dashboard fetches the content when the pane is opened.

import { test, expect } from "./helpers/mockedTest";
import type { Page } from "@playwright/test";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { openPanelsByDefault } from "./helpers/apiMocks";
import { clickSidebarSession } from "./helpers/sidebar";

const SESSION = "pinch-test";
const PANE_TOGGLE = '[data-testid="pane-toggle-plugin:acme.lazy:lazy_pane"]';
const PANE_ROUTE = /\/api\/plugins\/acme\.lazy\/panes\/lazy_pane\?/;

const UI_STATE = {
  entries: [
    {
      plugin_id: "acme.lazy",
      slot: "pane",
      id: "lazy_pane",
      session_id: SESSION,
      lazy: true,
      payload: { title: "Lazy", default_location: "right" },
    },
  ],
  notifications: [],
};

async function mockLazyStub(page: Page) {
  await mockTerminalApis(page);
  await openPanelsByDefault(page);
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.route("**/api/plugins/ui-state", (route) => route.fulfill({ json: UI_STATE }));
}

test.describe("Lazy plugin panes", () => {
  test("opening a lazy pane fetches its content for the session and renders it", async ({ page }) => {
    await mockLazyStub(page);
    const fetched: string[] = [];
    await page.route(PANE_ROUTE, (route) => {
      fetched.push(new URL(route.request().url()).searchParams.get("session_id") ?? "");
      return route.fulfill({ json: { blocks: [{ kind: "heading", text: "Rendered on demand" }] } });
    });

    await page.goto(`/session/${SESSION}`);
    await page.getByTestId("pane-menu-toggle").click();
    await expect(page.locator(PANE_TOGGLE)).toBeVisible();
    expect(fetched).toEqual([]);

    await page.locator(PANE_TOGGLE).click();
    await expect(page.getByText("Rendered on demand")).toBeVisible();
    expect(fetched).toEqual([SESSION]);
  });

  /** Opens a pane with a Merge button, focused from the keyboard. `reload` acts as a restarted Daemon and holds the
   *  new content until `answer`. */
  async function openWithFocusOnMerge(page: Page) {
    await mockLazyStub(page);
    let revision = 5;
    await page.route("**/api/plugins/ui-state", async (route) => {
      await route.fulfill({ json: { ...UI_STATE, revisions: { "acme.lazy": { [SESSION]: revision } } } });
    });
    const merge = { kind: "action", label: "Merge", method: "lazy.merge" };
    let content = Promise.resolve();
    await page.route(PANE_ROUTE, async (route) => {
      await content;
      await route.fulfill({ json: { blocks: [merge] } });
    });
    await page.goto(`/session/${SESSION}`);
    await page.getByTestId("pane-menu-toggle").click();
    await page.locator(PANE_TOGGLE).click();
    const button = page.getByRole("button", { name: "Merge" });
    await expect(button).toBeVisible();
    await button.focus();

    const held = Promise.withResolvers<void>();
    const reload = async () => {
      content = held.promise;
      revision = 1;
      await expect(button).toHaveCount(0);
    };
    return { button, reload, answer: held.resolve };
  }

  test("focus stays in the pane, off its buttons, when a reload removes the focused one", async ({ page }) => {
    const { button, reload, answer } = await openWithFocusOnMerge(page);
    const pane = page.getByTestId("plugin-pane-body").locator(":focus");
    await reload();
    await expect(pane).toHaveCount(1);
    answer();
    await expect(button).toBeVisible();
    await expect(button).not.toBeFocused();
    await expect(pane).toHaveCount(1);
    await page.keyboard.press("Tab");
    await expect(button).toBeFocused();
  });

  test("focus moved out of the pane during a reload stays where it went", async ({ page }) => {
    const { button, reload, answer } = await openWithFocusOnMerge(page);
    await reload();
    await page.keyboard.press("Shift+Tab");
    const outside = page.locator(":focus");
    await expect(outside).toHaveCount(1);
    expect(await outside.evaluate((el) => !!el.closest('[data-testid="plugin-pane-body"]'))).toBe(false);
    // As when a toast closes: its button goes and focus falls to the page.
    await outside.evaluate((el: HTMLElement) => el.blur());
    answer();
    await expect(button).toBeVisible();
    expect(await page.evaluate(() => document.activeElement === document.body)).toBe(true);
  });

  test("Tab reaches a long pane without controls, and Page Down scrolls it", async ({ page }) => {
    await mockLazyStub(page);
    const blocks = [{ kind: "note", text: "Example text. ".repeat(2000) }];
    const pane = { ...UI_STATE.entries[0], lazy: false, payload: { title: "Long", default_location: "right", blocks } };
    await page.route("**/api/plugins/ui-state", (route) =>
      route.fulfill({ json: { entries: [pane], notifications: [] } }),
    );
    await page.goto(`/session/${SESSION}`);
    await page.getByTestId("pane-menu-toggle").click();
    await page.locator(PANE_TOGGLE).click();
    const body = page.getByTestId("plugin-pane-body");
    await expect(body.getByText("Example text.")).toBeVisible();

    await page.getByRole("button", { name: "Maximize panel" }).focus();
    await page.keyboard.press("Tab");
    await page.keyboard.press("PageDown");
    await expect.poll(() => body.locator(":focus").evaluate((el) => el.scrollTop)).toBeGreaterThan(0);
  });
});

test.describe("Plugin pane buttons", () => {
  const OTHER = "other-test";
  const merge = (id: number) => ({ kind: "action", label: `Merge ${id}`, method: "demo.merge", params: { id } });

  async function togglePane(page: Page) {
    await page.getByTestId("pane-menu-toggle").click();
    await page.locator('[data-testid="pane-toggle-plugin:acme.demo:demo_pane"]').click();
  }

  /** Stands for a session: a pane on the Home page has none. */
  const HOME = "";

  /** Opens an eager pane in a session. `blocks` is what each session's pane shows from the next poll on. */
  async function openPane(page: Page, session: string, blocks: Record<string, object[]>) {
    await mockTerminalApis(page, { extraSessions: [{ id: OTHER, title: "Other" }] });
    await openPanelsByDefault(page);
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.route("**/api/plugins/ui-state", (route) => {
      const entries = Object.entries(blocks).map(([session_id, list]) => ({
        plugin_id: "acme.demo",
        slot: session_id === HOME ? "home-pane" : "pane",
        id: "demo_pane",
        session_id: session_id || undefined,
        payload: { title: "Demo", default_location: "right", blocks: list },
      }));
      return route.fulfill({ json: { entries, notifications: [] } });
    });
    const actions: unknown[] = [];
    await page.route("**/api/plugins/acme.demo/action", (route) => {
      const { params, session_id } = route.request().postDataJSON();
      actions.push([session_id ?? HOME, params.id]);
      return route.fulfill({ status: 202, json: { ok: true } });
    });
    await page.goto(session === HOME ? "/" : `/session/${session}`);
    if (session !== HOME) await togglePane(page);
    return { actions, pane: page.getByTestId("plugin-pane-body").locator('[tabindex="-1"]') };
  }

  test("Enter does not act on the next item when a refresh removes the focused one", async ({ page }) => {
    const blocks = { [SESSION]: [merge(12), merge(13)] };
    const { actions, pane } = await openPane(page, SESSION, blocks);
    await page.getByRole("button", { name: "Merge 12" }).focus();

    blocks[SESSION] = [merge(13)];
    await expect(page.getByRole("button", { name: "Merge 12" })).toHaveCount(0);
    await expect(pane).toBeFocused();
    await page.keyboard.press("Enter");
    await page.keyboard.press("Tab");
    await expect(page.getByRole("button", { name: "Merge 13" })).toBeFocused();
    await page.keyboard.press("Enter");
    await expect.poll(() => actions).toEqual([[SESSION, 13]]);
  });

  const long = { kind: "note", text: "Example text. ".repeat(2000) };
  const section = (...children: object[]) => ({ kind: "section", title: "Moved here", scroll: true, children });

  test("the focus follows an action that a refresh moves to another section", async ({ page }) => {
    const blocks: Record<string, object[]> = { [SESSION]: [merge(12), merge(13)] };
    const { actions } = await openPane(page, SESSION, blocks);
    const button = page.getByRole("button", { name: "Merge 12" });
    await button.focus();

    blocks[SESSION] = [merge(13), section(merge(12))];
    await expect(page.getByText("Moved here")).toBeVisible();
    await expect(button).toBeFocused();
    await expect(button).toBeInViewport();
    await page.keyboard.press("Enter");
    await expect.poll(() => actions).toEqual([[SESSION, 12]]);
  });

  const short = { kind: "note", text: "Example text. ".repeat(60) };
  for (const [where, session, height, moved] of [
    ["in the pane", SESSION, 720, [long, section(merge(12))]],
    // Tall enough for the button to end below the section, but within the pane.
    ["in a scrolled section", SESSION, 1600, [section(short, merge(12))]],
    ["on the Home page", HOME, 720, [long, section(merge(12))]],
  ] as const) {
    test(`the pane takes the focus when a refresh moves the action out of view ${where}`, async ({ page }) => {
      const blocks: Record<string, object[]> = { [session]: [merge(12)] };
      const { actions, pane } = await openPane(page, session, blocks);
      await page.setViewportSize({ width: 1280, height });
      const button = page.getByRole("button", { name: "Merge 12" });
      await button.focus();

      blocks[session] = [...moved];
      await expect(page.getByText("Moved here")).toBeAttached();
      await expect(pane).toBeFocused();
      const scrolled = await pane.evaluate((el) => {
        let sum = 0;
        for (let box: Element | null = el; box; box = box.parentElement) sum += box.scrollTop;
        return sum;
      });
      expect(scrolled).toBe(0);
      await page.keyboard.press("Enter");
      await button.focus();
      await page.keyboard.press("Enter");
      await expect.poll(() => actions).toEqual([[session, 12]]);
    });
  }

  test("Enter does not act in the other session when the session changes under the focus", async ({ page }) => {
    const { actions, pane } = await openPane(page, OTHER, { [SESSION]: [merge(12)], [OTHER]: [merge(12)] });
    const button = page.getByRole("button", { name: "Merge 12" });
    await clickSidebarSession(page, "pinch-test");
    await expect(page).toHaveURL(new RegExp(`/session/${SESSION}`));
    await togglePane(page);
    await button.focus();
    await page.goBack();
    await expect(page).toHaveURL(new RegExp(`/session/${OTHER}`));
    await expect(pane).toBeFocused();
    await page.keyboard.press("Enter");
    await page.keyboard.press("Tab");
    await expect(button).toBeFocused();
    await page.keyboard.press("Enter");
    await expect.poll(() => actions).toEqual([[OTHER, 12]]);
  });
});
