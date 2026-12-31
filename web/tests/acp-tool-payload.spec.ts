import { devices, type Locator } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, stopped, toolCallStarted } from "./helpers/acpMock";

test.use({ ...devices["iPhone 13"] });

const MESSAGE = [
  "Please include a new pick in the restage: branch `feature/web/example`.",
  "",
  "- one commit, web only",
  "- checks are **green**",
  "",
  "Reply if it conflicts.",
].join("\n");

/** Whether a tap at this viewport point lands on `target`. */
const hits = (target: Locator, x: number, y: number) =>
  target.evaluate((el, p) => el.contains(document.elementFromPoint(p.x, p.y)), { x, y });

test("a tool card lays out input and output with one header row per block", async ({ page }, testInfo) => {
  const mock = await mockAcpSession(page, {
    title: "story-tool-payload",
    initialEvents: [
      {
        ToolCallStarted: {
          tool_call: {
            id: "payload-1",
            name: "mcp__jobs__start_job",
            kind: "other",
            args_preview: JSON.stringify({
              identifier: "build-then-restart",
              command: ["bash", "-c", "gh run watch 42 --exit-status >/dev/null; echo 'build done'"],
              labels: ["web", "acp"],
              limits: { max_runtime: 3600, memory_max: "24G" },
              message: MESSAGE,
            }),
            started_at: new Date().toISOString(),
          },
        },
      },
      {
        ToolCallCompleted: {
          tool_call_id: "payload-1",
          is_error: false,
          content: JSON.stringify({ disposition: "steered", seq: 122819, tags: ["a", "b"] }),
        },
      },
      stopped(),
    ],
  });
  await openStructuredSession(page, mock);
  await page
    .getByRole("button")
    .filter({ hasText: /start.job/i })
    .first()
    .tap();

  const input = page.getByTestId("tool-input");
  const output = page.getByTestId("tool-output");
  await expect(input).toBeVisible();

  const command = input.getByTestId("payload-section").filter({ hasText: "command" });
  await expect(command).toContainText("gh run watch 42 --exit-status >/dev/null; echo 'build done'");
  await expect(command).not.toContainText("'\\''");

  // A long argument sits inside the input block, inset from its edges, not beside it.
  const inputBox = (await input.boundingBox())!;
  const commandBox = (await command.boundingBox())!;
  expect(commandBox.x).toBeGreaterThan(inputBox.x + 4);
  expect(commandBox.x + commandBox.width).toBeLessThan(inputBox.x + inputBox.width - 4);
  // Top-level cards, all one inset and width: input has a table, the command, a table, the limits group and the
  // message; output's three plain values share one table.
  const cards = page.locator(
    ":is([data-testid=payload-fields], [data-testid=payload-section], [data-testid=payload-group]):not([data-testid=payload-group] *)",
  );
  await expect(cards).toHaveCount(6);
  for (const card of await cards.all()) {
    const box = (await card.boundingBox())!;
    expect(Math.abs(box.x - commandBox.x)).toBeLessThan(1);
    expect(Math.abs(box.width - commandBox.width)).toBeLessThan(1);
  }

  // A section's title and its Wrap button share one row instead of stacking.
  const title = await command.getByText("command · bash -c", { exact: true }).boundingBox();
  const wrap = await command.getByRole("button", { name: "Wrap", exact: true }).boundingBox();
  expect(Math.abs(title!.y + title!.height / 2 - (wrap!.y + wrap!.height / 2))).toBeLessThan(4);

  // An object's name sits in its card's top border.
  const limits = input.getByTestId("payload-group").filter({ hasText: "limits" });
  const limitsTitle = (await limits.getByText("limits", { exact: true }).boundingBox())!;
  const limitsBox = (await limits.boundingBox())!;
  expect(limitsTitle.y).toBeLessThan(limitsBox.y + 2);
  expect(limitsTitle.y + limitsTitle.height).toBeGreaterThan(limitsBox.y + 2);

  // Phone tap targets reach 44px. Wrap draws at title-row height and its touch area overhangs below; Raw, which
  // can sit right above a card's Wrap, is a full 44px button instead.
  const wrapButton = command.getByRole("button", { name: "Wrap", exact: true });
  // Clear of the floating title bar and the bottom of the screen, where elementFromPoint finds nothing.
  await wrapButton.evaluate((el) => el.scrollIntoView({ block: "center" }));
  const wrapBox = (await wrapButton.boundingBox())!;
  expect(wrapBox.width).toBeGreaterThanOrEqual(44);
  expect(await hits(wrapButton, wrapBox.x + wrapBox.width / 2, wrapBox.y + 43)).toBe(true);
  const rawBox = (await input.getByRole("button", { name: "Raw" }).boundingBox())!;
  expect(rawBox.width).toBeGreaterThanOrEqual(44);
  expect(rawBox.height).toBeGreaterThanOrEqual(44);

  await expect(input.getByTestId("value-pill")).toHaveText(["web", "acp"]);
  // A nested object is a titled card laid out like the payload, its plain values in one table inset inside it.
  const limitsTable = limits.getByTestId("payload-fields");
  await expect(limitsTable.locator("dt")).toHaveText(["max_runtime", "memory_max"]);
  await expect(limitsTable.locator("dd")).toHaveText(["3600", "24G"]);
  const keyBox = (await limitsTable.locator("dt").first().boundingBox())!;
  expect(keyBox.x).toBeGreaterThan(limitsBox.x + 4);
  expect(keyBox.y).toBeGreaterThan(limitsTitle.y + limitsTitle.height - 1);
  await expect(input.getByTestId("payload-section").filter({ hasText: "message" }).locator("li")).toHaveCount(2);

  await expect(output.getByTestId("payload-fields").locator("dt")).toHaveText(["disposition", "seq", "tags"]);
  await expect(output.getByTestId("payload-fields").locator("dd").nth(1)).toHaveText("122819");
  await expect(output.getByTestId("value-pill")).toHaveText(["a", "b"]);

  await page.screenshot({ path: testInfo.outputPath("tool-payload.png"), fullPage: true });
  await input.screenshot({ path: testInfo.outputPath("tool-payload-input.png") });
  await output.screenshot({ path: testInfo.outputPath("tool-payload-output.png") });

  await output.getByRole("button", { name: "Raw" }).tap();
  await expect(output).toContainText('"disposition":"steered"');
  await page.screenshot({ path: testInfo.outputPath("tool-payload-raw.png"), fullPage: true });
});

