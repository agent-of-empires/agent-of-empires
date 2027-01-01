// #6993: a long press (phone) or right-click (desktop) on a Structured view message opens its menu.
import type { Locator, Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { copiedBy } from "./helpers/clipboard";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped, toolCallStarted } from "./helpers/acpMock";
import { DESKTOP, iPhone13 } from "./helpers/viewports";

const PROMPT = "Fix the **flaky** test";
const PNG_1X1_B64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
const REPLY = [
  "Done: the **flaky** test now waits for its `ready` event, as [the log](https://example.invalid/log) shows.",
  "```ts\nawait ready;\n```",
].join("\n\n");

async function open(page: Page, running = false, turn = [agentMessageChunk(REPLY), stopped()]) {
  await page.clock.install();
  const mock = await mockAcpSession(page, {
    title: "story-message-menu",
    initialEvents: [
      { AcpSessionAssigned: { acp_session_id: "acp-story" } },
      { PromptCapabilities: { image: false, audio: false, embedded_context: true, steering: false } },
      { UserPromptSent: { text: PROMPT, prompt_id: "p-1" } },
      ...turn,
      ...(running ? [{ UserPromptSent: { text: "Now run the suite", prompt_id: "p-2" } }] : []),
    ],
  });
  await openStructuredSession(page, mock);
  return mock;
}
const prompt = (page: Page) => page.getByTestId("user-message-bubble").filter({ hasText: "Fix the" });
const reply = (page: Page) => page.getByText("Done: the");
const menu = (page: Page) => page.getByTestId("message-menu");
const rows = (page: Page) => menu(page).getByRole("menuitem");

/** A touch hold on `target`'s first line; `slide` moves the finger first, past the touch slop. */
async function hold(page: Page, target: Locator, slide = 0) {
  const box = (await target.boundingBox())!;
  const at = { x: box.x + 16, y: box.y + Math.min(box.height / 2, 10), id: 1 };
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [at] });
  const moved = { ...at, x: at.x + slide };
  if (slide) await cdp.send("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: [moved] });
  // Past the 500 ms hold, so a timer still armed has fired.
  await page.clock.runFor(600);
  await cdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
}

test.describe("phone", () => {
  test.use({ ...iPhone13, permissions: ["clipboard-read", "clipboard-write"] });

  test("a long press opens each message's menu, and Copy on a reply gives the text as shown", async ({ page }) => {
    await open(page);
    await hold(page, prompt(page));
    await expect(rows(page)).toHaveText(["Copy", "Edit and send again", "Send again", "Select text"]);
    await page.keyboard.press("Escape");
    await expect(menu(page)).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Copy prompt" })).toBeFocused();

    await hold(page, reply(page), 40);
    await expect(menu(page)).toHaveCount(0);
    await hold(page, reply(page));
    await expect(rows(page)).toHaveText(["Copy", "Copy as Markdown", "Select text"]);
    const copied = await copiedBy(page, () => page.getByTestId("message-menu-copy").tap());
    expect(copied).toContain("Done: the flaky test now waits for its ready event, as the log shows.");
    expect(copied).toContain("await ready;");
    // The code block's language label and copy button are controls, not the reply.
    expect(copied).not.toMatch(/\bts\b|\bcopy\b/i);

    // Last, as the hold ends in a tap that opens the link: a link keeps the browser's own long press.
    await hold(page, page.getByRole("link", { name: "the log" }));
    await expect(menu(page)).toHaveCount(0);
  });

  test("Edit and send again unfolds a folded composer and loads the prompt into it", async ({ page }) => {
    await open(page);
    const toggle = page.getByTestId("composer-collapse-toggle");
    await toggle.click();
    await expect(toggle).toHaveAttribute("aria-label", "Expand message composer");
    await hold(page, prompt(page));
    await page.getByTestId("message-menu-edit").tap();
    await expect(toggle).toHaveAttribute("aria-label", "Collapse message composer");
    await expect(page.locator("textarea").first()).toHaveValue(PROMPT);
    await expect(page.locator("textarea").first()).toBeFocused();
  });

  test("Send again while a turn that can't steer runs lands in the queued strip", async ({ page }) => {
    await open(page, true);
    let queued: { id: string; seq: number; text: string; created_at: string }[] = [];
    await page.route("**/api/sessions/*/queue", (route) =>
      route.request().method() === "GET" ? route.fulfill({ json: queued }) : route.fallback(),
    );
    await page.route("**/api/sessions/*/acp/prompt", async (route) => {
      const body = route.request().postDataJSON() as { text: string; prompt_id: string };
      queued = [{ id: body.prompt_id, seq: 1, text: body.text, created_at: new Date().toISOString() }];
      await route.fulfill({ json: { disposition: "queued", queued_id: body.prompt_id } });
    });
    await hold(page, prompt(page));
    await page.getByTestId("message-menu-resend").tap();
    await expect(page.getByTestId("queued-strip-header")).toBeVisible();
    // The strip shows the raw text; the transcript renders its markdown.
    await expect(page.getByRole("button", { name: PROMPT, exact: true })).toBeVisible();
  });
});

