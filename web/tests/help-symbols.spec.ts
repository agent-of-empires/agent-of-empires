import { test, expect, pressShortcut } from "./helpers/mockedTest";
import {
  diffFileResponse,
  diffFilesResponse,
  openDiffFile,
  openDiffSession,
  setupDiffSession,
} from "./helpers/diffMocks";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";
import { installSidebarMocks } from "./helpers/sidebarMocks";
import { iPhone13 } from "./helpers/viewports";
import { openWizard } from "./helpers/wizard";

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

test("Escape closes only the top dialog, whichever one Help is stacked with", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 720 });
  const fromPalette = async (name: string) => {
    await pressShortcut(page, "ControlOrMeta+k");
    await page.getByPlaceholder("Search actions, sessions, settings…").fill(name);
    await page.getByRole("option", { name }).click();
  };
  const help = page.getByRole("dialog", { name: "Help" });
  const about = page.getByRole("dialog", { name: "Agent of Empires" });
  const tips = page.getByRole("dialog", { name: "Tip of the day" });
  const wizard = page.getByTestId("session-wizard");
  await page.goto("/");
  await page.getByRole("button", { name: "More options" }).focus();
  await page.keyboard.press("?");
  await expect(help).toBeVisible();
  await fromPalette("About");
  await expect(about).toBeVisible();
  await openWizard(page);

  await page.keyboard.press("Escape");
  await expect(wizard).toBeHidden();
  await expect(about).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(about).toBeHidden();
  await expect(help).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(help).toBeHidden();

  // Tips is drawn over a Help opened after it.
  await page.getByRole("button", { name: "More options" }).click();
  await page.getByRole("menuitem", { name: "Tips" }).click();
  await expect(tips).toBeVisible();
  await fromPalette("About");
  await expect(about).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(about).toBeHidden();
  await expect(tips).toBeVisible();
  await page.keyboard.press("?");
  await expect(help).toBeVisible();
  // Help leaves the keyboard to the dialog over it.
  await page.keyboard.press("Shift+Tab");
  await expect(tips.locator(":focus")).toHaveCount(1);
  await page.keyboard.press("Escape");
  await expect(tips).toBeHidden();
  await expect(help).toBeVisible();
  // Now on top, Help has the focus, so the arrow keys scroll it.
  const content = help.getByRole("group", { name: "Help" });
  await expect(content).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(help).toBeHidden();

  const more = page.getByRole("button", { name: "More options" });
  await more.click();
  await page.getByRole("menuitem", { name: "Tips" }).click();
  await expect(tips).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(tips).toBeHidden();
  await expect(more).toBeFocused();

  // About gives the focus back to ⋯, behind Help; Help takes it, and returns it there.
  await more.click();
  await page.getByRole("menuitem", { name: "About" }).click();
  await expect(about).toBeVisible();
  await page.keyboard.press("?");
  await expect(help).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(about).toBeHidden();
  await expect(content).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(more).toBeFocused();
});

test("Escape closes the snooze picker over Help, and Help with the next one", async ({ page }) => {
  const mock = await mockAcpSession(page, { title: "Garden planner", sessionFields: { acp_agent: "claude" } });
  await openStructuredSession(page, mock);
  await page.getByRole("button", { name: "More options" }).click();
  await page.getByRole("menuitem", { name: "Help" }).click();
  const help = page.getByRole("dialog", { name: "Help" });
  await expect(help).toBeVisible();
  await pressShortcut(page, "ControlOrMeta+k");
  await page.getByPlaceholder("Search actions, sessions, settings…").fill("snooze");
  await page.getByRole("option", { name: "Snooze…" }).click();
  const picker = page.getByTestId("snooze-modal");
  await expect(picker).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(picker).toBeHidden();
  await expect(help).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(help).toBeHidden();
});

for (const { name, opener, key, item } of [
  { name: "New group", opener: "sidebar-view-toggle", key: "Enter", item: "sidebar-view-new-group" },
  { name: "Snooze session", opener: "sidebar-session-row", key: "Shift+F10", item: "sidebar-context-menu-snooze" },
]) {
  test(`${name} closes over Help with one Escape, and Help takes the focus`, async ({ page }) => {
    await installSidebarMocks(page, {
      sessions: [{ id: "s-1", title: "Garden planner", project_path: "/tmp/garden", branch: "feat/beds" }],
    });
    await page.goto("/");
    const control = page.getByTestId(opener);
    await control.press(key);
    // The menu takes the focus a moment after it opens.
    await expect(control).not.toBeFocused();
    await page.getByTestId(item).press("Enter");
    const picker = page.getByRole("dialog", { name });
    await picker.getByRole("button").first().focus();
    await page.keyboard.press("?");
    const help = page.getByRole("dialog", { name: "Help" });
    await expect(help.getByTestId("help-symbols")).toBeVisible();

    await page.keyboard.press("Escape");
    await expect(picker).toBeHidden();
    // Soon, since the next poll renders Help and would hide a missed close.
    await expect(help.getByRole("group", { name: "Help" })).toBeFocused({ timeout: 1000 });
    await page.keyboard.press("Escape");
    await expect(help).toBeHidden();
    await expect(control).toBeFocused();
  });
}

test("New group is in front of Help, and the command palette in front of New group", async ({ page }) => {
  await installSidebarMocks(page, { sessions: [] });
  await page.goto("/");
  await page.getByTestId("sidebar-view-toggle").click();
  await page.getByTestId("sidebar-view-new-group").click();
  const cancel = page.getByRole("dialog", { name: "New group" }).getByRole("button", { name: "Cancel" });
  await cancel.focus();
  await page.keyboard.press("?");
  await expect(page.getByTestId("help-symbols")).toBeVisible();
  // A trial click fails while something covers the control.
  await cancel.click({ trial: true, timeout: 5000 });
  await pressShortcut(page, "ControlOrMeta+k");
  await page.getByPlaceholder("Search actions, sessions, settings…").click({ trial: true, timeout: 5000 });
});

test.describe("on a phone", () => {
  test.use(iPhone13);

  test("⋯ › Help starts with the symbols, and the menu has no entry of their own", async ({ page }) => {
    // The panel must not still slide in while Close is measured.
    await page.emulateMedia({ reducedMotion: "reduce" });
    await page.goto("/");
    await page.getByRole("button", { name: "More options" }).click();
    await expect(page.getByRole("menuitem", { name: "Symbol legend" })).toHaveCount(0);
    await page.getByRole("menuitem", { name: "Help" }).click();
    const help = page.getByRole("dialog", { name: "Help" });
    await expect(help.getByRole("heading", { level: 3 }).first()).toHaveText("Symbols");
    await expect(help.getByText("Running · the Agent is working")).toBeInViewport();
    // Close takes a tap just outside its drawn 40px. A click, since Chromium moves a touch to the nearest button.
    const box = (await help.getByRole("button", { name: "Close" }).boundingBox())!;
    await page.mouse.click(box.x + box.width / 2, box.y - 1);
    await expect(help).toBeHidden();
  });
});