test("a list of objects under one key shows each entry as a card inside that key's card", async ({
  page,
}, testInfo) => {
  const mock = await mockAcpSession(page, {
    title: "story-tool-payload-steps",
    initialEvents: [
      {
        ToolCallStarted: {
          tool_call: {
            id: "payload-3",
            name: "mcp__jobs__start_job",
            kind: "other",
            args_preview: JSON.stringify({
              identifier: "demo-go-checks",
              where: "cluster",
              max_runtime: 900,
              cpu: 4,
              steps: [
                { name: "vet", command: ["nix-shell", "-p", "go", "--run", "go vet ./..."] },
                { name: "test", command: ["nix-shell", "-p", "go", "--run", "go test -count=1 ./..."] },
              ],
            }),
            started_at: new Date().toISOString(),
          },
        },
      },
      {
        ToolCallCompleted: {
          tool_call_id: "payload-3",
          is_error: false,
          content: "Queued demo-go-checks as a pod in the cluster. Steps: vet, test.",
        },
      },
      stopped(),
    ],
  });
  // Tall enough that the floating title bar does not cover the card in the element shots.
  await page.setViewportSize({ width: 390, height: 1800 });
  await openStructuredSession(page, mock);
  await page
    .getByRole("button")
    .filter({ hasText: /start.job/i })
    .first()
    .tap();

  const input = page.getByTestId("tool-input");
  const steps = input.getByTestId("payload-group").filter({ hasText: "steps" }).first();
  const entries = steps.getByTestId("payload-group");
  await expect(entries).toHaveCount(2);
  await expect(entries.first().getByTestId("payload-fields")).toHaveText(["namevet"]);
  // A nested argv list reads as a command, as it does at the top level.
  await expect(entries.first().getByTestId("payload-section")).toContainText("nix-shell -p go --run 'go vet ./...'");

  await input.screenshot({ path: testInfo.outputPath("tool-payload-steps-input.png") });
  const output = page.getByTestId("tool-output");
  await output.screenshot({ path: testInfo.outputPath("tool-payload-steps-output.png") });

  // A plain-text output puts its card's Wrap right under Raw: each keeps its own touch area.
  const raw = output.getByRole("button", { name: "Raw" });
  const wrap = output.getByRole("button", { name: "Wrap", exact: true });
  const rawBox = (await raw.boundingBox())!;
  const wrapBox = (await wrap.boundingBox())!;
  expect(await hits(raw, rawBox.x + rawBox.width / 2, rawBox.y + rawBox.height - 1)).toBe(true);
  expect(await hits(wrap, wrapBox.x + wrapBox.width / 2, wrapBox.y + 1)).toBe(true);

  // Raw keeps keyboard focus through both mode switches.
  await raw.focus();
  await page.keyboard.press("Enter");
  await expect(raw).toHaveAttribute("aria-pressed", "true");
  await expect(raw).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(raw).toHaveAttribute("aria-pressed", "false");
  await expect(raw).toBeFocused();
});

