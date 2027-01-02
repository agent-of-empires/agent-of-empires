import { createServer } from "node:http";
import { readFileSync, renameSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { appDirFor, resolveAoeBinary, seedSessionViaAoeAdd, waitForSessions } from "../helpers/aoeServe";
import { test, recordedTest, expect, type ServeHandle } from "../helpers/liveTest";
import {
  HOLD,
  chunk,
  spawnAcpAgentAndWait,
  endTurn,
  openSession,
  openStructuredView,
  postAcp,
  releaseTurn,
  replayFrames,
  script,
  sessionIdByTitle,
  startAcpSession,
  waitForAcpReady,
  waitForReplayContains,
} from "../helpers/acp";

type Prompt = { text: string; prompt_id: string; queued_prompt_id?: string };

/** The proxy consumes the Daemon's response before closing the Client connection. */
async function loseAcceptedResponse(send: () => Promise<Response>) {
  let status: number | undefined;
  const proxy = createServer((_req, res) => {
    void (async () => {
      const upstream = await send();
      status = upstream.status;
      await upstream.arrayBuffer();
      res.destroy();
    })().catch(() => res.writeHead(502).end());
  });
  await new Promise<void>((resolve) => proxy.listen(0, "127.0.0.1", resolve));
  try {
    const addr = proxy.address();
    if (!addr || typeof addr === "string") throw new Error("proxy must bind a TCP port");
    await expect(fetch(`http://127.0.0.1:${addr.port}`, { method: "POST" })).rejects.toThrow();
    expect(status).toBe(202);
  } finally {
    await new Promise<void>((resolve) => proxy.close(() => resolve()));
  }
}

function driver(serve: ServeHandle, sessionId: string) {
  const url = `${serve.baseUrl}/api/sessions/${sessionId}/queue`;
  return {
    prompt: (body: Prompt) => postAcp(serve.baseUrl, sessionId, "/prompt", body),
    queue: async () => {
      const response = await fetch(url);
      expect(response.ok).toBe(true);
      return (await response.json()) as { id: string; text: string; held?: boolean }[];
    },
    enqueue: (id: string, text: string) =>
      fetch(url, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ id, text }),
      }),
    remove: (id: string) => fetch(`${url}/${id}`, { method: "DELETE" }),
    clear: (ids: string[]) =>
      fetch(url, {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ remove_ids: ids }),
      }),
    edit: (id: string, text: string) =>
      fetch(`${url}/${id}`, {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ text }),
      }),
  };
}

function agentPrompts(serve: ServeHandle) {
  return readFileSync(join(serve.home, "fake-acp.log"), "utf8")
    .split("\n")
    .flatMap((line) => {
      const payload = line.split("session/prompt prompt=")[1];
      if (!payload) return [];
      const blocks = JSON.parse(payload) as { type: string; text?: string }[];
      return [
        blocks
          .filter((b) => b.type === "text")
          .map((b) => b.text)
          .join(""),
      ];
    });
}

async function waitForIdle(serve: ServeHandle, sessionId: string, promptId: string) {
  type Frame = { event?: { UserPromptSent?: { prompt_id?: string }; Stopped?: { reason?: string } } };
  await expect
    .poll(async () => {
      const frames = (await replayFrames(serve.baseUrl, sessionId)) as Frame[];
      const sent = frames.findIndex((f) => f.event?.UserPromptSent?.prompt_id === promptId);
      return sent >= 0 && frames.slice(sent + 1).some((f) => f.event?.Stopped?.reason === "prompt_complete");
    })
    .toBe(true);
}

