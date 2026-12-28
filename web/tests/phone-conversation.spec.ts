import type { Locator, Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped, toolCallStarted } from "./helpers/acpMock";
import { iPhone13 } from "./helpers/viewports";

// Requests through the service worker pass the mocks by in WebKit.
test.use({ ...iPhone13, serviceWorkers: "block" });

const LAST = 64;
const LINE = "The garden plan lists beds, seeds and the week to plant them in. ";
const paragraphs = (name: string, from: number, count: number) =>
  Array.from({ length: count }, (_, i) => `${name} ${from + i}. ${LINE.repeat(4)}`).join("\n\n");
const items = (from: number, count: number, text = LINE) =>
  Array.from({ length: count }, (_, i) => `- Item ${from + i}. ${text}\n`).join("");
const prompt = (n: number) => ({ UserPromptSent: { text: `Question ${n}`, prompt_id: `p${n}`, attachments: [] } });
const conversation = Array.from({ length: 8 }, (_, turn) => [
  prompt(turn + 1),
  agentMessageChunk(paragraphs("Paragraph", turn * 8 + 1, 8)),
  stopped(),
]).flat();

async function openConversation(page: Page, more: unknown[] = [], last = `Paragraph ${LAST}.`) {
  const mock = await mockAcpSession(page, { title: "Garden planner", initialEvents: [...conversation, ...more] });
  await openStructuredSession(page, mock);
  await expect(page.getByText(last)).toBeInViewport();
  return mock;
}

/** WebKit reports a scroll a frame later; no reader turns the phone before that. */
const nextFrame = (page: Page) =>
  page.evaluate(() => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))));

/** Scrolls as a reader does until `reading` is just above the top edge. */
async function readAt(page: Page, reading: string | Locator) {
  const target = typeof reading === "string" ? page.getByText(reading) : reading;
  // A conversation that just opened still settles at its end, so one early scroll may not hold.
  await expect(async () => {
    await target.evaluate((el) => {
      const view = el.closest("[data-testid=acp-viewport]")!;
      view.dispatchEvent(new WheelEvent("wheel"));
      view.scrollTop += el.getBoundingClientRect().top - view.getBoundingClientRect().top + 5;
    });
    await expect(page.getByRole("button", { name: "Jump to latest" })).toBeVisible({ timeout: 500 });
  }).toPass();
  await nextFrame(page);
}

/** Safari on iPhone leaves the focus where it was when a button is tapped; the engines here move it. */
const keepFocusOnTap = (page: Page) =>
  page.addInitScript(() =>
    document.addEventListener("mousedown", (e) => {
      if ((e.target as Element).closest("button")) e.preventDefault();
    }),
  );

test("a tap elsewhere closes Send options, and new text does not bring it back", async ({ page }) => {
  await keepFocusOnTap(page);
  await page.route("**/acp/scheduled-prompts", (r) => r.fulfill({ json: [] }));
  await openConversation(page);
  const options = page.getByRole("button", { name: "Send options" });
  const menu = page.getByRole("group", { name: "Send later" });
  const message = page.locator("[data-session-composer] textarea");

  await message.fill("Water the beds");
  await options.tap();
  await expect(menu).toBeVisible();
  await page.getByTestId("acp-viewport").tap({ position: { x: 40, y: 100 } });
  await expect(menu).toBeHidden();

  await options.tap();
  await expect(menu).toBeVisible();
  await message.fill("");
  await expect(options).toBeDisabled();
  await message.fill("Plant the seeds");
  await expect(options).toBeEnabled();
  await expect(menu).toBeHidden();
});

test("Escape in a dialog over Send options leaves the menu and the focus alone", async ({ page }) => {
  await keepFocusOnTap(page);
  await page.route("**/acp/scheduled-prompts", (r) => r.fulfill({ json: [] }));
  await openConversation(page);
  const message = page.locator("[data-session-composer] textarea");
  await message.fill("Water the beds");
  await page.getByRole("button", { name: "Send options" }).tap();
  const menu = page.getByRole("group", { name: "Send later" });
  await expect(menu).toBeVisible();

  await page.keyboard.press("ControlOrMeta+k");
  const palette = page.getByRole("dialog", { name: "Command palette" });
  await expect(palette).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(palette).toBeHidden();
  await expect(message).toBeFocused();
  await expect(menu).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(menu).toBeHidden();
});

