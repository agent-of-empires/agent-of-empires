// Terminal focus: sidebar select and the paired-terminal chord.
import { test, expect } from "../../helpers/liveTest";
import { listSessions, seedSessionViaAoeAdd } from "../../helpers/aoeServe";
import { clickSidebarSession } from "../../helpers/sidebar";

const MOD = process.platform === "darwin" ? "Meta" : "Control";

const ECHO_AGENT = `#!/bin/bash\nwhile IFS= read -r line; do printf 'GOT-%s\\n' "$line"; done\n`;

// #6978: the outgoing Session's terminal is still mounted when the select lands, and must not take its focus.
for (const persistentTerminals of [false, true]) {
  test(`desktop: clicking a terminal session in the sidebar focuses its terminal (kept terminals ${persistentTerminals ? "on" : "off"})`, async ({
    page,
    spawnServe,
  }) => {
    const titles = ["story-click-a", "story-click-b"];
    const serve = await spawnServe({
      seedFn: (seed) => {
        for (const title of titles) seedSessionViaAoeAdd({ title, subdir: title, agentScript: ECHO_AGENT })(seed);
      },
    });
    const sessions = await listSessions(serve.baseUrl);
    const idOf = (title: string) => sessions.find((s) => s.title === title)!.id;
    await page.addInitScript((persistent) => {
      window.localStorage.setItem("aoe-web-settings", JSON.stringify({ persistentTerminals: persistent }));
    }, persistentTerminals);
    await page.goto(serve.baseUrl);

    const shown = page.locator('[aria-hidden="false"] [data-term="agent"]');
    for (const title of [...titles, ...titles]) {
      await clickSidebarSession(page, title);
      await expect(page).toHaveURL(new RegExp(`/session/${idOf(title)}$`), { timeout: 10_000 });
      await expect
        .poll(() => shown.evaluate((el) => el.contains(document.activeElement)), {
          timeout: 15_000,
          message: `${title}'s terminal has focus after one click`,
        })
        .toBe(true);
    }

    await page.keyboard.type("typed-after-click");
    await page.keyboard.press("Enter");
    await expect(shown.locator("[data-live-content]")).toContainText("GOT-typed-after-click", { timeout: 15_000 });
  });
}

test("Cmd/Ctrl+` activates the paired terminal panel", async ({ page, spawnServe }) => {
  const serve = await spawnServe({ seedFn: seedSessionViaAoeAdd({ title: "story-terminal-focus" }) });
  const [seeded] = await listSessions(serve.baseUrl);
  await page.goto(`${serve.baseUrl}/session/${encodeURIComponent(seeded!.id)}`);
  await expect(page.locator('[data-term="agent"]').first()).toBeVisible({ timeout: 15_000 });

  // The panels start closed; the chord opens the paired terminal tab and focuses it once its PTY is ready.
  await page.locator("body").click({ position: { x: 5, y: 5 } });
  await page.keyboard.press(`${MOD}+Backquote`);
  // The terminal opens in the right dock, below the review panes.
  await expect(page.locator('[data-pane-dock="right"] [data-testid^="pane-tab-terminal:"]')).toBeVisible({
    timeout: 10_000,
  });
  await expect(page.locator('[data-term="paired"]').first()).toBeVisible({ timeout: 15_000 });
  await expect(page.getByText(/Reconnecting/i)).toBeHidden({ timeout: 15_000 });
  await expect
    .poll(
      () =>
        page.evaluate(() => {
          const el = document.querySelector('[data-term="paired"]');
          return !!el && !!document.activeElement && el.contains(document.activeElement);
        }),
      { timeout: 10_000 },
    )
    .toBe(true);
});