test("restoring a missing project lets Start retry the same conversation choice", async ({ spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "Retry after missing project",
    fakeAcpScript: script(endTurn(chunk("project restored"))),
  });
  const establishmentCalls = () =>
    Array.from(
      readFileSync(join(serve.home, "fake-acp.log"), "utf8").matchAll(
        /\bhandleRequest method=(session\/(?:new|load))\b/g,
      ),
      (match) => match[1],
    );
  const stopped = await fetch(`${serve.baseUrl}/api/sessions/${sessionId}/acp`, { method: "DELETE" });
  expect(stopped.status, await stopped.text()).toBe(204);
  expect(establishmentCalls()).toEqual(["session/new"]);
  const project = join(serve.home, "project");
  const parked = `${project}-parked`;
  renameSync(project, parked);
  try {
    const failed = await postAcp(serve.baseUrl, sessionId, "/spawn", {});
    const reason = await failed.text();
    expect(failed.status, reason).toBe(500);
    expect(reason).toContain(project);
    expect(establishmentCalls()).toEqual(["session/new"]);
  } finally {
    renameSync(parked, project);
  }

  await waitForReplayContains(serve.baseUrl, sessionId, "project path no longer exists");
  const failedFrontier = (await replayFrames(serve.baseUrl, sessionId)).reduce<number>((cursor, frame) => {
    const seq = (frame as { seq?: number } | null)?.seq;
    return typeof seq === "number" ? Math.max(cursor, seq) : cursor;
  }, 0);
  const retried = await postAcp(serve.baseUrl, sessionId, "/spawn", {});
  expect(retried.status, await retried.text()).toBe(200);
  await waitForAcpReady(serve.baseUrl, sessionId, 30_000, serve.home, failedFrontier);
  const api = driver(serve, sessionId);
  expect((await api.prompt({ prompt_id: "after-restore", text: "start after restoring the project" })).status).toBe(
    202,
  );
  await waitForReplayContains(serve.baseUrl, sessionId, "project restored");
  expect(establishmentCalls()).toEqual(["session/new", "session/load"]);
  expect(agentPrompts(serve)).toEqual(["start after restoring the project"]);
});

test("a lost prompt reply leaves one busy queue row and the drained ID cannot come back", async ({ spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "idempotent-busy",
    fakeAcpScript: script(endTurn(chunk("held turn"), HOLD), endTurn(chunk("drain completed"))),
  });
  const api = driver(serve, sessionId);
  expect((await api.prompt({ prompt_id: "start", text: "start busy turn" })).status).toBe(202);
  await waitForReplayContains(serve.baseUrl, sessionId, "held turn");

  const body = { prompt_id: "busy", text: "only one queued follow-up" };
  await loseAcceptedResponse(() => api.prompt(body));
  expect((await api.edit(body.prompt_id, "edited before replay")).status).toBe(204);
  const replays = await Promise.all([api.prompt(body), api.prompt(body)]);
  expect(replays.map((res) => res.status)).toEqual([202, 202]);
  expect(await api.queue()).toMatchObject([{ id: body.prompt_id, text: "edited before replay" }]);

  releaseTurn(serve);
  await waitForReplayContains(serve.baseUrl, sessionId, "drain completed");
  await expect.poll(api.queue).toEqual([]);
  expect(agentPrompts(serve)).toEqual(["start busy turn", "edited before replay"]);
  expect(await (await api.prompt(body)).json()).toMatchObject({ disposition: "replayed", outcome: "delivered" });
  expect(await (await api.enqueue(body.prompt_id, body.text)).json()).toEqual({ id: body.prompt_id, delivered: true });
  expect(await api.queue()).toEqual([]);
  const witness = { prompt_id: "witness", text: "after the drain" };
  expect((await api.prompt(witness)).status).toBe(202);
  await waitForIdle(serve, sessionId, witness.prompt_id);
  expect(agentPrompts(serve)).toEqual(["start busy turn", "edited before replay", witness.text]);
});

