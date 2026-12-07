// Follow-up queue: the first turn is held open so the composer offers Queue instead of Send.

import type { Page } from "@playwright/test";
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
) {
  const turns = [endTurn(chunk("First turn."), HOLD)];
  if (secondTurnText) turns.push(endTurn(chunk(secondTurnText)));
  const { serve, sessionId } = await startAcpSession(spawnServe, { title, fakeAcpScript: script(...turns) });
  const composer = await openStructuredView(page, serve, sessionId, "kick off");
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

  // Observe fetch at invocation, before the network can reorder the POST and DELETE.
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
    if (route.request().method() !== "DELETE") return route.fallback();
    started.resolve();
    await release.promise;
    await route.continue();
  });
  const cleared = page.waitForResponse((res) => res.url() === queueUrl && res.request().method() === "DELETE");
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

test("retry after a lost fallback reply keeps one Daemon row across reload", async ({ page, spawnServe }) => {
  const { serve, sessionId, queue } = await startHeldTurn(page, spawnServe, "queue-retry");
  await queue("old first");
  await queue("old second");
  const sessionUrl = `${serve.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}`;
  const queueUrl = `${sessionUrl}/queue`;
  const started = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  const ids: string[] = [];
  const statuses: number[] = [];
  let promptPosts = 0;
  await page.route(`${sessionUrl}/acp/prompt`, (route) => {
    promptPosts++;
    return route.fulfill({ status: 503, body: "worker_not_ready" });
  });
  await page.route(queueUrl, async (route) => {
    if (route.request().method() === "DELETE") {
      started.resolve();
      await release.promise;
      return route.continue();
    }
    if (route.request().method() !== "POST") return route.fallback();
    const row = route.request().postDataJSON() as { id: string };
    ids.push(row.id);
    const response = await route.fetch();
    statuses.push(response.status());
    if (ids.length === 1) return route.abort();
    await route.fulfill({ response });
  });
  const saved = page.getByTestId("saved-prompt-draft");
  const text = "saved in the queue";
  const readQueue = async () => {
    const response = await fetch(queueUrl);
    expect(response.ok).toBe(true);
    const rows = (await response.json()) as Array<{ id: string; text: string }>;
    return rows.map(({ id, text }) => ({ id, text }));
  };
  try {
    await page.getByRole("button", { name: "Clear all" }).click();
    await started.promise;
    await queue(text);
    await expect(page.getByText("Waiting for Clear all…")).toBeVisible();
  } finally {
    release.resolve();
  }
  await expect(saved).toContainText(text);
  await expect.poll(readQueue).toEqual([{ id: ids[0], text }]);
  await page.reload();
  await saved.getByRole("button", { name: "Send saved message" }).click();
  await expect.poll(() => statuses).toEqual([200, 200]);
  await expect(page.getByText("Sending saved draft…")).toHaveCount(0);
  await expect(saved).toHaveCount(0);
  expect(ids).toEqual([ids[0], ids[0]]);
  expect(await readQueue()).toEqual([{ id: ids[0], text }]);
  expect(promptPosts).toBe(1);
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
