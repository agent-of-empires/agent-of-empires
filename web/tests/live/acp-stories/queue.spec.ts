// Follow-up queue: the first turn is held open so the composer offers Queue instead of Send.

import type { Page, Request } from "@playwright/test";
import { test, expect, type ServeHandle, type ServeOptions } from "../../helpers/liveTest";
import {
  HOLD,
  chunk,
  endTurn,
  openStructuredView,
  replayFrames,
  releaseTurn,
  script,
  startAcpSession,
  waitForReplayContains,
  waitForStructuredView,
} from "../../helpers/acp";

/** Start a held first turn and wait until the Queue button replaces Send. */
async function startHeldTurn(
  page: Page,
  spawnServe: (opts?: ServeOptions) => Promise<ServeHandle>,
  title: string,
  secondTurnText?: string,
  embeddedContext = false,
) {
  const turns = [endTurn(chunk("First turn."), HOLD)];
  if (secondTurnText) turns.push(endTurn(chunk(secondTurnText)));
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title,
    fakeAcpScript: { ...script(...turns), promptCapabilities: { embeddedContext } },
  });
  const composer = await openStructuredView(page, serve, sessionId);
  await composer.fill("kick off");
  await page.getByRole("button", { name: "Send message", exact: true }).click();
  await expect(page.getByText("First turn.")).toBeVisible({ timeout: 10_000 });
  // The Queue button renders only while the turn is active.
  const queueBtn = page.getByRole("button", { name: /Queue follow-up message/i });
  await expect(queueBtn).toBeVisible({ timeout: 5_000 });
  const queue = async (text: string) => {
    await composer.fill(text);
    await queueBtn.click();
  };
  return { serve, sessionId, queue };
}

async function leaveForSettings(page: Page, serve: ServeHandle) {
  await page.goto(`${serve.baseUrl}/settings`);
  await expect(page).toHaveURL(/\/settings/, { timeout: 10_000 });
  await expect(page.locator("select").first()).toBeVisible({ timeout: 10_000 });
}

test("delete a queued follow-up before it fires", async ({ page, spawnServe }) => {
  const { queue } = await startHeldTurn(page, spawnServe, "story-queue-del");
  await queue("doomed queued text");
  const queuedRow = page.getByRole("button", { name: /^doomed queued text$/ });
  await expect(queuedRow).toBeVisible({ timeout: 5_000 });

  await page.getByTitle("Drop this queued message").click();
  await expect(queuedRow).toHaveCount(0, { timeout: 5_000 });
});

test("Clear cancels a pending replay already in flight from another tab", async ({ page, request, spawnServe }) => {
  const { serve, sessionId, queue } = await startHeldTurn(page, spawnServe, "story-clear-replay");
  await queue("already queued");
  await expect(page.getByRole("button", { name: "already queued", exact: true })).toBeVisible();
  const session = `${serve.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}`;
  const url = `${session}/queue`;
  await page.route(`${session}/acp/prompt`, (route) => route.fulfill({ status: 503, body: "worker_not_ready" }));
  await page.route(url, (route) =>
    route.request().method() === "POST" ? route.fulfill({ status: 503 }) : route.continue(),
  );
  await queue("pending in both tabs");
  await expect(page.getByRole("button", { name: "pending in both tabs", exact: true })).toBeVisible();

  const other = await page.context().newPage();
  const release = Promise.withResolvers<void>();
  try {
    await other.route(url, async (route) => {
      if (route.request().method() === "POST") await release.promise;
      await route.continue();
    });
    const replay = other.waitForRequest((r) => r.url() === url && r.method() === "POST");
    await openStructuredView(other, serve, sessionId);
    const post = await replay;
    const { id } = post.postDataJSON() as { id: string };
    const cleared = page.waitForResponse((r) => r.url() === url && r.request().method() === "PATCH");
    await page.getByRole("button", { name: "Clear all", exact: true }).click();
    const response = await cleared;
    expect(response.request().postDataJSON().remove_ids).toContain(id);
    expect(response.status()).toBe(204);
    release.resolve();
    expect(await (await post.response())?.json()).toEqual({ id, cleared: true });
    expect(await (await request.get(url)).json()).toEqual([]);
    await expect(other.getByTestId("queued-strip")).toHaveCount(0);
  } finally {
    release.resolve();
    await other.close();
  }
});