recordedTest(
  "an expired queue attachment explains the rejection and lets the next prompt run",
  async ({ page, spawnServe }, testInfo) => {
    const { serve, sessionId } = await startAcpSession(spawnServe, {
      title: "Expired attachment",
      fakeAcpScript: {
        ...script(endTurn(chunk("First task is running."), HOLD), endTurn(chunk("The next task completed."))),
        promptCapabilities: { image: true },
      },
    });
    const first = "Start the first task";
    const expired = "Summarize the attached image";
    const next = "Continue with the next task";
    await openStructuredView(page, serve, sessionId, first);
    await expect(page.getByText("First task is running.", { exact: true })).toBeVisible();

    const result = await postAcp(serve.baseUrl, sessionId, "/prompt", {
      prompt_id: "expires",
      text: expired,
      attachments: [
        {
          kind: "image",
          mime_type: "image/png",
          name: "reference.png",
          data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
        },
      ],
    });
    expect(result.status).toBe(202);
    const queued = (await result.json()) as { disposition: string; queued_id: string };
    expect(queued).toMatchObject({ disposition: "queued", queued_id: expect.any(String) });
    const api = driver(serve, sessionId);
    expect((await api.enqueue("next", next)).status).toBe(200);
    expect(await api.queue()).toMatchObject([{ text: expired }, { text: next }]);
    await expect(page.getByText(next, { exact: true })).toBeVisible();

    // Simulate retention expiry of just this blob, without waiting for its TTL.
    const appDir = appDirFor(serve.home, serve.env.XDG_CONFIG_HOME!, resolveAoeBinary());
    const db = new DatabaseSync(join(appDir, "acp_events.db"));
    try {
      db.exec("PRAGMA busy_timeout = 3000");
      const removed = db.prepare("DELETE FROM acp_pending_attachments WHERE session_id = ? AND ref_id = ?");
      expect(removed.run(sessionId, queued.queued_id).changes).toBe(1);
    } finally {
      db.close();
    }

    releaseTurn(serve);
    const reason = page.getByText("Attachments expired. Attach the files again to resend this prompt.");
    await expect(reason).toBeVisible();
    await expect(page.getByRole("button", { name: "Retry rejected prompt" })).toHaveCount(0);
    await expect(page.getByText("The next task completed.", { exact: true })).toBeVisible();
    await expect.poll(api.queue).toEqual([]);
    expect(agentPrompts(serve)).toEqual([first, next]);
    await page.reload();
    await expect(reason).toBeVisible();

    const capture = testInfo.outputPath("expired-queue-attachment.png");
    await page.screenshot({ path: capture, animations: "disabled" });
    await testInfo.attach("expired-queue-attachment", { path: capture, contentType: "image/png" });
    await page.getByRole("button", { name: "Dismiss rejected prompt" }).click();
    await expect(reason).toHaveCount(0);
  },
);

test("a lost direct reply and a Daemon restart still produce one Agent turn per ID", async ({ spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "idempotent-direct",
    fakeAcpScript: script(endTurn(chunk("first completed"))),
  });
  const api = driver(serve, sessionId);
  const body = { prompt_id: "direct", text: "send once directly" };
  await loseAcceptedResponse(() => api.prompt(body));
  await waitForIdle(serve, sessionId, body.prompt_id);
  const replay = await api.prompt(body);
  expect(replay.status).toBe(202);
  // This later submission witnesses the worker processing requests after the retry.
  const witness = { prompt_id: "witness", text: "after the retry" };
  expect((await api.prompt(witness)).status).toBe(202);
  await waitForIdle(serve, sessionId, witness.prompt_id);
  expect(agentPrompts(serve)).toEqual([body.text, witness.text]);
  expect(await replay.json()).toMatchObject({ disposition: "replayed", outcome: "delivered" });

  const pid = serve.proc.pid;
  await serve.restart();
  expect(serve.proc.pid).not.toBe(pid);
  await waitForAcpReady(serve.baseUrl, sessionId, 20_000, serve.home);
  expect(await (await api.prompt(body)).json()).toMatchObject({ disposition: "replayed", outcome: "delivered" });
  expect(await (await api.enqueue(body.prompt_id, body.text)).json()).toEqual({ id: body.prompt_id, delivered: true });
  expect(await api.queue()).toEqual([]);
  const fresh = { ...body, prompt_id: "new-direct" };
  expect(await (await api.prompt(fresh)).json()).toMatchObject({ disposition: "sent" });
  await waitForIdle(serve, sessionId, fresh.prompt_id);
  expect(agentPrompts(serve)).toEqual([body.text, witness.text, body.text]);
  seedSessionViaAoeAdd({ title: "idempotent-other-session", structuredView: true, subdir: "other" })(serve);
  const otherId = await sessionIdByTitle(serve.baseUrl, "idempotent-other-session");
  await spawnAcpAgentAndWait(serve.baseUrl, otherId, 20_000, serve.home);
  const other = { ...body, text: "same ID in another session" };
  expect((await driver(serve, otherId).prompt(other)).status).toBe(202);
  await waitForIdle(serve, otherId, other.prompt_id);
  expect(agentPrompts(serve)).toEqual([body.text, witness.text, body.text, other.text]);
});

