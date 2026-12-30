import { test, expect } from "./helpers/mockedTest";
import { devices } from "@playwright/test";
import { agentMessageChunk, mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";

// On phones the composer folds away behind a handle that stays tappable in both states.
test.use({ ...devices["iPhone 13"] });

test.describe("mobile conversation chrome collapse", () => {
  test("the composer collapses and hands its height to the transcript", async ({ page }) => {
    const mock = await mockAcpSession(page, {
      title: "story-collapse",
      initialEvents: [agentMessageChunk("hello from the agent")],
    });
    await openStructuredSession(page, mock);
    await waitForComposerConnected(page);

    const composerToggle = page.getByTestId("composer-collapse-toggle");
    await expect(page.getByTestId("header-collapse-toggle")).toHaveCount(0);

    // Measure heights: a clipped child still reports visible, but the row must release its height.
    const heightOf = async (testId: string) =>
      (await (
        testId === "conversation-composer" ? page.locator(`[data-testid^="${testId}-"]`) : page.getByTestId(testId)
      ).boundingBox())!.height;
    const viewportHeight = () => heightOf("acp-viewport");

    await expect(page.getByTestId("composer-footer")).toBeVisible();

    // The draft must survive collapsing; typed before the baseline because the textarea sizes to content.
    const draft = page.getByRole("textbox").first();
    await draft.fill("half-written prompt");

    const composerHeight = await heightOf("conversation-composer");
    expect(composerHeight).toBeGreaterThan(0);
    const bothExpanded = await viewportHeight();

    await expect(composerToggle).toHaveAttribute("aria-label", "Collapse message composer");
    await composerToggle.click();
    await expect.poll(() => heightOf("conversation-composer")).toBe(0);
    await expect(composerToggle).toHaveAttribute("aria-label", "Expand message composer");
    // A collapsed composer is inert: taps and focus() miss it. It is off the accessibility tree, so query the DOM.
    await page.mouse.click(150, 250);
    const focusedAfter = await page.evaluate(() => {
      document.querySelector<HTMLTextAreaElement>("textarea")?.focus();
      return document.activeElement?.tagName ?? null;
    });
    expect(focusedAfter).not.toBe("TEXTAREA");
    expect(await viewportHeight()).toBeCloseTo(bothExpanded + composerHeight, 0);

    await composerToggle.click();
    await expect.poll(() => heightOf("conversation-composer")).toBe(composerHeight);
    expect(await viewportHeight()).toBeCloseTo(bothExpanded, 0);

    await expect(draft).toHaveValue("half-written prompt");
    await draft.fill("still typing");
    await page.getByRole("button", { name: "Send message" }).click();
    await expect.poll(() => mock.promptBodies.map((b) => b.text)).toContain("still typing");
  });

  // #6136: the open menu stays inside the viewport and above the composer, and its last item is reachable.
  for (const [length, branch] of [
    ["long", "feat/lifecycle-primitives-for-background-tasks-workflows-and-wakeups"],
    ["short", "feat/menu"],
  ]) {
    test(`the header's ⋯ menu ends above the composer and scrolls to Sign out for a ${length} branch`, async ({
      page,
    }) => {
      const mock = await mockAcpSession(page, {
        title: "story-menu",
        initialEvents: [agentMessageChunk("hello from the agent")],
        sessionFields: { branch },
      });
      // Registered after the mock so it wins; "Sign out" renders only when login is required.
      await page.route("**/api/login/status*", (r) =>
        r.fulfill({ json: { required: true, authenticated: true, elevated: true, elevated_until_secs: 600 } }),
      );
      await openStructuredSession(page, mock);
      await waitForComposerConnected(page);

      await page.locator("header").getByRole("button", { name: "More options" }).click();
      const menu = page.getByRole("menu");
      await expect(menu).toBeVisible();

      const composerTop = (await page.locator("[data-composer-bar]").boundingBox())!.y;
      const menuBox = (await menu.boundingBox())!;
      expect.soft(menuBox.y + menuBox.height, "menu bottom").toBeLessThanOrEqual(composerTop);
      expect.soft(menuBox.x, "menu left edge").toBeGreaterThanOrEqual(0);
      expect.soft(menuBox.x + menuBox.width, "menu right edge").toBeLessThanOrEqual(page.viewportSize()!.width);
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);

      const signOut = menu.getByRole("menuitem", { name: "Sign out" });
      await signOut.scrollIntoViewIfNeeded();
      const itemBox = (await signOut.boundingBox())!;
      expect.soft(itemBox.y, "Sign out top").toBeGreaterThanOrEqual(menuBox.y);
      expect.soft(itemBox.y + itemBox.height, "Sign out bottom").toBeLessThanOrEqual(menuBox.y + menuBox.height);
    });
  }

  test("on a very short screen the ⋯ menu covers the composer by one row and keeps the draft", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 360 });
    const mock = await mockAcpSession(page, { title: "story-menu-short" });
    await openStructuredSession(page, mock);
    await waitForComposerConnected(page);
    const draft = page.getByRole("textbox").first();
    const text = Array(12).fill("line").join("\n");
    await draft.fill(text);

    await page.locator("header").getByRole("button", { name: "More options" }).click();
    const menu = page.getByRole("menu");
    const menuBox = (await menu.boundingBox())!;
    const row = (await menu.locator('[role^="menuitem"]').first().boundingBox())!;
    // The premise: no row fits above the composer.
    expect((await page.locator("[data-composer-bar]").boundingBox())!.y - menuBox.y).toBeLessThan(row.height);
    expect.soft(row.y + row.height, "first row bottom").toBeLessThanOrEqual(menuBox.y + menuBox.height);
    expect.soft(menuBox.height, "menu height").toBeLessThan(row.height * 2);

    await page.keyboard.press("Escape");
    await expect(menu).toBeHidden();
    await expect(draft).toHaveValue(text);
  });

  test.describe("while the conversation's code loads", () => {
    // A service worker would fetch the held chunk past page.route.
    test.use({ serviceWorkers: "block" });

    test("a ⋯ menu opened early ends above the composer once it shows", async ({ page }) => {
      const mock = await mockAcpSession(page, { title: "story-menu-late" });
      const { promise: loading, resolve: load } = Promise.withResolvers<void>();
      await page.route("**/assets/StructuredView-*.js", async (route) => {
        await loading;
        await route.fallback();
      });
      await openStructuredSession(page, mock);
      await page.locator("header").getByRole("button", { name: "More options" }).click();
      const menu = page.getByRole("menu");
      await expect(menu).toBeVisible();
      const composer = page.locator("[data-composer-bar]");
      await expect(composer).toHaveCount(0);
      // The next session poll would hand the menu new items and measure it again.
      await page.route(
        (url) => url.pathname === "/api/sessions",
        () => {},
      );

      load();
      await expect(composer).toBeVisible();
      await expect
        .poll(async () => {
          const [box, bar] = [(await menu.boundingBox())!, (await composer.boundingBox())!];
          return box.y + box.height - bar.y;
        })
        .toBeLessThanOrEqual(0);
    });
  });
});
