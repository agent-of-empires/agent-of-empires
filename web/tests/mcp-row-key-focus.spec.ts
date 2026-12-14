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

test("unrelated server row keeps focus when a duplicate server name appears and disappears", async ({ page }) => {
  let off = false;
  let serverReads = 0;
  let releaseReload: () => void = () => {};
  let reloadGate = Promise.resolve();
  let markReloadStarted: () => void = () => {};
  let reloadStarted = Promise.resolve();

  const armNextReloadGate = () => {
    reloadGate = new Promise<void>((resolve) => {
      releaseReload = resolve;
    });
    reloadStarted = new Promise<void>((resolve) => {
      markReloadStarted = resolve;
    });
  };

  await mockStaticApis(page);
  await mockSettingsApis(page);
  await page.route(
    (url) => url.pathname === "/api/mcp/auth",
    (r) => r.fulfill({ json: { logins: [] } }),
  );
  await page.route(
    (url) => url.pathname === "/api/mcp/servers",
    async (r) => {
      serverReads += 1;
      if (serverReads >= 2) {
        markReloadStarted();
        await reloadGate;
      }
      await r.fulfill({
        json: {
          agent: "claude",
          effective: off
            ? [stdio("other", "global"), stdio("docs", "agent-native:claude")]
            : [stdio("other", "global"), stdio("docs", "global")],
          keptOnRemoval: [],
          disabled: off ? [stdio("docs", "global")] : [],
          conflicts: [],
          driftPaused: false,
        },
      });
    },
  );
  await page.route(
    (url) => url.pathname === "/api/mcp/toggles",
    (r) =>
      r.fulfill({
        json: {
          rows: [
            toggleRow("other", { enabled: true, decided_by: "global", own: true }),
            off
              ? toggleRow("docs", {
                  enabled: false,
                  decided_by: "global",
                  own: false,
                  shadowed_by: "agent-native:claude",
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
  const otherEdit = page.getByRole("button", { name: "edit other" });
  const docsManaged = page.locator('[data-testid="mcp-server-row"]', { hasText: "docs" }).filter({
    has: page.getByRole("button", { name: "Off" }),
  });
  await expect(otherEdit).toBeVisible();
  await expect(docsManaged).toHaveCount(1);

  armNextReloadGate();
  await docsManaged.getByRole("button", { name: "Off" }).click();
  await reloadStarted;

  await otherEdit.focus();
  await expect(otherEdit).toBeFocused();

  releaseReload();
  await expect(page.getByTestId("mcp-server-row")).toHaveCount(3);
  await expect(otherEdit).toBeFocused();

  armNextReloadGate();
  await docsManaged.getByRole("button", { name: "On" }).click();
  await reloadStarted;

  await otherEdit.focus();
  await expect(otherEdit).toBeFocused();

  releaseReload();
  await expect(page.getByTestId("mcp-server-row")).toHaveCount(2);
  await expect(otherEdit).toBeFocused();
});