test.describe("desktop", () => {
  test.use(DESKTOP);

  test("a right-click opens the menu at the pointer, but not over a selection", async ({ page }) => {
    await open(page);
    // Near the reply's left edge, where the menu has room and isn't moved to stay on screen.
    const box = (await reply(page).boundingBox())!;
    const at = { x: Math.round(box.x + 24), y: Math.round(box.y + box.height / 2) };
    await page.mouse.click(at.x, at.y, { button: "right" });
    const placed = (await menu(page).boundingBox())!;
    expect(Math.abs(placed.x - at.x)).toBeLessThanOrEqual(2);
    expect(Math.abs(placed.y - at.y)).toBeLessThanOrEqual(2);
    // A menu the mouse opened holds no focus, so a click elsewhere closes it, as on a sidebar row. The listener for
    // that click starts on the next frame, which the installed clock holds back.
    await page.clock.runFor(50);
    await page.mouse.click(at.x, placed.y + placed.height + 120);
    await expect(menu(page)).toHaveCount(0);

    // React handles the event before it bubbles to the document, so this sees whether ours took it.
    await page.evaluate(() => {
      const record = (e: Event) => document.body.setAttribute("data-took", String(e.defaultPrevented));
      document.addEventListener("contextmenu", record);
    });
    // Dragged from the prompt into the reply: the selection starts in another message.
    await page.evaluate(() => {
      const bodies = document.querySelectorAll("[data-message-body]");
      const range = document.createRange();
      range.setStartBefore(bodies[0]);
      range.setEndAfter(bodies[bodies.length - 1]);
      window.getSelection()!.removeAllRanges();
      window.getSelection()!.addRange(range);
    });
    const words = (await reply(page).boundingBox())!;
    await page.mouse.click(words.x + 8, words.y + words.height / 2, { button: "right" });
    await expect(page.locator("body")).toHaveAttribute("data-took", "false");
    await expect(menu(page)).toHaveCount(0);
    const selected = await page.evaluate(() => window.getSelection()?.toString());
    expect(selected).toContain("Fix the flaky test");
    expect(selected).toContain("Done: the flaky test");
  });

  test("an image in a reply keeps the browser's menu, and Select text opens a folded summary", async ({ page }) => {
    await page.route("https://pictures.example/**", (r) =>
      r.fulfill({
        contentType: "image/svg+xml",
        body: '<svg xmlns="http://www.w3.org/2000/svg" width="120" height="60"><rect width="120" height="60"/></svg>',
      }),
    );
    await open(page, false, [
      { ConversationCompactionSummary: { compaction_id: 1, text: "Earlier, the suite was made to wait." } },
      agentMessageChunk("The chart:\n\n![chart](https://pictures.example/chart.png)"),
      stopped(),
    ]);
    // The composer takes focus back from the page 250 and 700 ms after it mounts, which would clear the selection.
    await expect(page.locator("textarea").first()).toBeFocused();
    await page.clock.runFor(1000);
    await page.evaluate(() => {
      const record = (e: Event) => document.body.setAttribute("data-took", String(e.defaultPrevented));
      document.addEventListener("contextmenu", record);
    });
    await page.getByRole("img", { name: "chart" }).click({ button: "right" });
    await expect(page.locator("body")).toHaveAttribute("data-took", "false");
    await expect(menu(page)).toHaveCount(0);

    await page.getByText("Compaction summary").click({ button: "right" });
    await page.getByTestId("message-menu-select").click();
    await expect(page.locator("details", { hasText: "Compaction summary" })).toHaveAttribute("open", "");
    expect(await page.evaluate(() => window.getSelection()!.toString())).toContain("the suite was made to wait");
  });

  test("Select text off a text part takes the part nearest the press, not the tool card", async ({ page }) => {
    await open(page, false, [
      agentMessageChunk("First part of the reply."),
      toolCallStarted({ id: "t1", name: "Read", kind: "read", args_preview: "src/ready.ts" }),
      agentMessageChunk("Second part of the reply."),
      stopped(),
    ]);
    const body = (text: string) => page.locator("[data-message-body]", { hasText: text });
    // The composer takes focus back from the page 250 and 700 ms after it mounts, which would clear the selection.
    await expect(page.locator("textarea").first()).toBeFocused();
    await page.clock.runFor(1000);
    // Hovering waits for each to stop moving, as a locator click would; the press below is by coordinates.
    await page.getByText("read", { exact: true }).hover();
    await body("Second part").hover();
    const [first, second] = [(await body("First part").boundingBox())!, (await body("Second part").boundingBox())!];
    // A press in the gap under the tool card, which keeps the browser's own menu: one range over both parts would
    // take the card in.
    expect(second.y - first.y - first.height).toBeGreaterThan(16);
    const card = (await page.locator("[data-tool-id]").boundingBox())!;
    expect(second.y - card.y - card.height).toBeGreaterThanOrEqual(2);
    await page.mouse.click(second.x + 20, (card.y + card.height + second.y) / 2, { button: "right" });
    await page.getByTestId("message-menu-select").click();
    const selected = await page.evaluate(() => window.getSelection()!.toString());
    expect(selected).toContain("Second part");
    expect(selected).not.toContain("First part");
    expect(selected).not.toMatch(/\bread\b/i);
  });
});