test("drop and Clear retire queue IDs across restart while a new ID can still queue", async ({ spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "idempotent-cleared",
    fakeAcpScript: script(endTurn(chunk("held for clear"), HOLD)),
  });
  const api = driver(serve, sessionId);
  expect((await api.prompt({ prompt_id: "start", text: "start held clear turn" })).status).toBe(202);
  await waitForReplayContains(serve.baseUrl, sessionId, "held for clear");

  for (const id of ["dropped", "cleared"]) {
    expect((await api.enqueue(id, "same text")).status).toBe(200);
    expect((await (id === "dropped" ? api.remove(id) : api.clear([id]))).status).toBe(204);
    expect((await api.enqueue(id, "same text")).status).toBe(200);
    expect(await api.queue()).toEqual([]);
    expect(await (await api.prompt({ prompt_id: id, text: "same text" })).json()).toMatchObject({
      disposition: "replayed",
      outcome: "cleared",
    });
  }
  expect((await api.enqueue("new", "same text")).status).toBe(200);
  expect((await api.clear(["new", "late", "start"])).status).toBe(204);
  expect((await api.remove("pending")).status).toBe(404);
  await serve.restart();
  expect(await (await api.enqueue("start", "start held clear turn")).json()).toEqual({ id: "start", delivered: true });
  for (const id of ["dropped", "cleared", "new", "pending", "late"]) {
    expect(await (await api.enqueue(id, "same text")).json()).toEqual({ id, cleared: true });
  }
  expect(await api.queue()).toEqual([]);
});

test("a steered ID runs once and Send now can still consume an edited row", async ({ spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "idempotent-steering",
    fakeAcpScript: script(endTurn(chunk("running for steering"), HOLD)),
    extraEnv: { FAKE_ACP_STEERING: "1" },
  });
  const api = driver(serve, sessionId);
  expect((await api.prompt({ prompt_id: "start", text: "start steerable turn" })).status).toBe(202);
  await waitForReplayContains(serve.baseUrl, sessionId, ['"steering":true', "running for steering"], { mode: "all" });

  const steer = { prompt_id: "steer", text: "steer once" };
  await loseAcceptedResponse(() => api.prompt(steer));
  expect(await (await api.prompt(steer)).json()).toMatchObject({ disposition: "replayed", outcome: "delivered" });

  expect((await api.enqueue("promoted", "before edit")).status).toBe(200);
  expect((await api.edit("promoted", "promoted after edit")).status).toBe(204);
  expect(await (await api.enqueue("promoted", "before edit")).json()).toMatchObject({ text: "promoted after edit" });
  const sendNow = { prompt_id: "promoted", queued_prompt_id: "promoted", text: "promoted after edit" };
  expect(await (await api.prompt(sendNow)).json()).toMatchObject({ disposition: "steered" });
  expect(await (await api.prompt(sendNow)).json()).toMatchObject({ disposition: "replayed", outcome: "delivered" });
  expect(await api.queue()).toEqual([]);

  // A fresh steer is an observable worker barrier for the preceding replays.
  expect((await api.prompt({ prompt_id: "witness", text: "steering witness" })).status).toBe(202);
  await waitForReplayContains(serve.baseUrl, sessionId, ["steered: promoted after edit", "steered: steering witness"], {
    mode: "all",
  });
  const log = readFileSync(join(serve.home, "fake-acp.log"), "utf8");
  expect(log.match(/handleRequest method=_session\/steering id=/g)).toHaveLength(3);
  expect(agentPrompts(serve)).toEqual(["start steerable turn"]);
});

