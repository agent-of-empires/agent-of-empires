import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { clickSidebarSession } from "./helpers/sidebar";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { openPanelsByDefault } from "./helpers/apiMocks";
import { openLiveSession } from "./helpers/liveTerminal";
import { pickPhoneView } from "./helpers/phoneViews";
import { DESKTOP, iPhone13 } from "./helpers/viewports";

const FILES = ["src/main.rs", "src/lib.rs", "bad name.txt"];

/** Mocks the APIs and records what reaches the paired shell: raw input bytes and paste messages, not resize or claim control. */
async function mockPairedShell(page: Page) {
  const shell: string[] = [];
  const handle = await mockTerminalApis(page, {
    onLiveMessage: (url, message) => {
      if (!url.includes("/terminal/live-ws")) return;
      const text = message.toString();
      if (!text.startsWith("{") || text.includes('"type":"paste"')) shell.push(text);
    },
  });
  // Registered after the helper's empty index, so it wins.
  await page.route("**/api/sessions/*/acp/files", (r) => r.fulfill({ json: { files: FILES } }));
  const pastes = () => shell.filter((m) => m.startsWith("{")).map((m) => JSON.parse(m));
  return { handle, shell, pastes };
}

test.describe("Paired terminal Compose on desktop", () => {
  test.use(DESKTOP);

  test("Tab and Completion fill the draft locally, a list takes arrows, Enter and Escape, and only Send reaches the shell", async ({
    page,
  }) => {
    const { shell, pastes } = await mockPairedShell(page);
    await openPanelsByDefault(page);
    await page.goto("/");
    await clickSidebarSession(page, "pinch-test");
    await page.getByTestId("pane-tab-terminal:pinch-test:0").click();
    const paired = page.locator('[data-term="paired"]:visible').first();
    await expect(paired.locator("[data-live-content]")).toContainText("$ ready");

    // Direct typing stays the default.
    await paired.getByLabel("Live terminal input").focus();
    await page.keyboard.type("x");
    await expect.poll(() => shell).toContain("x");
    const baseline = shell.length;

    await paired.getByRole("button", { name: "Compose", exact: true }).click();
    const message = page.getByRole("textbox", { name: "Message" });
    await expect(message).toBeFocused();
    // The scope note is linked to the draft rather than asserted by its wording.
    await expect(message).toHaveAttribute("aria-describedby", /.+/);

    await page.keyboard.type("git stat");
    await page.keyboard.press("Tab");
    await expect(message).toHaveValue("git status ");
    await expect(message).toBeFocused();

    await page.keyboard.type("&& cat src/");
    await page.keyboard.press("Tab");
    const list = page.getByRole("listbox", { name: "Completions" });
    await expect(list.getByRole("option")).toHaveCount(2);
    // The first Escape closes only the list.
    await page.keyboard.press("Escape");
    await expect(list).toHaveCount(0);
    await expect(message).toBeVisible();

    const completion = page.getByRole("button", { name: "Completion", exact: true });
    await completion.click();
    await expect(list.getByRole("option")).toHaveCount(2);
    await expect(message).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("Enter");
    await expect(message).toHaveValue("git status && cat src/main.rs ");
    await expect(list).toHaveCount(0);

    // Repeated Tab cycles an open list like ArrowDown.
    await page.keyboard.type("&& cat src/");
    await page.keyboard.press("Tab");
    await expect(list.getByRole("option").first()).toHaveAttribute("aria-selected", "true");
    await page.keyboard.press("Tab");
    await expect(list.getByRole("option").nth(1)).toHaveAttribute("aria-selected", "true");
    await expect(message).toBeFocused();
    await page.keyboard.press("Escape");

    // Tab with no match stays in the draft and says so; Shift+Tab still moves focus.
    await page.keyboard.type(" zzzq");
    await page.keyboard.press("Tab");
    await expect(message).toBeFocused();
    await expect(page.getByText(/^No suggestions\./)).toBeVisible();
    await page.keyboard.press("Shift+Tab");
    await expect(message).not.toBeFocused();
    await message.focus();

    expect((await completion.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    expect(shell.length, "nothing reaches the shell before Send").toBe(baseline);

    // Clear empties the draft in place without sending or closing.
    const clear = page.getByRole("button", { name: "Clear", exact: true });
    await clear.click();
    await expect(message).toHaveValue("");
    await expect(message).toBeFocused();
    await expect(page.getByText(/^No suggestions\./)).toHaveCount(0);
    expect(shell.length, "Clear sends nothing").toBe(baseline);

    await page.keyboard.type("git status && cat src/main.rs ");
    await page.keyboard.press("ControlOrMeta+Enter");
    await expect.poll(pastes).toEqual([{ type: "paste", text: "git status && cat src/main.rs ", submit: true }]);
    await expect(message).toHaveCount(0);
  });
});

test.describe("Paired terminal Compose on a phone", () => {
  test.use(iPhone13);

  test("Completion taps fill git subcommands and only Send reaches the shell", async ({ page }) => {
    const { handle, shell, pastes } = await mockPairedShell(page);
    await openLiveSession(page, handle, { mobile: true });
    await pickPhoneView(page, "Terminal");
    const paired = page.locator('[data-term="paired"]:visible').first();
    await expect(paired.locator("[data-live-content]")).toContainText("$ ready");

    await paired.getByRole("button", { name: "Compose", exact: true }).tap();
    const message = page.getByRole("textbox", { name: "Message" });
    await expect(message).toBeFocused();
    const completion = page.getByRole("button", { name: "Completion", exact: true });
    const list = page.getByRole("listbox", { name: "Completions" });

    // Several subcommands match, so a list opens and a tapped option fills the draft.
    await message.fill("git s");
    await completion.tap();
    await list.getByRole("option", { name: /^status/ }).tap();
    await expect(message).toHaveValue("git status ");
    await expect(list).toHaveCount(0);
    await expect(message).toBeFocused();

    // A single match fills in place without a list.
    await message.fill("git stat");
    await completion.tap();
    await expect(message).toHaveValue("git status ");
    await expect(list).toHaveCount(0);
    expect(shell, "nothing reaches the shell before Send").toEqual([]);

    await page.getByRole("button", { name: "Send", exact: true }).tap();
    await expect.poll(pastes).toEqual([{ type: "paste", text: "git status ", submit: true }]);
    await expect(message).toHaveCount(0);
  });

  test("Clear fits a 320px screen and empties the draft without closing Compose", async ({ page }) => {
    const { handle, shell } = await mockPairedShell(page);
    await page.setViewportSize({ width: 320, height: 640 });
    await openLiveSession(page, handle, { mobile: true });
    await pickPhoneView(page, "Terminal");
    const paired = page.locator('[data-term="paired"]:visible').first();
    await expect(paired.locator("[data-live-content]")).toContainText("$ ready");

    await paired.getByRole("button", { name: "Compose", exact: true }).tap();
    const message = page.getByRole("textbox", { name: "Message" });
    await message.fill("git stat");
    const clear = page.getByRole("button", { name: "Clear", exact: true });
    const box = (await clear.boundingBox())!;
    expect(box.height).toBeGreaterThanOrEqual(44);
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.x + box.width).toBeLessThanOrEqual(320);
    await expect(page.getByRole("button", { name: "Discard draft" })).toBeInViewport();

    await clear.tap();
    await expect(message).toHaveValue("");
    await expect(message).toBeFocused();
    await expect(clear).toBeDisabled();
    expect(shell, "Clear sends nothing").toEqual([]);
  });
});