test("a reload while a message is held keeps a new message's file in the box, also through a second reload", async ({
  page,
}) => {
  // What a page that reloaded mid Send again left: "second" held behind that page's send for another minute.
  await page.addInitScript(() => {
    if (sessionStorage.getItem("held")) return;
    sessionStorage.setItem("held", "1");
    const row = { id: "row-second", text: "second", pending: true, holdUntil: Date.now() + 60_000 };
    localStorage.setItem("aoe:acp-pending:v1:sess-1:row-second", JSON.stringify({ savedAt: Date.now(), row }));
  });
  const mock = await mockAcpSession(page, {
    title: "story-held-files",
    initialEvents: [{ PromptCapabilities: { image: true, audio: false, embedded_context: false } }, stopped()],
  });
  const posts: string[] = [];
  page.on("request", (req) => {
    if (req.method() === "POST" && /\/acp\/prompt$|\/queue$/.test(new URL(req.url()).pathname)) posts.push(req.url());
  });
  await openStructuredSession(page, mock);
  const composer = page.getByRole("textbox", { name: /Send a message/i });
  await expect(composer).toBeVisible({ timeout: 10_000 });
  await page.locator('input[type="file"]').setInputFiles({
    name: "shot.png",
    mimeType: "image/png",
    buffer: Buffer.from(PNG_1X1_B64, "base64"),
  });
  await composer.fill("with a file");
  await composer.press("Enter");
  await expect(page.getByTestId("composer-reason")).toHaveText(
    "An earlier message is being sent again. You can send this one after it.",
  );
  await expect(page.getByRole("img", { name: "shot.png" })).toBeVisible();

  await page.reload();
  await expect(composer).toHaveValue("with a file", { timeout: 10_000 });
  await expect(page.getByRole("img", { name: "shot.png" })).toBeVisible();
  expect(posts).toEqual([]);
});
