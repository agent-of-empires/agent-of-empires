// Right panel against a real server (#1221): Open file from the diff list.

import { rmSync } from "node:fs";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { test, expect, type ServeHandle } from "../helpers/liveTest";
import { seedSessionViaAoeAdd } from "../helpers/aoeServe";
import { writeBinaryFile } from "../helpers/gitFixture";

const decodablePng = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEklEQVR4AWLSSN30H4SZGKAAAAAA//977exuAAAABklEQVQDADoABIHXJwUZAAAAAElFTkSuQmCC",
  "base64",
);

/** Opens the Session and its Diff pane, which starts closed by default. */
async function openSession(page: Page, serve: ServeHandle, title: string) {
  await page.goto(`${serve.baseUrl}/`);
  const row = page.getByRole("link").filter({ hasText: title }).first();
  await expect(row).toBeVisible({ timeout: 10_000 });
  await row.click();
  const panelToggle = page.getByTestId("right-dock-toggle").first();
  await expect(panelToggle).toHaveAttribute("aria-pressed", "false");
  await panelToggle.click();
}

// The dashboard mounts a desktop and a hidden mobile right panel, so visible-anywhere checks use first().
const first = (page: Page, text: string) => page.getByText(text, { exact: true }).first();

test("right panel diff list: Open file shows the worktree copy, saves HTML, and is disabled for a deleted file", async ({
  page,
  spawnServe,
}) => {
  const serve = await spawnServe({
    seedFn: seedSessionViaAoeAdd({
      title: "rp-open-file",
      committed: { "notes.txt": "committed copy\n", "gone.txt": "bye\n" },
      files: { "notes.txt": "worktree copy\n", "page.html": "<script>document.title = 'ran';</script>\n" },
      prepare: (dir) => {
        writeBinaryFile(dir, "image.png", decodablePng);
        rmSync(join(dir, "gone.txt"));
      },
    }),
  });
  await openSession(page, serve, "rp-open-file");
  await expect(first(page, "4 files")).toBeVisible({ timeout: 15_000 });

  const openFileFor = async (name: RegExp) => {
    await page.getByRole("button", { name }).first().click({ button: "right" });
    return page.getByRole("menuitem", { name: "Open file" });
  };

  const [textTab] = await Promise.all([page.waitForEvent("popup"), (await openFileFor(/notes\.txt/)).click()]);
  await expect(textTab.locator("body")).toContainText("worktree copy", { timeout: 10_000 });
  await textTab.close();

  const [imageTab] = await Promise.all([page.waitForEvent("popup"), (await openFileFor(/image\.png/)).click()]);
  const image = imageTab.locator("img");
  await expect(image).toHaveCount(1, { timeout: 10_000 });
  await expect
    .poll(() => image.evaluate((node) => (node as HTMLImageElement).naturalWidth), { timeout: 10_000 })
    .toBeGreaterThan(0);
  await imageTab.close();

  // Active content is saved under its own name rather than rendered in the dashboard's origin.
  const [download] = await Promise.all([page.waitForEvent("download"), (await openFileFor(/page\.html/)).click()]);
  expect(download.suggestedFilename()).toBe("page.html");

  await expect(await openFileFor(/gone\.txt/)).toBeDisabled();
});
