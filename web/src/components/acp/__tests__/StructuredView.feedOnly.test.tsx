// @vitest-environment jsdom

import { describe, expect, it, onTestFinished, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import { emptyAcpState, type AcpState } from "../../../lib/acpTypes";

let sessionState: AcpState | undefined;
const sendPrompt = vi.hoisted(() => vi.fn(async () => {}));

vi.mock("../../../hooks/useAcpSession", () => ({
  useAcpSession: () => ({
    state: sessionState ?? emptyAcpState(),
    status: "open",
    hasEverOpened: true,
    replayedWhileDown: false,
    snapshotSeen: true,
    reconnecting: false,
    retryCount: 0,
    maxRetries: 3,
    manualReconnect: () => {},
    resolveApproval: async () => {},
    resolveElicitation: async () => {},
    sendPrompt,
    retryRejectedPrompt: async () => {},
    pendingAttachments: [],
    setPendingAttachments: () => {},
    clearSentAttachments: () => {},
    forceEndTurn: async () => {},
    cancelSubagent: () => {},
    lastActivityRef: { current: 0 },
    dismissError: () => {},
    dismissSessionNotice: () => {},
    dismissModeSwitchFailed: () => {},
    dismissConfigOptionSwitchFailed: () => {},
    dismissPrimer: () => {},
    dismissCompactionReminder: () => {},
    removeQueuedPrompt: () => {},
    editQueuedPrompt: () => {},
    clearQueue: () => {},
    sendQueuedNow: () => {},
    canSendQueuedNow: false,
    sendNowInterruptsTurn: false,
    stopTurn: () => {},
    setConfigOption: async () => {},
    canLoadEarlierHistory: false,
    loadEarlierHistory: () => {},
    loadingEarlierHistory: false,
    loadOlder: async () => {},
    hasMoreOlder: false,
  }),
}));

import { StructuredView } from "../StructuredView";

const baseProps = {
  sessionId: "s1",
  acpWorkerState: "absent" as const,
  tool: "claude",
  acpAgent: "claude",
  acpProvider: null,
  archivedAt: null,
  snoozedUntil: null,
  trashedAt: null,
  recreateContainer: { block: null, title: "t" },
};

describe("StructuredView feed-only surface", () => {
  it("draws a pane's fed transcript without a composer or worker chrome", () => {
    render(<StructuredView {...baseProps} feedOnly startedBefore />);
    const viewport = screen.getByTestId("acp-viewport");
    expect(viewport).toBeDefined();
    expect(screen.queryByTestId("composer-footer")).toBeNull();
    // The feed copy, not the worker's "start the agent" or "not running" panels.
    expect(screen.getByTestId("acp-empty-fed")).toBeDefined();
    expect(screen.queryByTestId("acp-empty-not-running")).toBeNull();
    // No composer means the transcript is where the palette hands focus back.
    expect(viewport.getAttribute("data-focus-fallback")).toBe("transcript");
  });

  it("leaves the worker's own surface as the focus destination", () => {
    render(<StructuredView {...baseProps} />);
    expect(screen.getByTestId("acp-viewport").getAttribute("data-focus-fallback")).toBeNull();
  });

  it("keeps the composer on the worker's own surface", () => {
    render(<StructuredView {...baseProps} acpWorkerState="running" />);
    expect(screen.getByTestId("composer-footer")).toBeDefined();
  });

  it("hands a pane approval the server's read-only state, not just the row's", () => {
    render(
      <StructuredView
        {...baseProps}
        feedOnly
        serverReadOnly
        startedBefore
        paneApprovals={[{ nonce: "pane-abc", tool_name: "Allow edit?", target: "", destructive: false, choice: false }]}
      />,
    );
    expect((screen.getByRole("button", { name: /Allow/ }) as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByText("The server is read-only.")).toBeTruthy();
  });

  it("keeps a worker row's pending approval off the pane card", () => {
    // The row carries the worker's own approvals, choices included, and the control
    // stream's cards answer them with their labeled options.
    for (const choice of [false, true]) {
      const { unmount } = render(
        <StructuredView
          {...baseProps}
          paneApprovals={[{ nonce: "w-abc", tool_name: "Allow edit?", target: "", destructive: false, choice }]}
        />,
      );
      expect(screen.queryByTestId("pane-approval")).toBeNull();
      unmount();
    }
  });

  it("hands focus on when a poll removes the last pane card", () => {
    const approval = { nonce: "pane-abc", tool_name: "Allow edit?", target: "", destructive: false, choice: false };
    const { rerender } = render(<StructuredView {...baseProps} feedOnly paneApprovals={[approval]} />);

    const allow = screen.getByRole("button", { name: /Allow/ });
    allow.focus();
    expect(document.activeElement).toBe(allow);
    rerender(<StructuredView {...baseProps} feedOnly paneApprovals={[]} />);

    expect(document.activeElement).toBe(screen.getByTestId("acp-viewport"));
  });
});

it("shows provider confirmation and unconfirmed status without blocking the composer or duplicating the reset warning", () => {
  const pending = {
    version: 1,
    switch_id: "switch-1",
    session_id: "s1",
    provider: "vertex",
    revision: 3,
    state: "pending",
    committed: true,
    context_reset: null,
    reason: "awaiting_prompt",
    validation: null,
    successor_switch_id: null,
  } as const;
  const props = { ...baseProps, acpWorkerState: "running" as const, startedBefore: true };
  onTestFinished(() => {
    cleanup();
    sessionState = undefined;
    localStorage.removeItem("acp:draft:s1");
  });
  sendPrompt.mockClear();
  sessionState = { ...emptyAcpState(), sessionAssigned: true, providerSwitchOutcome: pending };
  const view = render(<StructuredView {...props} />);
  const input = view.container.querySelector<HTMLTextAreaElement>('textarea[name="input"]')!;
  input.focus();
  fireEvent.change(input, { target: { value: "A draft" } });
  expect(screen.getByText(/Waiting for a message to confirm conversation access/)).toBeTruthy();
  expect(input.disabled).toBe(false);
  expect(document.activeElement).toBe(input);
  expect(sendPrompt).not.toHaveBeenCalled();

  sessionState = {
    ...sessionState,
    providerSwitchOutcome: { ...pending, revision: 4, state: "interrupted", reason: "session_stopped" },
  };
  view.rerender(<StructuredView {...props} />);
  expect(screen.getByText(/Conversation access is unconfirmed/)).toBeTruthy();
  expect(screen.queryByText(/Agent lost its prior model context/)).toBeNull();

  sessionState = {
    ...sessionState,
    providerSwitchOutcome: {
      ...pending,
      revision: 5,
      state: "reset",
      reason: "resumed_session_refused",
      context_reset: true,
    },
    contextPrimerAvailable: { resetSeq: 80, reason: "resumed session refused" },
    activity: [
      {
        id: "reset-80",
        kind: "context_reset",
        text: "Previous conversation could not be resumed",
        at: "2026-01-01T00:00:00Z",
      },
    ],
  };
  view.rerender(<StructuredView {...props} />);
  expect(screen.getAllByText(/Agent lost its prior model context/)).toHaveLength(1);
  expect(screen.getByRole("button", { name: "Resume with prior context" })).toBeTruthy();
  expect(screen.getByTestId("provider-switch-status").textContent).toBe("");
  expect(input.value).toBe("A draft");
  expect(document.activeElement).toBe(input);
});

it("prefills the replacement composer after a rate-limit handoff without sending", async () => {
  const agent = (name: string) => ({
    name,
    display_name: name,
    kind: "builtin",
    binary: name,
    installed: true,
    acp_capable: true,
    acp_installed: true,
  });
  const switchBodies: unknown[] = [];
  const primerRequested = Promise.withResolvers<string | null>();
  const primer = Promise.withResolvers<void>();
  const server = setupServer(
    http.get("/api/agents", () => HttpResponse.json([agent("claude"), agent("codex")])),
    http.get("/api/acp/agents", () =>
      HttpResponse.json(["claude", "codex"].map((name) => ({ name, description: name, command: name }))),
    ),
    http.get("/api/sessions/s1/account-targets", () => HttpResponse.json({ targets: [] })),
    http.post("/api/sessions/s1/acp/switch-agent", async ({ request }) => {
      switchBodies.push(await request.json());
      return HttpResponse.json({
        session_id: "s1",
        agent: "codex",
        before_seq: 41,
        switch_seq: 42,
        status: "switched",
      });
    }),
    http.get("/api/sessions/s1/acp/context-primer", async ({ request }) => {
      primerRequested.resolve(new URL(request.url).searchParams.get("before_seq"));
      await primer.promise;
      return HttpResponse.json({ primer: "Prior conversation", unprocessed_prompt: "Finish the task" });
    }),
    http.all("*/api/*", () => new HttpResponse(null, { status: 404 })),
  );
  server.listen({ onUnhandledRequest: "error" });
  onTestFinished(() => {
    primer.resolve();
    cleanup();
    server.close();
    sessionState = undefined;
    localStorage.removeItem("acp:draft:s1");
  });
  sendPrompt.mockClear();
  sessionState = {
    ...emptyAcpState(),
    agent: "claude",
    sessionAssigned: true,
    rateLimit: { status: "limited", resets_at: null, kind: "usage" },
    activity: [{ id: "prior", kind: "user_prompt", text: "Prior conversation", at: "2026-01-01T00:00:00Z" }],
  };
  const props = { ...baseProps, acpWorkerState: "running" as const, rateLimitAutoResume: false };
  const view = render(<StructuredView {...props} />);
  const composer = () => view.container.querySelector<HTMLTextAreaElement>('textarea[name="input"]')!;
  const old = composer();
  expect(old).toBeTruthy();
  fireEvent.change(old, { target: { value: "My draft" } });
  fireEvent.click(await screen.findByRole("button", { name: "Switch Agent", exact: true }));
  fireEvent.click(await screen.findByRole("button", { name: "Continue in codex" }));
  expect(await primerRequested.promise).toBe("41");

  // The actual RuntimeHost key changes on the new transcript boundary.
  sessionState = {
    ...sessionState,
    agent: "codex",
    rateLimit: null,
    activity: [
      ...sessionState.activity,
      { id: "clear-1", kind: "session_cleared", text: "Conversation cleared", at: "2026-01-01T00:00:00Z" },
    ],
  };
  view.rerender(<StructuredView {...props} acpAgent="codex" tool="codex" />);
  expect(old.isConnected).toBe(false);
  expect(composer()).not.toBe(old);
  expect(screen.queryByTestId("switch-agent-modal")).toBeNull();
  await act(async () => primer.resolve());
  await waitFor(() =>
    expect(composer().value).toMatch(/CONTEXT HANDOFF[\s\S]*Prior conversation[\s\S]*Finish the task\n\nMy draft$/),
  );
  expect(switchBodies).toEqual([{ target: "codex", reason: "rate_limited" }]);
  expect(sendPrompt).not.toHaveBeenCalled();
});
