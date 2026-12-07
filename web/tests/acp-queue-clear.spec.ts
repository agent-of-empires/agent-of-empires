import type { Page } from "@playwright/test";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";
import { expect, test } from "./helpers/mockedTest";

async function openQueue(page: Page, clearStatus = 204) {
  const mock = await mockAcpSession(page, {
    title: "story-clear-queue",
    initialEvents: [
      { AcpSessionAssigned: { acp_session_id: "acp-story" } },
      { PromptCapabilities: { image: false, audio: false, embedded_context: true, steering: false } },
    ],
  });
  let rows = ["first follow-up", "second follow-up"].map((text, seq) => ({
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
    if (method !== "DELETE") return route.fallback();
    started.resolve();
    await release.promise;
    if (clearStatus === 204) rows = [];
    cleared.resolve();
    await route.fulfill({ status: clearStatus });
  });
  await openStructuredSession(page, mock);
  const composer = page.locator("[data-session-composer] textarea");
  await expect(page.getByRole("button", { name: "Clear all" })).toBeVisible();
  return { mock, composer, started, release, cleared };
}

test("Clear all works without Promise.withResolvers", async ({ page }) => {
  await page.addInitScript(() => Object.defineProperty(Promise, "withResolvers", { value: undefined }));
  const { started, release } = await openQueue(page);
  try {
    await page.getByRole("button", { name: "Clear all" }).click();
    await started.promise;
  } finally {
    release.resolve();
  }
  await expect(page.getByTestId("queued-strip")).toHaveCount(0);
});

for (const accepted of [true, false]) {
  test(`a recalled edit stays out of new submissions until Clear is ${accepted ? "confirmed" : "refused"}`, async ({
    page,
  }) => {
    const { mock, composer, started, release } = await openQueue(page, accepted ? 204 : 403);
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
    } finally {
      release.resolve();
    }
    if (accepted) {
      await expect(composer).toHaveValue("original draft");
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

test("restores the draft and attachment bytes when the page reloads before Clear answers", async ({ page }) => {
  const { mock, composer, started, release, cleared } = await openQueue(page);
  const bytes = Buffer.from("recover this exact file");
  await page.locator('[data-session-composer] input[type="file"]').setInputFiles({
    name: "notes.txt",
    mimeType: "text/plain",
    buffer: bytes,
  });
  try {
    await page.getByRole("button", { name: "Clear all" }).click();
    await started.promise;
    await composer.fill("recover me");
    await composer.press("Enter");
    await expect(page.getByText("Waiting for Clear all…")).toBeVisible();
    await page.reload();
    const saved = page.getByTestId("saved-prompt-draft");
    await expect(saved).toContainText("recover me");
    await expect(saved).toContainText("notes.txt");
    expect(mock.promptBodies).toEqual([]);
  } finally {
    release.resolve();
  }
  await cleared.promise;
  await page.getByRole("button", { name: "Send saved message" }).click();
  await expect
    .poll(() => mock.promptBodies)
    .toMatchObject([{ text: "recover me", attachments: [{ name: "notes.txt", data: bytes.toString("base64") }] }]);
});

for (const accepted of [true, false]) {
  test(`a saved send owns its files while a later message sends (accepted: ${accepted})`, async ({ page }) => {
    const { mock, composer, started, release } = await openQueue(page);
    const upload = page.locator('[data-session-composer] input[type="file"]');
    const attachment = Buffer.from("file for the first message");
    await upload.setInputFiles({ name: "first.txt", mimeType: "text/plain", buffer: attachment });
    await expect(page.getByRole("button", { name: "Remove first.txt" })).toBeVisible();
    const firstPost = Promise.withResolvers<{ attachments: unknown }>();
    const receipt = Promise.withResolvers<void>();
    await page.route("**/api/sessions/*/acp/prompt", async (route) => {
      const body = route.request().postDataJSON() as { text: string; prompt_id: string; attachments: unknown };
      if (body.text !== "first message") return route.fallback();
      firstPost.resolve(body);
      await receipt.promise;
      if (accepted) {
        await route.fulfill({ status: 202, json: { disposition: "queued", queued_id: body.prompt_id } });
      } else {
        await route.fulfill({ status: 422, body: "refused" });
      }
    });
    try {
      await page.getByRole("button", { name: "Clear all" }).click();
      await started.promise;
      await composer.fill("first message");
      await composer.press("Enter");
      await expect(page.getByText("Waiting for Clear all…")).toBeVisible();
      release.resolve();
      expect((await firstPost.promise).attachments).toMatchObject([
        { name: "first.txt", data: attachment.toString("base64") },
      ]);
      await expect(page.getByRole("button", { name: "Remove first.txt" })).toHaveCount(0);
      await composer.fill("second message");
      await composer.press("Enter");
      await expect.poll(() => mock.promptBodies).toMatchObject([{ text: "second message", attachments: [] }]);
      await composer.fill("next draft");
      await upload.setInputFiles({ name: "next.txt", mimeType: "text/plain", buffer: Buffer.from("new file") });
      await expect(page.getByRole("button", { name: "Remove next.txt" })).toBeVisible();
    } finally {
      release.resolve();
      receipt.resolve();
    }
    await expect(page.getByText("Sending saved draft…")).toHaveCount(0);
    const saved = page.getByTestId("saved-prompt-draft");
    if (accepted) {
      await expect(saved).toHaveCount(0);
    } else {
      await expect(saved).toContainText("first.txt");
    }
    await page.reload();
    await expect(composer).toHaveValue("next draft");
    await expect(page.getByRole("button", { name: "Remove next.txt" })).toBeVisible();
    if (!accepted) await expect(saved).toContainText("first.txt");
  });
}

test("a different prompt can send while the first post-Clear receipt is held", async ({ page }) => {
  const { mock, composer, started, release } = await openQueue(page);
  const firstPost = Promise.withResolvers<void>();
  const receipt = Promise.withResolvers<void>();
  const posts: string[] = [];
  await page.route("**/api/sessions/*/acp/prompt", async (route) => {
    const { text, prompt_id: id } = route.request().postDataJSON() as { text: string; prompt_id: string };
    posts.push(text);
    if (text !== "first draft") return route.fallback();
    firstPost.resolve();
    await receipt.promise;
    await route.fulfill({ status: 202, json: { disposition: "queued", queued_id: id } });
  });
  try {
    await page.getByRole("button", { name: "Clear all" }).click();
    await started.promise;
    await composer.fill("first draft");
    await composer.press("Enter");
    await expect(page.getByText("Waiting for Clear all…")).toBeVisible();
    release.resolve();
    await firstPost.promise;
    await expect(page.getByText("Sending saved draft…")).toBeVisible();
    await composer.press("Enter");
    await composer.fill("different draft");
    await composer.press("Enter");
    await expect.poll(() => mock.promptBodies).toMatchObject([{ text: "different draft" }]);
    await composer.fill("first draft");
    await expect(page.getByText("Sending saved draft…")).toBeVisible();
    await composer.press("Enter");
    expect(posts).toEqual(["first draft", "different draft"]);
  } finally {
    release.resolve();
    receipt.resolve();
  }
});

test("a deferred Send is submitted once and leaves an edit made while waiting in the composer", async ({ page }) => {
  const { mock, composer, started, release } = await openQueue(page);
  try {
    await page.getByRole("button", { name: "Clear all" }).click();
    await started.promise;
    await composer.fill("submitted draft");
    await page.getByRole("button", { name: "Send message", exact: true }).click();
    await expect(page.getByText("Waiting for Clear all…")).toBeVisible();
    await composer.fill("next draft");
    await composer.press("Enter");
    expect(mock.promptBodies).toEqual([]);
  } finally {
    release.resolve();
  }
  await expect(page.getByText("Sending saved draft…")).toBeHidden();
  await expect.poll(() => mock.promptBodies).toMatchObject([{ text: "submitted draft" }]);
  await expect(composer).toHaveValue("next draft");
  await page.reload();
  await expect(composer).toHaveValue("next draft");
});

test("a refused Clear restores the old rows and reports the failure as the deferred prompt posts", async ({ page }) => {
  const { mock, composer, started, release } = await openQueue(page, 403);
  try {
    await page.getByRole("button", { name: "Clear all" }).click();
    await started.promise;
    await composer.fill("during refused clear");
    await composer.press("Enter");
    await expect(page.getByText("Waiting for Clear all…")).toBeVisible();
  } finally {
    release.resolve();
  }
  await expect.poll(() => mock.promptBodies).toMatchObject([{ text: "during refused clear" }]);
  await expect(page.getByText("Could not clear queued messages. Try again.")).toBeVisible();
  await expect(page.getByRole("button", { name: "first follow-up", exact: true })).toBeVisible();
});

test("an older admission cannot expose queue editors or recall while Clear waits for a second admission", async ({
  page,
}) => {
  const { composer, started, release } = await openQueue(page);
  const old = ["first in flight", "second in flight"].map((text) => ({
    text,
    posted: Promise.withResolvers<void>(),
    reply: Promise.withResolvers<void>(),
  }));
  await page.route("**/api/sessions/*/acp/prompt", async (route) => {
    const { text, prompt_id: id } = route.request().postDataJSON() as { text: string; prompt_id: string };
    const admission = old.find((candidate) => candidate.text === text);
    if (!admission) return route.fallback();
    admission.posted.resolve();
    await admission.reply.promise;
    await route.fulfill({ status: 202, json: { disposition: "queued", queued_id: id } });
  });
  const strip = page.getByTestId("queued-strip");
  const firstBubble = page.getByText(old[0]!.text, { exact: true });
  try {
    for (const admission of old) {
      await composer.fill(admission.text);
      await composer.press("Enter");
      await admission.posted.promise;
    }
    await expect(firstBubble).toBeVisible();
    await page.getByRole("button", { name: "Clear all" }).click();
    await expect(strip).toHaveCount(0);

    old[0]!.reply.resolve();
    await expect(firstBubble).toHaveCount(0);
    await expect(strip).toHaveCount(0);
    await composer.press("ArrowUp");
    await expect(composer).toHaveValue("");

    old[1]!.reply.resolve();
    await started.promise;
  } finally {
    for (const admission of old) admission.reply.resolve();
    release.resolve();
  }
  await expect(composer).toBeFocused();
});
