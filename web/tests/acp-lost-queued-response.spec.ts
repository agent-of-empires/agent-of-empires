// #5401: a prompt the daemon queued, whose POST response never reaches the tab, must not leave
// the composer busy or a ghost user bubble once the queue lists it.

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";

test("a queued prompt whose POST response is lost clears the busy composer and the ghost bubble", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "story-lost-queued-response",
    initialEvents: [
      { AcpSessionAssigned: { acp_session_id: "acp-story" } },
      { PromptCapabilities: { image: true, audio: false, embedded_context: true, steering: true } },
    ],
  });
  let sentId = "";
  let posts = 0;
  let promptSeen!: () => void;
  const seen = new Promise<void>((resolve) => (promptSeen = resolve));
  // Never fulfilled: the daemon answered, but the response did not land in this tab.
  await page.route("**/api/sessions/*/acp/prompt", (r) => {
    posts++;
    sentId = (JSON.parse(r.request().postData() ?? "{}") as { prompt_id?: string }).prompt_id ?? "";
    promptSeen();
  });
  let releaseQueue!: () => void;
  const gate = new Promise<void>((resolve) => (releaseQueue = resolve));
  await page.route("**/api/sessions/*/queue", async (r) => {
    if (r.request().method() !== "GET") return r.fallback();
    await seen;
    await gate;
    await r.fulfill({
      json: [{ id: sentId, seq: 1, text: "queued during compact", created_at: new Date().toISOString() }],
    });
  });
  await openStructuredSession(page, mock);

  const composer = page.getByRole("textbox", { name: /Send a message/i });
  await composer.fill("queued during compact");
  await composer.press("Enter");
  await seen;
  await expect(page.getByRole("button", { name: "Stop" })).toBeVisible();

  releaseQueue();
  await expect(page.getByTestId("queued-strip-header")).toBeVisible();
  await expect(page.getByRole("button", { name: "Stop" })).toHaveCount(0);
  await expect(page.getByText("queued during compact")).toHaveCount(1);
  expect(posts).toBe(1);
});

test("a disconnected POST retries the queued submission with the same ID", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "story-retry-queued-response",
    initialEvents: [{ AcpSessionAssigned: { acp_session_id: "acp-story" } }],
  });
  const submissions: string[] = [];
  await page.route("**/api/sessions/*/acp/prompt", async (route) => {
    const body = route.request().postDataJSON() as { prompt_id: string };
    submissions.push(body.prompt_id);
    if (submissions.length === 1) {
      await route.abort("connectionreset");
    } else {
      await route.fulfill({
        status: 202,
        json: { disposition: "replayed", outcome: "queued", queued_id: submissions[0] },
      });
    }
  });
  await page.route("**/api/sessions/*/queue", async (route) => {
    if (route.request().method() !== "GET") return route.fallback();
    await route.fulfill({
      json:
        submissions.length > 0
          ? [{ id: submissions[0], seq: 1, text: "queued after disconnect", created_at: new Date().toISOString() }]
          : [],
    });
  });
  await openStructuredSession(page, mock);
  const composer = page.getByRole("textbox", { name: /Send a message/i });
  await composer.fill("queued after disconnect");
  await composer.press("Enter");

  await expect.poll(() => submissions).toEqual([expect.any(String), expect.any(String)]);
  expect(submissions[0]).toBeTruthy();
  expect(submissions[1]).toBe(submissions[0]);
  await expect(page.getByTestId("queued-strip-header")).toBeVisible();
  await expect(page.getByRole("button", { name: "Stop" })).toHaveCount(0);
  await expect(page.getByText("queued after disconnect")).toHaveCount(1);
});

test("a queued prompt whose enqueue reply is lost leaves the queue once the Daemon has sent it", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "story-lost-enqueue-response",
    initialEvents: [{ AcpSessionAssigned: { acp_session_id: "acp-story" } }],
  });
  const text = "Also update the changelog";
  const ids: string[] = [];
  let sent = false;
  await page.route("**/api/sessions/*/acp/prompt", (r) => r.fulfill({ status: 503, body: "worker_not_ready" }));
  await page.route("**/api/sessions/*/queue", async (r) => {
    if (r.request().method() === "GET") return r.fulfill({ json: [] });
    if (r.request().method() !== "POST") return r.fallback();
    const { id } = r.request().postDataJSON() as { id: string };
    ids.push(id);
    if (!sent) return r.abort("connectionreset");
    await r.fulfill({ json: { id, delivered: true } });
  });
  await openStructuredSession(page, mock);

  const composer = page.getByRole("textbox", { name: /Send a message/i });
  await composer.fill(text);
  await composer.press("Enter");
  const failed = page.getByText(/Couldn't queue your message on the server/);
  await expect(failed).toBeVisible();
  await expect(page.getByTestId("queued-strip-header")).toBeVisible();

  sent = true;
  mock.pushEvents([{ UserPromptSent: { text, prompt_id: ids[0] } }]);

  await expect(page.getByTestId("queued-strip-header")).toHaveCount(0);
  await expect(failed).toHaveCount(0);
  await expect(page.getByText(text)).toHaveCount(1);
  expect(ids).toEqual([ids[0], ids[0]]);
});
