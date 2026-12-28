// What a click on a plugin page's link does is up to the engine: a web link opens its tab, for a plugin with
// `browser_open`, and a link to a file of the page's own saves it.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockSessionShellApis, mockStaticApis } from "./helpers/apiMocks";
import { DASHBOARD_CSP, PLUGIN_LINK_PAGE_CSP } from "./helpers/pluginPageCsp";
import { mockSessionsList } from "./helpers/sessions";

// With the service worker on, WebKit stops answering once page routes fake the API.
test.use({ serviceWorkers: "block" });

const PAGE = {
  plugin_id: "acme.kit",
  id: "links",
  title: "Links",
  icon: "link",
  url: "/api/plugins/acme.kit/pages/links",
  capabilities: ["browser_open"],
};

// Sized, so the link has a box without a font.
const HTML = `<!doctype html><style>a { display: block; width: 200px; height: 40px }</style>
<a href="https://example.org/docs" target="_blank" rel="noopener noreferrer">docs</a><a id="file" download="notes.md">save</a>
<script>
file.href = URL.createObjectURL(new Blob(["# Notes"], { type: "text/markdown" }));
const { port1, port2 } = new MessageChannel();
parent.postMessage({ aoeBridge: 1, id: 1, method: "ready", params: { nonce: location.hash.slice(1) } }, "*", [port2]);
</script>`;

async function openPage(page: Page) {
  await mockStaticApis(page);
  await mockSessionShellApis(page);
  await mockSessionsList(page, () => []);
  await page.route("**/api/plugins/ui-state", (r) =>
    r.fulfill({ json: { entries: [], notifications: [], pages: [PAGE] } }),
  );
  await page.route(`**${PAGE.url}/ticket`, (r) => r.fulfill({ status: 204 }));
  await page.route(`**${PAGE.url}`, (r) =>
    r.fulfill({
      contentType: "text/html",
      headers: { "content-security-policy": PLUGIN_LINK_PAGE_CSP },
      body: HTML,
    }),
  );
  await page.goto(`/plugins/${PAGE.plugin_id}/${PAGE.id}`);
  return page.frameLocator("[data-testid=plugin-page-frame]");
}

test("a web link on a page with browser_open opens a normal tab without an opener", async ({ page, context }) => {
  await context.route("https://example.org/**", (r) => r.fulfill({ contentType: "text/html", body: "<p>docs</p>" }));
  const frame = await openPage(page);
  const opened = context.waitForEvent("page");
  await frame.getByRole("link", { name: "docs" }).click();
  const tab = await opened;
  await expect(tab).toHaveURL("https://example.org/docs");
  // An inherited sandbox would leave the site an opaque origin.
  expect(await tab.evaluate(() => [window.opener, window.origin])).toEqual([null, "https://example.org"]);
  await expect(page).toHaveURL(`/plugins/${PAGE.plugin_id}/${PAGE.id}`);
});

test("a page saves a file under the dashboard's policy, and stays open", async ({ page }) => {
  await page.route(`/plugins/${PAGE.plugin_id}/${PAGE.id}`, async (r) => {
    const response = await r.fetch();
    await r.fulfill({ response, headers: { ...response.headers(), "content-security-policy": DASHBOARD_CSP } });
  });
  const frame = await openPage(page);
  const save = frame.getByRole("link", { name: "save" });
  const [file] = await Promise.all([page.waitForEvent("download", { timeout: 10_000 }), save.click()]);
  expect(file.suggestedFilename()).toBe("notes.md");
  expect(await file.failure()).toBeNull();
  await expect(save).toBeVisible();
});
