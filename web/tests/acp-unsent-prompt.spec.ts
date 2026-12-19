// A send the Daemon refused used to stay in the transcript looking sent until a reload. It goes back in an empty
// composer instead, with the error in the strip, or stays in the transcript labelled Not sent over newer text. One that
// may have reached the Daemon (a 5xx, or no answer) stays in the transcript, labelled as not confirmed, and nothing goes
// back. A labelled message says why under its label, and the strip stays clear.

import type { Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { composer as composerBox, toastGapAboveComposer } from "./helpers/acp";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";

// The first send waits for `fail`, then is answered with `status`; later sends go to the mock, which answers them.
// `history` opens on an earlier exchange, for a story that checks where its rows land.
async function openSession(page: Page, title: string, status = 400, history = false) {
  const mock = await mockAcpSession(page, {
    title,
    initialEvents: [
      { AcpSessionAssigned: { acp_session_id: "acp-story" } },
      ...(history
        ? [{ UserPromptSent: { text: "hello", prompt_id: "p-hello" } }, agentMessageChunk("hi there"), stopped()]
        : []),
    ],
    onPrompt: () => [agentMessageChunk("docs updated"), stopped()],
  });
  let refuse = true;
  let answer: () => void = () => {};
  const answered = new Promise<void>((resolve) => (answer = resolve));
  let seen: () => void = () => {};
  const sent = new Promise<void>((resolve) => (seen = resolve));
  await page.route("**/api/sessions/*/acp/prompt", async (r) => {
    if (!refuse) return r.fallback();
    refuse = false;
    seen();
    await answered;
    await r.fulfill({ status, body: "the worker went away" });
  });
  await openStructuredSession(page, mock);
  const transcript = page.getByTestId("acp-viewport");
  if (history) await expect(transcript.getByText("hi there")).toBeVisible();
  return { composer: composerBox(page), sent, fail: answer, transcript };
}

test("a send the Daemon refuses goes back in the empty composer, not the transcript", async ({ page }) => {
  const { composer, sent, fail, transcript } = await openSession(page, "story-unsent-restored");
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  await expect(composer).toHaveValue("");
  fail();
  await expect(page.getByText(/Could not send prompt \(400\)/)).toBeVisible();
  await expect(composer).toHaveValue("fix the flaky build");
  await expect(transcript.getByText("fix the flaky build")).toHaveCount(0);
  await expect(page.getByTestId("user-message-not-sent")).toHaveCount(0);
});

test("a Not sent message says why, keeps its place as later messages land, survives a reload, and Dismiss removes it", async ({
  page,
}) => {
  const { composer, sent, fail, transcript } = await openSession(page, "story-unsent-kept", 400, true);
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  await composer.fill("and the docs");
  fail();
  await expect(page.getByTestId("user-message-not-sent")).toHaveText("Not sent");
  await expect(page.getByText(/Could not send prompt|Action did not complete/)).toHaveCount(0);
  await composer.press("Enter");
  await expect(transcript.getByText("docs updated")).toBeVisible();

  const top = async (text: string) => (await transcript.getByText(text, { exact: true }).boundingBox())!.y;
  const inOrder = async () => {
    const ys = await Promise.all(["hi there", "fix the flaky build", "and the docs", "docs updated"].map(top));
    expect(ys).toEqual([...ys].sort((a, b) => a - b));
  };
  await inOrder();

  await page.reload();
  await expect(transcript.getByText("docs updated")).toBeVisible();
  await expect(page.getByTestId("user-message-not-sent")).toHaveText("Not sent");
  await expect(page.getByTestId("user-message-send-failure")).toHaveText("Refused (400): the worker went away");
  await inOrder();

  await page.getByRole("button", { name: "Dismiss this unsent message" }).click();
  await expect(transcript.getByText("fix the flaky build")).toHaveCount(0);
  await page.reload();
  await expect(transcript.getByText("docs updated")).toBeVisible();
  await expect(transcript.getByText("fix the flaky build")).toHaveCount(0);
});

test("a failed send's error toast sits above the composer, clear of its send button (#7098)", async ({ page }) => {
  const { composer, sent, fail } = await openSession(page, "story-toast-clear", 500);
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  fail();
  await expect(page.getByTestId("toast-list")).toContainText("Server error 500");
  await expect.poll(() => toastGapAboveComposer(page)).toBeGreaterThanOrEqual(0);
  const send = page.getByRole("button", { name: "Send message" });
  const b = (await send.boundingBox())!;
  const hit = await page.evaluate(
    ([x, y]) => document.elementFromPoint(x, y)?.closest("button")?.getAttribute("aria-label"),
    [b.x + b.width / 2, b.y + b.height / 2],
  );
  expect(hit).toBe("Send message");
});

test("a send that may have reached the Daemon stays in the transcript, not confirmed with why, and nothing goes back", async ({
  page,
}) => {
  const { composer, sent, fail, transcript } = await openSession(page, "story-unsent-unconfirmed", 500);
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  fail();
  await expect(page.getByTestId("user-message-unconfirmed")).toHaveText(
    "Not confirmed: it may still run. Check before sending it again.",
  );
  await expect(page.getByTestId("user-message-send-failure")).toHaveText("Error 500: the worker went away");
  await expect(page.getByText(/Could not send prompt|Action did not complete/)).toHaveCount(0);
  await expect(transcript.getByText("fix the flaky build")).toHaveCount(1);
  await expect(page.getByTestId("user-message-not-sent")).toHaveCount(0);
  await expect(composer).toHaveValue("");
});
