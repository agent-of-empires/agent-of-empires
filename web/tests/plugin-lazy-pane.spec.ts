// Lazy plugin panes: the worker pushes only a stub, and the dashboard fetches the content when the pane is opened.

import { test, expect } from "./helpers/mockedTest";
import type { Page } from "@playwright/test";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { openPanelsByDefault } from "./helpers/apiMocks";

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