// The first width swaps the phone layout for the wide one, which builds the conversation anew; the second does not.
for (const landscape of [
  { width: 844, height: 390 },
  { width: 667, height: 375 },
])
  test(`turning the phone to ${landscape.width}px keeps the message being read, or the end`, async ({ page }) => {
    const portrait = page.viewportSize()!;
    await openConversation(page);
    const viewport = page.getByTestId("acp-viewport");
    const turn = async (size: typeof portrait) => {
      await page.setViewportSize(size);
      await expect
        .poll(() => viewport.evaluate((el) => el.clientWidth > 500 && el.clientHeight > 0))
        .toBe(size.width > size.height);
    };
    const staysThroughTurns = async (text: string) => {
      for (const size of [landscape, portrait]) {
        await turn(size);
        await expect(page.getByText(text)).toBeInViewport();
      }
    };

    await readAt(page, "Paragraph 29.");
    await staysThroughTurns("Paragraph 29.");

    await page.getByRole("button", { name: "Jump to latest" }).tap();
    await staysThroughTurns(`Paragraph ${LAST}.`);
  });

test("the reader can still scroll up after the phone turned with the keyboard open", async ({ page }) => {
  // An Android phone, whose keyboard shrinks the page; on its side that leaves the conversation no height.
  await page.setViewportSize({ width: 360, height: 380 });
  const mock = await openConversation(page);
  const view = page.getByTestId("acp-viewport");
  await page.setViewportSize({ width: 740, height: 150 });
  await expect(view).toHaveJSProperty("clientHeight", 0);
  await page.setViewportSize({ width: 740, height: 320 });
  await expect(view).not.toHaveJSProperty("clientHeight", 0);

  await readAt(page, "Paragraph 29.");
  mock.pushEvents([agentMessageChunk("New text."), stopped()]);
  await expect(page.getByText("New text.")).toBeAttached();
  await nextFrame(page);
  await expect(page.getByText("Paragraph 29.")).toBeInViewport();
});

for (const then of ["coming back", "a turn"])
  test(`an answer that grew keeps the text being read after ${then}`, async ({ page }) => {
    // One paragraph, so that the block at the top edge itself grows. It is typed out, so wait for its last words.
    const answer = `The answer. ${LINE.repeat(40)}So far.`;
    const mock = await openConversation(page, [prompt(9), agentMessageChunk(answer)], "So far.");
    const reading = page.getByText("The answer.");
    const view = page.getByTestId("acp-viewport");
    /** How much of the answer is above the top edge, as a share of it. */
    const shareAbove = () =>
      reading.evaluate((el) => {
        const { top, height } = el.getBoundingClientRect();
        return (el.closest("[data-testid=acp-viewport]")!.getBoundingClientRect().top - top) / height;
      });
    await readAt(page, "The answer.");
    await view.evaluate((el) => (el.scrollTop += 300));
    await nextFrame(page);
    mock.pushEvents([agentMessageChunk(` ${LINE.repeat(80)}The end.`), stopped()]);
    await expect(reading).toContainText("The end.");
    await nextFrame(page);
    const share = await shareAbove();

    if (then === "coming back") {
      // Not a reload: Playwright ends its touch mode before the page is gone, and that changes the sizes being saved.
      await page.evaluate(() => {
        history.pushState(null, "", "/");
        dispatchEvent(new PopStateEvent("popstate"));
      });
      await expect(view).toHaveCount(0);
      await page.goBack();
    } else {
      await page.setViewportSize({ width: 844, height: 390 });
      await expect(view).toHaveJSProperty("clientWidth", 830);
    }
    await expect(reading).toContainText("The end.");
    await expect.poll(async () => Math.abs((await shareAbove()) - share)).toBeLessThan(0.01);
  });

