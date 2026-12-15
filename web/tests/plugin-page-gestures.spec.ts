// A phone swipe on a plugin page body reaches the session drawer through the page bridge.

import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test, expect } from "./helpers/mockedTest";
import { mockSessionShellApis, mockStaticApis } from "./helpers/apiMocks";
import { mockSessionsList } from "./helpers/sessions";
import { iPhone13 } from "./helpers/viewports";
import type { Page } from "@playwright/test";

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
};

// The daemon inlines this tag. A sandboxed frame cannot fetch the dashboard host.
const HTML = `<!doctype html><html><head><script>${bridge}</script></head><body>
<div id="board" data-aoe-gesture="off" style="height:220px">board</div>
<input id="field" />
<script>
const channel = new MessageChannel();
channel.port1.onmessage = (event) => {
  window.__ready = true;
  if (event.data && String(event.data.id || "").indexOf("g") === 0) window.__hints = (window.__hints || 0) + 1;
};
parent.postMessage({ aoeBridge: 1, id: 1, method: "ready", params: { nonce: location.hash.slice(1) } }, "*", [channel.port2]);
</script></body></html>`;

async function install(page: Page, placement: "sidebar" | "header") {
  const spec = { ...PAGE, placement };
  await mockStaticApis(page);
  await mockSessionShellApis(page);
  await mockSessionsList(page, () => [{ id: "sess-a", title: "Ethiopians", project_path: "/tmp/agent-of-empires" }]);
  await page.route("**/api/plugins/ui-state", (route) =>
    route.fulfill({ json: { entries: [], notifications: [], pages: [spec] } }),
  );
  await page.route(`**${PAGE.url}/ticket`, (route) => route.fulfill({ status: 204 }));
  await page.route(`**${PAGE.url}`, (route) => {
    const origin = new URL(route.request().url()).origin;
    const csp =
      "sandbox allow-scripts allow-downloads; default-src 'none'; " +
      `script-src 'unsafe-inline' ${origin}/plugin-page-bridge.js; style-src 'unsafe-inline'; ` +
      "img-src data: blob:; connect-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'self'";
    return route.fulfill({
      contentType: "text/html",
      headers: { "content-security-policy": csp },
      body: HTML,
    });
  });
}

async function open(page: Page, placement: "sidebar" | "header") {
  await install(page, placement);
  await page.goto(`/plugins/${PAGE.plugin_id}/${PAGE.id}`);
  const frame = page.frameLocator("[data-testid=plugin-page-frame]");
  await expect.poll(() => frame.locator("body").evaluate(() => (window as { __ready?: boolean }).__ready)).toBe(true);
  return frame;
}

async function hints(page: Page) {
  return page
    .frameLocator("[data-testid=plugin-page-frame]")
    .locator("body")
    .evaluate(() => (window as { __hints?: number }).__hints ?? 0);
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
  await open(page, "sidebar");
  const scrim = page.getByTestId("sidebar-drawer-scrim");
  await expect(scrim).toBeHidden();
  await swipe(page, "body");
  await expect(scrim).toBeVisible();
});

test("a swipe on an opted-out region does not open the drawer", async ({ page }) => {
  await open(page, "sidebar");
  const scrim = page.getByTestId("sidebar-drawer-scrim");
  const before = await hints(page);
  await swipe(page, "#board");
  await page.frameLocator("[data-testid=plugin-page-frame]").locator("#field").focus();
  await expect.poll(() => hints(page)).toBeGreaterThan(before);
  expect((await hints(page)) - before).toBeLessThan(3);
  await expect(scrim).toBeHidden();
});

test("a header page does not open the drawer", async ({ page }) => {
  await open(page, "header");
  const scrim = page.getByTestId("sidebar-drawer-scrim");
  await swipe(page, "body");
  await expect(scrim).toBeHidden();
});

test("a host chord in the frame opens the palette, including from a text field", async ({ page }) => {
  await open(page, "sidebar");
  const frame = page.frameLocator("[data-testid=plugin-page-frame]");
  const before = await hints(page);
  await frame.locator("#field").evaluate((el) => {
    el.focus();
    el.dispatchEvent(new KeyboardEvent("keydown", { key: "n", code: "KeyN", bubbles: true, cancelable: true }));
  });
  await expect.poll(() => hints(page)).toBeGreaterThan(before);
  await expect(page.getByRole("heading", { name: "New session" })).toHaveCount(0);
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
});
