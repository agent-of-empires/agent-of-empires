// A send the Daemon refused used to stay in the transcript looking sent until a reload. It goes back in an empty
// composer instead, or stays in the transcript labelled Not sent over newer text. One that may have reached the Daemon
// (a 5xx, or no answer) stays in the transcript, labelled as not confirmed, and nothing goes back.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import type { Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { composer as composerBox } from "./helpers/acp";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";

const HERE = dirname(fileURLToPath(import.meta.url));
// The fixture is saved whole from a debug aoe serve; a partial one would fall back to zinc's colours.
const LATTE_WEB_VARS = 50;

async function openSession(page: Page, title: string, status = 400) {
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
    await r.fulfill({ status, body: "the worker went away" });
  });
  await openStructuredSession(page, mock);
  const composer = composerBox(page);
  return { composer, sent, fail: answer, transcript: page.getByTestId("acp-viewport") };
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

test("a Not sent message keeps its place as later messages land, survives a reload, and Dismiss removes it", async ({
  page,
}) => {
  const mock = await mockAcpSession(page, {
    title: "story-unsent-kept",
    initialEvents: [
      { AcpSessionAssigned: { acp_session_id: "acp-story" } },
      { UserPromptSent: { text: "hello", prompt_id: "p-hello" } },
      agentMessageChunk("hi there"),
      stopped(),
    ],
    onPrompt: () => [agentMessageChunk("docs updated"), stopped()],
  });
  let refuse = true;
  let answer: () => void = () => {};
  const answered = new Promise<void>((resolve) => (answer = resolve));
  let seen: () => void = () => {};
  const sent = new Promise<void>((resolve) => (seen = resolve));
  // Only the first send is refused; later ones go to the mock, which answers them.
  await page.route("**/api/sessions/*/acp/prompt", async (r) => {
    if (!refuse) return r.fallback();
    refuse = false;
    seen();
    await answered;
    await r.fulfill({ status: 400, body: "the worker went away" });
  });
  await openStructuredSession(page, mock);
  const composer = composerBox(page);
  const transcript = page.getByTestId("acp-viewport");
  await expect(transcript.getByText("hi there")).toBeVisible();
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  await composer.fill("and the docs");
  answer();
  await expect(page.getByTestId("user-message-not-sent")).toHaveText("Not sent");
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
  await inOrder();

  await page.getByRole("button", { name: "Dismiss this unsent message" }).click();
  await expect(transcript.getByText("fix the flaky build")).toHaveCount(0);
  await page.reload();
  await expect(transcript.getByText("docs updated")).toBeVisible();
  await expect(transcript.getByText("fix the flaky build")).toHaveCount(0);
});

test("a send that fails after the user typed again stays in the transcript, labelled Not sent", async ({ page }) => {
  const { composer, sent, fail, transcript } = await openSession(page, "story-unsent-labelled");
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  await composer.fill("and the docs");
  fail();
  await expect(page.getByText(/Could not send prompt \(400\)/)).toBeVisible();
  await expect(page.getByTestId("user-message-not-sent")).toHaveText("Not sent");
  await expect(transcript.getByText("fix the flaky build")).toHaveCount(1);
  await expect(composer).toHaveValue("and the docs");
});

// Each line of a status label ends at the message's right edge, where its bubble ends, even when a long one wraps.
async function linesEndAtRight(page: Page, label: string) {
  const { right, ends } = await page.getByTestId(label).evaluate((el) => {
    const range = document.createRange();
    range.selectNodeContents(el);
    const right = el.parentElement!.getBoundingClientRect().right;
    return { right, ends: Array.from(range.getClientRects(), (r) => r.right) };
  });
  expect(ends.length).toBeGreaterThan(0);
  return ends.map((end) => Math.abs(end - right) <= 2);
}

