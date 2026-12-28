import { randomUUID } from "node:crypto";
import { test, expect } from "../../helpers/liveTest";
import {
  HOLD,
  chunk,
  endTurn,
  openStructuredView,
  postAcp,
  releaseTurn,
  replayFrames,
  replayJson,
  script,
  startAcpSession,
} from "../../helpers/acp";

test("a held message survives restart and Send now waits for the current turn", async ({ page, spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "held-follow-up",
    fakeAcpScript: script(endTurn(chunk("Working on first turn"), HOLD), endTurn(chunk("Follow-up done"))),
  });
  const box = await openStructuredView(page, serve, sessionId);
  await box.fill("Held follow-up");
  await page.getByRole("button", { name: "Send options" }).click();
  await page.getByRole("button", { name: "Hold for later" }).click();
  await expect(page.getByText("Held for later", { exact: true })).toBeVisible();
  await expect(box).toHaveValue("");

  await box.fill("Scheduled example");
  await page.getByRole("button", { name: "Send options" }).click();
  await page.getByRole("button", { name: /In 15 min/ }).click();
  const scheduled = page.getByRole("listitem").filter({ hasText: "Scheduled example" });
  await expect(scheduled.getByText(/^Scheduled for /)).toBeVisible();
  await scheduled.getByRole("button", { name: "Edit or reschedule" }).click();
  await scheduled.getByRole("textbox", { name: "Saved message" }).fill("Updated scheduled example");
  await scheduled.getByRole("button", { name: "Save changes" }).click();
  const edited = page.getByRole("listitem").filter({ hasText: "Updated scheduled example" });
  await expect(edited).toBeVisible();
  await edited.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(edited).toHaveCount(0);

  await page.goto("about:blank");
  await serve.restart();
  await openStructuredView(page, serve, sessionId, "Start first turn");
  await expect(page.getByText("Working on first turn")).toBeVisible();
  await expect(page.getByText("Held for later", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Send now", exact: true }).click();
  await expect(page.getByText("Due · waiting for current turn", { exact: true })).toBeVisible();
  expect(await replayJson(serve.baseUrl, sessionId)).not.toContain("Held follow-up");

  await page.goto("about:blank");
  releaseTurn(serve);
  await expect.poll(() => replayJson(serve.baseUrl, sessionId)).toContain("Follow-up done");
  const frames = (await replayFrames(serve.baseUrl, sessionId)) as { event?: { UserPromptSent?: { text?: string } } }[];
  expect(frames.filter((frame) => frame.event?.UserPromptSent?.text === "Held follow-up")).toHaveLength(1);
});

test("an overdue message respects a durable Stop and sends after an explicit start", async ({ spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, { title: "stopped-scheduled-follow-up" });
  const acp = `${serve.baseUrl}/api/sessions/${sessionId}/acp`;
  const id = randomUUID();
  const ordinary = await postAcp(serve.baseUrl, sessionId, "/prompt", { prompt_id: id, text: "Ordinary follow-up" });
  expect(ordinary.ok).toBe(true);
  // Stop is setup for the scheduler test. Let the ordinary turn settle first.
  await expect
    .poll(async () => {
      const frames = (await replayFrames(serve.baseUrl, sessionId)) as {
        event?: { UserPromptSent?: { prompt_id?: string }; Stopped?: { reason?: string } };
      }[];
      const sent = frames.findIndex(({ event }) => event?.UserPromptSent?.prompt_id === id);
      return sent >= 0 && frames.slice(sent + 1).some(({ event }) => event?.Stopped?.reason === "prompt_complete");
    })
    .toBe(true);
  expect((await fetch(acp, { method: "DELETE" })).status).toBe(204);
  const text = "Overdue follow-up";
  const create = {
    action: "create",
    id,
    text,
    due_at: new Date(0).toISOString(),
  };
  const saved = await postAcp(serve.baseUrl, sessionId, "/scheduled-prompts", create);
  expect(saved.ok).toBe(true);
  // A Retry send for a row whose delivery never started is a stale click.
  const retry = await postAcp(serve.baseUrl, sessionId, "/scheduled-prompts", { action: "retry_send", id });
  expect(retry.status).toBe(409);
  expect(retry.headers.get("aoe-error-code")).toBe("stale_target");

  await serve.restart();
  const pending = await fetch(`${acp}/scheduled-prompts`);
  expect(await pending.json()).toMatchObject([{ id, text }]);
  expect(await replayJson(serve.baseUrl, sessionId)).not.toContain(text);

  const start = await fetch(`${serve.baseUrl}/api/sessions/${sessionId}/start`, { method: "POST" });
  expect(start.ok).toBe(true);
  await expect.poll(() => replayJson(serve.baseUrl, sessionId), { timeout: 15_000 }).toContain(text);
  await expect.poll(async () => (await fetch(`${acp}/scheduled-prompts`)).json()).toEqual([]);

  await serve.restart();
  const replayedSave = await postAcp(serve.baseUrl, sessionId, "/scheduled-prompts", { ...create, retry: true });
  expect(replayedSave.ok).toBe(true);
  expect(await replayedSave.json()).toEqual([]);
  const frames = (await replayFrames(serve.baseUrl, sessionId)) as {
    event?: { UserPromptSent?: { text?: string; prompt_id?: string } };
  }[];
  expect(frames.flatMap(({ event }) => (event?.UserPromptSent ? [event.UserPromptSent] : []))).toEqual([
    expect.objectContaining({ text: "Ordinary follow-up", prompt_id: id }),
    expect.objectContaining({ text }),
  ]);
  expect(frames.filter(({ event }) => event?.UserPromptSent?.prompt_id === id)).toHaveLength(1);
});
