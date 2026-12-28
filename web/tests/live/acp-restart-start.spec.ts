// Recovery for interrupted and stalled Structured view starts.

import { spawnSync } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { recordedTest, expect } from "../helpers/liveTest";
import {
  appDirFor,
  fakeAcpScriptPath,
  listSessions,
  resolveAoeBinary,
  seedSessionViaAoeAdd,
  waitForSessions,
} from "../helpers/aoeServe";
import {
  chunk,
  endTurn,
  openSession,
  postAcp,
  replayFrames,
  replayJson,
  sessionIdByTitle,
  spawnAcpAgent,
  startAcpSession,
  waitForAcpReady,
  waitForReplayContains,
} from "../helpers/acp";
import { showMoreOptions } from "../helpers/wizard";

recordedTest(
  "Interrupted saved-conversation start shows Retry same, Start fresh, and why messages cannot be sent",
  async ({ page, spawnServe }, info) => {
    const title = "Interrupted conversation start";
    const nativeId = "11111111-1111-4111-8111-111111111111";
    const reply = "The conversation is ready again.";
    const serve = await spawnServe({
      acp: true,
      fakeAcpScript: { holdInitialize: true, turns: [endTurn(chunk(reply))] },
      seedFn: (seed) => {
        const store = join(seed.home, "claude-store");
        seedSessionViaAoeAdd({
          title,
          tool: "claude",
          prepare: (project) => {
            const transcripts = join(store, "projects", project.replace(/[^a-zA-Z0-9-]/g, "-"));
            mkdirSync(transcripts, { recursive: true });
            writeFileSync(join(transcripts, `${nativeId}.jsonl`), "{}\n");
          },
        })(seed);
        const pinned = spawnSync(resolveAoeBinary(), ["session", "set-session-id", title, nativeId, "--store", store], {
          env: seed.env,
          encoding: "utf8",
        });
        expect(pinned.status, pinned.stderr).toBe(0);
      },
    });
    const sessionId = await sessionIdByTitle(serve.baseUrl, title);
    const agentLog = join(serve.home, "fake-acp.log");
    const readAgentLog = () => (existsSync(agentLog) ? readFileSync(agentLog, "utf8") : "");
    const enabled = await postAcp(serve.baseUrl, sessionId, "/enable");
    expect(enabled.ok, await enabled.text()).toBe(true);
    await expect.poll(readAgentLog, { timeout: 15_000 }).toContain("initialize held");
    // Crash before session/load is issued. Reload the real dashboard only after the Daemon is back.
    const exited = once(serve.proc, "exit", { signal: AbortSignal.timeout(10_000) });
    expect(serve.proc.kill("SIGKILL")).toBe(true);
    await exited;
    writeFileSync(`${fakeAcpScriptPath(serve.home)}.initialize-release`, "");
    await serve.restart();

    await openSession(page, serve, sessionId);
    const recovery = page.getByTestId("conversation-recovery-line");
    const retry = recovery.getByRole("button", { name: "Retry same", exact: true });
    const fresh = recovery.getByRole("button", { name: "Start fresh", exact: true });
    const reason = "Messages can't be sent until the conversation is ready.";
    await expect(recovery).toContainText(
      "The agent could not open this conversation. Your messages are saved. Retry same, or start fresh without the earlier context.",
      { timeout: 15_000 },
    );
    await expect(retry).toBeEnabled();
    await expect(fresh).toBeEnabled();
    await expect(page.getByTestId("composer-reason")).toHaveCount(0);
    const composer = page.locator('textarea[name="input"]');
    await expect(composer).toBeDisabled();
    await expect(composer).toHaveAttribute("placeholder", reason);
    await expect(page.getByRole("button", { name: reason, exact: true })).toBeDisabled();
    await info.attach("interrupted-start-retry-start-fresh-composer", {
      body: await page.screenshot({ fullPage: true, animations: "disabled" }),
      contentType: "image/png",
    });

    await fresh.click();
    const dialog = page.getByRole("dialog", { name: "Start fresh?" });
    await expect(dialog).toContainText("Your saved messages stay visible");
    await dialog.getByRole("button", { name: "Cancel" }).click();

    const retried = page.waitForResponse(
      (response) =>
        response.url().endsWith(`/api/sessions/${sessionId}/acp/restart`) && response.request().method() === "POST",
    );
    await retry.click();
    const response = await retried;
    expect(response.status(), await response.text()).toBe(200);
    const request = response.request().postDataJSON();
    expect(request).toMatchObject({ recovery: { action: "same", revision: expect.any(Array) } });
    expect(request.recovery.revision).toHaveLength(32);
    await waitForAcpReady(serve.baseUrl, sessionId, 30_000, serve.home);
    await expect(recovery).toBeHidden();
    await expect(page.getByTestId("composer-reason")).toHaveCount(0);
    await composer.fill("Continue in the same conversation.");
    await page.getByRole("button", { name: "Send message", exact: true }).click();
    await expect(page.getByText(reply, { exact: true })).toBeVisible();
    const log = readAgentLog();
    expect(log.match(/handleRequest method=session\/load/g)).toHaveLength(1);
    expect(log).not.toMatch(/handleRequest method=session\/new/);
  },
);

