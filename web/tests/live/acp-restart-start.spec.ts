// Restarting a Structured view start that is stuck after the handshake, from the startup line.

import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { test, expect } from "../helpers/liveTest";
import { listSessions, waitForSessions } from "../helpers/aoeServe";
import { replayJson } from "../helpers/acp";
import { showMoreOptions } from "../helpers/wizard";

test("Restart on the startup line replaces a start stuck in session/new, again if the replacement stalls too", async ({
  page,
  spawnServe,
}) => {
  let marker = "";
  let debugLog = "";
  const serve = await spawnServe({
    acp: true,
    extraEnv: (home) => ({
      FAKE_ACP_STALL_NEW: (marker = join(home, "stall-new")),
      FAKE_ACP_STALL_NEW_TIMES: "2",
      FAKE_ACP_DEBUG_LOG: (debugLog = join(home, "fake-acp.log")),
    }),
  });
  const PROMPT = "typed during the stalled start";
  const stalls = () => (existsSync(marker) ? readFileSync(marker, "utf8").split("\n").length - 1 : 0);
  const deliveries = () =>
    existsSync(debugLog)
      ? readFileSync(debugLog, "utf8")
          .split("\n")
          .filter((l) => l.includes("session/prompt") && l.includes(PROMPT)).length
      : 0;
  await page.clock.install();
  await page.goto(serve.baseUrl);
  await page.getByRole("button", { name: "New session", exact: true }).first().click();
  const wizard = page.getByTestId("session-wizard");
  await wizard.getByTestId("wizard-project-row").click();
  await wizard.getByRole("button", { name: "Scratch", exact: true }).click();
  await showMoreOptions(page);
  await expect(wizard.getByRole("radio", { name: "Structured view" })).toBeChecked({ timeout: 10_000 });
  const hello = page
    .waitForEvent("websocket", (ws) => ws.url().includes("/acp/ws"))
    .then((ws) => ws.waitForEvent("framereceived"));
  await wizard.getByRole("button", { name: /Launch session/ }).click();
  const [session] = await waitForSessions(serve.baseUrl);

  const line = page.getByTestId("startup-wait-line");
  await expect(line).toBeVisible({ timeout: 15_000 });
  await expect.poll(stalls, { timeout: 15_000 }).toBe(1);
  const restart = line.getByRole("button", { name: "Restart Claude Code" });
  await expect(restart).toHaveCount(0);
  await hello;

  // The clock is paused around restart. A transient list row can hide the line
  // without resetting its elapsed time, so allow polls while waiting for it.
  const whilePolling = async (check: () => Promise<void>) => {
    await expect(async () => {
      await page.clock.runFor(1_000);
      await check();
    }).toPass({ timeout: 15_000 });
  };
  // Let list polling continue while one actual click waits for actionability.
  const clickRestart = async () => {
    await page.clock.resume();
    try {
      await restart.click();
    } finally {
      await page.clock.pauseAt(await page.evaluate(() => Date.now() + 1_000));
    }
  };
  const waitForRestartOffer = async () => {
    await expect(async () => {
      const [list] = await Promise.all([
        page.waitForResponse((r) => r.url().endsWith("/api/sessions?state=untrashed"), { timeout: 2_000 }),
        page.clock.fastForward(3_000),
      ]);
      const { sessions } = (await list.json()) as { sessions: { id: string; acp_worker_state?: string }[] };
      expect(sessions.find((s) => s.id === session!.id)?.acp_worker_state).toBe("running");
    }).toPass({ timeout: 15_000 });
    await whilePolling(() => expect(line).toBeVisible({ timeout: 500 }));
    await page.clock.fastForward(31_000);
    await whilePolling(() => expect(restart).toBeVisible({ timeout: 500 }));
  };

  // The line says the composer is open; a prompt the daemon accepts now is carried across a restart.
  const composer = page.locator('textarea[name="input"]');
  await composer.fill(PROMPT);
  // The response proves the daemon took the prompt before Restart.
  const admitted = page.waitForResponse(
    (r) => r.url().endsWith("/acp/prompt") && r.request().postDataJSON()?.text === PROMPT,
  );
  await composer.press("Enter");
  const admission = await admitted;
  expect(admission.status(), await admission.text()).toBe(202);
  const dispatch = (await admission.json()) as { disposition?: string; queued_id?: string };
  expect(dispatch.disposition).toBe("sent");
  expect(dispatch.queued_id).toBeUndefined();

  await waitForRestartOffer();
  // Freeze the page clock so the replacement's line cannot reach 30 s on its own before the checks below.
  await page.clock.pauseAt(await page.evaluate(() => Date.now() + 1_000));
  const restarted = page.waitForResponse((r) => r.url().endsWith("/acp/restart") && r.request().method() === "POST");
  await clickRestart();
  const res = await restarted;
  expect(res.request().postDataJSON()).toEqual({});
  expect(res.status(), await res.text()).toBe(200);

  // The replacement is stuck as well.
  await expect.poll(stalls, { timeout: 30_000 }).toBe(2);
  await whilePolling(() => expect(line).toBeVisible({ timeout: 500 }));
  await expect(page.locator('[data-testid="state-card"][data-state="stopped"]')).toHaveCount(0);
  await expect(restart).toHaveCount(0);
  // The previous start crossed 0:30. This replacement's clock must have reset,
  // even if reaching the next list poll advanced it a few seconds.
  await expect(line.getByTestId("startup-wait-elapsed")).toHaveText(/^0:[012]\d$/);
  await waitForRestartOffer();
  const again = page.waitForResponse((r) => r.url().endsWith("/acp/restart") && r.request().method() === "POST");
  await clickRestart();
  expect((await again).status()).toBe(200);

  await expect
    .poll(async () => (await listSessions(serve.baseUrl)).find((s) => s.id === session!.id)?.acp_worker_state, {
      timeout: 30_000,
    })
    .toBe("running");
  // Live updates render on the next frame, and the paused clock runs none.
  await whilePolling(() => expect(line).toBeHidden({ timeout: 500 }));
  // The cancelled start reports before the restarted one can run, so the log already holds any error it published.
  expect(await replayJson(serve.baseUrl, session!.id)).not.toContain("AgentStartupError");
  await expect(page.getByTestId("startup-error-banner")).toHaveCount(0);
  const status = (await listSessions(serve.baseUrl)).find((s) => s.id === session!.id)?.status;
  expect(status).not.toBe("error");
  await expect(page.getByText(PROMPT)).toBeVisible();
  await expect(composer).toBeEnabled();
  // The prompt accepted during the stalled start reaches the replacement once, with no resend.
  const isPromptSent = (e: Record<string, unknown>) =>
    (e.UserPromptSent as { text?: string } | undefined)?.text === PROMPT;
  const stoppedReason = (e: Record<string, unknown>) => (e.Stopped as { reason?: string } | undefined)?.reason;
  const readLog = async () =>
    (JSON.parse(await replayJson(serve.baseUrl, session!.id)) as { event: Record<string, unknown> }[]).map(
      ({ event }) => event,
    );
  await expect
    .poll(
      async () => {
        const log = await readLog();
        const sent = log.findIndex(isPromptSent);
        return sent >= 0 && log.some((e, i) => i > sent && stoppedReason(e) === "prompt_complete");
      },
      { timeout: 15_000 },
    )
    .toBe(true);
  const log = await readLog();
  const sent = log.findIndex(isPromptSent);
  const done = log.findIndex((e, i) => i > sent && stoppedReason(e) === "prompt_complete");
  expect(log.filter(isPromptSent)).toHaveLength(1);
  expect(log.slice(sent, done).map(stoppedReason)).not.toContain("user_stopped");
  expect(deliveries()).toBe(1);
});
