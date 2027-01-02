import { test, expect, bootDashboard } from "../helpers/liveTest";
import { seedSessionViaAoeAdd } from "../helpers/aoeServe";
import { clickSidebarSession, openMobileSidebar } from "../helpers/sidebar";

test("phone loads Sessions and delivers compose and keyboard input to the live terminal", async ({
  page,
  spawnServe,
}) => {
  const serve = await spawnServe({
    seedFn: seedSessionViaAoeAdd({
      title: "phone-smoke",
      agentScript: `#!/bin/bash
printf 'PHONE_READY\\n'
while IFS= read -r line; do
  printf 'RECEIVED:%s\\n' "$line"
done
`,
    }),
  });
  await bootDashboard(page, serve);
  await openMobileSidebar(page);
  await expect(page.getByTestId("sidebar-session-row").filter({ hasText: "phone-smoke" })).toBeVisible();
  await clickSidebarSession(page, "phone-smoke");
  const content = page.locator('[data-term="agent"] [data-live-content]');
  await expect(content).toContainText("PHONE_READY", { timeout: 30_000 });

  await page.getByRole("button", { name: "Compose", exact: true }).tap();
  const compose = page.getByRole("dialog", { name: "Compose" });
  await compose.getByRole("textbox", { name: "Message" }).fill("compose-smoke");
  await compose.getByRole("button", { name: "Send", exact: true }).tap();
  await expect(compose).toHaveCount(0);
  await expect(content).toContainText("RECEIVED:compose-smoke");

  await page.getByRole("button", { name: /^Type in terminal\./ }).tap();
  await expect(page.getByLabel("Live terminal input")).toBeFocused();
  await page.keyboard.type("keyboard-smoke");
  await page.keyboard.press("Enter");
  await expect(content).toContainText("RECEIVED:keyboard-smoke");
});
