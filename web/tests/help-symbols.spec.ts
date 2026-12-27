import { test, expect } from "./helpers/mockedTest";
import { iPhone13 } from "./helpers/viewports";

test("? opens Help with the symbols beside the keys, scrolls by keyboard and gives the focus back", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 480 });
  await page.goto("/");
  const more = page.getByRole("button", { name: "More options" });
  await more.focus();
  await page.keyboard.press("?");

  const help = page.getByRole("dialog", { name: "Help" });
  const symbols = help.getByTestId("help-symbols");
  await expect(symbols.getByRole("heading", { name: "Symbols" })).toBeVisible();
  // Every status row, generated from the glyph tables, plus the other marks.
  await expect(symbols.getByTestId("help-symbol-status")).toHaveCount(10);
  await expect(symbols).toContainText("Waiting · the Agent needs your input");
  await expect(symbols).toContainText("Pinned project");
  const keys = help.getByRole("heading", { name: "Dashboard" });
  expect((await symbols.boundingBox())!.x).toBeGreaterThan((await keys.boundingBox())!.x + 200);

  const last = symbols.getByText("Group dot");
  await expect(last).not.toBeInViewport();
  await page.keyboard.press("End");
  await expect(last).toBeInViewport();

  await page.keyboard.press("Escape");
  await expect(help).toBeHidden();
  await expect(more).toBeFocused();
});

test.describe("on a phone", () => {
  test.use(iPhone13);

  test("⋯ › Help starts with the symbols, and the menu has no entry of their own", async ({ page }) => {
    await page.goto("/");
    await page.getByRole("button", { name: "More options" }).click();
    await expect(page.getByRole("menuitem", { name: "Symbol legend" })).toHaveCount(0);
    await page.getByRole("menuitem", { name: "Help" }).click();
    const help = page.getByRole("dialog", { name: "Help" });
    await expect(help.getByRole("heading", { level: 3 }).first()).toHaveText("Symbols");
    await expect(help.getByText("Running · the Agent is working")).toBeInViewport();
  });
});
