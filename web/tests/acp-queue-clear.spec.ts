import type { Page } from "@playwright/test";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";
import { expect, pressShortcut, test } from "./helpers/mockedTest";

async function openQueue(page: Page, clearStatus = 204, texts = ["first follow-up", "second follow-up"]) {
  const mock = await mockAcpSession(page, {
    title: "story-clear-queue",
    initialEvents: [
      { AcpSessionAssigned: { acp_session_id: "acp-story" } },
      { PromptCapabilities: { image: false, audio: false, embedded_context: true, steering: false } },
    ],
  });
  let rows = texts.map((text, seq) => ({
    id: `old-${seq}`,
    seq,
    text,
    created_at: new Date().toISOString(),
  }));
  const started = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  const cleared = Promise.withResolvers<void>();
  await page.route("**/api/sessions/*/queue", async (route) => {
    const method = route.request().method();
    if (method === "GET") return route.fulfill({ json: rows });
    if (method !== "PATCH") return route.fallback();
    const { remove_ids } = route.request().postDataJSON() as { remove_ids: string[] };
    started.resolve();
    await release.promise;
    if (clearStatus === 204) rows = rows.filter((row) => !remove_ids.includes(row.id));
    cleared.resolve();
    await route.fulfill({ status: clearStatus });
  });
  const removed: string[] = [];
  await page.route("**/api/sessions/*/queue/*", async (route) => {
    if (route.request().method() !== "DELETE") return route.fallback();
    const id = new URL(route.request().url()).pathname.split("/").pop()!;
    removed.push(id);
    rows = rows.filter((row) => row.id !== id);
    await route.fulfill({ status: 204 });
  });
  await openStructuredSession(page, mock);
  const composer = page.locator("[data-session-composer] textarea");
  // "Clear all", or "Clear 2 shown" once more rows than the strip shows are queued.
  await expect(page.getByRole("button", { name: /^Clear / })).toBeVisible();
  return { mock, composer, started, release, cleared, removed };
}

for (const accepted of [true, false]) {
  test(`a recalled edit stays out of new submissions until Clear is ${accepted ? "confirmed" : "refused"}`, async ({
    page,
  }) => {
    const { mock, composer, started, release } = await openQueue(page, accepted ? 204 : 403);
    const palette = page.getByPlaceholder("Search actions, sessions, settings…");
    await page.route("**/api/sessions/*/queue/old-1", (route) => route.fulfill({ status: 204 }));
    await composer.fill("original draft");
    await composer.evaluate((input: HTMLTextAreaElement) => input.setSelectionRange(0, 0));
    await composer.press("ArrowUp");
    await expect(composer).toHaveValue("second follow-up");
    await composer.fill("edited follow-up");
    try {
      await page.getByRole("button", { name: "Clear all" }).click();
      await started.promise;
      await composer.press("Enter");
      await expect(composer).toHaveValue("edited follow-up");
      if (accepted) {
        await pressShortcut(page, "ControlOrMeta+k");
        await expect(palette).toBeFocused();
      }
    } finally {
      release.resolve();
    }
    if (accepted) {
      await expect(composer).toHaveValue("original draft");
      await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      await expect(palette).toBeFocused();
    } else {
      await expect(page.getByRole("button", { name: "second follow-up" })).toBeVisible();
      const patch = page.waitForRequest(
        (request) => request.method() === "PATCH" && request.url().endsWith("/queue/old-1"),
      );
      await composer.press("Enter");
      expect((await patch).postDataJSON()).toEqual({ text: "edited follow-up" });
    }
    expect(mock.promptBodies).toEqual([]);
  });
}

