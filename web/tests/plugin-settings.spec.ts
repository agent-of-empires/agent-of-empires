import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";

const plugin = (id: string, name: string) => ({
  id,
  name,
  version: "1.0.0",
  description: "",
  enabled: true,
  builtin: false,
  validation: "community",
  source: `gh:${id.replace(".", "/")}`,
  capabilities: [],
  ui_contributions: [],
  granted: true,
  needs_reapproval: false,
});
const retries = (id: string) => ({
  section: `plugin:${id}`,
  field: "retries",
  category: "Plugins",
  label: "Retries",
  description: "How often to try again.",
  widget: { kind: "number", min: 0, max: 9 },
  web_write: { policy: "allow" },
  profile_overridable: false,
  validation: { rule: "none" },
  advanced: true,
  default: 3,
});

for (const [how, width] of [
  ["desktop", 1280],
  ["phone", 390],
] as const) {
  test(`${how}: each plugin's settings have an address, and its back returns to the list`, async ({ page }) => {
    await page.setViewportSize({ width, height: 800 });
    await mockStaticApis(page);
    await mockSettingsApis(page, { schema: [retries("acme.kit"), retries("acme.other")] });
    const plugins = [plugin("acme.kit", "Kit"), plugin("acme.other", "Other")];
    await page.route("**/api/plugins", (r) => r.fulfill({ json: { plugins, load_errors: [] } }));

    await page.goto("/settings/plugins");
    await page.getByTestId("plugin-open-acme.kit").click();
    await expect(page).toHaveURL(/\/settings\/plugins\/acme\.kit$/);
    await page.getByRole("button", { name: /^Show 1 more setting/ }).click();
    await expect(page.getByRole("spinbutton", { name: "Retries" })).toHaveCount(1);
    // The folds stay with the settings, above About and Uninstall.
    const top = async (name: string) => (await page.getByRole("heading", { name, exact: true }).boundingBox())!.y;
    expect(await top("Advanced")).toBeLessThan(await top("About"));
    await page
      .getByRole("button", { name: how === "phone" ? "Back to Plugins" : "Plugins", exact: true })
      .last()
      .click();
    await expect(page.getByTestId("plugin-open-acme.other")).toBeVisible();

    // A link to one setting opens its plugin's page, with the fold it is in.
    await page.goto("/settings/plugins?field=plugin:acme.other.retries");
    await expect(page).toHaveURL(/\/settings\/plugins\/acme\.other\?field=/);
    await expect(page.getByRole("spinbutton", { name: "Retries" })).toBeVisible();
  });
}