recordedTest("Retry same reopens the saved conversation after a refused Load", async ({ page, spawnServe }, info) => {
  const savedReply = "This message stays in the saved conversation.";
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "Retry a saved conversation",
    tool: "claude",
    fakeAcpScript: { refuseFirstLoad: true, turns: [endTurn(chunk(savedReply))] },
  });
  const currentSid = async () => (await listSessions(serve.baseUrl)).find((s) => s.id === sessionId)?.acp_session_id;
  await expect.poll(currentSid).toEqual(expect.any(String));
  const savedSid = await currentSid();
  expect(savedSid).toBeTruthy();

  const prompt = await postAcp(serve.baseUrl, sessionId, "/prompt", { text: "Remember the conversation context." });
  expect(prompt.status, await prompt.text()).toBe(202);
  await waitForReplayContains(serve.baseUrl, sessionId, [savedReply, "prompt_complete"], { mode: "all" });

  await openSession(page, serve, sessionId);
  const composer = page.locator('textarea[name="input"]');
  const send = page.getByRole("button", { name: "Send message", exact: true });
  const draft = "Continue only after the saved conversation opens.";
  await composer.fill(draft);
  await expect(send).toBeEnabled();

  const stopped = await fetch(`${serve.baseUrl}/api/sessions/${sessionId}/acp`, { method: "DELETE" });
  expect(stopped.status, await stopped.text()).toBe(204);
  await spawnAcpAgent(serve.baseUrl, sessionId);

  await expect(page.getByRole("region", { name: "Structured view startup error" })).toContainText(
    "adapter refused to open the saved conversation",
    { timeout: 15_000 },
  );
  const recovery = page.getByTestId("conversation-recovery-line");
  const retry = recovery.getByRole("button", { name: "Retry same", exact: true });
  await expect(retry).toBeEnabled({ timeout: 15_000 });
  await expect(recovery).toContainText("The agent could not open this conversation. Your messages are saved.");
  await expect(recovery.getByRole("button", { name: "Start fresh", exact: true })).toBeEnabled();
  await expect(page.getByText(savedReply, { exact: true })).toBeVisible();
  await expect(composer).toHaveValue(draft);
  await expect(composer).toBeDisabled();
  await expect(
    page.getByRole("button", { name: "Messages can't be sent until the conversation is ready.", exact: true }),
  ).toBeDisabled();
  const refused = await postAcp(serve.baseUrl, sessionId, "/prompt", { text: draft });
  expect(refused.status, await refused.text()).toBe(409);
  const queue = await fetch(`${serve.baseUrl}/api/sessions/${sessionId}/queue`);
  expect(queue.status).toBe(200);
  expect(await queue.json()).toEqual([]);
  const refusedSid = await currentSid();
  expect(refusedSid).toBe(savedSid);
  await info.attach("refused-load-retry-same", { body: await page.screenshot(), contentType: "image/png" });

  // Keep the failed attempt in history, but wait only on failures from this retry.
  const refusedFrontier = (await replayFrames(serve.baseUrl, sessionId)).reduce<number>((cursor, frame) => {
    const seq = (frame as { seq?: number } | null)?.seq;
    return typeof seq === "number" ? Math.max(cursor, seq) : cursor;
  }, 0);
  const restarted = page.waitForResponse(
    (r) => r.url().endsWith(`/api/sessions/${sessionId}/acp/restart`) && r.request().method() === "POST",
  );
  await retry.click();
  const response = await restarted;
  expect(response.status(), await response.text()).toBe(200);
  const request = response.request().postDataJSON();
  expect(request).toMatchObject({ recovery: { action: "same", revision: expect.any(Array) } });
  expect(request.recovery.revision).toHaveLength(32);
  await expect(recovery).toBeHidden();
  await expect(page.getByText(savedReply, { exact: true })).toBeVisible();

  await waitForAcpReady(serve.baseUrl, sessionId, 30_000, serve.home, refusedFrontier);
  await expect(composer).toHaveValue(draft);
  await expect(send).toBeEnabled();
  const loadedSid = await currentSid();
  expect(loadedSid).toBe(savedSid);
  const agentLog = readFileSync(join(serve.home, "fake-acp.log"), "utf8");
  expect(agentLog.match(/handleRequest method=session\/new id=/g)).toHaveLength(1);
  const loads = agentLog.match(/session\/load (?:refused|accepted) sessionId=[^\s]+/g);
  expect(loads).toEqual([`session/load refused sessionId=${savedSid}`, `session/load accepted sessionId=${savedSid}`]);
  await info.attach("refused-load-retry-same-proof", {
    body: JSON.stringify({ savedSid, refusedSid, loadedSid, loads, request }, null, 2),
    contentType: "application/json",
  });
});

