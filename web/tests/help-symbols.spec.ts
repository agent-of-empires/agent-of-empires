import { test, expect } from "./helpers/mockedTest";
import {
  diffFileResponse,
  diffFilesResponse,
  openDiffFile,
  openDiffSession,
  setupDiffSession,
} from "./helpers/diffMocks";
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

test("Escape closes Help from ⋯ alone: the file behind it stays and ⋯ has the focus", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 720 });
  const file = { path: "src/example.ts" };
  await setupDiffSession(page, {
    files: diffFilesResponse([file]),
    contents: diffFileResponse(file, "const x = 42;\n", "const y = 43;\n"),
  });
  await openDiffSession(page);
  await openDiffFile(page, "example.ts");
  const code = page.getByText("const y = 43;").first();
  await expect(code).toBeVisible({ timeout: 15000 });

  const more = page.getByRole("button", { name: "More options" });
  await more.click();
  await page.getByRole("menuitem", { name: "Help" }).click();
  await expect(page.getByTestId("help-symbols")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("help-overlay")).toBeHidden();
  await expect(more).toBeFocused();
  await expect(code).toBeVisible();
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
