// Keyboard answers to plugin prompts in a real browser: focus moves to the next open prompt,
// then to the composer, and back into the card when the answer fails, so a keyboard user is
// never left on the page body.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";

const prompt = (id: number) => ({
  id,
  plugin_id: "acme.wakeup",
  plugin_name: "Wakeup",
  tool: "add",
  title: `Request ${id}`,
  created_at: new Date().toISOString(),
  expires_at: new Date(Date.now() + 600_000).toISOString(),
});

/** Opens the structured view with `count` prompts, by default past the composer's mount-time
 *  focus reclaim, which takes a focus left on the page body. */
async function openPrompts(page: Page, count: number, pastReclaim = true) {
  await page.clock.install();
  const mock = await mockAcpSession(page, {
    title: "plugin-prompt-focus",
    sessionFields: { plugin_prompts: Array.from({ length: count }, (_, i) => prompt(i + 1)) },
  });
  await openStructuredSession(page, mock);
  await expect(page.getByTestId("plugin-prompt-card")).toHaveCount(count, { timeout: 10_000 });
  if (pastReclaim) await page.clock.runFor(1_000);
  return mock;
}

async function recordAnswers(page: Page) {
  const answers: unknown[] = [];
  await page.route("**/api/sessions/*/plugin-prompts/*", (r) => {
    answers.push({ url: new URL(r.request().url()).pathname, body: r.request().postDataJSON() });
    return r.fulfill({ status: 204 });
  });
  return answers;
}

test("Enter on each prompt walks focus to the next card, then to the composer", async ({ page }) => {
  const answers = await recordAnswers(page);
  const mock = await openPrompts(page, 2);
  const allow = page.getByTestId("plugin-prompt-allow");

  await allow.first().focus();
  await page.keyboard.press("Enter");
  await expect(page.getByTestId("plugin-prompt-card")).toHaveCount(1);
  await expect(page.getByTestId("plugin-prompt-card")).toBeFocused();
  await page.keyboard.press("Enter");

  await page.keyboard.press("Tab");
  await expect(allow).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.getByTestId("plugin-prompt-card")).toHaveCount(0);
  await expect(page.getByTestId("structured-view-root").locator("textarea").first()).toBeFocused();
  expect(answers).toEqual([
    { url: `/api/sessions/${mock.sessionId}/plugin-prompts/1`, body: { accept: true } },
    { url: `/api/sessions/${mock.sessionId}/plugin-prompts/2`, body: { accept: true } },
  ]);
});

test("a held Enter answers only the prompt it was pressed on", async ({ page }) => {
  const answers = await recordAnswers(page);
  const mock = await openPrompts(page, 3);
  const deny = page.getByTestId("plugin-prompt-deny");
  await deny.first().focus();
  for (let i = 0; i < 6; i++) await page.keyboard.down("Enter");
  await page.keyboard.up("Enter");
  await expect(page.getByTestId("plugin-prompt-card")).toHaveCount(2);
  await expect(page.getByTestId("plugin-prompt-card").first()).toBeFocused();
  await page.keyboard.press("Enter");
  // Answers arrive in order, so one sent after the repeats shows whether they answered anything.
  await deny.first().focus();
  await page.keyboard.press("Enter");
  await expect.poll(() => answers.length).toBeGreaterThanOrEqual(2);
  const url = (id: number) => `/api/sessions/${mock.sessionId}/plugin-prompts/${id}`;
  expect(answers).toEqual([
    { url: url(1), body: { accept: false } },
    { url: url(2), body: { accept: false } },
  ]);
});

test("a held Enter on the last prompt does not send the composer's draft", async ({ page }) => {
  await recordAnswers(page);
  const mock = await openPrompts(page, 1);
  await waitForComposerConnected(page);
  const composer = page.getByTestId("structured-view-root").locator("textarea").first();
  await composer.fill("hello");
  await page.getByTestId("plugin-prompt-allow").focus();
  await page.keyboard.down("Enter");
  await expect(composer).toBeFocused();
  for (let i = 0; i < 5; i++) await page.keyboard.down("Enter");
  await page.keyboard.up("Enter");
  await page.keyboard.type(" world");
  await page.keyboard.press("Enter");
  await expect.poll(() => mock.promptBodies.length).toBeGreaterThanOrEqual(1);
  expect(mock.promptBodies.map((b) => b.text)).toEqual(["hello world"]);
});

// Each reply stays pending past the composer's mount-time focus reclaim.
for (const { name, count, button, status, focused } of [
  {
    name: "a refused Deny returns focus to Deny",
    count: 1,
    button: "plugin-prompt-deny",
    status: 409,
    focused: "plugin-prompt-deny",
  },
  {
    name: "an Allow on a closed prompt moves focus to the card",
    count: 1,
    button: "plugin-prompt-allow",
    status: 404,
    focused: "plugin-prompt-card",
  },
  {
    name: "an Allow moves focus to the next prompt",
    count: 2,
    button: "plugin-prompt-allow",
    status: 204,
    focused: "plugin-prompt-card",
  },
]) {
  test(`Enter: ${name}`, async ({ page }) => {
    let release: () => void = () => {};
    const replied = new Promise<void>((resolve) => (release = resolve));
    await page.route("**/api/sessions/*/plugin-prompts/*", async (r) => {
      await replied;
      return status === 204 ? r.fulfill({ status }) : r.fulfill({ status, json: {} });
    });
    await openPrompts(page, count, false);
    const target = page.getByTestId(button).first();
    await target.focus();
    await page.keyboard.press("Enter");
    await expect(target).toBeDisabled();
    await page.clock.runFor(1_000);
    release();
    if (status === 204) await expect(page.getByTestId("plugin-prompt-card")).toHaveCount(1);
    else await expect(page.getByTestId("plugin-prompt-error")).not.toBeEmpty();
    await expect(page.getByTestId(focused)).toBeFocused();
  });
}
