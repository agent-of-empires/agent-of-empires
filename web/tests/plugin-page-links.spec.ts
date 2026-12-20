// A web link on a plugin page opens its tab straight from the click, in every engine. Only a plugin with `browser_open`
// gets the sandbox tokens for it.

import { test, expect } from "./helpers/mockedTest";
import { mockSessionShellApis, mockStaticApis } from "./helpers/apiMocks";
import { PLUGIN_LINK_PAGE_CSP } from "./helpers/pluginPageCsp";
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
const HTML = `<!doctype html><a style="display: block; width: 200px; height: 40px" href="https://example.org/docs" target="_blank" rel="noopener noreferrer">docs</a>`;

test("a web link on a page with browser_open opens a normal tab without an opener", async ({ page, context }) => {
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
  await context.route("https://example.org/**", (r) => r.fulfill({ contentType: "text/html", body: "<p>docs</p>" }));

  await page.goto(`/plugins/${PAGE.plugin_id}/${PAGE.id}`);
  const opened = context.waitForEvent("page");
  await page.frameLocator("[data-testid=plugin-page-frame]").getByRole("link", { name: "docs" }).click();
  const tab = await opened;
  await expect(tab).toHaveURL("https://example.org/docs");
  // An inherited sandbox would leave the site an opaque origin.
  expect(await tab.evaluate(() => [window.opener, window.origin])).toEqual([null, "https://example.org"]);
  await expect(page).toHaveURL(`/plugins/${PAGE.plugin_id}/${PAGE.id}`);
});