test("long keys and deep nesting keep every value on screen on a phone", async ({ page }, testInfo) => {
  const tag = "x".repeat(40);
  const deep = { level1: { level2: { level3: { level4: "the innermost value", tags: [tag] } } } };
  const mock = await mockAcpSession(page, {
    title: "story-tool-payload-narrow",
    initialEvents: [
      {
        ToolCallStarted: {
          tool_call: {
            id: "payload-2",
            name: "mcp__files__stat",
            kind: "other",
            args_preview: JSON.stringify({ root: "/srv" }),
            started_at: new Date().toISOString(),
          },
        },
      },
      {
        ToolCallCompleted: {
          tool_call_id: "payload-2",
          is_error: false,
          content: JSON.stringify({
            "/home/user/projects/example/web/src/components/acp/ToolPayload.tsx": "modified",
            pattern: "a  b",
            ...deep,
            agent_pane: { state: "absent", tmux_session: null },
            auxiliary: [{ target: { kind: "host", index: 0 }, state: "absent" }],
            log: "word ".repeat(3000),
          }),
        },
      },
      stopped(),
    ],
  });
  await openStructuredSession(page, mock);
  await page.getByRole("button").filter({ hasText: /stat/i }).first().tap();

  const output = page.getByTestId("tool-output");
  await expect(output).toContainText("the innermost value");
  const viewport = page.viewportSize()!;
  await expect(output.getByTestId("payload-group").filter({ hasText: "level4" })).toHaveCount(3);
  const values = output.getByTestId("payload-fields").locator("dd");
  for (let i = 0; i < (await values.count()); i++) {
    const box = (await values.nth(i).boundingBox())!;
    expect(box.width).toBeGreaterThan(80);
    expect(box.x + box.width).toBeLessThanOrEqual(viewport.width);
  }
  const pattern = output.locator("dt", { hasText: /^pattern$/ }).locator("xpath=following-sibling::dd[1]");
  expect(await pattern.innerText()).toBe("a  b");

  // An unbroken pill deep in nested cards wraps inside its card instead of being clipped.
  const tagCard = output.getByTestId("payload-fields").filter({ hasText: tag });
  const tagCardBox = (await tagCard.boundingBox())!;
  const pillBox = (await tagCard.getByTestId("value-pill").boundingBox())!;
  expect(pillBox.x + pillBox.width).toBeLessThanOrEqual(tagCardBox.x + tagCardBox.width);

  // A long key wraps in its row instead of losing its end.
  const pathKey = "/home/user/projects/example/web/src/components/acp/ToolPayload.tsx";
  const pathTitle = output.getByTestId("payload-fields").locator("dt", { hasText: pathKey });
  const pathBox = (await pathTitle.boundingBox())!;
  expect(pathBox.x + pathBox.width).toBeLessThanOrEqual(viewport.width);
  expect(await pathTitle.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
  await page.screenshot({ path: testInfo.outputPath("tool-payload-narrow.png"), fullPage: true });

  // A long text field starts wrapped like a paragraph. Its one line is a single row by count, but folds by
  // rendered height, and Show all keeps keyboard focus in the payload.
  const log = output.getByTestId("payload-section").filter({ hasText: "log" });
  const logWrap = log.getByRole("button", { name: "Wrap", exact: true });
  await expect(logWrap).toHaveAttribute("aria-pressed", "true");
  // Wrapped lines start right under the title row; Wrap's touch area still reaches 44px over them.
  await logWrap.evaluate((el) => el.scrollIntoView({ block: "center" }));
  const logWrapBox = (await logWrap.boundingBox())!;
  expect(await hits(logWrap, logWrapBox.x + logWrapBox.width / 2, logWrapBox.y + 43)).toBe(true);
  const showAll = log.getByRole("button", { name: "Show all" });
  await expect(showAll).toBeVisible();
  expect((await showAll.boundingBox())!.height).toBeGreaterThanOrEqual(44);

  // Tall enough that the floating title bar does not cover the cards in the element shot. Taken after the scroll
  // above: following the bottom, the page answers a resize by returning there, which can undo a scroll made meanwhile.
  await page.setViewportSize({ width: viewport.width, height: 3000 });
  await output.screenshot({ path: testInfo.outputPath("tool-payload-narrow-output.png") });
  await page.setViewportSize(viewport);

  await showAll.focus();
  await page.keyboard.press("Enter");
  await expect(showAll).toHaveCount(0);
  expect(await output.evaluate((el) => el.contains(document.activeElement))).toBe(true);
});

test("Tab skips the links and code a fold hides until Show all", async ({ page }) => {
  const items = Array.from({ length: 40 }, (_, i) => `- item ${i}`).join("\n");
  const code = `\`\`\`\n${"x".repeat(200)}\n\`\`\``;
  const message = `[shown](https://example.com/shown)\n\n${items}\n\n[hidden](https://example.com/hidden)\n\n${code}`;
  const mock = await mockAcpSession(page, {
    title: "story-tool-payload-folded-links",
    initialEvents: [
      {
        ToolCallStarted: {
          tool_call: {
            id: "payload-links",
            name: "mcp__jobs__start_job",
            kind: "other",
            args_preview: JSON.stringify({ message }),
            started_at: new Date().toISOString(),
          },
        },
      },
      { ToolCallCompleted: { tool_call_id: "payload-links", is_error: false, content: "ok" } },
      stopped(),
    ],
  });
  await openStructuredSession(page, mock);
  await page
    .getByRole("button")
    .filter({ hasText: /start.job/i })
    .first()
    .tap();

  const input = page.getByTestId("tool-input");
  const shown = input.getByRole("link", { name: "shown" });
  const showAll = input.getByRole("button", { name: "Show all" });
  await expect(showAll).toBeVisible();
  await shown.focus();
  await page.keyboard.press("Tab");
  await expect(showAll).toBeFocused();

  await page.keyboard.press("Enter");
  await page.keyboard.press("Tab");
  await expect(shown).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(input.getByRole("link", { name: "hidden" })).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(input.locator("pre")).toBeFocused();
});

test("a link that comes into view inside a fold can be reached with Tab again", async ({ page }) => {
  const link = "[moved](https://example.com/moved)";
  const words = (n: number) => "word ".repeat(n);
  const call = (message: string) =>
    toolCallStarted({
      id: "moved",
      name: "mcp__jobs__start_job",
      kind: "other",
      args_preview: JSON.stringify({ message }),
    });
  const mock = await mockAcpSession(page, {
    title: "story-tool-payload-moved-link",
    initialEvents: [call(`${words(400)}${link} word`), stopped()],
  });
  await openStructuredSession(page, mock);
  await page
    .getByRole("button")
    .filter({ hasText: /start.job/i })
    .first()
    .tap();
  const moved = page.getByTestId("tool-input").getByRole("link", { name: "moved" });
  await expect(moved).toHaveAttribute("tabindex", "-1");

  // The same words around the link keep the height.
  mock.pushEvents([call(`word ${link} ${words(400)}`)]);
  await expect(moved).not.toHaveAttribute("tabindex");

  const rows = Array.from({ length: 40 }, (_, i) => `| ${i === 20 ? link : i} |`).join("\n");
  mock.pushEvents([call(`| a |\n|---|\n${rows}`)]);
  await expect(moved).toHaveAttribute("tabindex", "-1");
  const scrollTable = (y: number) => page.locator(".acp-table-wrap").evaluate((el, y) => el.scrollTo(0, y), y);
  await scrollTable(450);
  await expect(moved).not.toHaveAttribute("tabindex");
  // Out above, then back.
  await scrollTable(800);
  await expect(moved).toHaveAttribute("tabindex", "-1");
  await scrollTable(450);
  await expect(moved).not.toHaveAttribute("tabindex");
});
