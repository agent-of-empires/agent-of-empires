import { devices } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";

test.use({ ...devices["iPhone 13"] });

const MESSAGE = [
  "Please include a new pick in the restage: branch `feature/web/example`.",
  "",
  "- one commit, web only",
  "- checks are **green**",
  "",
  "Reply if it conflicts.",
].join("\n");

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
              command: ["bash", "/tmp/work/build then restart.sh"],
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

  const command = input.getByTestId("tool-input-section").filter({ hasText: "command" });
  await expect(command).toContainText("bash '/tmp/work/build then restart.sh'");
  await expect(command).not.toContainText("[");

  // A section's title and its Wrap button share one row instead of stacking.
  const title = await command.getByText("command", { exact: true }).boundingBox();
  const wrap = await command.getByRole("button", { name: "Wrap", exact: true }).boundingBox();
  expect(Math.abs(title!.y + title!.height / 2 - (wrap!.y + wrap!.height / 2))).toBeLessThan(4);

  // Phone tap targets are at least 44px.
  const raw = await input.getByRole("button", { name: "Raw" }).boundingBox();
  for (const box of [wrap!, raw!]) {
    expect(box.height).toBeGreaterThanOrEqual(44);
    expect(box.width).toBeGreaterThanOrEqual(44);
  }

  await expect(input.getByTestId("value-pill")).toHaveText(["web", "acp"]);
  await expect(input.locator("dt")).toContainText(["identifier", "labels", "limits", "max_runtime", "memory_max"]);
  await expect(input.getByTestId("tool-input-section").filter({ hasText: "message" }).locator("li")).toHaveCount(2);

  await expect(output.locator("dt")).toHaveText(["disposition", "seq", "tags"]);
  await expect(output.getByTestId("value-pill")).toHaveText(["a", "b"]);

  await page.screenshot({ path: testInfo.outputPath("tool-payload.png"), fullPage: true });

  await output.getByRole("button", { name: "Raw" }).tap();
  await expect(output).toContainText('"disposition":"steered"');
  await page.screenshot({ path: testInfo.outputPath("tool-payload-raw.png"), fullPage: true });
});

test("long keys and deep nesting keep every value on screen on a phone", async ({ page }, testInfo) => {
  const deep = { level1: { level2: { level3: { level4: "the innermost value" } } } };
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
  const values = output.locator("dd");
  for (let i = 0; i < (await values.count()); i++) {
    const box = (await values.nth(i).boundingBox())!;
    expect(box.width).toBeGreaterThan(80);
    expect(box.x + box.width).toBeLessThanOrEqual(viewport.width);
  }
  expect(
    await output
      .locator("dd")
      .filter({ hasText: /^a\s+b$/ })
      .innerText(),
  ).toBe("a  b");
  await page.screenshot({ path: testInfo.outputPath("tool-payload-narrow.png"), fullPage: true });

  // One long wrapped line is a single row by count, but still folds by its rendered height.
  const showAll = output.getByRole("button", { name: "Show all" });
  await expect(showAll).toBeVisible();
  expect((await showAll.boundingBox())!.height).toBeGreaterThanOrEqual(44);
});
