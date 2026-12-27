import { expect, test } from "@playwright/test";

import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";

test("the switcher adds a server by keyboard, gives the focus back, and opens the one chosen, from which Back returns", async ({
  page,
}) => {
  let servers: string[] = [];
  await mockStaticApis(page);
  await mockSettingsApis(page);
  await page.route(
    (url) => url.pathname === "/api/settings",
    async (r) => {
      if (r.request().method() === "PATCH") servers = r.request().postDataJSON().web.servers;
      await r.fulfill({ json: { web: { servers } } });
    },
  );
  await page.route("https://work.example.com/", (r) =>
    r.fulfill({ contentType: "text/html", body: "Work's own page" }),
  );
  await page.goto("/");

  const switcher = page.getByRole("button", { name: "switch server" });
  await switcher.press("Enter");
  await expect(page.getByRole("menuitemradio", { checked: true })).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(switcher).toBeFocused();

  await page.keyboard.press("Enter");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await expect(page.getByLabel("Name")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(switcher).toBeFocused();

  await switcher.click();
  await page.getByRole("menuitem", { name: "Add server" }).click();
  await page.getByLabel("Name").fill("Work");
  await page.getByLabel("Address").fill("work.example.com");
  await page.keyboard.press("Enter");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  await switcher.click();
  const tab = page.context().waitForEvent("page");
  await page.getByRole("menuitemradio", { name: "Work" }).click({ modifiers: ["ControlOrMeta"] });
  await (await tab).close();
  await expect(switcher).toBeFocused();

  await switcher.click();
  await page.getByRole("menuitemradio", { name: "Work" }).press("Space");
  await expect(page).toHaveURL("https://work.example.com/");
  // A server too old to have the switcher has no other way back.
  await page.goBack();
  await expect(switcher).toBeVisible();
});

test("the switcher drops a server removed in Settings when the settings can't be read again", async ({ page }) => {
  let saved = false;
  await mockStaticApis(page);
  await mockSettingsApis(page, {
    schema: [
      {
        section: "web",
        field: "servers",
        label: "Other servers",
        category: "Web",
        description: "",
        advanced: false,
        profile_overridable: false,
        web_tab: "security",
        widget: { kind: "custom", id: "servers" },
        validation: { rule: "none" },
        web_write: { policy: "allow" },
      },
    ],
  });
  await page.route(
    (url) => url.pathname === "/api/settings",
    async (r) => {
      if (r.request().method() === "PATCH") saved = true;
      else if (saved) return r.fulfill({ status: 503, json: {} });
      await r.fulfill({ json: { web: { servers: ["Work=https://work.example.com", "Lab=https://lab.example.com"] } } });
    },
  );
  await page.goto("/");
  const switcher = page.getByRole("button", { name: "switch server" });
  await switcher.click();
  await page.getByRole("menuitem", { name: "Manage servers" }).click();
  await page.getByRole("button", { name: "Remove Work" }).click();
  await expect.poll(() => saved).toBe(true);
  await page.goBack();
  await switcher.click();
  await expect(page.getByRole("menuitemradio", { name: "Lab" })).toBeVisible();
  await expect(page.getByRole("menuitemradio", { name: "Work" })).toHaveCount(0);
});
