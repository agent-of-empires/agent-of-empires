import { test, expect } from "./helpers/mockedTest";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped, toolCallStarted } from "./helpers/acpMock";

const call = (n: number) =>
  toolCallStarted({
    id: `g-${n}`,
    name: `Read file-${n}.ts`,
    kind: "read",
    args_preview: JSON.stringify({ path: `file-${n}.ts` }),
  });
const thought = (text: string) => ({ AgentThoughtChunk: { text } });

test("thinking between tool calls and runs past 10 calls fold into one group", async ({ page }) => {
  const calls = Array.from({ length: 14 }, (_, i) => call(i + 1));
  const mock = await mockAcpSession(page, {
    title: "story-tool-group-thinking",
    initialEvents: [
      thought("Opening thought."),
      ...calls.slice(0, 4),
      thought("Alpha thought."),
      ...calls.slice(4, 9),
      thought("Beta thought."),
      ...calls.slice(9),
      thought("Closing thought."),
      agentMessageChunk("All done."),
      stopped(),
    ],
  });
  await openStructuredSession(page, mock);

  await expect(page.getByText("All done.")).toBeVisible();
  const groups = page.getByRole("button").filter({ hasText: /\d+ actions/ });
  await expect(groups).toHaveCount(1);
  await expect(groups.first()).toContainText("14 actions");
  await expect(page.locator("summary", { hasText: "Thinking" })).toHaveCount(0);

  await groups.first().click();
  const thinking = page.locator("summary", { hasText: "Thinking" });
  await expect(thinking).toHaveCount(4);
  for (const s of await thinking.all()) await s.click();
  await expect(page.getByText("Opening thought.")).toBeVisible();
  await expect(page.getByText("Closing thought.")).toBeVisible();
  await expect(page.getByText("Alpha thought.")).toBeVisible();
  await expect(page.getByText("Beta thought.")).toBeVisible();

  const order = await page.evaluate(() => {
    const pos = (needle: string) => {
      const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
      for (let n = walker.nextNode(); n; n = walker.nextNode()) {
        if (n.textContent?.includes(needle)) return n;
      }
      throw new Error(`missing ${needle}`);
    };
    const seq = [
      "Opening thought.",
      "file-1.ts",
      "file-4.ts",
      "Alpha thought.",
      "file-5.ts",
      "file-9.ts",
      "Beta thought.",
      "file-10.ts",
      "file-14.ts",
      "Closing thought.",
      "All done.",
    ].map(pos);
    return seq.slice(1).map((n, i) => !!(seq[i]!.compareDocumentPosition(n) & Node.DOCUMENT_POSITION_FOLLOWING));
  });
  expect(order).toEqual(Array(10).fill(true));
});
