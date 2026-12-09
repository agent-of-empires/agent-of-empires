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
  // The browser's clipboard outlives a test, so each run seeds it, through the real write even where the page lacks one.
  const seed = (page: Page) =>
    page.evaluate(() =>
      (window as unknown as { seedClipboard: (text: string) => Promise<void> }).seedClipboard("BEFORE"),
    );
  // Playwright can't press a native Cmd+C here (Ctrl+C goes to the terminal on Linux), so this dispatches the copy
  // event the browser would send the focused input.
  const copyEvent = (page: Page) =>
    page.evaluate(() => {
      const data = new DataTransfer();
      const event = new ClipboardEvent("copy", { clipboardData: data, bubbles: true, cancelable: true });
      document.querySelector("textarea[aria-label='Live terminal input']")!.dispatchEvent(event);
      return { text: data.getData("text/plain"), taken: event.defaultPrevented };
    });
  /** Selects from `from` in the terminal's text to `to` in a node `toSelector` finds (the terminal's own by default). */
  const select = (page: Page, from: string, to: string, toSelector = "[data-live-content]") =>
    page.evaluate(
      ([from, to, toSelector]) => {
        const textIn = (root: Element, text: string) => {
          const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
          for (let n = walker.nextNode(); n; n = walker.nextNode()) {
            const at = n.textContent!.indexOf(text);
            if (at >= 0) return { node: n, at };
          }
          throw new Error(`no text ${text}`);
        };
        const a = textIn(document.querySelector("[data-live-content]")!, from);
        const b = textIn(document.querySelector(toSelector)!, to);
        window.getSelection()!.setBaseAndExtent(a.node, a.at, b.node, b.at + to.length);
      },
      [from, to, toSelector] as const,
    );

  for (const [screen, flags, asyncWrite] of [
    ["the normal screen", {}, true],
    ["a mouse app's screen", { altScreen: true, mouse: true, mouseSgr: true }, true],
    ["the normal screen without the async clipboard write", {}, false],
  ] as const) {
    test(`Shift-drag on ${screen} selects from the press and copies on release`, async ({ page }) => {
      await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
      await page.addInitScript((asyncWrite) => {
        const write = Clipboard.prototype.writeText;
        Object.defineProperty(window, "seedClipboard", {
          value: (text: string) => write.call(navigator.clipboard, text),
        });
        if (!asyncWrite)
          Object.defineProperty(Clipboard.prototype, "writeText", { value: undefined, configurable: true });
      }, asyncWrite);
      const handle = await openLiveTerminal(page, { settings: { desktopFontSize: 14 } });
      await handle.pushLiveFrame({ content, rows: 24, history: 0, cursor: null, ...flags });
      const first = page.getByText(FIRST, { exact: false }).first();
      const second = page.getByText("second row", { exact: true });
      await second.waitFor();
      await page.locator("[data-live-terminal]").first().click();
      const input = page.getByRole("textbox", { name: "Live terminal input" });
      await expect(input).toBeFocused();
      await seed(page);
      await expect.poll(() => clipboard(page)).toBe("BEFORE");
      const sent = handle.liveMessages.length;

      const a = (await first.boundingBox())!;
      const b = (await second.boundingBox())!;
      const cell = b.width / "second row".length;
      await page.keyboard.down("Shift");
      // An earlier selection away from the press, which the browser's own Shift+press would extend. It's made with
      // Shift already down: a key press in the focused input puts the selection back in the input.
      await select(page, "row", "row");
      // Left half of "alpha"'s first cell, to the right half of "second"'s last.
      await page.mouse.move(a.x + 7 * cell + 1, a.y + a.height / 2);
      await page.mouse.down();
      await page.mouse.move(b.x + 6 * cell - 1, b.y + b.height / 2, { steps: 6 });
      await page.mouse.up();
      await page.keyboard.up("Shift");

      const want = "alpha beta gamma\nsecond";
      await expect.poll(() => clipboard(page)).toBe(want);
      // The copy keeps the selection and the input's focus.
      expect(await page.evaluate(() => window.getSelection()?.toString().startsWith("alpha"))).toBe(true);
      await expect(input).toBeFocused();
      // The drag stays local: no mouse report reaches the app.
      expect(handle.liveMessages.slice(sent).some((m) => /\x1b\[</.test(m.toString("latin1")))).toBe(false);

      // A copy event on the focused input takes the terminal's selection.
      expect(await copyEvent(page)).toEqual({ text: want, taken: true });
      // A selection reaching outside the terminal keeps the browser's own copy.
      await page.evaluate(() => {
        const outside = document.createElement("p");
        outside.id = "outside";
        outside.textContent = "outside text";
        document.body.append(outside);
      });
      await select(page, "alpha", "outside", "#outside");
      expect((await copyEvent(page)).taken).toBe(false);
    });
  }
});
