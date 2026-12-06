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
    await expect.poll(() => pastes(handle)).toEqual([{ type: "paste", text: "first line\nsecond", submit: true }]);
    expect(handle.liveInput.length).toBe(typedBefore);
  });

  test("with the keyboard up, the bar's Compose moves typing into the sheet", async ({ page }) => {
    await openLiveTerminal(page, { mobile: true });
    await page.getByRole("button", { name: "Message pinch-test", exact: true }).tap();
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
      await expect.poll(() => pastes(handle)).toEqual([{ type: "paste", text: "go", submit: true }]);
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

  test("the default key row fits one line, and an eight-key row still does not scroll", async ({ page }) => {
    const handle = await openLiveTerminal(page, { mobile: true });
    const row = ["Escape", "Tab", "Shift+Tab", "Enter", "Ctrl", "Paste from clipboard"];
    const tops = [];
    for (const name of row) {
      const key = page.getByRole("button", { name, exact: true });
      await expect(key).toBeVisible();
      tops.push((await key.boundingBox())!.y);
    }
    expect(new Set(tops).size, `the default row's keys share one line: ${tops}`).toBe(1);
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

  test("a long-press moves the joystick to the left edge, clear of the bars below, and it stays there", async ({
    page,
  }) => {
    await openLiveTerminal(page, { mobile: true });
    const pad = page.getByRole("group", { name: "Arrow keys joystick" });
    const start = (await pad.boundingBox())!;
    const cdp = await page.context().newCDPSession(page);
    const touch = (type: string, x: number, y: number) =>
      cdp.send("Input.dispatchTouchEvent", {
        type,
        touchPoints: type === "touchEnd" ? [] : [{ x, y }],
      } as never);
    const cx = start.x + start.width / 2;
    const cy = start.y + start.height / 2;
    await touch("touchStart", cx, cy);
    await expect(pad).toHaveAttribute("data-moving", "true");
    // Dropped low on the left, past the bottom of the terminal area, so the clamp has to hold it above the bars.
    for (const step of [20, 60, 120, 200, 260]) await touch("touchMove", cx - step, cy + step);
    await touch("touchEnd", cx - 260, cy + 260);
    await expect(pad).not.toHaveAttribute("data-moving");

    const placed = async () => {
      const r = await pad.evaluate((el) => {
        const own = el.getBoundingClientRect();
        const area = el.parentElement!.getBoundingClientRect();
        const below = [...document.querySelectorAll("[data-terminal-toolbar], [data-live-control-strip]")].map(
          (bar) => bar.getBoundingClientRect().top,
        );
        return {
          leftGap: own.left - area.left,
          top: own.top,
          bottom: own.bottom,
          areaTop: area.top,
          areaBottom: area.bottom,
          below,
        };
      });
      return { ...r, clearOfBars: r.below.every((top) => r.bottom <= top) };
    };
    await expect.poll(async () => (await placed()).leftGap).toBe(8);
    const dropped = await placed();
    // Dropped below the area, it rests on the left side's floor: an 8px gap above the area's bottom.
    expect(dropped.areaBottom - dropped.bottom).toBe(8);
    expect(dropped.top).toBeGreaterThanOrEqual(dropped.areaTop);
    expect(dropped.below.length).toBeGreaterThan(0);
    expect(dropped.clearOfBars).toBe(true);

    await openLiveTerminal(page, { mobile: true });
    await expect.poll(async () => (await placed()).leftGap).toBe(8);
    expect((await placed()).bottom).toBe(dropped.bottom);
  });

  test("dragging the joystick sends arrows and never opens the sidebar", async ({ page }) => {
    const handle = await openLiveTerminal(page, { mobile: true });
    const pad = page.getByRole("group", { name: "Arrow keys joystick" });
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