for (const clearStatus of [204, 403]) {
  test(`one Send keeps the draft until Clear answers with ${clearStatus}`, async ({ page }) => {
    await page.addInitScript(() => Object.defineProperty(Promise, "withResolvers", { value: undefined }));
    const { mock, composer, started, release } = await openQueue(page, clearStatus);
    const bytes = Buffer.from("file for the deferred message");
    await page.locator('[data-session-composer] input[type="file"]').setInputFiles({
      name: "notes.txt",
      mimeType: "text/plain",
      buffer: bytes,
    });
    await expect(page.locator("[data-session-composer]").getByText("notes.txt", { exact: true })).toBeVisible();
    try {
      await page.getByRole("button", { name: "Clear all" }).click();
      await started.promise;
      await composer.fill("send after clear");
      await composer.press("Enter");
      await expect(composer).toHaveValue("send after clear");
      await expect(page.locator("[data-session-composer]").getByText("notes.txt", { exact: true })).toBeVisible();
      expect(mock.promptBodies).toEqual([]);
    } finally {
      release.resolve();
    }
    await expect
      .poll(() => mock.promptBodies)
      .toMatchObject([
        { text: "send after clear", attachments: [{ name: "notes.txt", data: bytes.toString("base64") }] },
      ]);
    await expect(composer).toHaveValue("");
    await expect(page.locator("[data-session-composer]").getByText("notes.txt", { exact: true })).toHaveCount(0);
    if (clearStatus === 403) {
      await expect(page.getByTestId("error-line")).toContainText("Could not clear queued messages. Try again.");
      await expect(page.getByRole("button", { name: "first follow-up", exact: true })).toBeVisible();
    }
  });
}

test("Enter on × moves focus to the next ×, a held Enter removes one row, and the last leaves it in the composer", async ({
  page,
}) => {
  const { composer, removed } = await openQueue(page, 204, ["first follow-up", "second follow-up", "third follow-up"]);
  const strip = page.getByTestId("queued-strip");
  const firstRemove = strip.getByTitle("Drop this queued message").first();
  await firstRemove.focus();
  // A second down without an up is a key repeat.
  await page.keyboard.down("Enter");
  await page.keyboard.down("Enter");
  await page.keyboard.up("Enter");
  await expect(strip.getByText("first follow-up")).toHaveCount(0);
  await expect(firstRemove).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(strip.getByText("second follow-up")).toHaveCount(0);
  await expect(firstRemove).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(strip).toHaveCount(0);
  await expect(composer).toBeFocused();
  // Each press removed its own row: a repeat that also removed one would put old-1 second and drop a press.
  await expect.poll(() => removed).toEqual(["old-0", "old-1", "old-2"]);
});

test("Enter on Clear hides the rows and leaves focus in the composer while it clears", async ({ page }) => {
  const { composer, started, release } = await openQueue(page);
  const strip = page.getByTestId("queued-strip");
  await strip.getByRole("button", { name: /^Clear / }).focus();
  await page.keyboard.press("Enter");
  await started.promise;
  await expect(strip).toHaveCount(0);
  await expect(composer).toBeFocused();
  release.resolve();
  await expect(page.getByText("Waiting for Clear…")).toHaveCount(0);
  await expect(composer).toBeFocused();
});

test("reload restores the editable draft and requires a new Send", async ({ page }) => {
  const { mock, composer, started, release, cleared } = await openQueue(page);
  const bytes = Buffer.from("recover this exact file");
  await page.locator('[data-session-composer] input[type="file"]').setInputFiles({
    name: "notes.txt",
    mimeType: "text/plain",
    buffer: bytes,
  });
  await expect(page.locator("[data-session-composer]").getByText("notes.txt", { exact: true })).toBeVisible();
  try {
    await page.getByRole("button", { name: "Clear all" }).click();
    await started.promise;
    await composer.fill("recover me");
    await page.getByRole("button", { name: "Send message", exact: true }).click();
    await page.reload();
    await expect(composer).toHaveValue("recover me");
    await expect(page.locator("[data-session-composer]").getByText("notes.txt", { exact: true })).toBeVisible();
  } finally {
    release.resolve();
  }
  await cleared.promise;
  const send = page.getByRole("button", { name: "Send message", exact: true });
  await expect(send).toBeEnabled();
  expect(mock.promptBodies).toEqual([]);
  await send.click();
  await expect
    .poll(() => mock.promptBodies)
    .toMatchObject([{ text: "recover me", attachments: [{ name: "notes.txt", data: bytes.toString("base64") }] }]);
});
