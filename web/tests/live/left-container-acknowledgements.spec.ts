import { once } from "node:events";
import { existsSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test, expect, bootDashboard } from "../helpers/liveTest";
import { appDirFor, listSessions, resolveAoeBinary, seedSessionViaAoeAdd } from "../helpers/aoeServe";

test("two browsers retain the highest left-container acknowledgement across reordered writes and restart", async ({
  page,
  browser,
  spawnServe,
}, testInfo) => {
  const title = "left-container-ack";
  let registry = "";
  let id = "";
  const serve = await spawnServe({
    seedFn: (seed) => {
      seedSessionViaAoeAdd({ title })(seed);
      const profiles = join(appDirFor(seed.home, seed.xdg, resolveAoeBinary()), "profiles");
      for (const profile of readdirSync(profiles)) {
        const path = join(profiles, profile, "sessions.json");
        if (!existsSync(path)) continue;
        const rows = JSON.parse(readFileSync(path, "utf8")) as Array<Record<string, unknown>>;
        const row = rows.find((candidate) => candidate.title === title);
        if (!row || typeof row.id !== "string") continue;
        id = row.id;
        registry = path;
        row.left_container_count = 1;
        row.left_sandbox_pins = [
          {
            container_id: "retained-guest",
            runtime: {
              kind: "docker",
              program: "docker",
              cwd: seed.home,
              endpoint: "tcp://retained.invalid:2375",
              local_mounts: false,
              routing: [],
            },
          },
        ];
        writeFileSync(path, JSON.stringify(rows));
        break;
      }
      if (!id) throw new Error("The isolated warning Session was not registered");
    },
  });
  const acknowledgementPath = `/api/sessions/${id}/left-container-acknowledgement`;
  const readPath = "/api/app-state/left-container-acknowledgements?surface=web";
  const held = Promise.withResolvers<void>();
  const arrived = Promise.withResolvers<void>();
  const secondContext = await browser.newContext();
  const second = await secondContext.newPage();
  try {
    await bootDashboard(page, serve);
    await page.getByRole("link").filter({ hasText: title }).first().click();
    const notice = page.getByRole("status").filter({ hasText: "retained-guest" });
    await expect(notice).toBeVisible();
    expect((await listSessions(serve.baseUrl)).find((row) => row.id === id)?.left_container_count).toBe(1);
    await expect(page.getByRole("button", { name: /^Dismiss new sandbox container notice$/ }).locator("..")).toHaveCSS(
      "opacity",
      "1",
    );
    await testInfo.attach("left-container-before-dismiss", { body: await page.screenshot(), contentType: "image/png" });

    // Hold A before network delivery, not a fulfilled or mocked backend response.
    await page.route(`**${acknowledgementPath}`, async (route) => {
      expect(route.request().postDataJSON()).toEqual({ surface: "web", count: 1 });
      arrived.resolve();
      await held.promise;
      await route.continue();
    });
    const staleResponse = page.waitForResponse((response) => response.url().endsWith(acknowledgementPath));
    await page.getByRole("button", { name: /^Dismiss new sandbox container notice$/ }).click();
    await arrived.promise;

    // Only the occurrence is seeded; all acknowledgement reads, writes and persistence use the real Daemon.
    const exited = once(serve.proc, "exit");
    serve.proc.kill("SIGTERM");
    await exited;
    const rows = JSON.parse(readFileSync(registry, "utf8")) as Array<Record<string, unknown>>;
    const row = rows.find((candidate) => candidate.id === id);
    if (!row) throw new Error("The warning Session disappeared before the fixture restart");
    row.left_container_count = 2;
    writeFileSync(registry, JSON.stringify(rows));
    await serve.restart();

    await bootDashboard(second, serve);
    await second.getByRole("link").filter({ hasText: title }).first().click();
    await expect(second.getByRole("status").filter({ hasText: "retained-guest" })).toBeVisible();
    expect((await listSessions(serve.baseUrl)).find((session) => session.id === id)?.left_container_count).toBe(2);
    const [newerResponse] = await Promise.all([
      second.waitForResponse((response) => response.url().endsWith(acknowledgementPath)),
      second.getByRole("button", { name: /^Dismiss new sandbox container notice$/ }).click(),
    ]);
    expect(newerResponse.ok()).toBe(true);
    expect(await newerResponse.json()).toEqual({ count: 2 });
    held.resolve();
    const olderResponse = await staleResponse;
    expect(olderResponse.ok()).toBe(true);
    expect(await olderResponse.json()).toEqual({ count: 2 });

    await serve.restart();
    for (const current of [page, second]) {
      const [read] = await Promise.all([
        current.waitForResponse((response) => response.url().endsWith(readPath)),
        current.reload(),
      ]);
      expect(read.ok()).toBe(true);
      expect(await read.json()).toEqual({ [id]: 2 });
      await expect(current.getByRole("status").filter({ hasText: "retained-guest" })).toBeHidden();
    }
    expect((await listSessions(serve.baseUrl)).find((session) => session.id === id)).toMatchObject({
      left_container_count: 2,
      left_container: expect.stringContaining("retained-guest"),
    });
    const tui = await fetch(`${serve.baseUrl}/api/app-state/left-container-acknowledgements?surface=tui`);
    expect(tui.ok).toBe(true);
    expect(await tui.json()).toEqual({});
    await testInfo.attach("left-container-after-persisted-dismiss", {
      body: await second.screenshot(),
      contentType: "image/png",
    });
  } finally {
    held.resolve();
    await secondContext.close();
  }
});
