// A send nothing kept (the Daemon failed it, or the network did) used to stay in the transcript looking sent until a
// reload. It goes back in an empty composer instead, or stays in the transcript labelled Not sent over newer text.

import type { Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { composer as composerBox } from "./helpers/acp";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";

async function openSession(page: Page, title: string) {
  const mock = await mockAcpSession(page, {
    title,
    initialEvents: [{ AcpSessionAssigned: { acp_session_id: "acp-story" } }],
  });
  let answer: () => void = () => {};
  const answered = new Promise<void>((resolve) => (answer = resolve));
  let seen: () => void = () => {};
  const sent = new Promise<void>((resolve) => (seen = resolve));
  await page.route("**/api/sessions/*/acp/prompt", async (r) => {
    seen();
    await answered;
    await r.fulfill({ status: 500, body: "the worker went away" });
  });
  await openStructuredSession(page, mock);
  const composer = composerBox(page);
  return { composer, sent, fail: answer, transcript: page.getByTestId("acp-viewport") };
}

test("a send the Daemon fails goes back in the empty composer, not the transcript", async ({ page }) => {
  const { composer, sent, fail, transcript } = await openSession(page, "story-unsent-restored");
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  await expect(composer).toHaveValue("");
  fail();
  await expect(page.getByText(/Could not send prompt \(500\)/)).toBeVisible();
  await expect(composer).toHaveValue("fix the flaky build");
  await expect(transcript.getByText("fix the flaky build")).toHaveCount(0);
  await expect(page.getByTestId("user-message-not-sent")).toHaveCount(0);
});

test("a send that fails after the user typed again stays in the transcript, labelled Not sent", async ({ page }) => {
  const { composer, sent, fail, transcript } = await openSession(page, "story-unsent-labelled");
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  await composer.fill("and the docs");
  fail();
  await expect(page.getByText(/Could not send prompt \(500\)/)).toBeVisible();
  await expect(page.getByTestId("user-message-not-sent")).toHaveText("Not sent");
  await expect(transcript.getByText("fix the flaky build")).toHaveCount(1);
  await expect(composer).toHaveValue("and the docs");
});
