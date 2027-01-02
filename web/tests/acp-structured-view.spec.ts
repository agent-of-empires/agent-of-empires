// Structured view against replayed ACP frames: transcript rendering, the
// composer footer, transcript font size, the trashed and archived read-only
// states, the seen-ping telemetry, and tool run folding.

import type { Locator, Page } from "@playwright/test";
import { test, expect, waitForResponseBody, publishedRequests, observeFor } from "./helpers/mockedTest";
import {
  agentMessageChunk,
  configOptionsUpdated,
  mockAcpSession,
  openStructuredSession,
  stopped,
  toolCallStarted,
  usageUpdated,
  waitForComposerConnected,
} from "./helpers/acpMock";
import { iPhone13 } from "./helpers/viewports";

import type { SessionRecovery } from "../src/lib/acpTypes";
const composerBox = (page: Page) => page.getByRole("textbox", { name: /Send a message/i });
const acpViewport = (page: Page) => page.getByTestId("acp-viewport");

/** The element's horizontal overflow, in px. */
const overflowX = (locator: Locator) =>
  locator.evaluate((el) => (el as HTMLElement).scrollWidth - (el as HTMLElement).clientWidth);

// ─────────────────────────── transcript ───────────────────────────
// #1469: unbreakable tokens wrap inside the bubble instead of scrolling the viewport; fenced code still scrolls itself.
test.describe("chat bubble overflow", () => {
  // Narrow viewport so the unbreakable tokens are wider than the bubble.
  test.use({ viewport: { width: 480, height: 800 } });

  const LONG_URL = "https://github.com/njbrake/agent-of-empires/actions/runs/26342421371/job/77546632641";

  // Un-indented so markdown renders a paragraph, not a code block.
  const PW_PROSE =
    "Failure at /Users/seluj78/aoe/agent-of-empires-worktrees/fix-flaky-pw-tests/web/tests/terminal-focus-shortcut.spec.ts:79:48 ────────────────────────────────────";

  const LONG_CODE_LINE = "const x = " + "a".repeat(200) + ";";

  test("long URL, PW paste, and code line stay inside the chat viewport", async ({ page }) => {
    const mock = await mockAcpSession(page, {
      title: "story-overflow",
      initialEvents: [
        agentMessageChunk(
          `Run link: ${LONG_URL}\n\n` + `${PW_PROSE}\n\n` + "```ts\n" + `${LONG_CODE_LINE}\n` + "```\n",
        ),
        stopped(),
      ],
    });
    await openStructuredSession(page, mock);

    const link = page.getByRole("link", { name: LONG_URL });
    await expect(link).toBeVisible({ timeout: 10_000 });

    const viewport = acpViewport(page);
    await expect(viewport).toBeVisible();
    await expect.poll(() => overflowX(viewport)).toBeLessThanOrEqual(0);
    await expect(viewport).toHaveCSS("overflow-x", "hidden");

    const codeScroller = viewport.locator(".acp-markdown .overflow-x-auto").first();
    await expect(codeScroller).toBeVisible();
    await expect
      .poll(async () => codeScroller.evaluate((el) => getComputedStyle(el).overflowX))
      .toMatch(/^(auto|scroll)$/);

    // The wrap rule does not reach code, so the line stays wider than its box.
    const codePre = codeScroller.locator("pre").first();
    await expect.poll(() => overflowX(codePre)).toBeGreaterThan(0);

    // #2443: the <pre> scrolls rather than clipping.
    await expect.poll(async () => codePre.evaluate((el) => getComputedStyle(el).overflowX)).toMatch(/^(auto|scroll)$/);
  });
});

