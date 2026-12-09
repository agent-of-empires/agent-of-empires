import { test, expect } from "./helpers/mockedTest";
import type { Page } from "@playwright/test";
import { openLiveTerminal } from "./helpers/liveTerminal";
import { DESKTOP } from "./helpers/viewports";

// Shift+drag is the local selection in both screens; jsdom has no caret hit-testing, so this runs in a browser.
test.describe("Live terminal Shift-drag copy (desktop)", () => {
  test.use(DESKTOP);

  const FIRST = "COPYME alpha beta gamma";
  // Trailing blanks, as a full-screen app pads its rows.
  const content = [`${FIRST}     `, "second row", ...Array<string>(22).fill("")].join("\n") + "\n";
  const clipboard = (page: Page) => page.evaluate(() => navigator.clipboard.readText());
  const nativeCopy = (page: Page) =>
    page.evaluate(() => {
      const data = new DataTransfer();
      const event = new ClipboardEvent("copy", { clipboardData: data, bubbles: true, cancelable: true });
      document.querySelector("textarea[aria-label='Live terminal input']")!.dispatchEvent(event);
      return { text: data.getData("text/plain"), taken: event.defaultPrevented };
    });

  for (const [screen, flags] of [
    ["the normal screen", {}],
    ["a mouse app's screen", { altScreen: true, mouse: true, mouseSgr: true }],
  ] as const) {
    test(`Shift-drag on ${screen} selects from the press, copies on release, and a native copy takes it`, async ({
      page,
    }) => {
      await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
      const handle = await openLiveTerminal(page, { settings: { desktopFontSize: 14 } });
      await handle.pushLiveFrame({ content, rows: 24, history: 0, cursor: null, ...flags });
      const first = page.getByText(FIRST, { exact: false }).first();
      const second = page.getByText("second row", { exact: true });
      await second.waitFor();
      await page.locator("[data-live-terminal]").first().click();
      const input = page.getByRole("textbox", { name: "Live terminal input" });
      await expect(input).toBeFocused();
      await page.evaluate(() => navigator.clipboard.writeText("BEFORE"));
      const sent = handle.liveMessages.length;

      const a = (await first.boundingBox())!;
      const b = (await second.boundingBox())!;
      const cell = b.width / "second row".length;
      await page.keyboard.down("Shift");
      // Left half of "alpha"'s first cell, to the right half of "second"'s last.
      await page.mouse.move(a.x + 7 * cell + 1, a.y + a.height / 2);
      await page.mouse.down();
      await page.mouse.move(b.x + 6 * cell - 1, b.y + b.height / 2, { steps: 6 });
      await page.mouse.up();
      await page.keyboard.up("Shift");

      const want = "alpha beta gamma\nsecond";
      await expect.poll(() => clipboard(page)).toBe(want);
      expect(await page.evaluate(() => window.getSelection()?.toString().startsWith("alpha"))).toBe(true);
      await expect(input).toBeFocused();
      // The drag stays local: no mouse report reaches the app.
      expect(handle.liveMessages.slice(sent).some((m) => /\x1b\[</.test(m.toString("latin1")))).toBe(false);

      // Cmd+C copies while the hidden input has focus.
      expect(await nativeCopy(page)).toEqual({ text: want, taken: true });
      // A selection outside the terminal keeps the browser's own copy.
      await page.evaluate(() => {
        const outside = document.createElement("p");
        outside.textContent = "outside text";
        document.body.append(outside);
        window.getSelection()!.selectAllChildren(outside);
      });
      expect((await nativeCopy(page)).taken).toBe(false);
    });
  }
});
