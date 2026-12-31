import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";
import { expect, test } from "./helpers/mockedTest";

function stdio(name: string, provenance: string) {
  return { name, transport: "stdio", command: name, args: [], envKeys: [], provenance };
}

function toggleRow(key: string, overrides: Record<string, unknown> = {}) {
  return {
    key,
    plugin_id: null,
    enabled: true,
    decided_by: "default",
    unknown: false,
    shadowed_by: null,
    plugin_status: null,
    ...overrides,
  };
}

test("keyboard toggling keeps focus on the managed row across same-named native transitions", async ({ page }) => {
  let off = false;
  await mockStaticApis(page);
  await mockSettingsApis(page);
  await page.route(
    (url) => url.pathname === "/api/mcp/auth",
    (r) => r.fulfill({ json: { logins: [] } }),
  );
  await page.route(
    (url) => url.pathname === "/api/mcp/servers",
    (r) =>
      r.fulfill({
        json: {
          agent: "fake-agent",
          effective: off ? [stdio("docs", "agent-native:fake-agent")] : [stdio("docs", "global")],
          keptOnRemoval: [],
          disabled: off ? [stdio("docs", "global")] : [],
          conflicts: [],
          driftPaused: false,
          nativeStore: "/h/.claude.json",
        },
      }),
  );
  await page.route(
    (url) => url.pathname === "/api/mcp/toggles",
    (r) =>
      r.fulfill({
        json: {
          rows: [
            off
              ? toggleRow("docs", {
                  enabled: false,
                  decided_by: "global",
                  own: false,
                  shadowed_by: "agent-native:fake-agent",
                })
              : toggleRow("docs", { enabled: true, decided_by: "global", own: true }),
          ],
          plugins: [],
          layers_unreadable: false,
        },
      }),
  );
  await page.route(
    (url) => url.pathname === "/api/mcp/toggles/global",
    (r) => {
      const body = r.request().postDataJSON() as { enabled: boolean | null };
      off = body.enabled === false;
      return r.fulfill({ status: 204 });
    },
  );

  await page.goto("/settings/mcp");
  const managed = page.locator('[data-mcp-key="docs"]');
  const offButton = managed.getByRole("button", { name: "Off" });
  await expect(offButton).toBeVisible();

  await offButton.focus();
  await expect(offButton).toBeFocused();
  await page.keyboard.press("Enter");

  await expect(page.getByTestId("mcp-server-row")).toHaveCount(2);
  await expect(managed.getByRole("button", { name: "Off" })).toHaveAttribute("aria-pressed", "true");
  await expect(managed.getByRole("button", { name: "Off" })).toBeFocused();

  const onButton = managed.getByRole("button", { name: "On" });
  await onButton.focus();
  await expect(onButton).toBeFocused();
  await page.keyboard.press("Enter");

  await expect(page.getByTestId("mcp-server-row")).toHaveCount(1);
  await expect(managed.getByRole("button", { name: "On" })).toHaveAttribute("aria-pressed", "true");
  await expect(managed.getByRole("button", { name: "On" })).toBeFocused();
});