test("a mounted second tab retries a paused prompt when Clear is refused", async ({ page, request, spawnServe }) => {
  const { serve, sessionId, queue } = await startHeldTurn(page, spawnServe, "story-refused-clear");
  await queue("already queued");
  await expect(page.getByRole("button", { name: "already queued", exact: true })).toBeVisible();
  const session = `${serve.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}`;
  const url = `${session}/queue`;
  const clearing = Promise.withResolvers<void>();
  const refuse = Promise.withResolvers<void>();
  await page.route(`${session}/acp/prompt`, (route) => route.fulfill({ status: 503, body: "worker_not_ready" }));
  await page.route(url, async (route) => {
    if (route.request().method() === "POST") return route.fulfill({ status: 503 });
    if (route.request().method() !== "PATCH") return route.continue();
    clearing.resolve();
    await refuse.promise;
    await route.fulfill({ status: 403 });
  });
  const failed = page.waitForResponse((r) => r.url() === url && r.request().method() === "POST");
  await queue("saved locally");
  expect((await failed).status()).toBe(503);
  const other = await page.context().newPage();
  try {
    await page.getByRole("button", { name: "Clear all", exact: true }).click();
    await clearing.promise;
    const listed = other.waitForResponse((r) => r.url() === url && r.request().method() === "GET");
    await openStructuredView(other, serve, sessionId);
    await listed;
    await expect(other.getByText(/Paused. Use ×/)).toBeVisible();
    const replay = other.waitForResponse((r) => r.url() === url && r.request().method() === "POST", { timeout: 5000 });
    refuse.resolve();
    expect((await replay).status()).toBe(200);
    await expect(other.getByText(/Paused. Use ×/)).toHaveCount(0);
    expect(await (await request.get(url)).json()).toMatchObject([
      { text: "already queued" },
      { text: "saved locally" },
    ]);
  } finally {
    refuse.resolve();
    await other.close();
  }
});

test.describe("collapsed phone queue", () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 375, height: 812 } });

  test("a delayed Clear and its retry remove only the rows shown at the click", async ({
    page,
    request,
    spawnServe,
  }) => {
    // The phone queue shows one row while collapsed.
    const { serve, sessionId, queue } = await startHeldTurn(
      page,
      spawnServe,
      "story-queue-clear",
      "After Clear.",
      true,
    );
    const queueUrl = `${serve.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/queue`;
    const readQueue = async () => {
      const response = await request.get(queueUrl);
      expect(response.status()).toBe(200);
      return (await response.json()) as { id: string; text: string; attachments: { id: string; name: string }[] }[];
    };
    const row = (text: string) => page.getByRole("button", { name: text, exact: true });

    await queue("visible before Clear");
    await queue("hidden before Clear");
    await expect(row("visible before Clear")).toBeVisible();
    await expect(page.getByRole("button", { name: "Show 1 more", exact: true })).toBeVisible();
    await expect(row("hidden before Clear")).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Clear 1 shown", exact: true })).toBeVisible();
    await page.getByRole("button", { name: "Show 1 more", exact: true }).click();
    await expect(row("hidden before Clear")).toBeVisible();
    await expect(page.getByRole("button", { name: "Clear all", exact: true })).toBeVisible();
    await page.getByRole("button", { name: "Show less", exact: true }).click();
    await expect(row("hidden before Clear")).toHaveCount(0);
    await expect
      .poll(async () => (await readQueue()).map((q) => q.text))
      .toEqual(["visible before Clear", "hidden before Clear"]);
    const [visible, hidden] = await readQueue();

    // Hold both writes in the fixture. A lost acknowledgement makes the browser retry.
    const attempts: Request[] = [];
    await page.route(queueUrl, async (route) => {
      if (route.request().method() !== "PATCH") return route.continue();
      attempts.push(route.request());
      await route.fulfill({ status: 503 });
    });
    await page.getByRole("button", { name: "Clear 1 shown", exact: true }).click();
    await expect(page.getByRole("button", { name: "Resume sending" })).toBeVisible();
    expect(attempts.map((attempt) => attempt.postDataJSON())).toEqual([
      { remove_ids: [visible!.id] },
      { remove_ids: [visible!.id] },
    ]);
    await expect(row(visible!.text)).toHaveCount(0);
    await expect(row(hidden!.text)).toBeVisible();
    await expect(page.getByTestId("queued-strip-header")).toContainText("Queued (1)");

    await openStructuredView(page, serve, sessionId);
    const bytes = Buffer.from("The later follow-up's attachment.");
    await expect(page.getByRole("button", { name: "Attach files" })).toBeEnabled();
    await page
      .locator('input[type="file"]')
      .setInputFiles({ name: "later.txt", mimeType: "text/plain", buffer: bytes });
    await expect(page.getByText("later.txt", { exact: true })).toBeVisible();
    await queue("queued after reopening");
    await expect
      .poll(async () => (await readQueue()).map((q) => q.text))
      .toEqual([visible!.text, hidden!.text, "queued after reopening"]);
    const later = (await readQueue())[2]!;
    expect(later.attachments).toMatchObject([{ name: "later.txt" }]);

    for (const attempt of attempts) {
      expect((await request.fetch(attempt)).status()).toBe(204);
      expect(await readQueue()).toEqual([hidden, later]);
    }

    await openStructuredView(page, serve, sessionId);
    await expect(row("hidden before Clear")).toBeVisible();
    await page.getByRole("button", { name: "Show 1 more", exact: true }).click();
    await expect(row("queued after reopening")).toBeVisible();
    await expect(row("visible before Clear")).toHaveCount(0);

    releaseTurn(serve);
    await waitForReplayContains(serve.baseUrl, sessionId, ["queued after reopening", "After Clear."], { mode: "all" });
    const attachment = await request.get(
      `${serve.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/acp/attachments/${later.attachments[0]!.id}`,
    );
    expect(attachment.status()).toBe(200);
    expect(await attachment.body()).toEqual(bytes);
  });
});