test("Enter sends a multi-line message that keeps its line breaks and renders the streamed response as one message", async ({
  page,
}) => {
  const mock = await mockAcpSession(page, {
    title: "story-send-enter",
    onPrompt: () => [
      agentMessageChunk("Hello from "),
      agentMessageChunk("fake ACP "),
      agentMessageChunk("agent."),
      stopped(),
    ],
  });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);

  const composer = composerBox(page);
  await composer.fill("hello agent\nline b\nline c");
  await composer.press("Enter");

  await expect(page.getByText("Hello from fake ACP agent.")).toBeVisible({
    timeout: 10_000,
  });
  // The clear can land after the streamed chunk renders.
  await expect(composer).toHaveValue("", { timeout: 5_000 });

  expect(mock.promptBodies.map((b) => b.text)).toEqual(["hello agent\nline b\nline c"]);
  // #1472: single newlines survive in the sent user bubble.
  const userBubble = page.locator("div.rounded-br-sm").filter({ hasText: "hello agent" });
  await expect(userBubble).toBeVisible();
  await expect(userBubble.locator("br")).toHaveCount(2);
  await expect(userBubble).toContainText("line b");
  await expect(userBubble).toContainText("line c");
});

test("starter chip sends its exact prompt and renders the reply", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    onPrompt: () => [agentMessageChunk("Here is the codebase overview."), stopped()],
  });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);

  await page.getByRole("button", { name: "Explain this codebase", exact: true }).click();

  await expect(page.getByText("Here is the codebase overview.", { exact: true })).toBeVisible();
  expect(mock.promptBodies).toEqual([
    { text: "Explain this codebase", prompt_id: expect.stringMatching(/\S+/), attachments: [] },
  ]);
  await expect(page.getByText("Explain this codebase", { exact: true })).toBeVisible();
});

test("Compact now sends the compact command and renders the reply", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    about: { acp_compaction_reminder: true },
    reducedState: { available_commands: [{ name: "compact", description: "Compact the context" }] },
    initialEvents: [usageUpdated({ used: 80, size: 100, cost: null })],
    onPrompt: () => [agentMessageChunk("Context compacted successfully."), stopped()],
  });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);

  await page.getByRole("button", { name: "Compact now", exact: true }).click();

  await expect(page.getByText("Context compacted successfully.", { exact: true })).toBeVisible();
  expect(mock.promptBodies).toEqual([{ text: "/compact", prompt_id: expect.stringMatching(/\S+/), attachments: [] }]);
});

test("earlier cleared turns expand and collapse without sending a prompt", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    initialEvents: [
      { UserPromptSent: { text: "The old question", prompt_id: "old-prompt" } },
      agentMessageChunk("The old answer"),
      "SessionCleared",
      agentMessageChunk("The fresh answer"),
      stopped(),
    ],
  });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  const oldQuestion = page.getByText("The old question", { exact: true });
  const oldAnswer = page.getByText("The old answer", { exact: true });
  await expect(page.getByText("The fresh answer", { exact: true })).toBeVisible();
  await expect(oldQuestion).toBeHidden();
  await expect(oldAnswer).toBeHidden();

  await page.getByRole("button", { name: /^Show \d+ earlier turns/ }).click();
  await expect(oldQuestion).toBeVisible();
  await expect(oldAnswer).toBeVisible();
  await page.getByRole("button", { name: /^Hide \d+ earlier turns/ }).click();
  await expect(oldQuestion).toBeHidden();
  await expect(oldAnswer).toBeHidden();
  await expect(page.getByText("The fresh answer", { exact: true })).toBeVisible();
  await observeFor(page, 500, async () => {
    expect(await publishedRequests(page, `/api/sessions/${mock.sessionId}/acp/prompt`, "POST")).toEqual([]);
    expect(mock.promptBodies).toEqual([]);
  });
});

// ─────────────────────────── composer ────────────────────────────
// Narrow viewport: the populated left cluster is wider than the row.
test.use({ viewport: { width: 360, height: 740 } });