for (const fault of ["malformed", "conflicting", "exit"]) {
  const scenario = fault === "exit" ? recordedTest : test;
  scenario(
    `an uncertain reset keeps follow-ups queued after restart (${fault})`,
    async ({ page, spawnServe }, info) => {
      const { serve, sessionId } = await startAcpSession(spawnServe, {
        title: "unconfirmed-reset-with-follow-up",
        tool: "claude",
        fakeAcpScript: script(endTurn(chunk("held before reset"), HOLD)),
        extraEnv: { FAKE_ACP_RESET_REPLY: fault },
      });
      const api = driver(serve, sessionId);
      if (fault === "exit") await openStructuredView(page, serve, sessionId);
      expect((await api.prompt({ prompt_id: "start", text: "start" })).status).toBe(202);
      await waitForReplayContains(serve.baseUrl, sessionId, "held before reset");
      const reset = { prompt_id: "reset", text: "/clear" };
      expect((await api.enqueue(reset.prompt_id, reset.text)).status).toBe(200);
      expect((await api.enqueue("after", "after the reset")).status).toBe(200);
      releaseTurn(serve);
      await expect
        .poll(async () => (await (await api.prompt(reset)).json()).outcome, { timeout: 8_000 })
        .toBe("delivery_unknown");
      const sendNow = { prompt_id: "after", queued_prompt_id: "after", text: "after the reset" };
      const blocked = await api.prompt(sendNow);
      expect(blocked.status).toBe(409);
      expect(await blocked.text()).toMatch(/remove/i);
      const edit = await api.edit("reset", "replacement text");
      expect(edit.status).toBe(409);
      expect(await edit.text()).toMatch(/remove/i);
      expect(await api.queue()).toMatchObject([
        { id: "reset", text: "/clear" },
        { id: "after", text: "after the reset" },
      ]);

      if (fault === "malformed") {
        // A surviving worker does not prove which conversation the adapter selected.
        const fresh = await api.prompt({ prompt_id: "fresh", text: "explicit prompt in the current context" });
        expect(fresh.status).toBe(409);
        expect(await fresh.text()).toContain("We could not confirm which conversation can receive messages.");
      }

      await serve.restart();
      await waitForSessions(serve.baseUrl);
      expect(await (await api.prompt(reset)).json()).toMatchObject({
        disposition: "replayed",
        outcome: "delivery_unknown",
      });
      const reopened = await api.queue();
      expect(reopened).toMatchObject([{ id: "reset", text: "/clear", held: true }, { id: "after" }]);
      expect(reopened[1]).not.toHaveProperty("held");
      expect(agentPrompts(serve)).toEqual(["start"]);

      expect((await api.remove("reset")).status).toBe(204);
      const sentPrompts = async () =>
        (await replayFrames(serve.baseUrl, sessionId)).flatMap((frame) => {
          if (!frame || typeof frame !== "object" || !("event" in frame)) return [];
          const event = frame.event;
          if (!event || typeof event !== "object" || !("UserPromptSent" in event)) return [];
          const prompt = event.UserPromptSent;
          if (!prompt || typeof prompt !== "object" || !("prompt_id" in prompt)) return [undefined];
          return [prompt.prompt_id];
        });
      const sentBefore = await sentPrompts();
      expect(sentBefore).toContain("start");
      expect(sentBefore).not.toContain("after");

      // Removing the held prompt retires its ID, not the uncertain native request.
      let stillBlocked = await api.prompt(sendNow);
      expect(stillBlocked.status).toBe(409);
      if (fault === "exit") {
        // The restarted Daemon can briefly answer as an unresolved selection before
        // its retained runner authority is observable; wait for that response.
        await expect
          .poll(
            async () => {
              const type = stillBlocked.headers.get("content-type") ?? "";
              if (type.includes("application/json")) {
                const body = await stillBlocked.clone().json();
                if (
                  body.disposition === "unavailable" &&
                  body.unavailability?.source === "native" &&
                  body.unavailability?.cause === "stdout_eof"
                ) {
                  return true;
                }
              }
              stillBlocked = await api.prompt(sendNow);
              expect(stillBlocked.status).toBe(409);
              const nextType = stillBlocked.headers.get("content-type") ?? "";
              if (!nextType.includes("application/json")) return false;
              const body = await stillBlocked.clone().json();
              return (
                body.disposition === "unavailable" &&
                body.unavailability?.source === "native" &&
                body.unavailability?.cause === "stdout_eof"
              );
            },
            { timeout: 10_000, intervals: [100, 200, 500] },
          )
          .toBe(true);
      }
      const remaining = await api.queue();
      expect(remaining).toMatchObject([{ id: "after", text: "after the reset" }]);
      expect(remaining[0]).not.toHaveProperty("held");
      expect(await sentPrompts()).toEqual(sentBefore);
      expect(await (await api.enqueue("reset", "/clear")).json()).toEqual({ id: "reset", delivery_unknown: true });
      expect(agentPrompts(serve)).toEqual(["start"]);
      const log = readFileSync(join(serve.home, "fake-acp.log"), "utf8");
      expect(log.match(/handleRequest method=session\/new id=/g)).toHaveLength(2);
      expect(log).not.toMatch(/handleRequest method=session\/load id=/);

      if (fault === "exit") {
        expect(await stillBlocked.json()).toMatchObject({
          disposition: "unavailable",
          unavailability: { source: "native", cause: "stdout_eof" },
        });
        await openSession(page, serve, sessionId);
        const banner = page.getByTestId("native-channel-unavailable");
        await expect(banner).toContainText("Cannot send messages to the agent");
        await expect(banner).toContainText(
          "The connection to the agent was lost. Your saved messages are still available.",
        );
        const recovery = page.getByTestId("conversation-recovery-line");
        await expect(recovery.getByRole("button", { name: "Start fresh" })).toBeEnabled();
        await recovery.getByRole("button", { name: "Start fresh" }).click();
        await expect(page.getByRole("dialog")).toContainText("Your saved messages stay visible");
        await page.getByRole("dialog").getByRole("button", { name: "Cancel" }).click();
        expect(await api.queue()).toEqual(remaining);
        expect(agentPrompts(serve)).toEqual(["start"]);
        await expect(page.getByText("held before reset", { exact: true })).toBeVisible();
        await expect(page.getByTestId("user-message-send-failure")).toHaveText(
          "The agent may have started a new conversation. Your saved messages are still available.",
        );
        await info.attach("connection-lost-saved-messages", {
          body: await page.screenshot({ fullPage: true, animations: "disabled" }),
          contentType: "image/png",
        });
        await recovery.getByRole("button", { name: "Start fresh" }).click();
        const restarted = page.waitForResponse(
          (response) => response.url().endsWith("/acp/restart") && response.request().method() === "POST",
        );
        await page.getByTestId("startup-fresh-confirm").click();
        const response = await restarted;
        expect(response.status(), await response.text()).toBe(200);
        await expect.poll(() => agentPrompts(serve), { timeout: 15_000 }).toEqual(["start", "after the reset"]);
      } else if (stillBlocked.headers.get("content-type")?.includes("application/json")) {
        // The restarted Daemon checks retained runner authority before durable conversation selection.
        expect(await stillBlocked.json()).toEqual({
          error: "acp_connection_unavailable",
          message: "The connection to the agent is unavailable. Your message is still queued.",
          disposition: "unavailable",
          unavailability: { source: "runner_record", cause: "ownership_unconfirmed", phase: "establishing" },
        });
      } else {
        expect(await stillBlocked.text()).toContain("We could not confirm which conversation can receive messages.");
      }
    },
  );
}