test("edit a queued follow-up before it fires", async ({ page, spawnServe }) => {
  const { serve, sessionId, queue } = await startHeldTurn(page, spawnServe, "story-queue-edit");
  await queue("original queued text");
  const queuedRow = page.getByRole("button", { name: /^original queued text$/ });
  await expect(queuedRow).toBeVisible({ timeout: 5_000 });

  await queuedRow.click();
  // The row click blurs the composer and the editor autofocuses, so :focus is the editor.
  const editor = page.locator("textarea:focus");
  await expect(editor).toBeVisible({ timeout: 5_000 });
  await editor.fill("edited queued text");
  await editor.press("Enter");

  // Assert only after the daemon holds the edit, so a late list cannot race the PATCH.
  const queueUrl = `${serve.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/queue`;
  await expect
    .poll(async () => ((await fetch(queueUrl).then((r) => r.json())) as Array<{ text: string }>).map((r) => r.text), {
      timeout: 10_000,
    })
    .toEqual(["edited queued text"]);
  await expect(page.getByRole("button", { name: /^edited queued text$/ })).toBeVisible({ timeout: 5_000 });
  await expect(page.getByRole("button", { name: /^original queued text$/ })).toHaveCount(0);
});

test("a follow-up added during Clear all survives reopening the session", async ({ page, spawnServe }) => {
  const { serve, sessionId, queue } = await startHeldTurn(page, spawnServe, "queue-clear-order");
  const sessionPath = `/api/sessions/${encodeURIComponent(sessionId)}`;
  const queueUrl = `${serve.baseUrl}${sessionPath}/queue`;
  const queuedTexts = async () =>
    ((await fetch(queueUrl).then((res) => res.json())) as Array<{ text: string }>).map((row) => row.text);
  const oldTexts = ["old first", "old second"];
  for (const text of oldTexts) await queue(text);
  await expect.poll(async () => (await queuedTexts()).sort()).toEqual(oldTexts);

  // Observe fetch at invocation, before the network can reorder the POST and PATCH.
  const promptPosts = await page.evaluateHandle((promptPath) => {
    let count = 0;
    const fetch = window.fetch.bind(window);
    window.fetch = (input, init) => {
      if (input === promptPath && init?.method === "POST") count++;
      return fetch(input, init);
    };
    return () => count;
  }, `${sessionPath}/acp/prompt`);
  const started = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  await page.route(queueUrl, async (route) => {
    if (route.request().method() !== "PATCH") return route.fallback();
    started.resolve();
    await release.promise;
    await route.continue();
  });
  const cleared = page.waitForResponse((res) => res.url() === queueUrl && res.request().method() === "PATCH");
  let postedBeforeClear: number;
  try {
    await page.getByRole("button", { name: "Clear all" }).click();
    await started.promise;
    await expect(page.getByTestId("queued-strip")).toHaveCount(0);
    await queue("keep after clear");
    postedBeforeClear = await promptPosts.evaluate((readCount) => readCount());
  } finally {
    release.resolve();
  }
  expect((await cleared).status()).toBe(204);
  expect(postedBeforeClear).toBe(0);
  await expect.poll(queuedTexts).toEqual(["keep after clear"]);

  await leaveForSettings(page, serve);
  await page.goto(`${serve.baseUrl}/session/${encodeURIComponent(sessionId)}`);
  await waitForStructuredView(page);
  const strip = page.getByTestId("queued-strip");
  await expect(strip.getByRole("button", { name: "keep after clear", exact: true })).toBeVisible();
  await expect(strip.getByTestId("queued-strip-header")).toContainText("Queued (1)");
});