test("mobile composer footer keeps the Send action reachable when config controls are present", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    agent: "claude",
    title: "story-footer-actions",
    initialEvents: [
      configOptionsUpdated([
        {
          id: "model",
          name: "Model",
          category: "model",
          current_value: "claude-opus-4-7",
          options: [
            { value: "claude-opus-4-7", name: "Claude Opus 4.7" },
            { value: "claude-sonnet-4-6", name: "Claude Sonnet 4.6" },
          ],
        },
        {
          id: "effort",
          name: "Reasoning Effort",
          category: "thought_level",
          current_value: "default",
          options: [
            { value: "default", name: "Default" },
            { value: "low", name: "Low" },
            { value: "medium", name: "Medium" },
            { value: "high", name: "High" },
          ],
        },
      ]),
      // Usage shows at every width, so its hint competes for footer space (#3916).
      usageUpdated({ used: 1_950_000, size: 2_000_000, cost: { amount: 1234.5678, currency: "EUR" } }),
    ],
  });
  await openStructuredSession(page, mock);

  // The model chip rendering confirms the left cluster carries the
  // config controls that create the width pressure this story guards.
  await expect(page.getByTestId("config-option-model")).toBeVisible({
    timeout: 15_000,
  });
  await expect(page.getByTestId("composer-usage")).toBeVisible();

  // Core regression: the footer must not overflow horizontally, so the
  // right action cluster is never pushed past the clipped viewport edge.
  const footer = page.getByTestId("composer-footer");
  await expect(footer).toBeVisible();
  await expect.poll(() => overflowX(footer)).toBeLessThanOrEqual(0);

  // The Send button sits entirely within the viewport (pre-fix its
  // right edge exceeded the 360px viewport width).
  const send = page.getByRole("button", { name: "Send message" });
  await expect(send).toBeVisible();
  const box = (await send.boundingBox())!;
  expect(box.x).toBeGreaterThanOrEqual(0);
  expect(box.x + box.width).toBeLessThanOrEqual(page.viewportSize()!.width);

  // And it is actually tappable without a forced click: the click must
  // land and dispatch the prompt POST.
  const composer = composerBox(page);
  await composer.fill("reachable on mobile");
  await send.click();
  await expect.poll(() => mock.promptBodies.length).toBe(1);
  expect(mock.promptBodies[0]!.text).toBe("reachable on mobile");

  // Mid-turn the cluster holds Stop and Queue, its widest state. An ancestor
  // clips the composer, so the footer's own scroll width cannot see overflow.
  for (const name of ["Stop", "Queue follow-up message"]) {
    const button = page.getByRole("button", { name, exact: true });
    await expect(button).toBeVisible();
    const b = (await button.boundingBox())!;
    expect(b.x + b.width, name).toBeLessThanOrEqual(page.viewportSize()!.width);
  }
});

// ─────────────────────────── font size ───────────────────────────

// The transcript font size has mobile and desktop values chosen by
// clientFormFactor() (coarse pointer and under 768px). A browser test because
// jsdom evaluates neither pointer media nor rem; pointer capability is fixed
// per context, so each describe owns one and resizes live.
const MOBILE_SIZE = 11;
const DESKTOP_SIZE = 20;

async function openTranscript(page: Page) {
  await page.addInitScript(
    ([mobile, desktop]) => {
      window.localStorage.setItem(
        "aoe-web-settings",
        JSON.stringify({ structuredMobileFontSize: mobile, structuredDesktopFontSize: desktop }),
      );
    },
    [MOBILE_SIZE, DESKTOP_SIZE],
  );

  const mock = await mockAcpSession(page, {
    title: "story-font-size",
    initialEvents: [agentMessageChunk("# heading\n\nplain paragraph text\n\n```\nfenced code\n```"), stopped()],
  });
  await openStructuredSession(page, mock);

  const body = page.locator(".acp-markdown-body").first();
  await expect(body).toBeVisible({ timeout: 10_000 });
  return body;
}

const fontSizeOf = (locator: Locator) => locator.evaluate((el) => getComputedStyle(el).fontSize);

test.describe("structured view conversation font size (coarse pointer)", () => {
  test.use(iPhone13);

  test("uses the mobile size when narrow and the desktop size once the viewport widens", async ({ page }) => {
    const body = await openTranscript(page);
    const heading = body.locator("h1").first();

    expect(await fontSizeOf(body)).toBe("11px");
    expect(await fontSizeOf(heading)).toBe("15.73px");

    await page.setViewportSize({ width: 900, height: 800 });
    await expect.poll(() => fontSizeOf(body)).toBe("20px");
    await expect.poll(() => fontSizeOf(heading)).toBe("28.6px");
  });
});

