// What a click on a plugin page's link does is up to the engine: a web link opens its tab, for a plugin with
// `browser_open`, and a link to a file of the page's own saves it.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockSessionShellApis, mockStaticApis } from "./helpers/apiMocks";
import { DASHBOARD_CSP, PLUGIN_LINK_PAGE_CSP } from "./helpers/pluginPageCsp";
import { mockSessionsList } from "./helpers/sessions";

declare global {
  interface Window {
    saw: (message: unknown) => Promise<void>;
  }
}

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

// Its own parent, since the dashboard drops a frame that loads a second document. The frame has no `sandbox`, so the
// opaque origin can only come from the page's policy.
test("a blob: document of the page keeps the page's policy and opaque origin", async ({ page, browserName }) => {
  const inner = `<script>
parent.postMessage(origin, "*");
fetch("https://example.org/", { mode: "no-cors" })
  .then(() => "answered", () => "refused")
  .then((result) => parent.postMessage(result, "*"));
</script>`;
  const outer = `<template>${inner}</template><script>
onload = () => {
  const html = document.querySelector("template").innerHTML;
  location.href = URL.createObjectURL(new Blob([html], { type: "text/html" }));
};
</script>`;
  const serve = (url: string, csp: string, body: string) =>
    page.route(url, (r) => r.fulfill({ contentType: "text/html", headers: { "content-security-policy": csp }, body }));
  await serve("**/parent", DASHBOARD_CSP, `<iframe src="${PAGE.url}"></iframe>`);
  await serve(`**${PAGE.url}`, PLUGIN_LINK_PAGE_CSP, outer);
  await serve("https://example.org/", "", "");
  const seen: unknown[] = [];
  await page.exposeFunction("saw", (what: unknown) => void seen.push(what));
  await page.addInitScript(() => {
    if (window !== top) return;
    addEventListener("message", (e) => void window.saw(e.data));
    // Posted too, so a load comes after what the frame reported before it.
    document.addEventListener("load", (e) => e.target instanceof HTMLIFrameElement && postMessage("load", "*"), true);
  });
  await page.goto("/parent");
  // WebKit also applies the page's `frame-ancestors` and shows no such document, so there it must report nothing.
  const reports = browserName === "webkit" ? [] : ["null", "refused"];
  await expect.poll(() => seen.filter((s) => s === "load").length).toBe(2);
  await expect.poll(() => seen.filter((s) => s !== "load")).toEqual(reports);
});
