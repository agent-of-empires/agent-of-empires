import { test, expect, observeFor } from "./helpers/mockedTest";
import { mockTerminalApis, type MockHandle } from "./helpers/terminal-mocks";
import { openLiveTerminal } from "./helpers/liveTerminal";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";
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
    const handle = await openLiveTerminal(page, {
      mobile: true,
      settings: { mobileFontSize: 14, autoOpenKeyboard: false },
    });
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

  test("words typed in the Structured view are in Compose after a switch to the terminal, and an edit there comes back", async ({
    page,
  }) => {
    const handle = await mockTerminalApis(page);
    // Registered after the terminal mocks, so the Session and its Structured view are this mock's.
    const acp = await mockAcpSession(page, { sessionId: "pinch-test", title: "pinch-test" });
    await page.route(/\/api\/sessions\/pinch-test\/acp\/(terminal-check|disable|enable)$/, (r) => {
      const step = r.request().url().split("/").pop();
      if (step === "terminal-check") {
        return r.fulfill({ json: { context: "continues", reason: null, agent: "claude", container: null } });
      }
      const view = step === "disable" ? "terminal" : "structured";
      acp.setSessionFields({ view, acp_capable: true, keeps_context: true });
      return r.fulfill({ json: { session_id: "pinch-test", view } });
    });
    // A terminal Session without a Structured view, so the way back is a switch too.
    await page.route(/\/api\/sessions\/pinch-test\/surfaces$/, (r) =>
      r.fulfill({
        json: {
          runtime: "pane",
          terminal: { keys: true, live_send: "single", attachment: "many" },
          structured: { transcript: "none", prompt: "none", plan: "none", approvals: "none", keys: false },
        },
      }),
    );
    await openStructuredSession(page, acp);
    const switchTo = async (item: RegExp) => {
      await page.locator("header").getByRole("button", { name: "More options" }).tap();
      await page.getByRole("menuitem", { name: item }).tap();
      await page.getByTestId("switch-view-confirm").tap();
    };
    const composer = page.locator("[data-session-composer] textarea");
    await composer.tap();
    await page.keyboard.insertText("typed in Structured");
    // Right after typing, so the save timer may not have fired: leaving the view saves the words.
    await switchTo(/^Switch to terminal/);
    await handle.waitForLiveReady();

    await page.getByRole("button", { name: "Compose" }).tap();
    const message = page.getByRole("textbox", { name: "Message" });
    await expect(message).toHaveValue("typed in Structured");
    await page.keyboard.type(", then here");
    await page.getByRole("button", { name: /^Minimize/ }).tap();
    await switchTo(/^Switch to structured view/);
    await expect(composer).toHaveValue("typed in Structured, then here");
  });

  test("the message box frame marks the field's focus", async ({ page }) => {
    await openLiveTerminal(page, { mobile: true });
    await page.getByRole("button", { name: "Compose" }).tap();
    const message = page.getByRole("textbox", { name: "Message" });
    await expect(message).toBeFocused();
    const frame = message.locator("xpath=../..");
    const brand = await page.evaluate(() => {
      const probe = document.body.appendChild(document.createElement("div"));
      probe.style.borderColor = "var(--color-brand-600)";
      const color = getComputedStyle(probe).borderTopColor;
      probe.remove();
      return color;
    });
    await expect(frame).toHaveCSS("border-top-color", brand);
    await message.blur();
    await expect(frame).not.toHaveCSS("border-top-color", brand);
  });

  test("a long draft grows the field to 40% of the screen's height, then scrolls", async ({ page }) => {
    await openLiveTerminal(page, { mobile: true });
    await page.getByRole("button", { name: "Compose" }).tap();
    const message = page.getByRole("textbox", { name: "Message" });
    await message.fill(Array.from({ length: 30 }, (_, i) => `line ${i + 1}`).join("\n"));
    const field = await message.evaluate((el) => ({
      height: el.getBoundingClientRect().height,
      limit: innerHeight * 0.4,
      scrolls: el.scrollHeight > el.clientHeight,
    }));
    expect(Math.abs(field.height - field.limit)).toBeLessThanOrEqual(1);
    expect(field.scrolls).toBe(true);
  });

  for (const chord of ["Control+Enter", "Meta+Enter"]) {
    test(`${chord} pastes once and hands focus to the terminal`, async ({ page }) => {
      const handle = await openLiveTerminal(page, {
        mobile: true,
        settings: { mobileFontSize: 14, autoOpenKeyboard: false },
      });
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

  test("Tab and Shift+Tab from the terminal input go to the pane, keep focus there and leave a latched Ctrl for the next key", async ({
    page,
  }) => {
    const handle = await openLiveTerminal(page, {
      mobile: true,
      settings: { mobileFontSize: 14, autoOpenKeyboard: false },
    });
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

  test("dragging the joystick sends arrows and never opens the sidebar", async ({ page }) => {
    const handle = await openLiveTerminal(page, {
      mobile: true,
      settings: { mobileFontSize: 14, autoOpenKeyboard: false },
    });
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
          const t = new Touch({
            identifier: 7,
            target,
            clientX: x,
            clientY: 400,
          });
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
