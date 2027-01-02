// The startup line of a new Structured view Session, and a running Session that must not show it.

import type { Page } from "@playwright/test";
import { emptyAcpState } from "../src/lib/acpTypes";
import { currentControlSnapshot } from "./helpers/acpControlSnapshot";
import { test, expect } from "./helpers/mockedTest";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";

test("Send now stops the turn opened by a raw thought before the next snapshot or frame", async ({ page }) => {
  await page.clock.install();
  const mock = await mockAcpSession(page, { title: "thought-opens-turn" });
  await page.route("**/api/sessions/*/queue", (route) =>
    route.fulfill({ json: [{ id: "queued", seq: 1, text: "follow up", created_at: "2026-01-01T00:00:00Z" }] }),
  );
  await page.route("**/api/sessions/*/acp/cancel", (route) => route.fulfill({ status: 204 }));
  await openStructuredSession(page, mock);
  const action = page.getByTestId("queued-send-now");
  await expect(action).toHaveAccessibleName("Send this queued message now");
  await expect(action).toBeEnabled();

  // No reduced_state, animation frame or 100 ms fallback may supply the turn change.
  await page.clock.pauseAt(await page.evaluate(() => Date.now() + 1_000));
  mock.sendRawFrame(1, { AgentThoughtChunk: { text: "opening thought" } });
  await expect(action).toHaveText("Stop and send");
  const request = page.waitForRequest((req) => /\/acp\/(?:cancel|prompt)$/.test(req.url()));
  await action.dispatchEvent("click");
  const sent = await request;
  expect(sent.method()).toBe("POST");
  expect(new URL(sent.url()).pathname).toBe(`/api/sessions/${mock.sessionId}/acp/cancel`);
  expect(mock.promptBodies).toEqual([]);
});

test("a snapshot rejected behind queued replay cannot defer native readiness", async ({ page }) => {
  const at = "2026-01-01T00:00:00Z";
  const seq = 5;
  const stale = currentControlSnapshot(emptyAcpState(), { ready: true }, seq - 1);
  await page.clock.install();
  await page.addInitScript(
    ({ stale, seq, at }) => {
      let deliver: (data: unknown) => void;
      window.WebSocket = class extends WebSocket {
        constructor(url: string | URL, protocols?: string | string[]) {
          super(url, protocols);
          if (String(url).includes("/acp/ws?")) {
            deliver = (data) => this.dispatchEvent(new MessageEvent("message", { data: JSON.stringify(data) }));
          }
        }
      };
      window.addEventListener("acp-fixture-message", (event) => deliver((event as CustomEvent<unknown>).detail));
      const readJson = Response.prototype.json;
      Response.prototype.json = async function (this: Response) {
        const data = await readJson.call(this);
        if (this.headers.get("x-acp-fixture") === "queue-stale-with-replay") {
          Object.defineProperty(data, "lost", {
            get() {
              // fetchForward reads lost and dispatches the replay page in one continuation. Deliver the stale
              // snapshot in its microtask checkpoint, before React commits the page and updates lastSeqRef.
              queueMicrotask(() => {
                deliver(stale);
                deliver({
                  kind: "transcript_delta",
                  seq,
                  delta: { Append: { id: "waiting-chunk", kind: "message", text: "waiting chunk", at } },
                });
                deliver({ ...stale, seq });
              });
              return false;
            },
          });
        }
        return data;
      };
    },
    { stale, seq, at },
  );
  const mock = await mockAcpSession(page, {
    title: "replay-control-snapshot",
    initialEvents: [{ UserPromptSent: { text: "earlier turn" } }, stopped()],
  });
  let recovering = false;
  const queueRefresh = Promise.withResolvers<void>();
  await page.route("**/api/sessions/*/queue", async (route) => {
    // Queue hydration would flush buffered socket actions and mask the regression.
    if (recovering) await queueRefresh.promise;
    await route.fulfill({ json: [{ id: "queued", seq: 1, text: "follow up", created_at: at }] });
  });
  await openStructuredSession(page, mock);
  const send = page.getByTestId("queued-send-now");
  await expect(send).toBeEnabled();
  await page.route(/\/acp\/replay(\?|$)/, (route) => {
    const rows = new URL(route.request().url()).searchParams.get("view") === "rows";
    return route.fulfill({
      headers: rows ? {} : { "x-acp-fixture": "queue-stale-with-replay" },
      json: {
        frames: rows ? [] : [{ session_id: mock.sessionId, seq, event: agentMessageChunk("replay reached five") }],
        rows: rows ? [{ id: "replayed-five", seq, kind: "message", text: "replay reached five", at }] : [],
        highest_seq: seq,
        lost: false,
      },
    });
  });

  await page.clock.pauseAt(await page.evaluate(() => Date.now() + 1_000));
  recovering = true;
  try {
    await page.evaluate(() => {
      dispatchEvent(new CustomEvent("acp-fixture-message", { detail: { kind: "lagged", skipped: 3 } }));
    });
    await expect(page.getByText("replay reached five")).toBeVisible();
    await expect(send, "the valid snapshot must enable Send now without advancing the clock").toBeEnabled();
  } finally {
    queueRefresh.resolve();
  }
});

