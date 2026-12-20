// Agent status surfaces: rate-limit resume, plan removal, and a refused request.

import { readFileSync } from "node:fs";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { test, expect } from "../../helpers/liveTest";
import {
  chunk,
  endTurn,
  idleComposer,
  openStructuredView,
  postPrompt,
  replayFrames,
  script,
  startAcpSession,
  waitForReplayContains,
} from "../../helpers/acp";
import { appDirFor, resolveAoeBinary } from "../../helpers/aoeServe";

// The fake reports the reset only on a usage_update's meta, like claude-agent-acp.
const rateLimitedTurn = (resetsAt: number) => ({
  updates: [
    chunk("Starting the task."),
    {
      sessionUpdate: "usage_update",
      used: 1234,
      size: 200000,
      _meta: { "_claude/rateLimit": { status: "rejected", resetsAt } },
    },
  ],
  rateLimit: { message: "usage limit reached" },
});

// Persist the fake's turn cursor so the resumed worker gets the next turn.
const persistTurnCursor = (home: string) => ({ FAKE_ACP_TURN_STATE: join(home, "fake-acp-turn-cursor") });

/** Distinct from the `now + 1h` fallback so a regression renders a different time. */
const resetIn = (hours: number, minutes: number) => Math.floor(Date.now() / 1000) + hours * 3600 + minutes * 60;

async function expectResetBanner(page: Page, resetSecs: number, timeout: number) {
  // Computed in-browser so locale and timezone match the UI.
  const expected = await page.evaluate(
    (ms) => new Date(ms).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" }),
    resetSecs * 1000,
  );
  await expect(page.getByTestId("usage-limit-reset")).toContainText(`Resets ${expected}`, { timeout });
}

test("resume re-issues the interrupted prompt so the agent continues", async ({ page, spawnServe }) => {
  // #3028: resume must respawn the worker and re-send the rate-limited prompt.
  const reset = resetIn(2, 37);
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "rl-resume",
    fakeAcpScript: script(rateLimitedTurn(reset), endTurn(chunk("Resumed and continued the task."))),
    extraEnv: persistTurnCursor,
  });
  await openStructuredView(page, serve, sessionId, "keep working on the task");
  await expect(page.getByTestId("usage-limit-banner")).toContainText("usage limit reached", { timeout: 15_000 });
  await expectResetBanner(page, reset, 15_000);

  await page.getByTestId("usage-limit-resume").click();
  await waitForReplayContains(serve.baseUrl, sessionId, "Resumed and continued the task.", { timeoutMs: 30_000 });
});

test("a rate_limit primitive from a proxied agent parks the turn with its reset", async ({ page, spawnServe }) => {
  const reset = resetIn(3, 11);
  const limited = {
    ...chunk("Starting the task."),
    _meta: {
      aoe: {
        v: 4,
        key: "rate-limit-1",
        rate_limit: {
          status: "rejected",
          resets_at: new Date(reset * 1000).toISOString(),
          window: "5h",
          overage: "rejected",
        },
      },
    },
  };
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "rl-primitive",
    fakeAcpScript: { ...script(endTurn(limited)), proxy: { handles: ["rate_limit"] } },
  });
  await openStructuredView(page, serve, sessionId, "keep working on the task");
  await expect(page.getByTestId("usage-limit-banner")).toBeVisible({ timeout: 15_000 });
  await expectResetBanner(page, reset, 15_000);
});

test("a turn_error primitive from a proxied agent shows sign-in steps for an error that names no login", async ({
  page,
  spawnServe,
}) => {
  const authRequired = {
    ...chunk("Checking credentials."),
    _meta: {
      aoe: { v: 4, key: "turn-error-1", ephemeral: true, turn_error: { kind: "auth_required", message: "Sign in" } },
    },
  };
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "auth-primitive",
    fakeAcpScript: {
      ...script({ updates: [authRequired], error: { code: -32603, message: "Internal error" } }),
      proxy: { handles: ["turn_error"] },
    },
  });
  await openStructuredView(page, serve, sessionId, "do the task");
  // The profile's sign-in steps render in the banner; assert the wording, not the agent's command.
  await expect(page.getByTestId("startup-error-banner")).toContainText("isn't signed in", { timeout: 15_000 });
});

