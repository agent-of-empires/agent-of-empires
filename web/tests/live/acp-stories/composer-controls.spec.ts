// Structured view composer controls: Stop and the mode picker.

import type { Page } from "@playwright/test";
import { test, expect } from "../../helpers/liveTest";
import {
  HOLD,
  chunk,
  endTurn,
  idleComposer,
  openStructuredView,
  replayFrames,
  script,
  spawnAcpAgent,
  startAcpSession,
  stopButton,
} from "../../helpers/acp";

const STOP_CASES = [
  {
    name: "streaming a message",
    prompt: "start a long turn",
    updates: [chunk("Thinking..."), HOLD, chunk("Should never appear.")],
    marker: "Thinking...",
  },
  {
    name: "reasoning",
    prompt: "think about this",
    updates: [
      { sessionUpdate: "agent_thought_chunk", content: { type: "text", text: "Reasoning about the problem..." } },
      HOLD,
    ],
    marker: "AgentThoughtChunk",
  },
  {
    name: "running a tool",
    prompt: "run a slow tool",
    updates: [
      { sessionUpdate: "tool_call", toolCallId: "tc-stop-tool-1", title: "Slow tool", kind: "read", status: "pending" },
      HOLD,
    ],
    marker: "Slow tool",
  },
  {
    // Child tool calls render grouped under their parent; the grouping must keep the Stop path.
    name: "running a sub-agent task",
    prompt: "investigate this",
    updates: [
      {
        sessionUpdate: "tool_call",
        toolCallId: "parent-task",
        title: "Task: investigate",
        kind: "task",
        status: "pending",
      },
      {
        sessionUpdate: "tool_call",
        toolCallId: "child-read",
        title: "Read file",
        kind: "read",
        status: "pending",
        _meta: { claudeCode: { parentToolUseId: "parent-task" } },
      },
      HOLD,
    ],
    marker: "Task: investigate",
  },
];

test("Stop cancels the turn whatever the agent is doing", async ({ page, spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "story-stop",
    tool: "claude",
    fakeAcpScript: script(...STOP_CASES.map((c) => endTurn(...c.updates))),
  });
  await openStructuredView(page, serve, sessionId);
  const replay = async () => JSON.stringify(await replayFrames(serve.baseUrl, sessionId));
  const cancelledTurns = async () => ((await replay()).match(/"reason":"cancelled"/g) ?? []).length;
  const idle = idleComposer(page);

  for (const c of STOP_CASES) {
    await test.step(`Stop while ${c.name}`, async () => {
      const cancelledBefore = await cancelledTurns();
      await idle.fill(c.prompt);
      await idle.press("Enter");
      await expect.poll(replay).toContain(c.marker);
      await expect(stopButton(page)).toBeVisible({ timeout: 15_000 });
      await stopButton(page).click();
      await expect(idle).toBeVisible({ timeout: 15_000 });
      await expect(stopButton(page)).toBeHidden({ timeout: 15_000 });
      await expect.poll(cancelledTurns).toBe(cancelledBefore + 1);
      await expect(page.getByText("Should never appear.")).toHaveCount(0);
    });
  }
});

function modeTrigger(page: Page, labels: RegExp) {
  return page
    .locator("button")
    .filter({ has: page.locator(":scope > span", { hasText: labels }) })
    .first();
}

async function pickMode(page: Page, mode: RegExp) {
  const item = page.locator('[role="menu"]').getByText(mode).first();
  await expect(item).toBeVisible({ timeout: 5_000 });
  await item.click();
}

test("ModePicker uses OpenCode's config-option modes and never traps the user", async ({ page, spawnServe }) => {
  // #1764: OpenCode advertises modes only as a config option and rejects claude's phantom "Default".
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "story-mode-opencode",
    tool: "opencode",
    extraEnv: { FAKE_ACP_MODE_VIA_CONFIG_OPTION: "1" },
  });
  await spawnAcpAgent(serve.baseUrl, sessionId, "opencode");
  await openStructuredView(page, serve, sessionId);

  const trigger = modeTrigger(page, /^(Build|Plan)$/);
  await expect(trigger).toBeVisible({ timeout: 10_000 });
  // Scoped to the chip: the reasoning-effort selector has its own "Default".
  await expect(trigger).toContainText(/Build/i);

  await trigger.click();
  await expect(page.locator('[role="menu"]').getByText(/^Default$/)).toHaveCount(0);
  await pickMode(page, /^Plan$/i);
  await expect(trigger).toContainText(/Plan/i, { timeout: 10_000 });

  // Switching back used to fail with "mode not found".
  await trigger.click();
  await pickMode(page, /^Build$/i);
  await expect(trigger).toContainText(/Build/i, { timeout: 10_000 });
});
