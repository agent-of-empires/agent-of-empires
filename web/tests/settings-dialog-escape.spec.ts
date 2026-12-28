// #4627: the document capture shortcut must not unmount Settings before a
// dialog's own Escape handler can run in the browser.
import { test, expect, publishedRequests } from "./helpers/mockedTest";
import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";

const EXAMPLE = {
  id: "example.plugin",
  name: "Example",
  version: "1.0.0",
  description: "A community plugin.",
  enabled: true,
  builtin: false,
  validation: "community",
  source: "gh:example/plugin",
  capabilities: [],
  ui_contributions: [],
  granted: true,
  needs_reapproval: false,
};

test.beforeEach(async ({ page }) => {
  await mockStaticApis(page);
  await mockSettingsApis(page);
  await page.route("**/api/plugins", (route) =>
    route.fulfill({
      json: {
        plugins: [EXAMPLE],
        load_errors: [],
      },
    }),
  );
  await page.goto("/settings/plugins");
  await expect(page.getByTestId("plugin-example.plugin")).toBeVisible();
});

test("Escape dismisses uninstall without uninstalling or leaving Settings", async ({ page }) => {
  await page.getByTestId("plugin-open-example.plugin").click();
  await page.getByTestId("plugin-uninstall-example.plugin").click();
  const dialog = page.getByRole("dialog", { name: "Uninstall Example", exact: true });
  await expect(dialog).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  await expect(page).toHaveURL(/\/settings\/plugins\/example\.plugin$/);
  await expect(page.getByTestId("plugin-page-example.plugin")).toBeVisible();
  expect(await publishedRequests(page, "/api/plugins/example.plugin/uninstall", "POST")).toEqual([]);

  await page.keyboard.press("Escape");
  await expect(page).toHaveURL(/\/$/);
});

test("Escape closes the palette before the underlying uninstall confirmation", async ({ page }) => {
  await page.getByTestId("plugin-open-example.plugin").click();
  await page.getByTestId("plugin-uninstall-example.plugin").click();
  const uninstall = page.getByRole("dialog", { name: "Uninstall Example", exact: true });
  await expect(uninstall).toBeVisible();
  await page.keyboard.press("ControlOrMeta+k");
  const palette = page.getByRole("dialog", { name: "Command palette", exact: true });
  await expect(palette).toBeVisible();
  await expect(palette.getByRole("combobox")).toBeFocused();

  await page.keyboard.press("Escape");
  await expect(palette).toBeHidden();
  await expect(uninstall).toBeVisible();
  await expect(page).toHaveURL(/\/settings\/plugins\/example\.plugin$/);
  expect(await publishedRequests(page, "/api/plugins/example.plugin/uninstall", "POST")).toEqual([]);

  await page.keyboard.press("Escape");
  await expect(uninstall).toBeHidden();
  await expect(page).toHaveURL(/\/settings\/plugins\/example\.plugin$/);
  expect(await publishedRequests(page, "/api/plugins/example.plugin/uninstall", "POST")).toEqual([]);

  await page.keyboard.press("Escape");
  await expect(page).toHaveURL(/\/$/);
});