recordedTest(
  "Restart on the startup line replaces a start stuck in session/new, again if the replacement stalls too",
  async ({ page, spawnServe }, info) => {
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
    const deliveries = (text = PROMPT) =>
      existsSync(debugLog)
        ? readFileSync(debugLog, "utf8")
            .split("\n")
            .filter((l) => l.includes("session/prompt") && l.includes(text)).length
        : 0;
    const snapshots = new Map<string, Record<string, unknown>>();
    page.on("websocket", (socket) => {
      if (!new URL(socket.url()).pathname.endsWith("/acp/ws")) return;
      socket.on("framereceived", ({ payload }) => {
        const frame = JSON.parse(payload.toString()) as {
          kind: string;
          session_id: string;
          state: Record<string, unknown>;
        };
        if (frame.kind === "reduced_state") snapshots.set(frame.session_id, frame.state);
      });
    });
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
    const queueUrl = `${serve.baseUrl}/api/sessions/${session!.id}/queue`;
    const readQueue = async () => {
      const response = await fetch(queueUrl);
      const body = await response.text();
      expect(response.status, body).toBe(200);
      return JSON.parse(body);
    };
    const registry = join(
      appDirFor(serve.home, serve.env.XDG_CONFIG_HOME!, resolveAoeBinary()),
      "acp-workers",
      `${session!.id}.json`,
    );
    const owner = () => {
      const raw = readFileSync(registry, "utf8");
      const { pid, runner_identity: birth } = JSON.parse(raw) as { pid: number; runner_identity: unknown };
      // The epoch is a u64; do not compare JSON.parse's rounded numbers.
      const generation = raw.match(/"generation"\s*:\s*(\d+)/)?.[1];
      expect(pid).toBeGreaterThan(1);
      expect(birth).toEqual(expect.any(Object));
      expect(generation).toMatch(/^\d+$/);
      return { process: { pid, birth }, generation };
    };

    const line = page.getByTestId("startup-wait-line");
    await expect(line).toBeVisible({ timeout: 15_000 });
    await expect.poll(stalls, { timeout: 15_000 }).toBe(1);
    const originalOwner = owner();
    const restart = line.getByTestId("startup-wait-restart");
    await expect(restart).toHaveCount(0);
    await hello;

    // A transient list row can hide the line without resetting its elapsed time.
    // Keep polling while the page clock is paused.
    const whilePolling = async (check: () => Promise<void>) => {
      await expect(async () => {
        await page.clock.runFor(1_000);
        await check();
      }).toPass({ timeout: 15_000 });
    };
    const confirmFresh = async () => {
      // Let list polling continue while the action waits for the line to reappear.
      await page.clock.resume();
      await restart.click();
      await expect(page.getByRole("dialog", { name: "Start fresh?" })).toContainText("Unsent messages stay queued.");
      const [response] = await Promise.all([
        page.waitForResponse(
          (r) => r.url().endsWith(`/api/sessions/${session!.id}/acp/restart`) && r.request().method() === "POST",
        ),
        (async () => {
          await page.getByTestId("startup-fresh-confirm").click();
          // Freeze before waiting for the response so the replacement cannot age past 0:30.
          await page.clock.pauseAt(await page.evaluate(() => Date.now() + 1_000));
        })(),
      ]);
      return response;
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
      await whilePolling(() => expect(restart).toBeEnabled({ timeout: 500 }));
    };

    // The daemon can admit a prompt to this start without granting native input yet.
    await expect
      .poll(() => snapshots.get(session!.id), { timeout: 15_000 })
      .toMatchObject({
        connection_ready: false,
        connection_unavailable: null,
        prompt_wake_eligible: true,
        host_prompt_intent: null,
      });
    const composer = page.locator('textarea[name="input"]');
    await composer.fill(PROMPT);
    await expect(page.getByRole("button", { name: "Sends when Claude Code is ready.", exact: true })).toBeEnabled();
    // Stop and the caption are optimistic; the response proves the daemon took the prompt before Restart.
    const admitted = page.waitForResponse(
      (r) =>
        r.url().endsWith(`/api/sessions/${session!.id}/acp/prompt`) &&
        r.request().method() === "POST" &&
        r.request().postDataJSON()?.text === PROMPT,
    );
    await composer.press("Enter");
    const admission = await admitted;
    expect(admission.status(), await admission.text()).toBe(202);
    const dispatch = (await admission.json()) as { disposition?: string; queued_id?: string };
    expect(dispatch.disposition).toBe("sent");
    expect(dispatch.queued_id).toBeUndefined();
    expect(owner()).toEqual(originalOwner);
    const stopButton = page.getByRole("button", { name: "Stop", exact: true });
    await expect(stopButton).toBeVisible();
    expect(deliveries()).toBe(0);

    // Initial Creation has only the host-intent slot, not durable queue admission.
    expect(await readQueue()).toEqual([]);
    await waitForRestartOffer();
    const res = await confirmFresh();
    const firstRecovery = res.request().postDataJSON();
    expect(firstRecovery).toMatchObject({ recovery: { action: "fresh", revision: expect.any(Array) } });
    expect(firstRecovery.recovery.revision).toHaveLength(32);
    expect(res.status(), await res.text()).toBe(200);

    // The replacement is stuck as well.
    await expect.poll(stalls, { timeout: 30_000 }).toBe(2);
    const replacementOwner = owner();
    expect(replacementOwner.process).not.toEqual(originalOwner.process);
    expect(replacementOwner.generation).not.toEqual(originalOwner.generation);
    await whilePolling(() => expect(line).toBeVisible({ timeout: 500 }));
    await expect(page.locator('[data-testid="state-card"][data-state="stopped"]')).toHaveCount(0);
    await expect(restart).toHaveCount(0);
    // The replacement starts a new clock, even if reaching the next list poll advanced it a few seconds.
    await expect(line.getByTestId("startup-wait-elapsed")).toHaveText(/^0:[012]\d$/);
    expect(deliveries()).toBe(0);
    // The carried Send still is not a queue row. The admitted replacement can
    // independently accept a durable follow-up while its native New is in flight.
    expect(await readQueue()).toEqual([]);
    const queued = { id: "stalled-start-follow-up", text: "Follow up after the stalled start." };
    const enqueue = await fetch(queueUrl, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(queued),
    });
    const queuedBody = await enqueue.text();
    expect(enqueue.status, queuedBody).toBe(200);
    expect(JSON.parse(queuedBody)).toMatchObject(queued);
    const queueOnReplacement = await readQueue();
    expect(queueOnReplacement).toMatchObject([queued]);
    await waitForRestartOffer();
    const second = await confirmFresh();
    await page.clock.resume();
    expect(second.status(), await second.text()).toBe(200);
    const secondRecovery = second.request().postDataJSON();
    expect(secondRecovery).toMatchObject({ recovery: { action: "fresh", revision: expect.any(Array) } });
    expect(secondRecovery.recovery.revision).toHaveLength(32);
    expect(secondRecovery.recovery.revision).not.toEqual(firstRecovery.recovery.revision);

    await expect
      .poll(async () => (await listSessions(serve.baseUrl)).find((s) => s.id === session!.id)?.acp_worker_state, {
        timeout: 30_000,
      })
      .toBe("running");
    await expect(line).toBeHidden({ timeout: 15_000 });
    // The cancelled start reports before the restarted one can run, so the log already holds any error it published.
    expect(await replayJson(serve.baseUrl, session!.id)).not.toContain("AgentStartupError");
    await expect(page.getByTestId("startup-error-banner")).toHaveCount(0);
    const status = (await listSessions(serve.baseUrl)).find((s) => s.id === session!.id)?.status;
    expect(status).not.toBe("error");
    await expect(page.getByText(PROMPT)).toBeVisible();
    await expect(composer).toBeEnabled();
    await waitForAcpReady(serve.baseUrl, session!.id);
    const finalOwner = owner();
    expect(finalOwner.process).not.toEqual(replacementOwner.process);
    expect(finalOwner.generation).not.toEqual(replacementOwner.generation);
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
    await expect.poll(() => deliveries(queued.text), { timeout: 15_000 }).toBe(1);
    await info.attach("repeated-stalled-start-prompt-proof", {
      body: JSON.stringify(
        {
          queueOnReplacement,
          carriedPromptDeliveries: deliveries(),
          queuedPromptDeliveries: deliveries(queued.text),
        },
        null,
        2,
      ),
      contentType: "application/json",
    });
  },
);