// ──────────────────────────── trashed ─────────────────────────────
// User story (#2529): a trashed structured-view session is read-only until
// restored. The transcript stays visible under the trashed banner, but the
// queue strips and composer are gone: the reconciler will never resume a
// trashed session, so any input would only stash into a queue that never
// drains.

test.describe("trashed structured session is read-only", () => {
  test("renders the trashed banner and no composer", async ({ page }) => {
    const mock = await mockAcpSession(page, {
      title: "story-trashed",
      trashedAt: new Date().toISOString(),
      // A transcript line plus a user_stopped worker so the trashed banner
      // (which gates on workerStopped) shows, matching a real trashed session.
      initialEvents: [agentMessageChunk("earlier reply"), stopped("user_stopped")],
    });
    await openStructuredSession(page, mock);

    await expect(page.getByTestId(`acp-trashed-banner-${mock.sessionId}`)).toBeVisible({ timeout: 10_000 });
    // The transcript is still shown read-only.
    await expect(page.getByText("earlier reply")).toBeVisible();
    // No composer / send affordance for a session that cannot be resumed.
    await expect(page.getByTestId("composer-footer")).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Send message" })).toHaveCount(0);
  });

  // #4116: an archived session cannot start either, so it gets no composer that would drop a prompt.
  for (const width of [360, 1200]) {
    test(`unarchives from the banner at ${width}px and restores the composer`, async ({ page }) => {
      await page.setViewportSize({ width, height: 740 });
      const mock = await mockAcpSession(page, {
        title: "story-archived",
        archivedAt: new Date().toISOString(),
        initialEvents: [agentMessageChunk("earlier reply"), stopped("user_stopped")],
      });
      const [list] = await Promise.all([
        page.waitForResponse((r) => new URL(r.url()).pathname === "/api/sessions" && r.ok()),
        openStructuredSession(page, mock),
      ]);
      const { sessions } = await list.json();

      const archivePath = `/api/sessions/${mock.sessionId}/archive`;
      await page.route(`**${archivePath}`, (route) => {
        mock.setSessionFields({ archived_at: null });
        return route.fulfill({ json: { ...sessions[0], archived_at: null } });
      });

      const banner = page.getByTestId(`acp-archived-banner-${mock.sessionId}`);
      await expect(banner).toBeVisible({ timeout: 10_000 });
      await expect(page.getByText("earlier reply")).toBeVisible();
      await expect(page.getByTestId("composer-footer")).toHaveCount(0);

      const [request] = await Promise.all([
        page.waitForRequest((r) => r.method() === "PATCH" && new URL(r.url()).pathname === archivePath),
        banner.getByRole("button", { name: "Unarchive", exact: true }).click(),
      ]);
      expect(request.postDataJSON()).toMatchObject({ archived: false });
      await expect(banner).toHaveCount(0);
      await expect(page.getByTestId("composer-footer")).toBeVisible();
    });
  }
});

// ────────────────────────── seen telemetry ────────────────────────
test("opening a structured view session fires the structured view seen-ping", async ({ page }) => {
  const mock = await mockAcpSession(page, { title: "acp-seen-ping" });
  await openStructuredSession(page, mock);

  // The structured view mount fires `reportTelemetrySeen("structured_view")`.
  // Pre-fix no caller passed `"structured_view"`, so this poll timed out
  // (the bug).
  await expect
    .poll(() => mock.telemetryPings.some((p) => p.surface === "structured_view"), {
      timeout: 10_000,
    })
    .toBe(true);

  // The on-load `"web"` ping still fires too; the structured view ping is
  // additive, not a replacement.
  expect(mock.telemetryPings.some((p) => p.surface === "web")).toBe(true);
});

