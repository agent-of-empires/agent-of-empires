// A send the Daemon refused used to stay in the transcript looking sent until a reload. It goes back in an empty
// composer instead, with the error in the strip, or stays in the transcript labelled Not sent over newer text. One that
// may have reached the Daemon (a 5xx, or no answer) stays in the transcript, labelled as not confirmed, and nothing goes
// back. A labelled message says why under its label, and the strip stays clear.

import type { Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { composer as composerBox } from "./helpers/acp";
import {
  agentMessageChunk,
  mockAcpSession,
  openStructuredSession,
  stopped,
  waitForComposerConnected,
} from "./helpers/acpMock";
import { pickPhoneView } from "./helpers/phoneViews";
import { iPhone13 } from "./helpers/viewports";

// The first send waits for `fail`, then is answered with `status`; later sends go to the mock, which answers them.
// `history` opens on an earlier exchange, for a story that checks where its rows land.
async function openSession(page: Page, title: string, status = 400, history = false, otherTitle?: string) {
  const mock = await mockAcpSession(page, {
    title,
    otherTitle,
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

/** The visible error; the sr-only status says the same. */
const refusalStrip = (page: Page) =>
  page.getByTestId("interaction-error").filter({ hasText: /Could not send prompt \(400\)/ });

test("a send the Daemon refuses goes back in the empty composer, not the transcript", async ({ page }) => {
  const { composer, sent, fail, transcript } = await openSession(page, "story-unsent-restored");
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  await expect(composer).toHaveValue("");
  fail();
  await expect(refusalStrip(page)).toBeVisible();
  await expect(page.getByTestId("send-result-status")).toContainText("Could not send prompt (400)");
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
  await expect(page.getByTestId("error-line")).toHaveCount(0);
});

test("a send that fails after the user left the Session is named in the error bar, which leads back to it", async ({
  page,
}) => {
  const { composer, sent, fail } = await openSession(page, "Fix the login page", 500, false, "Write the docs");
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  await page.getByRole("link", { name: /Write the docs/ }).click();
  await expect(page).toHaveURL(/-other$/);
  // The URL changes before the transcript does.
  await expect(page.getByText("fix the flaky build")).toHaveCount(0);
  fail();
  const line = page.getByTestId("error-line");
  await expect(line).toContainText("Message to “Fix the login page” not confirmed");
  await line.getByRole("button", { name: "Open session" }).click();
  await expect(page).toHaveURL(/\/session\/sess-1$/);
  await expect(page.getByTestId("user-message-send-failure")).toHaveText("Error 500: the worker went away");
  await expect(line).toHaveCount(0);
});

test.describe("on a phone", () => {
  test.use(iPhone13);

  test("a send that fails behind the terminal is in the error bar until its transcript is back", async ({ page }) => {
    const { composer, sent, fail, transcript } = await openSession(page, "Fix the login page", 400);
    await page.route("**/api/sessions/*/terminal*", (r) => r.fulfill({ status: 200, body: "" }));
    await waitForComposerConnected(page);
    await composer.fill("fix the flaky build");
    await page.getByRole("button", { name: "Send message" }).click();
    await sent;
    await pickPhoneView(page, "Terminal");
    await expect(transcript).not.toBeVisible();
    fail();
    const line = page.getByTestId("error-line");
    await expect(line).toContainText("Message to “Fix the login page” failed");
    await expect(line.getByRole("button", { name: "Open session" })).toHaveCount(0);
    await pickPhoneView(page, "Agent");
    await expect(refusalStrip(page)).toBeVisible();
    await expect(line).toHaveCount(0);
  });
});

for (const [outcome, testId, label, dismiss] of [
  ["refused", "user-message-not-sent", "Not sent", "Dismiss this unsent message"],
  [
    "unknown",
    "user-message-outcome-unknown",
    "Outcome unknown: the agent may have acted on it.",
    "Dismiss this unknown outcome",
  ],
] as const) {
  test(`a stored prompt the Daemon marks ${outcome} says so after a reload, and stays dismissed after one`, async ({
    page,
  }) => {
    const mock = await mockAcpSession(page, {
      title: `story-handoff-${outcome}`,
      initialEvents: [{ AcpSessionAssigned: { acp_session_id: "acp-story" } }],
      onPrompt: (body) => [
        {
          PromptHandoffFailed: { row_id: body.prompt_id, failure: { outcome, reason: "the worker went away" } },
        },
        stopped(),
      ],
    });
    await openStructuredSession(page, mock);
    await composerBox(page).fill("fix the flaky build");
    await composerBox(page).press("Enter");
    const transcript = page.getByTestId("acp-viewport");
    await expect(page.getByTestId(testId)).toHaveText(label);
    await page.reload();
    await expect(page.getByTestId(testId)).toHaveText(label);
    await expect(page.getByTestId("user-message-send-failure")).toHaveText("the worker went away");
    await page.getByRole("button", { name: dismiss }).click();
    await expect(page.getByTestId(testId)).toHaveCount(0);
    await page.reload();
    await expect(transcript.getByText("fix the flaky build")).toHaveCount(1);
    await expect(page.getByTestId(testId)).toHaveCount(0);
  });
}