for (const left of ["the end", "the middle"])
  test(`scrolling up right after opening is not undone in a conversation left at ${left}`, async ({ page }) => {
    await openConversation(page);
    const reading = left === "the end" ? `Paragraph ${LAST}.` : "Paragraph 29.";
    await readAt(page, "Paragraph 29.");
    if (left === "the end") await page.getByRole("button", { name: "Jump to latest" }).tap();
    await expect(page.getByText(reading)).toBeInViewport();
    await page.addInitScript(() => {
      // The first scroll event is that of the position being put back, ahead of the passes that repeat it.
      const onScroll = ({ target: view }: Event) => {
        if (!(view instanceof HTMLElement) || view.scrollTop < 1500) return;
        document.removeEventListener("scroll", onScroll, true);
        view.dispatchEvent(new WheelEvent("wheel"));
        view.scrollTop -= 1500;
        // Past the last of those passes.
        setTimeout(() => document.documentElement.setAttribute("data-settled", ""), 400);
      };
      document.addEventListener("scroll", onScroll, true);
    });
    await page.reload();
    await page.locator("html[data-settled]").waitFor();
    await expect(page.getByRole("button", { name: "Jump to latest" })).toBeVisible();
    await expect(page.getByText(reading)).not.toBeInViewport();
  });

test("a turn keeps the list item being read, and goes to a summary that is folded again", async ({ page }) => {
  // Safari before 17.4 has no such check.
  await page.addInitScript(() => Reflect.deleteProperty(Element.prototype, "checkVisibility"));
  // Long items wrap less at the new width and short ones do not, so a share of the whole list is another item.
  const list = items(1, 14, LINE.repeat(4)) + items(15, 26, "Water.");
  await openConversation(
    page,
    [
      { ConversationCompactionSummary: { compaction_id: "c1", text: paragraphs("Summary", 1, 20) } },
      prompt(9),
      agentMessageChunk(`${list}\n\n${paragraphs("Step", 1, 6)}`),
      stopped(),
    ],
    "Step 6.",
  );
  await readAt(page, "Item 20.");
  await page.setViewportSize({ width: 667, height: 375 });
  await expect(page.getByTestId("acp-viewport")).toHaveJSProperty("clientWidth", 667);
  await expect(page.getByText("Item 20.")).toBeInViewport();

  const summary = page.getByText("Compaction summary");
  await summary.evaluate((el: HTMLElement) => el.click());
  await expect(page.getByText("Summary 10.")).toBeVisible();
  await readAt(page, "Summary 10.");
  await page.setViewportSize({ width: 844, height: 390 });
  await expect(page.getByText("Summary 10.")).toBeHidden();
  await expect(summary).toBeInViewport();
});

for (const [reading, kept] of [
  ["the text after it", "Step 1."],
  ["its last card", "Step 1."],
  ["its last card, with no text after it", "4 actions"],
] as const)
  test(`a turn that closes a group of tool cards shows ${kept} to a reader at ${reading}`, async ({ page }) => {
    const tools = ["t1", "t2", "t3", "t4"].flatMap((id) => [
      toolCallStarted({ id, name: `Look up ${id}`, kind: "read", args_preview: "{}" }),
      { ToolCallCompleted: { tool_call_id: id, is_error: false, content: "" } },
    ]);
    const next = kept === "Step 1." ? [] : [stopped(), prompt(10)];
    const answer = [agentMessageChunk("Before."), ...tools, ...next, agentMessageChunk(paragraphs("Step", 1, 12))];
    await openConversation(page, [prompt(9), ...answer, stopped()], "Step 12.");
    const cards = page.locator("[data-tool-id]");
    await page.getByText("4 actions").evaluate((el: HTMLElement) => el.click());
    await expect(cards).toHaveCount(4);
    await readAt(page, reading === "the text after it" ? "Step 1." : cards.last());
    await page.setViewportSize({ width: 844, height: 390 });
    await expect(cards).toHaveCount(0);
    await expect(page.getByText(kept)).toBeInViewport();
  });