test("on a phone, the Not confirmed label wraps right-aligned over its message, as Not sent sits, with Dismiss by it", async ({
  page,
}) => {
  await page.setViewportSize({ width: 375, height: 812 });
  const unconfirmed = await openSession(page, "story-unsent-align", 500);
  await unconfirmed.composer.fill("fix the flaky build");
  await unconfirmed.composer.press("Enter");
  await unconfirmed.sent;
  unconfirmed.fail();
  await expect(page.getByTestId("user-message-unconfirmed")).toBeVisible();
  const ends = await linesEndAtRight(page, "user-message-unconfirmed");
  expect(ends.length, "the label wraps at this width").toBeGreaterThan(1);
  expect(ends).toEqual(ends.map(() => true));
  // Measured from the label's text lines, not its box: a right-aligned label's box can reach far left of its text.
  const dismiss = (await page.getByRole("button", { name: "Dismiss this unconfirmed message" }).boundingBox())!;
  const lines = await page.getByTestId("user-message-unconfirmed").evaluate((el) => {
    const range = document.createRange();
    range.selectNodeContents(el);
    return Array.from(range.getClientRects(), ({ left, right, top, bottom }) => ({ left, right, top, bottom }));
  });
  const apart = (a0: number, a1: number, b0: number, b1: number) => Math.max(0, b0 - a1, a0 - b1);
  const nearest = Math.min(
    ...lines.map((l) =>
      Math.max(
        apart(l.left, l.right, dismiss.x, dismiss.x + dismiss.width),
        apart(l.top, l.bottom, dismiss.y, dismiss.y + dismiss.height),
      ),
    ),
  );
  expect(nearest, "Dismiss's distance from the nearest line of the label").toBeLessThanOrEqual(12);
});

test("on a phone, the Not sent label ends at its message's right edge", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const { composer, sent, fail } = await openSession(page, "story-unsent-align-not-sent");
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  await composer.fill("and the docs");
  fail();
  await expect(page.getByTestId("user-message-not-sent")).toBeVisible();
  expect(await linesEndAtRight(page, "user-message-not-sent")).toEqual([true]);
});

test("in a light theme with a pale warning hue, Not confirmed and its banner use the theme's warning text colour", async ({
  page,
}) => {
  // Catppuccin Latte as /api/theme/current serves it; its warning hue is too pale to read as text.
  const latte = JSON.parse(readFileSync(join(HERE, "fixtures/theme-catppuccin-latte.json"), "utf8"));
  const vars: Record<string, string> = latte.web.cssVars;
  expect(Object.keys(vars)).toHaveLength(LATTE_WEB_VARS);
  const text = vars["--color-status-warning-text"]!;
  expect(text, "the projection lifts Latte's warning text off its warning hue").not.toBe(
    vars["--color-status-warning"],
  );
  await page.route("**/api/theme/current", (r) => r.fulfill({ json: latte }));
  const unconfirmed = await openSession(page, "story-unsent-warning-text", 500);
  await unconfirmed.composer.fill("fix the flaky build");
  await unconfirmed.composer.press("Enter");
  await unconfirmed.sent;
  unconfirmed.fail();
  const rgb = `rgb(${[1, 3, 5].map((i) => parseInt(text.slice(i, i + 2), 16)).join(", ")})`;
  await expect(page.getByTestId("user-message-unconfirmed")).toHaveCSS("color", rgb);
  await expect(page.getByText("Action did not complete", { exact: true })).toHaveCSS("color", rgb);
});

test("a send that may have reached the Daemon stays in the transcript, not confirmed, and nothing goes back", async ({
  page,
}) => {
  const { composer, sent, fail, transcript } = await openSession(page, "story-unsent-unconfirmed", 500);
  await composer.fill("fix the flaky build");
  await composer.press("Enter");
  await sent;
  fail();
  await expect(page.getByText(/Could not send prompt \(500\)/)).toBeVisible();
  await expect(page.getByTestId("user-message-unconfirmed")).toHaveText(
    "Not confirmed: it may still run. Check before sending it again.",
  );
  await expect(transcript.getByText("fix the flaky build")).toHaveCount(1);
  await expect(page.getByTestId("user-message-not-sent")).toHaveCount(0);
  await expect(composer).toHaveValue("");
});
