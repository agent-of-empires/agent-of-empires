// A phone swipe and keys on a plugin page body reach the dashboard through the page bridge.

import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test, expect } from "./helpers/mockedTest";
import { mockSessionShellApis, mockStaticApis } from "./helpers/apiMocks";
import { PLUGIN_PAGE_CSP } from "./helpers/pluginPageCsp";
import { mockSessionsList } from "./helpers/sessions";
import { iPhone13 } from "./helpers/viewports";
import type { Page } from "@playwright/test";

declare global {
  interface Window {
    __hints: Hint[];
    __replies: unknown[];
  }
}

const bridge = readFileSync(
  resolve(dirname(fileURLToPath(import.meta.url)), "../public/plugin-page-bridge.js"),
  "utf8",
);

test.use(iPhone13);

const PAGE = {
  plugin_id: "acme.kit",
  id: "gestures",
  title: "Gestures",
  icon: "kanban",
  url: "/api/plugins/acme.kit/pages/gestures",
  capabilities: ["session.read"],
  split_view: false,
  placement: "sidebar",
};

// The daemon inlines this tag. A sandboxed frame cannot fetch the dashboard host.
const HTML = `<!doctype html><html><head><script>${bridge}</script></head><body>
<input id="field" />
<button id="last" type="button">Last</button>
<script>
const channel = new MessageChannel();
window.__hints = [];
window.__replies = [];
const post = channel.port1.postMessage.bind(channel.port1);
channel.port1.postMessage = (message) => {
  window.__hints.push(message);
  post(message);
};
channel.port1.onmessage = (event) => {
  window.__ready = true;
  if (!event.data.event) window.__replies.push(event.data.id);
};
parent.postMessage({ aoeBridge: 1, id: 1, method: "ready", params: { nonce: location.hash.slice(1) } }, "*", [channel.port2]);
</script></body></html>`;

async function install(page: Page) {
  await mockStaticApis(page);
  await mockSessionShellApis(page);
  await mockSessionsList(page, () => [{ id: "sess-a", title: "Ethiopians", project_path: "/tmp/agent-of-empires" }]);
  await page.route("**/api/plugins/ui-state", (route) =>
    route.fulfill({ json: { entries: [], notifications: [], pages: [PAGE] } }),
  );
  await page.route(`**${PAGE.url}/ticket`, (route) => route.fulfill({ status: 204 }));
  await page.route(`**${PAGE.url}`, (route) =>
    route.fulfill({
      contentType: "text/html",
      headers: { "content-security-policy": PLUGIN_PAGE_CSP },
      body: HTML,
    }),
  );
}

async function open(page: Page) {
  await install(page);
  await page.goto(`/plugins/${PAGE.plugin_id}/${PAGE.id}`);
  const frame = page.frameLocator("[data-testid=plugin-page-frame]");
  await expect.poll(() => frame.locator("body").evaluate(() => (window as { __ready?: boolean }).__ready)).toBe(true);
  return frame;
}

type Hint = { method: string; params: Record<string, unknown> };

async function hints(page: Page) {
  return page
    .frameLocator("[data-testid=plugin-page-frame]")
    .locator("body")
    .evaluate(() => window.__hints);
}

async function keys(page: Page) {
  return (await hints(page)).filter((hint) => hint.method === "input.key").map((hint) => hint.params.key);
}

async function swipe(page: Page, selector: string) {
  await page
    .frameLocator("[data-testid=plugin-page-frame]")
    .locator(selector)
    .evaluate((el) => {
      const fire = (type: string, x: number) => {
        const touch = new Touch({ identifier: 1, target: el, clientX: x, clientY: 80 });
        const end = type === "touchend";
        el.dispatchEvent(
          new TouchEvent(type, {
            bubbles: true,
            cancelable: true,
            touches: end ? [] : [touch],
            changedTouches: [touch],
          }),
        );
      };
      fire("touchstart", 80);
      fire("touchmove", 170);
      fire("touchmove", 280);
      fire("touchend", 280);
    });
}

test("a right swipe on a sidebar page body opens the session drawer", async ({ page }) => {
  await open(page);
  const scrim = page.getByTestId("sidebar-drawer-scrim");
  await expect(scrim).toBeHidden();
  await swipe(page, "body");
  await expect(scrim).toBeVisible();
  // Only `ready` is answered: a hint's reply could settle a page request with the same id.
  const replies = await page
    .frameLocator("[data-testid=plugin-page-frame]")
    .locator("body")
    .evaluate(() => window.__replies);
  expect(replies).toEqual([1]);
});

test("a real n stays with a document or window handler and opens New session otherwise", async ({ page }) => {
  const heading = page.getByRole("heading", { name: "New session" });

  await open(page);
  await page.frameLocator("[data-testid=plugin-page-frame]").locator("#last").focus();
  await page.keyboard.press("n");
  await expect(heading).toBeVisible();

  for (const which of ["document", "window"] as const) {
    await open(page);
    const frame = page.frameLocator("[data-testid=plugin-page-frame]");
    await frame.locator("#last").evaluate((el, target) => {
      const node = target === "document" ? document : window;
      node.addEventListener("keydown", (event) => {
        if (event.key === "n") {
          event.preventDefault();
          (window as { __handled?: boolean }).__handled = true;
        }
      });
      (el as HTMLButtonElement).focus();
    }, which);
    await page.keyboard.press("n");
    await expect
      .poll(() => frame.locator("body").evaluate(() => (window as { __handled?: boolean }).__handled))
      .toBe(true);
    // A forwarded n opens the dialog. Wait that long, then require it to still be absent.
    const opened = await heading
      .waitFor({ state: "visible", timeout: 1000 })
      .then(() => true)
      .catch((error: unknown) => {
        if (error instanceof Error && error.name === "TimeoutError") return false;
        throw error;
      });
    expect(opened, which).toBe(false);
  }
});

test("a host chord in the frame opens the palette, including from a text field", async ({ page }) => {
  await open(page);
  const frame = page.frameLocator("[data-testid=plugin-page-frame]");
  await frame.locator("#field").evaluate((el) => {
    el.focus();
    el.dispatchEvent(new KeyboardEvent("keydown", { key: "n", code: "KeyN", bubbles: true, cancelable: true }));
  });
  await frame.locator("#field").evaluate((el) => {
    const mac = /Mac|iPhone|iPad|iPod/.test(navigator.platform);
    el.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "k",
        code: "KeyK",
        bubbles: true,
        cancelable: true,
        metaKey: mac,
        ctrlKey: !mac,
      }),
    );
  });
  await expect(page.getByRole("dialog", { name: "Command palette" })).toBeVisible();
  expect(await keys(page)).toEqual(["k"]);
  await expect(page.getByRole("heading", { name: "New session" })).toHaveCount(0);
});