const planItems = (planId: string, ...titles: string[]) => ({
  sessionUpdate: "plan_update",
  plan: {
    type: "items",
    planId,
    entries: titles.map((content) => ({ content, status: "pending", priority: "medium" })),
  },
});

test("a removed plan and /clear drop the PlanStrip and the sidebar PlanProgressMini", async ({ page, spawnServe }) => {
  // #5532: /clear is a driven reset the adapter never sees, so only AoE's own clear drops that plan.
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "story-plan-cleared",
    fakeAcpScript: script(
      endTurn(planItems("plan", "Write a fix", "Add tests"), chunk("Planned.")),
      endTurn({ sessionUpdate: "plan_removed", planId: "plan" }, chunk("Checklist done.")),
      endTurn(planItems("plan", "Start over"), chunk("Replanned.")),
    ),
  });
  const strip = page.getByTestId("plan-strip");
  const progress = page.getByRole("progressbar", { name: /Plan progress/i });
  const send = async (text: string, reply?: string) => {
    const box = idleComposer(page);
    await box.fill(text);
    await box.press("Enter");
    if (reply) await expect(page.getByText(reply)).toBeVisible({ timeout: 15_000 });
  };
  const expectPlan = async (steps: number) => {
    await expect(strip).toContainText(`0/${steps}`, { timeout: 15_000 });
    await expect(progress).toHaveAccessibleName(new RegExp(`0 of ${steps} steps`), { timeout: 20_000 });
  };
  const expectNoPlan = async () => {
    await expect(strip).toHaveCount(0, { timeout: 15_000 });
    await expect(progress).toHaveCount(0, { timeout: 20_000 });
  };

  await openStructuredView(page, serve, sessionId);
  await send("plan this work", "Planned.");
  await expectPlan(2);
  await send("finish the checklist", "Checklist done.");
  await expectNoPlan();
  await send("plan again", "Replanned.");
  await expectPlan(1);
  // The composer's slash menu would take the Enter.
  expect((await postPrompt(serve.baseUrl, sessionId, "/clear")).status).toBe(202);
  await expectNoPlan();
});

