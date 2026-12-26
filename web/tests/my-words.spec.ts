import { test, expect } from "./helpers/mockedTest";

test("a refused word keeps the focus in its form, and Escape closes only the form", async ({ page }) => {
  const connection = { provider: "own", address: "http://my-desktop:8090", model: "asr", signed_in: false };
  await page.route("**/api/speech", (r) =>
    r.fulfill({ json: { connection: { ...connection, live_drafts: true }, local_server: null, cloud_providers: [] } }),
  );
  const message = "“pool request” is already replaced by “pull request”";
  await page.route("**/api/speech/words", (r) =>
    r.request().method() === "GET"
      ? r.fulfill({ json: { words: [{ word: "merge", heard: [] }], hinted: 1 } })
      : r.fulfill({ status: 400, json: { error: "speech_word_refused", message } }),
  );
  await page.route("**/api/speech/suggestions", (r) => r.fulfill({ json: { on: true, waiting: [], dismissed: [] } }));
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
