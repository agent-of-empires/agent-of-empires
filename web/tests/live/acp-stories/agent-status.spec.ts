// Agent status surfaces: rate-limit resume, plan removal, resumed children, and a refused request.

import { readFileSync, unlinkSync } from "node:fs";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { test, recordedTest, expect } from "../../helpers/liveTest";
import {
  chunk,
  endTurn,
  HOLD,
  idleComposer,
  openStructuredView,
  postPrompt,
  releaseTurn,
  replayFrames,
  script,
  startAcpSession,
  waitForReplayContains,
} from "../../helpers/acp";
import { appDirFor, fakeAcpScriptPath, resolveAoeBinary } from "../../helpers/aoeServe";
import { openReviewPane } from "../../helpers/panes";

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
  // Resume delivers the interrupted prompt on the retained native conversation.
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
    tool: "claude",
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

test("a resumed background child replaces its report in the card and Background pane after reload", async ({
  page,
  spawnServe,
}) => {
  const child = "resumed-background-child";
  const launch = "background-delegation";
  const description = "Investigate the background result";
  const firstReport = "The initial investigation found one candidate.";
  const latestReport = "The resumed investigation confirmed the final candidate.";
  const failedReport = "The candidate passed inspection before verification failed.";
  const diagnostic = "The verification service rejected the final request.";
  const stoppedReport = "The retry verified the candidate before it was stopped.";
  const childState = (
    state: "running" | "idle",
    stop = { stopReason: "end_turn" } as {
      stopReason: string;
      error?: { code: number; message: string };
    },
  ) => ({
    sessionUpdate: "subagent_update",
    sessionId: child,
    // The card and pane label a child by its roster title.
    title: description,
    description,
    state: state === "idle" ? { state, ...stop } : { state },
    capabilities: { cancel: {} },
  });
  const handBack = (messageId: string, text: string) => ({
    sessionUpdate: "session_message",
    messageId,
    senderSessionId: child,
    recipientSessionId: "$root",
    content: [{ type: "text", text }],
  });
  const childAnswer = (messageId: string, text: string) => ({
    sessionUpdate: "child_update",
    sessionId: child,
    update: { ...chunk(text), messageId },
  });
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "resumed-background-report",
    tool: "claude",
    fakeAcpScript: script(
      endTurn(
        childState("running"),
        {
          sessionUpdate: "session_message",
          messageId: launch,
          senderSessionId: "$root",
          recipientSessionId: child,
          recipientMessageId: launch,
          content: [{ type: "text", text: "Investigate the candidate in the background." }],
        },
        handBack(`${launch}:reply`, "Async agent launched successfully. (internal metadata) agentId: report-child"),
        childAnswer("first-answer", firstReport),
        childState("idle"),
        chunk("The initial background investigation is complete."),
      ),
      endTurn(
        childState("running"),
        HOLD,
        // No tool calls or hand-back message: an addressed text-only answer must replace the old completion.
        childAnswer("second-answer", latestReport),
        childState("idle"),
        chunk("The resumed background investigation is complete."),
      ),
      endTurn(
        childState("running"),
        handBack("verification-hand-back", failedReport),
        HOLD,
        childState("idle", { stopReason: "error", error: { code: -32000, message: diagnostic } }),
      ),
      endTurn(
        childState("running"),
        handBack("retry-hand-back", stoppedReport),
        HOLD,
        childState("idle", { stopReason: "cancelled" }),
      ),
    ),
  });
  type Completion = {
    tool_call_id: string;
    content: string;
    completed_at: string;
    subagent_report_id?: string;
  };
  type Roster = { session_id: string; state: string; report_id?: string; stop_reason?: string; error?: string };
  type Frame = { event?: { ToolCallCompleted?: Completion; SubagentUpdated?: { subagent: Roster } } };
  const completions = async () =>
    ((await replayFrames(serve.baseUrl, sessionId)) as Frame[]).flatMap(({ event }) =>
      event?.ToolCallCompleted?.tool_call_id === launch ? [event.ToolCallCompleted] : [],
    );
  const roster = async () =>
    ((await replayFrames(serve.baseUrl, sessionId)) as Frame[])
      .flatMap(({ event }) =>
        event?.SubagentUpdated?.subagent.session_id === child ? [event.SubagentUpdated.subagent] : [],
      )
      .at(-1);
  await page.setViewportSize({ width: 1440, height: 1000 });
  await openStructuredView(page, serve, sessionId, "Start the background investigation");
  const card = page.getByTestId("structured-view-root").locator(`[data-tool-id="${launch}"]`);
  const pane = page.locator('section[data-pane-dock="right"]').filter({ has: page.getByTestId("pane-tab-agents") });
  const paneDetail = pane.getByTestId("subagent-detail");
  const expandCard = async () => {
    const toggle = card.locator("button[aria-controls]").first();
    await expect(toggle).toBeVisible();
    if ((await toggle.getAttribute("aria-expanded")) !== "true") await toggle.click();
  };
  const expectReport = async (text: string) => {
    await expect(card.getByRole("status")).toHaveText(`${description} done`, { timeout: 15_000 });
    await expandCard();
    for (const detail of [card, paneDetail]) {
      await expect(detail.getByRole("button", { name: "Copy report", exact: true })).toBeVisible();
      await expect(detail).toContainText(text);
    }
  };
  const openBackgroundDetail = async () => {
    await openReviewPane(page, "agents");
    await page.getByTestId("pane-tab-agents").click();
    if ((await paneDetail.count()) === 0) {
      await pane.getByRole("button", { name: new RegExp(description) }).click();
    }
  };
  await expect(card).toContainText(firstReport, { timeout: 15_000 });
  await openBackgroundDetail();
  await expectReport(firstReport);
  const [first] = await completions();
  expect(first).toMatchObject({ content: firstReport, subagent_report_id: expect.any(String) });
  expect(await roster()).toMatchObject({ state: "idle", report_id: first.subagent_report_id });

  const box = idleComposer(page);
  const send = async (prompt: string) => {
    await expect(box).toBeEditable();
    await box.fill(prompt);
    await box.press("Enter");
  };
  await send("Resume the same child and finish its investigation");
  // Hold the answer until both live surfaces have consumed the resumed state, not an arbitrary delay.
  for (const detail of [card, paneDetail]) {
    await expect(detail.getByRole("status")).toHaveText(`${description} running`, { timeout: 15_000 });
  }
  expect(await roster()).not.toHaveProperty("report_id");
  releaseTurn(serve);
  await expectReport(latestReport);
  for (const detail of [card, paneDetail]) await expect(detail).not.toContainText(firstReport);
  await expect
    .poll(async () => (await completions()).map((entry) => entry.content))
    .toEqual([firstReport, latestReport]);
  const completed = await completions();
  const latest = completed[1];
  expect(latest).toMatchObject({ content: latestReport, subagent_report_id: expect.any(String) });
  expect(latest.subagent_report_id).not.toBe(first.subagent_report_id);
  expect(latest.completed_at).toEqual(expect.any(String));
  expect(Number.isFinite(Date.parse(latest.completed_at))).toBe(true);
  expect(await roster()).toMatchObject({ state: "idle", report_id: latest.subagent_report_id });

  // A full document reload discards the live React/store state and rebuilds both surfaces from the daemon.
  await page.reload();
  await expect(card).toBeVisible({ timeout: 15_000 });
  await openBackgroundDetail();
  await expectReport(latestReport);
  for (const detail of [card, paneDetail]) await expect(detail).not.toContainText(firstReport);
  // Completion provenance and the latest finish time survive replay, without ordering reports by timestamps.
  expect(await completions()).toEqual(completed);
  expect(await roster()).toMatchObject({ state: "idle", report_id: latest.subagent_report_id });

  const expectOutput = async (status: "running" | "failed" | "stopped", report: string, absent: string[]) => {
    await expandCard();
    for (const detail of [card, paneDetail]) {
      await expect(detail.getByRole("status")).toHaveText(`${description} ${status}`, { timeout: 15_000 });
      // Scope to the Output body so a collapsed card or pane summary alone cannot satisfy this.
      const output = detail.getByText("Output", { exact: true }).locator("xpath=../following-sibling::div[1]");
      await expect(output.getByText(report, { exact: true })).toBeVisible();
      if (status === "failed") await expect(output.getByText(diagnostic, { exact: true })).toBeVisible();
      for (const text of absent) await expect(detail).not.toContainText(text);
    }
  };
  const captureProof = async (stage: "active" | "error" | "stopped") => {
    await card.scrollIntoViewIfNeeded();
    const name = `resumed-background-hand-back-${stage}`;
    const path = test.info().outputPath(`${name}.png`);
    await page.screenshot({ path, animations: "disabled" });
    await test.info().attach(name, { path, contentType: "image/png" });
  };
  const stageHandBack = async (prompt: string, report: string, absent: string[]) => {
    // The fake does not consume the release file. The last terminal has arrived, so re-arm before prompting.
    unlinkSync(`${fakeAcpScriptPath(serve.home)}.release`);
    await send(prompt);
    await expect.poll(async () => (await completions()).at(-1)?.content).toBe(report);
    await expect.poll(roster).toMatchObject({ state: "running", report_id: expect.any(String) });
    await expectOutput("running", report, absent);
  };

  const earlierReports = [firstReport, latestReport];
  await stageHandBack("Resume verification and hand back the findings", failedReport, [...earlierReports, diagnostic]);
  await captureProof("active");
  // Both surfaces have shown the active report; only now may the terminal update arrive.
  releaseTurn(serve);
  await expect.poll(roster).toMatchObject({ state: "idle", stop_reason: "error", error: diagnostic });
  await expectOutput("failed", failedReport, earlierReports);
  await captureProof("error");

  const replaced = [...earlierReports, failedReport, diagnostic];
  await stageHandBack("Retry verification and hand back before stopping", stoppedReport, replaced);
  releaseTurn(serve);
  await expect.poll(roster).toMatchObject({ state: "idle", stop_reason: "cancelled" });
  await expectOutput("stopped", stoppedReport, replaced);
  await captureProof("stopped");
});

recordedTest(
  "request refusal preserves the real Native owner, retained diagnostic, and explicit retry",
  async ({ page, spawnServe }) => {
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
    expect(
      failed.some((event) => event.AgentStartupError !== undefined || event.SessionContextReset !== undefined),
    ).toBe(false);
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
    expect(
      after.flatMap((event) => (event.AcpSessionAssigned === undefined ? [] : [event.AcpSessionAssigned])),
    ).toEqual(assigned);
    expect(after.filter((event) => event.UserPromptSent !== undefined)).toHaveLength(2);
    expect(after.filter((event) => event.PromptRuntimeError !== undefined)).toHaveLength(1);
    expect(
      after.some((event) => event.AgentStartupError !== undefined || event.SessionContextReset !== undefined),
    ).toBe(false);
    expect(nativePrompts()).toHaveLength(2);
    await test.info().attach("request-refusal-native-owner-proof", {
      body: JSON.stringify(
        { originalOwner, currentOwner: owner(), assigned, failures, nativePrompts: nativePrompts() },
        null,
        2,
      ),
      contentType: "application/json",
    });
  },
);