test("request refusal preserves the real Native owner, retained diagnostic, and explicit retry", async ({
  page,
  spawnServe,
}) => {
  const diagnostic = "Provider refused this request";
  const continued = "The next explicit request used the same native conversation.";
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "request-error-owner",
    fakeAcpScript: script(
      {
        updates: [chunk("Partial work survives the request failure.")],
        error: {
          code: -32603,
          message: diagnostic,
          data: { errorKind: "provider_error", privateTokenMarker: "must-not-leak" },
        },
      },
      endTurn(chunk(continued)),
    ),
  });
  const xdg = serve.env.XDG_CONFIG_HOME;
  expect(xdg).toBeTruthy();
  const registry = join(appDirFor(serve.home, xdg!, resolveAoeBinary()), "acp-workers", `${sessionId}.json`);
  const owner = () => {
    const raw = readFileSync(registry, "utf8");
    const record = JSON.parse(raw) as { pid: number; runner_identity: unknown };
    const generation = raw.match(/"generation"\s*:\s*(\d+)/)?.[1];
    expect(record.pid).toBeGreaterThan(1);
    expect(record.runner_identity).toEqual(expect.any(Object));
    expect(generation).toMatch(/^\d+$/);
    return { pid: record.pid, birth: record.runner_identity, generation };
  };
  const nativePrompts = () =>
    readFileSync(join(serve.home, "fake-acp.log"), "utf8")
      .split("\n")
      .filter((line) => line.includes("session/prompt prompt="));
  type Frame = { event?: Record<string, unknown> };
  const events = async () =>
    ((await replayFrames(serve.baseUrl, sessionId)) as Frame[]).map((frame) => frame.event ?? {});
  await waitForReplayContains(serve.baseUrl, sessionId, '"AcpSessionAssigned"');
  const originalOwner = owner();
  const assigned = (await events()).flatMap((event) =>
    event.AcpSessionAssigned === undefined ? [] : [event.AcpSessionAssigned],
  );
  expect(assigned).toHaveLength(1);
  const box = await openStructuredView(page, serve, sessionId, "First explicit request");
  await waitForReplayContains(serve.baseUrl, sessionId, diagnostic);
  const failed = await events();
  const failures = failed.flatMap((event) =>
    event.PromptRuntimeError === undefined
      ? []
      : [event.PromptRuntimeError as { message: string; evidence: Record<string, unknown> }],
  );
  expect(failures).toHaveLength(1);
  expect(failures[0].message).toBe(diagnostic);
  expect(failures[0].evidence).toMatchObject({
    source: "local_prompt_result",
    operation: "prompt",
    runtime: "unknown",
    blocking_scope: "operation",
    reported_code: -32603,
  });
  expect(failures[0].evidence).not.toHaveProperty("origin");
  expect(failures[0].evidence).not.toHaveProperty("retryable");
  expect(JSON.stringify(failed)).not.toContain("must-not-leak");
  expect(failed.some((event) => event.AgentStartupError !== undefined || event.SessionContextReset !== undefined)).toBe(
    false,
  );
  expect(nativePrompts()).toHaveLength(1);
  expect(owner()).toEqual(originalOwner);
  await expect(page.getByText("Action did not complete", { exact: true })).toBeVisible();
  await expect(page.getByText(diagnostic, { exact: true })).toBeVisible();
  await expect(page.locator('[data-testid="state-card"][data-state="stopped"]')).toHaveCount(0);
  await expect(page.getByRole("heading", { name: /couldn't start in Structured view/ })).toHaveCount(0);
  await expect(box).toBeEditable();
  await page.reload();
  await expect(page.getByText(diagnostic, { exact: true })).toBeVisible();
  await expect(box).toBeEditable();
  expect(owner()).toEqual(originalOwner);
  expect(nativePrompts()).toHaveLength(1);
  const capture = test.info().outputPath("request-refusal-native-owner-retained.png");
  await page.screenshot({ path: capture, fullPage: true, animations: "disabled" });
  await test.info().attach("request-refusal-native-owner-retained", { path: capture, contentType: "image/png" });
  await box.fill("Second explicit request");
  await box.press("Enter");
  await waitForReplayContains(serve.baseUrl, sessionId, continued);
  await expect(page.getByText(continued, { exact: true })).toBeVisible();
  await expect(page.getByText("Action did not complete", { exact: true })).toHaveCount(0);
  const after = await events();
  expect(owner()).toEqual(originalOwner);
  expect(after.flatMap((event) => (event.AcpSessionAssigned === undefined ? [] : [event.AcpSessionAssigned]))).toEqual(
    assigned,
  );
  expect(after.filter((event) => event.UserPromptSent !== undefined)).toHaveLength(2);
  expect(after.filter((event) => event.PromptRuntimeError !== undefined)).toHaveLength(1);
  expect(after.some((event) => event.AgentStartupError !== undefined || event.SessionContextReset !== undefined)).toBe(
    false,
  );
  expect(nativePrompts()).toHaveLength(2);
  await test.info().attach("request-refusal-native-owner-proof", {
    body: JSON.stringify(
      { originalOwner, currentOwner: owner(), assigned, failures, nativePrompts: nativePrompts() },
      null,
      2,
    ),
    contentType: "application/json",
  });
});