test("a read-only server sends no telemetry seen-ping", async ({ page }) => {
  // The seen-ping effects (both `"web"` and `"structured_view"`) share the
  // same guard: skip on read-only servers, which can't persist a snapshot.
  const mock = await mockAcpSession(page, { about: { read_only: true } });

  await page.goto("/");
  await expect(page.locator('[role="navigation"][aria-label="Sessions sidebar"]')).toBeAttached();
  await waitForResponseBody(page, "/api/about");
  await expect(page.getByTestId("sidebar-session-row")).toHaveCount(1);
  await observeFor(page, 500, async () => {
    expect(await publishedRequests(page, "/api/telemetry/seen", "POST")).toEqual([]);
    expect(mock.telemetryPings).toEqual([]);
  });
});

// ───────────────────── tool run folding keeps the reader's place ─────────────────────
// A run folds into a group once text follows it. A card the reader has open must
// stay open, and neither it nor the scroll offset may move. Browser-only: jsdom has no layout.
test.describe("tool run folding", () => {
  test.use({ viewport: { width: 1200, height: 700 }, hasTouch: false });

  // Scrolls away from the bottom and waits for it to hold. The transcript samples its anchor on the
  // scroll event, a frame after a programmatic scroll, and a late height change can re-pin it first.
  const scrollAwayFromBottom = (page: Page, px: number) =>
    expect
      .poll(async () => {
        const distance = await acpViewport(page).evaluate((el, away) => {
          el.scrollTop = el.scrollHeight - el.clientHeight - away;
          return new Promise<number>((resolve) =>
            requestAnimationFrame(() =>
              requestAnimationFrame(() => resolve(el.scrollHeight - el.clientHeight - el.scrollTop)),
            ),
          );
        }, px);
        return Math.round(distance);
      })
      .toBe(px);

  // An unfinished turn: the agent is busy, so its trailing run may still grow.
  const liveTurn = { UserPromptSent: { text: "go", prompt_id: "p-fold" } };

  const readTool = (n: number) => ({
    id: `fold-${n}`,
    name: "Read",
    kind: "read",
    args_preview: JSON.stringify({ file_path: `/tmp/fold-${n}.rs` }),
  });
  const completed = (n: number) => ({
    ToolCallCompleted: { tool_call_id: `fold-${n}`, content: `OUTPUT-${n}` },
  });

  test("an opened card stays open and in place while its run folds", async ({ page }) => {
    const filler = Array.from({ length: 40 }, (_, i) => `Filler paragraph ${i + 1}.`).join("\n\n");
    const mock = await mockAcpSession(page, {
      title: "story-fold-in-place",
      initialEvents: [
        liveTurn,
        agentMessageChunk(filler),
        ...[1, 2, 3, 4].flatMap((n) => [toolCallStarted(readTool(n)), completed(n)]),
      ],
    });
    await openStructuredSession(page, mock);

    const viewport = acpViewport(page);
    const card = page.locator('[data-tool-id="fold-2"]');
    await expect(card).toBeVisible({ timeout: 10_000 });
    // Still growing, so the run has not folded.
    await expect(page.getByText("4 actions")).toHaveCount(0);

    await card.getByRole("button").first().click();
    await expect(page.getByText("OUTPUT-2")).toBeVisible();
    // Read mid-transcript, away from the bottom pin.
    await scrollAwayFromBottom(page, 120);
    const before = await card.boundingBox();
    const scrollBefore = await viewport.evaluate((el) => el.scrollTop);

    mock.pushEvents([agentMessageChunk("Moving on.")]);
    await expect(page.getByText("4 actions")).toBeVisible();

    await expect(page.getByText("OUTPUT-2")).toBeVisible();
    await expect(page.getByText("OUTPUT-1")).toHaveCount(0);
    await page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => resolve())));
    const after = await card.boundingBox();
    expect(Math.abs(after!.y - before!.y)).toBeLessThanOrEqual(1);
    const scrollAfter = await viewport.evaluate((el) => el.scrollTop);
    // The group header sits above the card, so the offset moves by the header height to hold it.
    expect(scrollAfter).toBeGreaterThan(scrollBefore);
  });
});