test("a queued follow-up drains while its chat is closed", async ({ page, spawnServe }) => {
  // #3331: never return to the session; `page.goto` reloads, exercising the localStorage rearm path.
  const queuedText = "drained-while-away";
  const turnTwoText = "Second turn while away.";
  const { serve, sessionId, queue } = await startHeldTurn(page, spawnServe, "queue-unmounted-a", turnTwoText);
  await queue(queuedText);
  // Also guarantees the queue reached localStorage before the reload.
  await expect(page.getByText(/Queued \(1\)/i)).toBeVisible({ timeout: 5_000 });

  await leaveForSettings(page, serve);
  releaseTurn(serve);
  await waitForReplayContains(serve.baseUrl, sessionId, [queuedText, turnTwoText], { mode: "all", timeoutMs: 25_000 });
  await expect(page).toHaveURL(/\/settings/);

  // The fake falls back to a generic turn once scripted turns run out, so count user sends, not agent chunks.
  const frames = (await replayFrames(serve.baseUrl, sessionId)) as { event?: { UserPromptSent?: { text?: string } } }[];
  expect(frames.filter((f) => f.event?.UserPromptSent?.text === queuedText)).toHaveLength(1);
});

test("queued follow-up fires after navigation away and back", async ({ page, spawnServe }) => {
  const { serve, sessionId, queue } = await startHeldTurn(page, spawnServe, "queue-nav-a", "Second turn after nav.");
  await queue("from-after-nav");

  // A document navigation aborts an in-flight enqueue POST, so wait until the daemon owns the row.
  const queueUrl = `${serve.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/queue`;
  await expect
    .poll(async () => ((await fetch(queueUrl).then((r) => r.json())) as Array<{ text: string }>).map((r) => r.text), {
      timeout: 10_000,
    })
    .toEqual(["from-after-nav"]);

  await leaveForSettings(page, serve);
  await page.goto(`${serve.baseUrl}/session/${encodeURIComponent(sessionId)}`);
  await waitForStructuredView(page);

  releaseTurn(serve);
  // The renderer may prepend an inline empty-command marker to the same paragraph.
  await expect(page.getByText("Second turn after nav.")).toHaveCount(1, { timeout: 20_000 });
});

test("sidebar row shows the queued-prompt count badge", async ({ page, spawnServe }) => {
  const { serve, sessionId, queue } = await startHeldTurn(page, spawnServe, "sidebar-queue-a");
  const promptEndpoint = `${serve.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/acp/prompt`;
  for (const text of ["follow-up one", "follow-up two"]) {
    const responsePromise = page.waitForResponse(
      (response) => response.url() === promptEndpoint && response.request().method() === "POST",
    );
    await queue(text);
    const response = await responsePromise;
    expect(response.status()).toBe(202);
    expect(await response.json()).toMatchObject({ disposition: "queued" });
  }
  // After the hard navigation the chip's count comes from the Daemon's session list.
  await expect(page.getByText("Queued (2)", { exact: true })).toBeVisible();

  await page.goto(serve.baseUrl);
  await expect(page.getByTitle("2 queued messages")).toBeVisible({ timeout: 15_000 });
});