async function openStarting(page: Page) {
  const mock = await mockAcpSession(page, { title: "story-starting", workerStarting: true });
  await openStructuredSession(page, mock);
  const line = page.getByTestId("startup-wait-line");
  await expect(line).toContainText("Starting Fake Agent… You can type now.");
  return line;
}

test("one startup line names the Agent and counts", async ({ page }) => {
  const line = await openStarting(page);
  await expect(page.getByTestId("startup-wait-line")).toHaveCount(1);
  await expect(page.getByText(/structured view worker|few seconds/)).toHaveCount(0);
  await expect(line.getByTestId("startup-wait-elapsed")).toHaveText(/^0:0[0-9]$/);
});

test("a stopped Session offers an explicit Start without granting native send permission", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "story-absent",
    workerState: "absent",
    acpSessionId: "retained-session",
    sessionFields: { status: "Stopped" },
    nativeAvailable: false,
    promptWakeEligible: false,
  });
  const starts: string[] = [];
  await page.route("**/api/sessions/*/start", (r) => {
    starts.push(r.request().method());
    return r.fulfill({ json: { message: "Session started" } });
  });
  const at = new Date().toISOString();
  await page.route("**/api/sessions/*/queue", (r) =>
    r.fulfill({
      json: [
        { id: "q1", seq: 1, text: "first", created_at: at },
        { id: "q2", seq: 2, text: "second", created_at: at },
      ],
    }),
  );
  await openStructuredSession(page, mock);
  await expect(page.getByRole("button", { name: "first", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "second", exact: true })).toBeVisible();
  const start = page.getByTestId("queued-send-now").first();
  await expect(start).toHaveText("Start and send");
  await expect(start).toBeEnabled();
  await expect(page.getByTestId("startup-wait-line")).toHaveCount(0);
  expect(starts).toEqual([]);
  expect(mock.promptBodies).toEqual([]);
  await start.click();
  await expect.poll(() => starts).toEqual(["POST"]);
  expect(mock.promptBodies).toEqual([]);
});

test("socket-open with unknown native authority cannot send queued intent before a governor receipt", async ({
  page,
}) => {
  const mock = await mockAcpSession(page, {
    title: "story-unknown-authority",
    workerState: "running",
    acpSessionId: "retained-session",
    nativeAvailable: false,
    promptWakeEligible: false,
  });
  const at = new Date().toISOString();
  await page.route("**/api/sessions/*/queue", (r) =>
    r.fulfill({
      json: [
        { id: "q1", seq: 1, text: "first", created_at: at },
        { id: "q2", seq: 2, text: "second", created_at: at },
      ],
    }),
  );
  await openStructuredSession(page, mock);
  const queuedSend = page.getByTestId("queued-send-now");
  await expect(queuedSend).toHaveCount(2);
  await expect(queuedSend.nth(0)).toBeDisabled();
  await expect(queuedSend.nth(1)).toBeDisabled();
  expect(mock.promptBodies).toEqual([]);
  mock.setNativeState({ ready: false, wakeEligible: true });
  await expect(queuedSend.nth(0)).toBeEnabled();
  await expect(queuedSend.nth(1)).toBeEnabled();
  expect(mock.promptBodies).toEqual([]);
  await queuedSend.nth(0).click();
  await expect.poll(() => mock.promptBodies.length).toBe(1);
  expect(mock.promptBodies[0]?.text).toBe("first");
});

test("a running Session assigned only before the replay tail shows no startup line and keeps Stop and run", async ({
  page,
}) => {
  // Over 1,000 frames, so the assignment reaches the browser only through the seq-0 handshake prefix.
  const turns = Array.from({ length: 400 }, (_, i) => [
    { UserPromptSent: { text: `earlier ${i}`, prompt_id: `p${i}` } },
    agentMessageChunk(`reply ${i}`),
    stopped(),
  ]).flat();
  const mock = await mockAcpSession(page, {
    agent: "claude",
    title: "story-assigned-before-tail",
    workerState: "running",
    unassigned: true,
    initialEvents: [
      { AcpSessionAssigned: { acp_session_id: "acp-after-new" } },
      { PromptCapabilities: { image: true, audio: false, embedded_context: true, steering: true } },
      ...turns,
      { UserPromptSent: { text: "Refactor the parser" } },
    ],
  });
  const at = new Date().toISOString();
  await page.route("**/api/sessions/*/queue", (r) =>
    r.fulfill({ json: [{ id: "q1", seq: 1, text: "/compact keep the parser notes", created_at: at }] }),
  );
  const prefix = page.waitForResponse((r) => {
    const url = new URL(r.url());
    return url.pathname.endsWith("/acp/replay") && url.searchParams.get("since") === "0";
  });
  await openStructuredSession(page, mock);
  await prefix;
  await expect(page.getByText("Refactor the parser")).toBeVisible();
  await expect(page.getByTestId("queued-send-now")).toHaveText("Stop and run");
  await expect(page.getByTestId("startup-wait-line")).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Restart" })).toHaveCount(0);
});