test.describe("current native control authority", () => {
  const sendButton = (page: Page) =>
    page.getByTestId("composer-actions").getByRole("button", {
      name: /^(Send message|Queue message until session resumes)$/,
    });
  const modelOption = {
    id: "model",
    name: "Model",
    category: "model",
    current_value: "one",
    options: [
      { value: "one", name: "One" },
      { value: "two", name: "Two" },
    ],
  };
  const loss = { source: "native", cause: "stdout_eof", phase: "established" } as const;

  test("socket/history do not grant native controls; current same-seq receipts dominate delayed raw loss", async ({
    page,
  }) => {
    const retainedTool = {
      id: "retained-tool",
      name: "Schedule",
      kind: "other",
      args_preview: "{}",
      tool_presentation: { icon: "calendar", label: "retained schedule" },
    };
    const mock = await mockAcpSession(page, {
      title: "story-native-receipt",
      emitNativeSnapshot: false,
      initialEvents: [
        configOptionsUpdated([modelOption]),
        toolCallStarted(retainedTool),
        { ToolCallCompleted: { tool_call_id: retainedTool.id, content: "Listed schedules" } },
        { PromptRuntimeError: { message: "Earlier request failed" } },
        stopped("prompt_failed"),
        { AcpSessionAssigned: { acp_session_id: "historical-only", connection_ready: true } },
      ],
      onPrompt: () => [agentMessageChunk("Same retained conversation answered."), stopped("prompt_complete")],
    });
    await openStructuredSession(page, mock);
    const composer = composerBox(page);
    await composer.fill("explicit next request");
    const send = sendButton(page);
    const model = page.getByTestId("config-option-model");
    const toolLabel = page.getByText("retained schedule", { exact: true });
    await expect(toolLabel).toBeVisible();
    await expect(send).toBeDisabled();
    await expect(model).toBeDisabled();
    await expect(page.getByText("Earlier request failed", { exact: true })).toBeVisible();
    await composer.press("Enter");
    await expect(composer).toHaveValue("explicit next request");
    expect(mock.promptBodies).toEqual([]);

    const receiptSeq = 7;
    mock.setNativeState({ ready: true }, receiptSeq);
    await expect(send).toBeEnabled();
    await expect(model).toBeEnabled();
    // This independent replay delivery was already covered by the current snapshot.
    mock.sendRawFrame(receiptSeq, { AcpConnectionUnavailable: loss });
    await expect(send).toBeEnabled();
    await expect(model).toBeEnabled();

    mock.setNativeState({ ready: false, unavailable: loss }, receiptSeq);
    await expect(page.getByTestId("native-channel-unavailable")).toBeVisible();
    await expect(toolLabel).toBeVisible();
    await expect(send).toBeDisabled();
    await expect(model).toBeDisabled();
    await expect(page.getByText("Earlier request failed", { exact: true })).toBeVisible();
    expect(mock.promptBodies).toEqual([]);
    mock.setNativeState({ ready: false }, receiptSeq);
    await expect(send).toBeDisabled();
    mock.setNativeState({ ready: true }, receiptSeq);
    await expect(send).toBeEnabled();
    await expect(page.getByTestId("native-channel-diagnostic")).toBeVisible();
    await expect(page.getByText("Earlier request failed", { exact: true })).toBeVisible();
    await expect(composer).toHaveValue("explicit next request");
    expect(mock.promptBodies).toEqual([]);
    await send.click();
    await expect(page.getByText("Same retained conversation answered.")).toBeVisible();
    await expect(toolLabel).toBeVisible();
    expect(mock.promptBodies.map((body) => body.text)).toEqual(["explicit next request"]);
  });

  test("only an explicit current dormant governor admits a wake intent; it does not enable native config", async ({
    page,
  }) => {
    const mock = await mockAcpSession(page, {
      title: "story-governed-wake",
      nativeAvailable: false,
      initialEvents: [configOptionsUpdated([modelOption]), stopped("idle_auto_stop")],
    });
    await openStructuredSession(page, mock);
    await composerBox(page).fill("one governed wake intent");
    const send = sendButton(page);
    await expect(send).toBeDisabled();
    await expect(page.getByTestId("config-option-model")).toBeDisabled();
    expect(mock.promptBodies).toEqual([]);
    mock.setNativeState({ ready: false, wakeEligible: true });
    await expect(send).toBeEnabled();
    await expect(page.getByTestId("config-option-model")).toBeDisabled();
    const accepted = page.waitForResponse(
      (response) => response.request().method() === "POST" && response.url().endsWith("/acp/prompt"),
    );
    await send.click();
    const response = await accepted;
    expect(response.status()).toBe(202);
    const acknowledgement = await response.json();
    expect(acknowledgement.disposition).toBe("queued");
    expect(typeof acknowledgement.queued_id).toBe("string");
    // A queued acknowledgement removes the optimistic chat echo. The named
    // retained queue card, not that transient echo, is the durable outcome.
    const queued = page.getByRole("button", { name: "one governed wake intent", exact: true });
    await expect(queued).toHaveCount(1);
    await expect(queued).toBeVisible();
    await expect(page.getByTestId("acp-viewport").getByText("one governed wake intent", { exact: true })).toHaveCount(
      0,
    );
    await expect(page.getByTestId("config-option-model")).toBeDisabled();
    expect(mock.promptBodies.map((body) => body.text)).toEqual(["one governed wake intent"]);
    expect(mock.configOptionBodies).toEqual([]);
  });
});

