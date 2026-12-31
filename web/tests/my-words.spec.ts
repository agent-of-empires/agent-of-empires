import type { Route } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";

test.beforeEach(async ({ page }) => {
  const connection = { provider: "own", address: "http://my-desktop:8090", model: "asr", signed_in: false };
  await page.route("**/api/speech", (r) =>
    r.fulfill({ json: { connection: { ...connection, live_drafts: true }, local_server: null, cloud_providers: [] } }),
  );
  await page.route("**/api/speech/suggestions", (r) => r.fulfill({ json: { on: true, waiting: [], dismissed: [] } }));
});

test("a refused word keeps the focus in its form, and Escape closes only the form", async ({ page }) => {
  const message = "“pool request” is already replaced by “pull request”";
  await page.route("**/api/speech/words", (r) =>
    r.request().method() === "GET"
      ? r.fulfill({ json: { words: [{ word: "merge", heard: [] }], hinted: 1 } })
      : r.fulfill({ status: 400, json: { error: "speech_word_refused", message } }),
  );
  await page.goto("/settings/speech");
  const row = page.getByRole("button", { name: "Edit merge" });
  await row.press("Enter");
  const heard = page.getByLabel("Always write it for");
  await heard.fill("pool request");
  await heard.press("Enter");
  await expect(page.getByRole("alert")).toHaveText(message);
  await expect(heard).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(row).toBeFocused();
  await expect(page).toHaveURL(/\/settings\/speech$/);
});

test("a late answer leaves the focus where the user put it, and Show all moves it to the first new row", async ({
  page,
}) => {
  let words = Array.from({ length: 14 }, (_, n) => ({ word: `term${n + 10}`, heard: [] }));
  const waiting: Route[] = [];
  const answer = (r: Route) => r.fulfill({ json: { words, hinted: words.length } });
  await page.route("**/api/speech/words", (r) => (r.request().method() === "GET" ? answer(r) : void waiting.push(r)));
  await page.goto("/settings/speech");
  const filter = page.getByRole("button", { name: /^Replacing/ });
  for (const change of ["Save", "Delete"]) {
    await page.getByRole("button", { name: "Edit term10" }).click();
    await page.getByRole("button", { name: change, exact: true }).click();
    await expect.poll(() => waiting.length).toBe(1);
    await filter.focus();
    if (change === "Delete") words = words.slice(1);
    await answer(waiting.pop()!);
    await expect(page.getByLabel("Word", { exact: true })).toHaveCount(0);
    await expect(filter).toBeFocused();
  }
  await page.getByRole("button", { name: "Show all 13" }).click();
  await expect(page.getByRole("button", { name: "Edit term23" })).toBeFocused();
});

test("the focus stays with a suggestion that is cancelled, added or brought back", async ({ page }) => {
  const fix = { heard: "crown job", wanted: "cron job" };
  let dismissed = [{ heard: "sir day", wanted: "serde" }, fix];
  const to = { word: "cron job", heard: ["crown job"] };
  let saved: object | undefined = { id: "one", new: true };
  await page.route("**/api/speech/words", (r) => {
    const added = r.request().method() === "PUT";
    return r.fulfill({ json: added ? { words: [to], hinted: 1, saved } : { words: [], hinted: 0 } });
  });
  await page.route("**/api/speech/suggestions", (r) => {
    if (r.request().method() === "PATCH") dismissed = dismissed.slice(1);
    const back = !dismissed.length;
    return r.fulfill({
      json: {
        on: true,
        waiting: [{ heard: "clippie", wanted: "Clippy", times: 2 }, ...(back ? [{ ...fix, times: 2 }] : [])],
        dismissed,
      },
    });
  });
  await page.goto("/settings/speech");
  await page.getByRole("button", { name: "Suggested 1" }).click();
  await page.getByRole("button", { name: "Dismissed 2" }).press("Enter");
  await page.getByRole("button", { name: "Bring back serde" }).press("Enter");
  await expect(page.getByRole("button", { name: "Dismissed 1" })).toBeFocused();
  await page.getByRole("button", { name: "Bring back cron job" }).press("Enter");
  await expect(page.getByRole("switch", { name: "Suggest words I fix twice" })).toBeFocused();
  const change = page.getByRole("button", { name: /^Change cron job/ });
  await change.press("Enter");
  await page.keyboard.press("Escape");
  await expect(change).toBeFocused();
  await page.getByRole("button", { name: "Add cron job" }).press("Enter");
  await page.getByRole("button", { name: "Undo cron job" }).press("Enter");
  // Another browser added it first now, so there is no Undo.
  saved = undefined;
  const add = page.getByRole("button", { name: "Add cron job" });
  await expect(add).toBeFocused();
  await add.press("Enter");
  await expect(page.getByRole("status").filter({ hasText: "Added cron job" })).toBeFocused();
});
