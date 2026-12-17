import { test, expect, observeFor } from "./helpers/mockedTest";
import type { MockHandle } from "./helpers/terminal-mocks";
import { openLiveTerminal } from "./helpers/liveTerminal";
import { clickSidebarSession, openMobileSidebar } from "./helpers/sidebar";
import { seedSettings } from "./helpers/terminal-mocks";
import { iPhone13 } from "./helpers/viewports";

const pastes = (handle: MockHandle) =>
  handle.liveMessages.flatMap((message) => {
    try {
      const parsed = JSON.parse(message.toString()) as { type?: string };
      return parsed.type === "paste" ? [parsed] : [];
    } catch {
      return [];
    }
  });

test.describe("Live terminal mobile controls", () => {
  test.use(iPhone13);

  test("the sheet clears the home indicator, typing stays in it, and Send pastes once and drops focus", async ({
    page,
  }) => {
    const cdp = await page.context().newCDPSession(page);
    await cdp.send("Emulation.setSafeAreaInsetsOverride" as never, { insets: { bottom: 34 } } as never);
    const handle = await openLiveTerminal(page, { mobile: true });
    const typedBefore = handle.liveInput.length;

    await page.getByRole("button", { name: "Compose" }).tap();
    const message = page.getByRole("textbox", { name: "Message" });
    await expect(message).toBeFocused();
    const sheet = page.getByRole("dialog", { name: "Compose" });
    expect(await sheet.evaluate((el) => innerHeight - el.getBoundingClientRect().bottom)).toBe(34);
    await page.keyboard.type("first line");
    await page.keyboard.press("Enter");
    await page.keyboard.type("second");
    await page.getByRole("button", { name: "Send" }).tap();

    await expect(sheet).toHaveCount(0);
    await expect(page.getByLabel("Live terminal input")).not.toBeFocused();
    expect(await page.evaluate(() => document.activeElement === document.body)).toBe(true);
    await expect
      .poll(() => pastes(handle))
      .toEqual([{ type: "paste", text: "first line\nsecond", submit: true, request_id: expect.any(Number) }]);
    expect(handle.liveInput.length).toBe(typedBefore);
  });

  test("a swipe down minimizes the sheet and keeps the draft, which survives a reload with the caret at the end", async ({
    page,
  }) => {
    await openLiveTerminal(page, { mobile: true });
    await page.getByRole("button", { name: "Compose" }).tap();
    const message = page.getByRole("textbox", { name: "Message" });
    await page.keyboard.type("keep this");
    await page.keyboard.press("Enter");
    await page.keyboard.type("for later");

    // The drag starts on the header's title, which belongs to the swipe area.
    const box = (await page.getByRole("dialog").getByText("Compose", { exact: true }).boundingBox())!;
    const cdp = await page.context().newCDPSession(page);
    const touch = (type: string, y: number) =>
      cdp.send("Input.dispatchTouchEvent", {
        type,
        touchPoints: type === "touchEnd" ? [] : [{ x: box.x + box.width / 2, y }],
      } as never);
    const y = box.y + box.height / 2;
    await touch("touchStart", y);
    for (const dy of [30, 60, 100]) await touch("touchMove", y + dy);
    await touch("touchEnd", y + 100);
    await expect(page.getByRole("dialog", { name: /^Compose a message/ })).toHaveCount(0);

    const draft = page.getByRole("button", { name: "Compose, draft saved. Tap to continue" });
    await expect(draft).toHaveText("Draft");
    await page.reload();
    await draft.tap();
    const kept = "keep this\nfor later";
    await expect(message).toHaveValue(kept);
    expect(await message.evaluate((el: HTMLTextAreaElement) => [el.selectionStart, el.selectionEnd])).toEqual([
      kept.length,
      kept.length,
    ]);
  });

  test("with the keyboard up, the bar's Compose moves typing into the sheet", async ({ page }) => {
    await openLiveTerminal(page, { mobile: true });
    await page
      .getByRole("button", {
        name: "Type in terminal. Opens the keyboard; keys go straight to pinch-test",
        exact: true,
      })
      .tap();
    await expect(page.getByLabel("Live terminal input")).toBeFocused();

    await page.getByRole("button", { name: "Compose" }).tap();
    await expect(page.getByRole("textbox", { name: "Message" })).toBeFocused();
  });

  for (const chord of ["Control+Enter", "Meta+Enter"]) {
    test(`${chord} pastes once and hands focus to the terminal`, async ({ page }) => {
      const handle = await openLiveTerminal(page, { mobile: true });
      const typedBefore = handle.liveInput.length;

      await page.getByRole("button", { name: "Compose" }).tap();
      await expect(page.getByRole("textbox", { name: "Message" })).toBeFocused();
      await page.keyboard.type("go");
      await page.keyboard.press(chord);

      await expect(page.getByRole("dialog", { name: "Compose" })).toHaveCount(0);
      await expect(page.getByLabel("Live terminal input")).toBeFocused();
      await expect
        .poll(() => pastes(handle))
        .toEqual([{ type: "paste", text: "go", submit: true, request_id: expect.any(Number) }]);
      expect(handle.liveInput.length).toBe(typedBefore);
    });
  }

  test("Enter sends the line and puts the soft keyboard away; Shift+Enter keeps it up", async ({ page }) => {
    const handle = await openLiveTerminal(page, { mobile: true });
    const input = page.getByLabel("Live terminal input");
    await input.focus();
    // The soft keyboard occludes the bottom of the visual viewport.
    await page.evaluate(async () => {
      const vv = window.visualViewport!;
      const height = window.innerHeight - 300;
      Object.defineProperty(vv, "height", { get: () => height, configurable: true });
      vv.dispatchEvent(new Event("resize"));
      // Two frames, so the keyboard state the resize set has rendered.
      await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    });
    await page.keyboard.press("Shift+Enter");
    await expect(input).toBeFocused();
    await page.keyboard.press("Enter");
    await expect.poll(() => handle.liveInput.map((b) => b.toString())).toContain("\r");
    await expect(input).not.toBeFocused();
  });

  test("Tab and Shift+Tab from the terminal input go to the pane, keep focus there and leave a latched Ctrl for the next key", async ({
    page,
  }) => {
    const handle = await openLiveTerminal(page, { mobile: true });
    const input = page.getByLabel("Live terminal input");
    const ctrl = page.getByRole("button", { name: "Ctrl", exact: true });
    await page.getByRole("button", { name: /^Type in terminal/ }).tap();
    await ctrl.tap();
    await expect(ctrl).toHaveAttribute("aria-pressed", "true");
    await expect(input).toBeFocused();

    const before = handle.liveInput.length;
    const sent = () => handle.liveInput.slice(before).map((b) => b.toString());
    const expected: string[] = [];
    for (const [key, bytes] of [
      ["Tab", "\t"],
      ["Shift+Tab", "\x1b[Z"],
    ] as const) {
      await page.keyboard.press(key);
      await expect(input, key).toBeFocused();
      expected.push(bytes);
      await expect.poll(sent, key).toEqual(expected);
      await expect(ctrl, key).toHaveAttribute("aria-pressed", "true");
    }
    await page.keyboard.press("c");
    await expect.poll(sent).toEqual([...expected, "\x03"]);
    await expect(ctrl).toHaveAttribute("aria-pressed", "false");
  });

  test("the default key row fits one line, and an eight-key row still does not scroll", async ({ page }) => {
    const handle = await openLiveTerminal(page, { mobile: true });
    const row = ["Escape", "Tab", "Paste from clipboard"];
    for (const name of [...row, "Enter"]) await expect(page.getByRole("button", { name, exact: true })).toBeVisible();
    // Ctrl is drawn only while the keyboard is open.
    await expect(page.getByRole("button", { name: "Ctrl", exact: true })).toHaveCount(0);
    await page.getByRole("button", { name: /^Type in terminal/ }).tap();
    await expect(page.getByRole("button", { name: "Ctrl", exact: true })).toBeVisible();
    await page.getByRole("button", { name: "Hide keyboard" }).tap();
    await expect(page.getByRole("button", { name: "Ctrl", exact: true })).toHaveCount(0);
    // Compose sits in the typing bar, not the row.
    await expect(page.locator("[data-terminal-toolbar]").getByRole("button", { name: "Compose" })).toHaveCount(0);
    await expect(page.locator("[data-terminal-typing-bar]").getByRole("button", { name: "Compose" })).toBeVisible();
    await page.getByRole("button", { name: "Tab", exact: true }).tap();
    await expect.poll(() => handle.liveInput.map((b) => b.toString())).toContain("\t");

    await seedSettings(page, {
      mobileToolbarKeys: ["esc", "tab", "shift-tab", "ctrl", "backspace", "enter", "paste", "compose"],
    });
    await page.reload();
    await openMobileSidebar(page);
    await clickSidebarSession(page, "pinch-test");
    const enter = page.getByRole("button", { name: "Enter", exact: true });
    await expect(enter).toBeVisible();
    // A row with its own Compose key leaves the bar without one.
    await expect(page.getByRole("button", { name: "Compose", exact: true })).toHaveCount(1);
    await expect(page.locator("[data-terminal-typing-bar]").getByRole("button", { name: "Compose" })).toHaveCount(0);
    expect((await enter.boundingBox())!.width).toBeGreaterThanOrEqual(40);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  });

  test("the key row sits low and inset from the corners without a keyboard, and keeps the full inset with one", async ({
    page,
  }) => {
    const cdp = await page.context().newCDPSession(page);
    await cdp.send("Emulation.setSafeAreaInsetsOverride" as never, { insets: { bottom: 34 } } as never);
    await openLiveTerminal(page, { mobile: true });
    const esc = page.getByRole("button", { name: "Escape" });
    const layout = () =>
      esc.evaluate((key) => {
        const bar = key.parentElement!.getBoundingClientRect();
        const cap = key.getBoundingClientRect();
        return {
          barGap: innerHeight - bar.bottom,
          keyGap: innerHeight - cap.bottom,
          left: cap.left,
          height: cap.height,
        };
      });
    // 34 - 8 below the keys, and 0.7 * 34 in from each corner.
    const closed = await layout();
    expect(closed).toMatchObject({ barGap: 0, keyGap: 26, height: 36 });
    expect(closed.left).toBeCloseTo(23.8, 0);

    await page.getByLabel("Live terminal input").focus();
    await expect.poll(async () => (await layout()).keyGap).toBe(40);
    expect(await layout()).toMatchObject({ barGap: 0, left: 8, height: 40 });
  });

  test("the joystick ends the bottom row after Compose, a drag that leaves it keeps steering, and Tab from Compose shows its arrow buttons above Back to live", async ({
    page,
  }) => {
    const handle = await openLiveTerminal(page, { mobile: true });
    const pad = page.locator("[data-arrow-joystick]");
    const row = page.locator("[data-terminal-typing-bar]");
    const layout = await row.evaluate((bar) => {
      const pad = bar.querySelector("[data-arrow-joystick]")!.getBoundingClientRect();
      const compose = [...bar.querySelectorAll("button")].find((b) => b.textContent === "Compose")!;
      const c = compose.getBoundingClientRect();
      return {
        last: bar.lastElementChild!.contains(bar.querySelector("[data-arrow-joystick]")),
        afterCompose: pad.left >= c.right,
        size: [pad.width, pad.height],
        inside: pad.left >= 0 && pad.right <= innerWidth && pad.top >= 0 && pad.bottom <= innerHeight,
        sameRow: Math.abs(pad.top + pad.height / 2 - (c.top + c.height / 2)) <= 1,
      };
    });
    expect(layout).toEqual({ last: true, afterCompose: true, size: [48, 48], inside: true, sameRow: true });

    // 20px up is still on the pad (its half is 24px) and sends Up. The drag then goes 90px left, off the pad: only a
    // move seen there can turn it to Left.
    const box = (await pad.boundingBox())!;
    const cx = box.x + box.width / 2;
    const cy = box.y + box.height / 2;
    const cdp = await page.context().newCDPSession(page);
    const touch = (type: string, x: number, y: number) =>
      cdp.send("Input.dispatchTouchEvent", {
        type,
        touchPoints: type === "touchEnd" ? [] : [{ x, y }],
      } as never);
    const sent = (from: number) => handle.liveInput.slice(from).map((b) => b.toString());
    const typedBefore = handle.liveInput.length;
    await touch("touchStart", cx, cy);
    for (const step of [6, 20]) await touch("touchMove", cx, cy - step);
    await expect.poll(() => sent(typedBefore)).toContain("\x1b[A");
    const offPad = { x: cx - 90, y: cy - 20 };
    expect(offPad.x < box.x || offPad.x > box.x + box.width || offPad.y < box.y || offPad.y > box.y + box.height).toBe(
      true,
    );
    const leftBefore = handle.liveInput.length;
    for (const dx of [40, 90]) await touch("touchMove", cx - dx, offPad.y);
    await expect.poll(() => sent(leftBefore)).toContain("\x1b[D");
    await touch("touchEnd", offPad.x, offPad.y);

    // Scrolled up, so Back to live shows in the terminal's bottom right corner, under where the cluster opens.
    await page.evaluate(() => {
      const el = document.querySelector<HTMLElement>("[data-live-terminal] > div")!;
      el.scrollTop = 0;
      el.dispatchEvent(new Event("scroll"));
    });
    await expect(page.getByRole("button", { name: "Back to live" })).toBeVisible();

    const keys = page.getByRole("group", { name: "Arrow keys" });
    expect((await keys.boundingBox())!.width).toBeLessThanOrEqual(1);
    await page.getByRole("button", { name: "Compose", exact: true }).focus();
    await page.keyboard.press("Tab");
    const up = page.getByRole("button", { name: "Up", exact: true });
    await expect(up).toBeFocused();
    await expect.poll(async () => (await keys.boundingBox())?.width ?? 0).toBeGreaterThan(100);
    const shown = (await keys.boundingBox())!;
    expect(shown.y + shown.height).toBeLessThanOrEqual(box.y);
    // Every button is a 44px target and is the topmost element at its centre, Right included.
    for (const name of ["Up", "Down", "Left", "Right"]) {
      const b = page.getByRole("button", { name, exact: true });
      const r = (await b.boundingBox())!;
      expect([Math.round(r.width), Math.round(r.height)], name).toEqual([44, 44]);
      const top = await page.evaluate(
        ({ x, y }) => document.elementFromPoint(x, y)?.closest("button")?.getAttribute("aria-label") ?? null,
        { x: r.x + r.width / 2, y: r.y + r.height / 2 },
      );
      expect(top, name).toBe(name);
    }
    const before = handle.liveInput.length;
    await page.keyboard.press("Enter");
    await expect.poll(() => sent(before)).toEqual(["\x1b[A"]);
  });

  test("at 375px the Draft button, its dot and the joystick share the bottom row without overlapping, keyboard closed or up", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 375, height: 667 });
    await openLiveTerminal(page, { mobile: true });
    await page.getByRole("button", { name: "Compose" }).tap();
    await page.keyboard.type("keep this");
    await page.getByRole("button", { name: "Minimize. Your draft is kept" }).tap();
    const draft = page.getByRole("button", { name: "Compose, draft saved. Tap to continue" });
    await expect(draft).toHaveText("Draft");

    const row = page.locator("[data-terminal-typing-bar]");
    const layout = () =>
      row.evaluate((bar) => {
        const r = (el: Element) => el.getBoundingClientRect();
        const draft = bar.querySelector('[aria-label="Compose, draft saved. Tap to continue"]')!;
        const dot = r(draft.querySelector("span[aria-hidden]")!);
        const pad = r(bar.querySelector("[data-arrow-joystick]")!);
        const items = [...bar.children].map(r).filter((b) => b.width > 0);
        const apart = items.every((a, i) => items.slice(i + 1).every((b) => a.right <= b.left || b.right <= a.left));
        return {
          apart,
          inside: items.every((b) => b.left >= 0 && b.right <= innerWidth),
          dotInDraft: dot.left >= r(draft).left && dot.right <= r(draft).right,
          dotClearOfPad: dot.right <= pad.left,
          draftUntruncated: draft.scrollWidth <= draft.clientWidth,
        };
      });
    const ok = { apart: true, inside: true, dotInDraft: true, dotClearOfPad: true, draftUntruncated: true };
    expect(await layout(), "keyboard closed").toEqual(ok);
    await page.getByRole("button", { name: /^Type in terminal/ }).tap();
    await expect(page.getByRole("button", { name: "Hide keyboard" })).toBeVisible();
    expect(await layout(), "keyboard up").toEqual(ok);
  });

  test("dragging the joystick sends arrows and never opens the sidebar", async ({ page }) => {
    const handle = await openLiveTerminal(page, { mobile: true });
    const pad = page.locator("[data-arrow-joystick]");
    const box = (await pad.boundingBox())!;
    const cx = box.x + box.width / 2;
    const cy = box.y + box.height / 2;
    const cdp = await page.context().newCDPSession(page);
    const touch = (type: string, x: number, y: number) =>
      cdp.send("Input.dispatchTouchEvent", {
        type,
        touchPoints: type === "touchEnd" ? [] : [{ x, y }],
      } as never);
    const typedBefore = handle.liveInput.length;
    await touch("touchStart", cx, cy);
    for (const step of [4, 8, 16, 24, 30]) await touch("touchMove", cx - step, cy);
    await touch("touchEnd", cx - 30, cy);
    await expect.poll(() => handle.liveInput.slice(typedBefore).map((b) => b.toString())).toContain("\x1b[D");

    // A swipe this long opens the sidebar from the terminal, but not when it runs over the joystick.
    const sidebarOpen = () => page.getByTestId("sidebar-session-row").first().isVisible();
    const swipeRight = (selector: string) =>
      page.evaluate((selector) => {
        const target = document.querySelector<HTMLElement>(selector)!;
        const fire = (type: string, x: number) => {
          const t = new Touch({ identifier: 7, target, clientX: x, clientY: 400 });
          const lifted = type === "touchend";
          target.dispatchEvent(
            new TouchEvent(type, {
              bubbles: true,
              cancelable: true,
              touches: lifted ? [] : [t],
              changedTouches: [t],
            }),
          );
        };
        fire("touchstart", 60);
        fire("touchmove", 120);
        fire("touchmove", 200);
        fire("touchend", 200);
      }, selector);
    await swipeRight("[data-arrow-joystick]");
    await observeFor(page, 400, async () => expect(await sidebarOpen()).toBe(false));
    await swipeRight("[data-live-terminal] > div");
    await expect.poll(sidebarOpen).toBe(true);
  });
});
