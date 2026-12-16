import { test, expect } from "./helpers/mockedTest";
import { installSidebarMocks, threeSessionsInOneRepo } from "./helpers/sidebarMocks";

const waitingFirst = () =>
  threeSessionsInOneRepo().map((session, index) =>
    index === 1 ? { ...session, fields: { status: "Waiting" } } : session,
  );

test.describe("sidebar legend on desktop", () => {
  test.beforeEach(async ({ page }) => {
    await installSidebarMocks(page, { sessions: waitingFirst() });
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
  });

  test("⋯ › Symbol legend opens a popover; Escape and an outside click close it", async ({ page }) => {
    const more = page.getByRole("button", { name: "More options" });
    const legend = page.getByTestId("sidebar-legend");
    const open = async () => {
      await more.click();
      await page.getByRole("menuitem", { name: "Symbol legend" }).click();
      await expect(legend).toBeVisible();
    };
    await expect(page.getByRole("button", { name: "What do these symbols mean?" })).toHaveCount(0);

    await open();
    // Every status row, generated from the glyph tables, plus the other marks.
    await expect(legend.getByTestId("sidebar-legend-status")).toHaveCount(10);
    for (const text of [
      "Waiting · the Agent needs your input",
      "Dormant",
      "Unread",
      "Pinned project",
      "Project · a registered Project",
      "Group dot",
    ]) {
      await expect(legend).toContainText(text);
    }
    await expect(legend).not.toContainText("Worker");

    await page.keyboard.press("Escape");
    await expect(legend).toBeHidden();
    await expect(more).toBeFocused();

    await open();
    // The outside-click listener attaches a frame after opening, as for every context menu.
    await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))));
    await page.mouse.click(640, 680);
    await expect(legend).toBeHidden();
    // Blank space takes no focus, so it returns to ⋯.
    await expect(more).toBeFocused();

    // The compact rail, where the glyph is the only signal left on a row, still reaches it.
    await page.getByRole("separator", { name: "Resize sidebar" }).focus();
    await page.keyboard.press("Home");
    await expect(page.getByRole("navigation", { name: "Sessions sidebar" })).toHaveAttribute("data-compact", "true");
    await open();
  });
});