test("shared recovery opens a blank explicit composition and keeps native controls independent from stale recovery", async ({
  page,
}) => {
  const recovery: SessionRecovery = {
    reason: "operation_failed",
    diagnostic: "The provider rejected this operation.",
    evidence: {
      source: "local_prompt_result",
      operation: "prompt",
      runtime: "unknown",
      blocking_scope: "operation",
      retryable: true,
      observed_at_ms: 10,
    },
    runtime: "acp_transport_ready",
    work_in_progress: false,
    uncertainty: null,
    guidance: "Repair provider configuration in the Agent, then compose a new operation.",
    actions: { attach: true, retry_operation: true, restart_same: false, stop: true, fresh: false },
    expected: "opaque-current-exact-selection",
    observe_expected: "opaque-current-exact-runner",
  };
  const mutations: string[] = [];
  page.on("request", (request) => {
    if (request.method() === "POST" && /\/(?:restart|ensure|spawn)$/.test(new URL(request.url()).pathname)) {
      mutations.push(request.url());
    }
  });
  const mock = await mockAcpSession(page, {
    title: "shared-recovery",
    acpSessionId: "original-exact-native-history",
    recovery,
    onPrompt: () => [agentMessageChunk("Explicit operation completed."), stopped()],
  });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  await expect(page.getByTestId("session-recovery")).toHaveAttribute("data-session-id", mock.sessionId);
  await expect(page.getByTestId("session-recovery")).toHaveAttribute("data-reason", "operation_failed");
  const composer = composerBox(page);
  await composer.fill("retained draft must not be replayed");
  await page.getByTestId("session-recovery-retry-operation").click();
  await expect(composer).toHaveValue("");
  expect(mock.promptBodies).toEqual([]);
  expect(mutations).toEqual([]);

  mock.setNativeState({ ready: true });
  await expect(page.getByTestId("session-recovery-retry-operation")).toBeDisabled();
  await expect(page.getByText(recovery.diagnostic)).toBeVisible();
  // Missing recovery does not revoke C's independently qualified native input.
  await expect(page.getByRole("button", { name: "Send message" })).toBeVisible();
  mock.setNativeState({ ready: true, recovery });
  await expect(page.getByTestId("session-recovery-retry-operation")).toBeEnabled();
  await composer.fill("new explicit operation");
  await composer.press("Enter");
  await expect(page.getByText("Explicit operation completed.")).toBeVisible();
  expect(mock.promptBodies.map((body) => body.text)).toEqual(["new explicit operation"]);
  expect(mutations).toEqual([]);
  mock.setNativeState({ ready: true, recovery: null });
  await expect(page.getByTestId("session-recovery")).toHaveCount(0);
});
