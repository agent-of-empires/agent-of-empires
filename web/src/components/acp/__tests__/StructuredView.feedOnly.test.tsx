// @vitest-environment jsdom

import { describe, expect, it, onTestFinished, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import { emptyAcpState, type AcpState } from "../../../lib/acpTypes";
import { useReducer } from "react";
import { reducer, type Action } from "../../../hooks/acpSession/reducer";
import { currentControlSnapshot } from "../../../../tests/helpers/acpControlSnapshot";
import { useRetryStop } from "../../../hooks/acpSession/useRetryStop";
import { useSessions, type StopRequest } from "../../../hooks/useSessions";
import * as api from "../../../lib/api";
import type { SessionResponse } from "../../../lib/types";

let sessionState: AcpState | undefined;
let retryFixture: AcpState | undefined;
let retryDispatch: ((action: Action) => void) | undefined;
const sendPrompt = vi.hoisted(() => vi.fn(async () => {}));

vi.mock("../../../hooks/useAcpSession", () => ({
  useAcpSession: (...args: Parameters<typeof import("../../../hooks/useAcpSession").useAcpSession>) => {
    const [retryState, dispatch] = useReducer(reducer, retryFixture ?? emptyAcpState());
    const state = retryFixture ? retryState : (sessionState ?? emptyAcpState());
    retryDispatch = retryFixture ? dispatch : undefined;
    useRetryStop(args[0], args[5], state, dispatch, args[6], args[7], args[8], args[9]);
    return {
      state,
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
      queueClearState: null,
      sendNowInterruptsTurn: false,
      stopTurn: () => {},
      setConfigOption: async () => {},
      canLoadEarlierHistory: false,
      loadEarlierHistory: () => {},
      loadingEarlierHistory: false,
      loadOlder: async () => {},
      hasMoreOlder: false,
    };
  },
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
    providerSwitchOutcome: { ...pending, revision: 4, state: "refused", reason: "resumed_session_refused" },
  };
  view.rerender(<StructuredView {...props} />);
  expect(screen.getByTestId("provider-switch-status").textContent).toMatch(/refused.*Switch back/);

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

describe("StructuredView Retry recovery", () => {
  it("keeps the Retry clock and composer until a Stop has a durable server row", async () => {
    vi.useFakeTimers();
    const running = { id: "s1", status: "Running", acp_worker_state: "running" } as SessionResponse;
    const stopped = { ...running, status: "Stopped", acp_worker_state: "absent" } as SessionResponse;
    let envelope: api.SessionsEnvelope = {
      sessions: [{ ...stopped, acp_worker_state: "running" }],
      workspace_ordering: [],
      cursor: { epoch: "boot", revision: 1n },
    };
    const list = vi.spyOn(api, "fetchSessions").mockImplementation(async () => envelope);
    retryFixture = {
      ...emptyAcpState(),
      sessionAssigned: true,
      nativeSnapshotSeq: 1,
      promptWakeEligible: true,
      restartInFlight: true,
      retriedError: "startup failed",
    };
    onTestFinished(() => {
      cleanup();
      retryFixture = undefined;
      list.mockRestore();
      vi.useRealTimers();
    });
    let dashboard!: ReturnType<typeof useSessions>;
    function Owner() {
      dashboard = useSessions();
      const session = dashboard.sessions[0];
      return session ? (
        <StructuredView
          {...baseProps}
          startedBefore
          canRestartAgent
          acpWorkerState={session.acp_worker_state ?? "absent"}
          sessionStopped={dashboard.stoppedById[session.id]}
          sessionGeneration={session.lifecycle_generation}
          sessionCursor={dashboard.observedById[session.id]}
          sessionRuntimeEpoch={dashboard.runtimeEpoch}
          sessionStopAttempt={dashboard.stopAttemptsById[session.id]}
        />
      ) : null;
    }
    const waiting = () => document.getElementById("composer-reason-s1")?.textContent;
    const elapsed = () => screen.getByTestId("startup-wait-elapsed").textContent;
    const view = render(<Owner />);
    await act(async () => {});
    expect(elapsed()).toBe("0:00");
    envelope = { ...envelope, sessions: [running], cursor: { epoch: "boot", revision: 2n } };
    await act(async () => dashboard.refresh());
    await act(async () => vi.advanceTimersByTimeAsync(5000));

    // The local Stop request paints the sidebar immediately. Its pending/refused HTTP response does not end Retry.
    let refusedAttempt!: StopRequest;
    act(() => {
      refusedAttempt = dashboard.beginStopAttempt("s1");
      dashboard.setSessionStatus("s1", "Stopped");
    });
    expect(dashboard.stopAttemptsById.s1?.confirmed).toBe(false);
    expect(dashboard.sessions[0]?.status).toBe("Stopped");
    expect(waiting()).toBe("Sends when claude is ready.");
    expect(elapsed()).toBe("0:05");
    await act(async () => vi.advanceTimersByTimeAsync(2000));
    // An older refusal must not clear the newer request or manufacture a confirmation.
    let newerAttempt!: StopRequest;
    act(() => {
      newerAttempt = dashboard.beginStopAttempt("s1");
      dashboard.refuseStopAttempt("s1", refusedAttempt);
    });
    expect(newerAttempt.id).toBeGreaterThan(refusedAttempt.id);
    expect(dashboard.stopAttemptsById.s1).toEqual({
      id: newerAttempt.id,
      request: newerAttempt,
      runtimeEpoch: "boot",
      confirmed: false,
    });
    // An unknown outcome is not a refusal, even for the matching current attempt.
    act(() => dashboard.completeStopAttempt("s1", newerAttempt, null));
    expect(dashboard.stopAttemptsById.s1?.id).toBe(newerAttempt.id);
    expect(dashboard.stopAttemptsById.s1?.confirmed).toBe(false);
    act(() => {
      dashboard.refuseStopAttempt("s1", newerAttempt);
      dashboard.setSessionStatus("s1", "Error");
    });
    expect(dashboard.stopAttemptsById.s1).toEqual({
      id: newerAttempt.id,
      runtimeEpoch: "boot",
      confirmed: false,
      settled: { kind: "refused" },
    });
    expect(waiting()).toBe("Sends when claude is ready.");
    expect(elapsed()).toBe("0:07");
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();

    // A second request succeeds. Only the covering full row (not the optimistic status or an old poll) retires Retry.
    act(() => dashboard.setSessionStatus("s1", "Stopped"));
    expect(elapsed()).toBe("0:07");
    envelope = { ...envelope, sessions: [stopped], cursor: { epoch: "boot", revision: 3n } };
    await act(async () => dashboard.refresh());
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    expect(screen.getByText("claude is stopped")).toBeTruthy();
    expect((screen.getByRole("button", { name: "Start" }) as HTMLButtonElement).disabled).toBe(false);
    expect(waiting()).toBe("claude is stopped: Send starts it, then sends.");
    view.unmount();
  });

  it("retires a Retry for a later external Stop after an earlier successful Stop was superseded", async () => {
    const starting = {
      id: "s1",
      status: "Stopped",
      acp_worker_state: "resuming",
      lifecycle_generation: 1,
      created_at: "2026-01-01T00:00:00Z",
      profile: "default",
    } as SessionResponse;
    const stopped = { ...starting, acp_worker_state: "absent", lifecycle_generation: 2 } as SessionResponse;
    const running = {
      ...starting,
      status: "Running",
      acp_worker_state: "running",
      lifecycle_generation: 3,
    } as SessionResponse;
    let envelope: api.SessionsEnvelope = {
      sessions: [starting],
      workspace_ordering: [],
      cursor: { epoch: "boot", revision: 1n },
    };
    const list = vi.spyOn(api, "fetchSessions").mockImplementation(async () => envelope);
    retryFixture = {
      ...emptyAcpState(),
      sessionAssigned: true,
      nativeSnapshotSeq: 1,
      restartInFlight: true,
      retriedError: "startup failed",
    };
    onTestFinished(() => {
      cleanup();
      retryFixture = undefined;
      list.mockRestore();
    });
    let dashboard!: ReturnType<typeof useSessions>;
    function Owner({ show }: { show: boolean }) {
      dashboard = useSessions();
      const session = dashboard.sessions[0];
      return show && session ? (
        <StructuredView
          {...baseProps}
          startedBefore
          canRestartAgent
          acpWorkerState={session.acp_worker_state ?? "absent"}
          sessionStopped={dashboard.stoppedById[session.id]}
          sessionGeneration={session.lifecycle_generation}
          sessionCursor={dashboard.observedById[session.id]}
          sessionRuntimeEpoch={dashboard.runtimeEpoch}
          sessionStopAttempt={dashboard.stopAttemptsById[session.id]}
        />
      ) : null;
    }
    const view = render(<Owner show={false} />);
    await act(async () => {});
    let attempt!: StopRequest;
    act(() => {
      attempt = dashboard.beginStopAttempt("s1");
      dashboard.applyPushedStatus("s1", "Running", { epoch: "boot", revision: 4n });
    });
    act(() =>
      dashboard.completeStopAttempt("s1", attempt, { session: stopped, cursor: { epoch: "boot", revision: 2n } }),
    );
    expect(dashboard.stopAttemptsById.s1?.receipt?.generation).toBe(2);
    envelope = { ...envelope, sessions: [running], cursor: { epoch: "boot", revision: 5n } };
    await act(async () => dashboard.refresh());
    view.rerender(<Owner show />);
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    envelope = {
      ...envelope,
      sessions: [{ ...stopped, lifecycle_generation: 4 }],
      cursor: { epoch: "boot", revision: 6n },
    };
    await act(async () => dashboard.refresh());
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    expect(screen.getByText("claude is stopped")).toBeTruthy();
    expect(dashboard.stopAttemptsById.s1?.settled?.kind).toBe("superseded");
  });

  it.each([
    "receipt-before-running",
    "receipt-between-rows",
    "receipt-after-rows",
    "pin-before-final",
    "pin-after-final",
    "same-stop",
    "later-receipt",
    "later-generation",
    "uncertain",
    "newer-refusal",
    "unknown-then-newer",
    "refused-after-rows",
    "refused-after-pin",
    "refused-without-running",
    "refused-between-rows",
    "overlap-refused",
    "overlap-unknown",
    "overlap-third",
    "overlap-pin",
    "overlap-wrong-session",
    "overlap-epoch",
    "displaced-between",
    "displaced-after-pin",
    "displaced-same",
    "displaced-too-late",
    "displaced-other-epoch",
    "displaced-missing-generation",
  ] as const)(
    "uses an ordered retry transition only after the exact older Stop is accounted for: %s",
    async (order) => {
      const starting = {
        id: "s1",
        status: "Stopped",
        acp_worker_state: "resuming",
        lifecycle_generation: 1,
        created_at: "2026-01-01T00:00:00Z",
        profile: "default",
      } as SessionResponse;
      const running = {
        ...starting,
        status: "Running",
        acp_worker_state: "running",
        lifecycle_generation: 3,
      } as SessionResponse;
      const stopped = {
        ...starting,
        status: "Stopped",
        acp_worker_state: "absent",
        lifecycle_generation: order === "later-generation" ? 5 : 4,
      } as SessionResponse;
      const oldStop = {
        ...stopped,
        lifecycle_generation:
          order === "same-stop" || order === "later-generation" || order === "displaced-same" ? 4 : 2,
      };
      const stopCursor = {
        epoch: order === "displaced-other-epoch" ? "another" : "boot",
        revision:
          order === "same-stop" || order === "displaced-same"
            ? 6n
            : order === "later-receipt" || order === "displaced-too-late"
              ? 5n
              : 2n,
      };
      let envelope: api.SessionsEnvelope = {
        sessions: [starting],
        workspace_ordering: [],
        cursor: { epoch: "boot", revision: 1n },
      };
      const list = vi.spyOn(api, "fetchSessions").mockImplementation(async () => envelope);
      retryFixture = {
        ...emptyAcpState(),
        sessionAssigned: true,
        nativeSnapshotSeq: 1,
        restartInFlight: true,
        retriedError: "startup failed",
      };
      onTestFinished(() => {
        cleanup();
        retryFixture = undefined;
        list.mockRestore();
      });
      let dashboard!: ReturnType<typeof useSessions>;
      function Owner({ show }: { show: boolean }) {
        dashboard = useSessions();
        const session = dashboard.sessions[0];
        return show && session ? (
          <StructuredView
            {...baseProps}
            startedBefore
            canRestartAgent
            acpWorkerState={session.acp_worker_state ?? "absent"}
            sessionStopped={dashboard.stoppedById[session.id]}
            sessionGeneration={session.lifecycle_generation}
            sessionCursor={dashboard.observedById[session.id]}
            sessionRuntimeEpoch={dashboard.runtimeEpoch}
            sessionStopAttempt={dashboard.stopAttemptsById[session.id]}
          />
        ) : null;
      }
      const view = render(<Owner show={false} />);
      await act(async () => {});
      let attempt!: StopRequest;
      act(() => {
        attempt = dashboard.beginStopAttempt("s1");
      });
      view.rerender(<Owner show />);
      expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
      const acknowledge = () =>
        act(() =>
          dashboard.completeStopAttempt(
            "s1",
            attempt,
            order === "uncertain" ? null : { session: oldStop, cursor: stopCursor },
          ),
        );
      const accept = async (session: SessionResponse, revision: bigint) => {
        envelope = { ...envelope, sessions: [session], cursor: { epoch: "boot", revision } };
        await act(async () => dashboard.refresh());
      };
      if (order === "receipt-before-running") {
        acknowledge();
        expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
      }
      if (order !== "refused-without-running") await accept(running, 4n);
      expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
      if (order === "refused-between-rows") act(() => dashboard.refuseStopAttempt("s1", attempt));
      if (order === "receipt-between-rows") acknowledge();
      if (order === "pin-before-final") {
        act(() => dashboard.applySession({ ...oldStop, title: "Pinned" }));
        acknowledge();
        expect(dashboard.observedById.s1).toBeUndefined();
        expect(dashboard.sessions.find((s) => s.id === "s1")?.title).toBe("Pinned");
        expect(dashboard.stoppedById.s1).toBeUndefined();
        expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
      }
      if (order === "newer-refusal" || order.startsWith("overlap-") || order.startsWith("displaced-")) {
        act(() => {
          const newer = dashboard.beginStopAttempt("s1");
          dashboard.refuseStopAttempt("s1", newer);
          if (order === "overlap-third") dashboard.beginStopAttempt("s1");
        });
      }
      if (order === "displaced-between") acknowledge();
      if (order === "unknown-then-newer") {
        await accept({ ...stopped, acp_worker_state: "stopping" }, 5n);
        acknowledge();
        expect(dashboard.stopAttemptsById.s1?.receipt).toBeDefined();
        await accept({ ...stopped, acp_worker_state: "stopping" }, 5n);
        expect(dashboard.stopAttemptsById.s1?.settled?.kind).toBe("superseded");
        expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
        act(() => dashboard.beginStopAttempt("s1"));
      }
      await accept(stopped, 6n);
      if (order.startsWith("displaced-") || order === "newer-refusal") {
        const current = dashboard.stopAttemptsById.s1;
        expect(current?.settled?.kind).toBe("refused");
        if (order !== "displaced-between") {
          expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
          if (order === "displaced-after-pin") act(() => dashboard.applySession({ ...stopped, title: "Pinned" }));
          if (order === "displaced-missing-generation") {
            act(() =>
              dashboard.completeStopAttempt("s1", attempt, {
                session: { ...oldStop, lifecycle_generation: undefined },
                cursor: stopCursor,
              }),
            );
          } else acknowledge();
          if (order === "displaced-after-pin") {
            expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
            expect(dashboard.sessions[0]?.title).toBe("Pinned");
          }
        }
        expect(dashboard.stopAttemptsById.s1).toBe(current);
        await accept(stopped, 6n);
      } else if (order.startsWith("overlap-")) {
        const current = dashboard.stopAttemptsById.s1;
        expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
        if (order === "overlap-pin") act(() => dashboard.applySession({ ...stopped, title: "Pinned" }));
        if (order === "overlap-epoch") {
          envelope = { ...envelope, cursor: { epoch: "next", revision: 1n } };
          await act(async () => dashboard.refresh());
          expect(dashboard.stopAttemptsById.s1).toBeUndefined();
        }
        if (order === "overlap-unknown") act(() => dashboard.completeStopAttempt("s1", attempt, null));
        else act(() => dashboard.refuseStopAttempt(order === "overlap-wrong-session" ? "s2" : "s1", attempt));
        if (order === "overlap-epoch") {
          expect(dashboard.stopAttemptsById.s1).toBeUndefined();
          envelope = { ...envelope, cursor: { epoch: "next", revision: 2n } };
          await act(async () => dashboard.refresh());
        } else {
          expect(dashboard.stopAttemptsById.s1).toBe(current);
          if (order === "overlap-pin") expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
          await accept(stopped, 6n);
        }
      } else if (order.startsWith("refused-")) {
        if (order !== "refused-between-rows") {
          expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
          if (order === "refused-after-pin") act(() => dashboard.applySession({ ...stopped, title: "Pinned" }));
          act(() => dashboard.refuseStopAttempt("s1", attempt));
          if (order === "refused-after-pin") expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
        }
        expect(dashboard.stopAttemptsById.s1?.settled?.kind).toBe("refused");
        await accept(stopped, 6n);
      } else if (order === "pin-after-final") {
        act(() => dashboard.applySession({ ...oldStop, title: "Pinned" }));
        acknowledge();
        expect(dashboard.observedById.s1).toBeUndefined();
        expect(dashboard.sessions.find((s) => s.id === "s1")?.title).toBe("Pinned");
        expect(dashboard.stoppedById.s1).toBeUndefined();
        expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
        await accept(stopped, 6n);
      } else if (
        !["receipt-before-running", "receipt-between-rows", "pin-before-final", "unknown-then-newer"].includes(order)
      ) {
        expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
        acknowledge();
      }
      const attributable = [
        "receipt-before-running",
        "receipt-between-rows",
        "receipt-after-rows",
        "pin-before-final",
        "pin-after-final",
        "unknown-then-newer",
        "refused-after-rows",
        "refused-after-pin",
        "refused-between-rows",
        "overlap-refused",
        "overlap-third",
        "overlap-pin",
        "newer-refusal",
        "displaced-between",
        "displaced-after-pin",
      ].includes(order);
      if (attributable) {
        expect(screen.queryByTestId("startup-wait-line")).toBeNull();
        expect(screen.getByText("claude is stopped")).toBeTruthy();
        expect((screen.getByRole("button", { name: "Start" }) as HTMLButtonElement).disabled).toBe(false);
      } else {
        expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
        expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
      }
    },
  );

  it("retires a fast local Stop with no intervening non-Stopped poll, but not a previous attempt", () => {
    retryFixture = {
      ...emptyAcpState(),
      sessionAssigned: true,
      nativeSnapshotSeq: 1,
      promptWakeEligible: true,
      restartInFlight: true,
      retriedError: "startup failed",
    };
    onTestFinished(() => {
      retryFixture = undefined;
    });
    const props = { ...baseProps, startedBefore: true, canRestartAgent: true, sessionRuntimeEpoch: "A" };
    const previous = { id: 1, runtimeEpoch: "A", confirmed: false };
    const { rerender } = render(<StructuredView {...props} acpWorkerState="resuming" sessionStopAttempt={previous} />);
    // The old request was already in flight at Retry start. Even its success cannot retire this Retry.
    rerender(
      <StructuredView
        {...props}
        acpWorkerState="absent"
        sessionStopped
        sessionStopAttempt={{ ...previous, confirmed: true }}
      />,
    );
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    // A later click occurred in this Retry. Its versioned confirmation reaches the list before a running poll.
    const current = { id: 2, runtimeEpoch: "A", confirmed: true };
    rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped sessionStopAttempt={current} />);
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    expect(screen.getByText("claude is stopped")).toBeTruthy();
    expect((screen.getByRole("button", { name: "Start" }) as HTMLButtonElement).disabled).toBe(false);
    expect(document.getElementById("composer-reason-s1")?.textContent).toBe(
      "claude is stopped: Send starts it, then sends.",
    );
  });

  it.each(["cancel-first", "stop-first", "daemon", "attempt", "failure", "retry"] as const)(
    "matches a cancelled Retry to its local Stop: %s",
    (order) => {
      retryFixture = {
        ...emptyAcpState(),
        sessionAssigned: true,
        nativeSnapshotSeq: 1,
        restartInFlight: true,
        retriedError: "startup failed",
      };
      onTestFinished(() => {
        retryFixture = undefined;
      });
      const props = { ...baseProps, startedBefore: true, canRestartAgent: true, sessionRuntimeEpoch: "A" };
      const pending = { id: 3, runtimeEpoch: "A", confirmed: false };
      const { rerender } = render(<StructuredView {...props} acpWorkerState="resuming" sessionStopped={false} />);
      rerender(
        <StructuredView {...props} acpWorkerState="resuming" sessionStopped={false} sessionStopAttempt={pending} />,
      );
      const refusal: Action = {
        kind: "restart_failed",
        epoch: 0,
        message: "spawn_cancelled: spawn failed: concurrent shutdown",
        code: "spawn_cancelled",
      };
      if (order !== "stop-first") act(() => retryDispatch!(refusal));
      if (order === "failure") {
        act(() =>
          retryDispatch!({
            kind: "frame",
            frame: { session_id: "s1", seq: 2, event: { AgentStartupError: { message: "new failure" } } },
          }),
        );
      }
      if (order === "retry") {
        act(() => retryDispatch!({ kind: "restart_started", epoch: 1, retriedError: "another start" }));
      }
      const runtimeEpoch = order === "daemon" ? "B" : "A";
      const confirmed = { id: order === "attempt" ? 4 : 3, runtimeEpoch, confirmed: true };
      rerender(
        <StructuredView
          {...props}
          acpWorkerState="absent"
          sessionStopped
          sessionRuntimeEpoch={runtimeEpoch}
          sessionStopAttempt={confirmed}
        />,
      );
      if (order === "stop-first") act(() => retryDispatch!(refusal));
      if (order === "stop-first" || order === "cancel-first") {
        expect(screen.queryByTestId("startup-error-banner")).toBeNull();
        expect(screen.getByText("claude is stopped")).toBeTruthy();
        expect((screen.getByRole("button", { name: "Start" }) as HTMLButtonElement).disabled).toBe(false);
      } else {
        expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
        if (order !== "retry") expect(screen.getByTestId("startup-error-banner")).toBeTruthy();
        else {
          expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
          rerender(
            <StructuredView
              {...props}
              acpWorkerState="resuming"
              sessionStopped={false}
              sessionStopAttempt={confirmed}
            />,
          );
          rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped sessionStopAttempt={confirmed} />);
          expect(screen.getByText("claude is stopped")).toBeTruthy();
        }
      }
    },
  );

  it.each([
    "same",
    "generation",
    "revision",
    "attempt",
    "reset",
    "reset-replaced",
    "no-wake",
    "disconnect-first",
    "disconnect-first-revision",
    "late-pending",
    "late-pending-revision",
    "unknown-row",
    "unknown-row-generation",
    "pending-replaced",
    "pending-settled-replaced",
  ] as const)("reconciles an early cancellation only with its own settled constructor: %s", (change) => {
    retryFixture = {
      ...emptyAcpState(),
      sessionAssigned: true,
      nativeSnapshotSeq: 1,
      promptWakeEligible: !change.startsWith("late-pending"),
      establishmentRevision: change.startsWith("late-pending") ? null : Array<number>(32).fill(1),
      restartInFlight: true,
      retriedError: "startup failed",
    };
    onTestFinished(() => {
      retryFixture = undefined;
    });
    const props = {
      ...baseProps,
      startedBefore: true,
      canRestartAgent: true,
      sessionRuntimeEpoch: "A",
      sessionGeneration: 7,
    };
    const pending = { id: 3, runtimeEpoch: "A", confirmed: false };
    const { rerender } = render(<StructuredView {...props} acpWorkerState="resuming" sessionStopped={false} />);
    if (change.startsWith("disconnect-first")) {
      // Lose the Native receipt while its constructor is pending, before Stop or its HTTP cancellation.
      act(() => retryDispatch!({ kind: "native_authority_pending" }));
    }
    rerender(
      <StructuredView {...props} acpWorkerState="resuming" sessionStopped={false} sessionStopAttempt={pending} />,
    );
    act(() =>
      retryDispatch!({
        kind: "restart_failed",
        epoch: 0,
        message: "spawn_cancelled: concurrent shutdown",
        code: "spawn_cancelled",
      }),
    );
    // The typed restart_failed action arrived before the full Stopped row and confirmation.
    expect(screen.getByTestId("startup-error-banner")).toBeTruthy();
    if (change.startsWith("late-pending")) {
      const snapshot = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: true }, 2);
      snapshot.state.establishment_revision = Array<number>(32).fill(1);
      act(() => retryDispatch!(snapshot));
      act(() => retryDispatch!({ kind: "native_authority_pending" }));
    }
    if (change === "pending-settled-replaced") {
      const firstSettled = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: false }, 2);
      firstSettled.state.establishment_revision = null;
      act(() => retryDispatch!(firstSettled));
    }
    if (change === "pending-replaced" || change === "pending-settled-replaced") {
      // The new constructor appears before the Stop is confirmed. A disconnect hides both revisions.
      const replaced = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: true }, 3);
      replaced.state.establishment_revision = Array<number>(32).fill(2);
      act(() => retryDispatch!(replaced));
      act(() => retryDispatch!({ kind: "native_authority_pending" }));
    }
    const confirmed = { ...pending, confirmed: true };
    rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped sessionStopAttempt={confirmed} />);
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
    expect(screen.getByTestId("startup-error-banner")).toBeTruthy();
    if (change.startsWith("unknown-row")) {
      // A metadata/status update discarded the full-row observation, not the Stop receipt.
      rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopAttempt={confirmed} />);
      expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
      expect(screen.getByTestId("startup-error-banner")).toBeTruthy();
      rerender(
        <StructuredView
          {...props}
          acpWorkerState="absent"
          sessionStopped
          sessionGeneration={change === "unknown-row-generation" ? 8 : 7}
          sessionStopAttempt={confirmed}
        />,
      );
    } else if (change === "generation" || change === "attempt") {
      rerender(
        <StructuredView
          {...props}
          acpWorkerState="absent"
          sessionStopped
          sessionGeneration={change === "generation" ? 8 : 7}
          sessionStopAttempt={{ ...confirmed, id: change === "attempt" ? 4 : 3 }}
        />,
      );
    } else if (change === "reset" || change === "reset-replaced") {
      act(() =>
        retryDispatch!({
          kind: "frame",
          frame: {
            session_id: props.sessionId,
            seq: 2,
            event: { SessionContextReset: { reason: "session/load failed" } },
          },
        }),
      );
      expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
      if (change === "reset-replaced") {
        const newer = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: true }, 3);
        newer.state.establishment_revision = Array<number>(32).fill(2);
        act(() => retryDispatch!(newer));
      }
    } else if (change === "no-wake") {
      const partial = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: false }, 2);
      partial.state.establishment_revision = Array<number>(32).fill(1);
      act(() => retryDispatch!(partial));
      expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
    } else if (change === "revision" || change === "disconnect-first-revision" || change === "late-pending-revision") {
      const replaced = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: true }, 3);
      replaced.state.establishment_revision = Array<number>(32).fill(2);
      act(() => retryDispatch!(replaced));
    }
    act(() => retryDispatch!({ kind: "native_authority_pending" }));
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
    const settled = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: false }, 4);
    settled.state.establishment_revision = null;
    act(() => retryDispatch!(settled));
    if (
      change === "same" ||
      change === "reset" ||
      change === "no-wake" ||
      change === "disconnect-first" ||
      change === "late-pending" ||
      change === "unknown-row"
    ) {
      expect(screen.getByText("claude is stopped")).toBeTruthy();
      expect(screen.queryByTestId("startup-error-banner")).toBeNull();
    } else {
      expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
      expect(screen.getByTestId("startup-error-banner")).toBeTruthy();
    }
  });

  it("does not retire a previous daemon's Retry using replacement daemon rows or receipts", () => {
    retryFixture = {
      ...emptyAcpState(),
      sessionAssigned: true,
      nativeSnapshotSeq: 1,
      promptWakeEligible: true,
      restartInFlight: true,
      retriedError: "startup failed",
    };
    onTestFinished(() => {
      retryFixture = undefined;
    });
    const props = { ...baseProps, startedBefore: true, canRestartAgent: true };
    const { rerender } = render(
      <StructuredView {...props} acpWorkerState="running" sessionStopped={false} sessionRuntimeEpoch="A" />,
    );
    rerender(<StructuredView {...props} acpWorkerState="running" sessionStopped={false} sessionRuntimeEpoch="B" />);
    rerender(
      <StructuredView
        {...props}
        acpWorkerState="absent"
        sessionStopped
        sessionRuntimeEpoch="B"
        sessionStopAttempt={{ id: 1, runtimeEpoch: "B", confirmed: true }}
      />,
    );
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
  });

  it.each([
    "same",
    "generation",
    "constructor",
    "unknown-same",
    "unknown-generation",
    "unknown-constructor",
    "unknown-settle-first",
  ])("restores presentation from a late pending receipt and spends Stop evidence only for %s lifecycle", (change) => {
    retryFixture = {
      ...emptyAcpState(),
      sessionAssigned: true,
      nativeSnapshotSeq: 1,
      promptWakeEligible: true,
      restartInFlight: true,
      retriedError: "startup failed",
    };
    onTestFinished(() => {
      retryFixture = undefined;
    });
    const props = {
      ...baseProps,
      startedBefore: true,
      canRestartAgent: true,
      sessionRuntimeEpoch: "A",
      sessionGeneration: 7,
    };
    const { rerender } = render(<StructuredView {...props} acpWorkerState="running" sessionStopped={false} />);
    rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped />);
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    if (change.startsWith("unknown-")) {
      // Metadata update temporarily removes the last full-row observation.
      rerender(<StructuredView {...props} acpWorkerState="absent" />);
    }
    const snapshot = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: true }, 2);
    snapshot.state.establishment_revision = Array<number>(32).fill(1);
    act(() => retryDispatch!(snapshot));
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
    act(() => retryDispatch!({ kind: "restart_failed", epoch: 0, message: "old failure" }));
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    expect(screen.queryByText("old failure")).toBeNull();
    expect(document.getElementById("composer-reason-s1")?.textContent).toBe("Sends when claude is ready.");

    if (change === "generation" || change === "unknown-generation") {
      rerender(<StructuredView {...props} sessionGeneration={8} acpWorkerState="absent" sessionStopped />);
    } else if (change === "constructor" || change === "unknown-constructor") {
      const replacement = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: true }, 3);
      replacement.state.establishment_revision = Array<number>(32).fill(2);
      act(() => retryDispatch!(replacement));
      if (change === "unknown-constructor")
        rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped />);
    } else if (change === "unknown-same") {
      rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped />);
    }
    // Losing the channel is not a receipt retiring its constructor.
    act(() => retryDispatch!({ kind: "native_authority_pending" }));
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    const settled = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: false }, 4);
    settled.state.establishment_revision = null;
    act(() => retryDispatch!(settled));
    if (change === "unknown-settle-first") {
      expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
      expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
      rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped />);
    }
    if (change === "same" || change === "unknown-same" || change === "unknown-settle-first") {
      expect(screen.queryByTestId("startup-wait-line")).toBeNull();
      expect(screen.getByText("claude is stopped")).toBeTruthy();
      act(() => retryDispatch!({ kind: "restart_started", epoch: 1, retriedError: "stale ACK" }));
      expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    } else {
      expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
      expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
    }
  });

  it.each([false, true])(
    "remembers a live row through an older Stop refusal and an unknown observation: %s",
    (oldStopped) => {
      retryFixture = {
        ...emptyAcpState(),
        sessionAssigned: true,
        nativeSnapshotSeq: 1,
        restartInFlight: true,
        retriedError: "startup failed",
      };
      onTestFinished(() => {
        retryFixture = undefined;
      });
      const props = { ...baseProps, startedBefore: true, canRestartAgent: true, sessionRuntimeEpoch: "A" };
      const previous = { id: 1, runtimeEpoch: "A", confirmed: false };
      const { rerender } = render(
        <StructuredView {...props} acpWorkerState="resuming" sessionStopAttempt={previous} />,
      );
      rerender(
        <StructuredView {...props} acpWorkerState="running" sessionStopped={false} sessionStopAttempt={previous} />,
      );
      if (oldStopped)
        rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped sessionStopAttempt={previous} />);
      rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopAttempt={previous} />);
      expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
      const refused = { ...previous, settled: { kind: "refused" as const } };
      rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopAttempt={refused} />);
      expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
      rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped sessionStopAttempt={refused} />);
      if (oldStopped) expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
      else {
        expect(screen.queryByTestId("startup-wait-line")).toBeNull();
        expect(screen.getByText("claude is stopped")).toBeTruthy();
      }
    },
  );

  it("does not mistake an absent attempt marker for a definite older Stop refusal", () => {
    retryFixture = {
      ...emptyAcpState(),
      sessionAssigned: true,
      nativeSnapshotSeq: 1,
      restartInFlight: true,
      retriedError: "startup failed",
    };
    onTestFinished(() => {
      retryFixture = undefined;
    });
    const props = { ...baseProps, startedBefore: true, canRestartAgent: true, sessionRuntimeEpoch: "A" };
    const previous = { id: 1, runtimeEpoch: "A", confirmed: false };
    const { rerender } = render(<StructuredView {...props} acpWorkerState="resuming" sessionStopAttempt={previous} />);
    rerender(
      <StructuredView {...props} acpWorkerState="running" sessionStopped={false} sessionStopAttempt={previous} />,
    );
    rerender(<StructuredView {...props} acpWorkerState="absent" />);
    rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped />);
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
  });

  it.each([false, true])("releases a refused older Stop without borrowing its receipt: stopped row %s", (stopped) => {
    retryFixture = {
      ...emptyAcpState(),
      sessionAssigned: true,
      nativeSnapshotSeq: 1,
      restartInFlight: true,
      retriedError: "startup failed",
    };
    onTestFinished(() => {
      retryFixture = undefined;
    });
    const props = { ...baseProps, startedBefore: true, canRestartAgent: true, sessionRuntimeEpoch: "A" };
    const previous = { id: 1, runtimeEpoch: "A", confirmed: false };
    const { rerender } = render(
      <StructuredView {...props} acpWorkerState="resuming" sessionStopped={false} sessionStopAttempt={previous} />,
    );
    const refused = { ...previous, settled: { kind: "refused" as const } };
    rerender(
      <StructuredView {...props} acpWorkerState="resuming" sessionStopped={stopped} sessionStopAttempt={refused} />,
    );
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    // Observe the actual live row after failure, then a later durable Stop.
    rerender(
      <StructuredView {...props} acpWorkerState="running" sessionStopped={false} sessionStopAttempt={refused} />,
    );
    rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped sessionStopAttempt={refused} />);
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    expect(screen.getByText("claude is stopped")).toBeTruthy();
  });

  it.each([
    "same",
    "generation",
    "constructor",
    "cancelled",
    "late",
    "replacement-late",
    "disconnect-first",
    "disconnect-first-cancelled",
    "disconnect-first-replacement",
  ] as const)("holds the ordinary Stop through a lost Native receipt: %s", (change) => {
    retryFixture = {
      ...emptyAcpState(),
      sessionAssigned: true,
      nativeSnapshotSeq: 1,
      promptWakeEligible: true,
      establishmentRevision: Array<number>(32).fill(1),
      restartInFlight: true,
      retriedError: "startup failed",
    };
    onTestFinished(() => {
      retryFixture = undefined;
    });
    const props = {
      ...baseProps,
      startedBefore: true,
      canRestartAgent: true,
      sessionRuntimeEpoch: "A",
      sessionGeneration: 7,
    };
    const { rerender } = render(<StructuredView {...props} acpWorkerState="resuming" sessionStopped={false} />);
    const confirmed = { id: 1, runtimeEpoch: "A", confirmed: true };
    const late = change === "late" || change === "replacement-late";
    const disconnectFirst = change.startsWith("disconnect-first");
    if (disconnectFirst) act(() => retryDispatch!({ kind: "native_authority_pending" }));
    const initial = late ? { ...confirmed, confirmed: false } : confirmed;
    rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped sessionStopAttempt={initial} />);
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();

    // This is the action the actual WebSocket close dispatches, not a settling receipt.
    act(() => retryDispatch!({ kind: "native_authority_pending" }));
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();

    if (change === "cancelled" || change === "disconnect-first-cancelled") {
      act(() =>
        retryDispatch!({
          kind: "restart_failed",
          epoch: 0,
          message: "spawn_cancelled: concurrent shutdown",
          code: "spawn_cancelled",
        }),
      );
      expect(screen.getByTestId("startup-error-banner")).toBeTruthy();
    }
    if (change === "generation") {
      rerender(
        <StructuredView
          {...props}
          sessionGeneration={8}
          acpWorkerState="absent"
          sessionStopped
          sessionStopAttempt={confirmed}
        />,
      );
    } else if (change === "constructor" || change === "replacement-late" || change === "disconnect-first-replacement") {
      const replacement = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: true }, 2);
      replacement.state.establishment_revision = Array<number>(32).fill(2);
      act(() => retryDispatch!(replacement));
    } else {
      const pending = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: true }, 2);
      pending.state.establishment_revision = Array<number>(32).fill(1);
      act(() => retryDispatch!(pending));
    }
    if (late) {
      rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped sessionStopAttempt={confirmed} />);
    }
    if (change !== "cancelled" && change !== "disconnect-first-cancelled")
      expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    else expect(screen.getByTestId("startup-error-banner")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
    const settled = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: false }, 3);
    settled.state.establishment_revision = null;
    act(() => retryDispatch!(settled));
    if (
      change === "same" ||
      change === "late" ||
      change === "cancelled" ||
      change === "disconnect-first" ||
      change === "disconnect-first-cancelled"
    ) {
      expect(screen.queryByTestId("startup-wait-line")).toBeNull();
      expect(screen.getByText("claude is stopped")).toBeTruthy();
      expect(document.getElementById("composer-reason-s1")?.textContent).toBe(
        "claude is stopped: Send starts it, then sends.",
      );
    } else {
      expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
      expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
    }
  });

  it("does not hide the Retry clock or show a Stopped card while its current constructor still owns wake", () => {
    retryFixture = {
      ...emptyAcpState(),
      sessionAssigned: true,
      nativeSnapshotSeq: 1,
      promptWakeEligible: true,
      establishmentRevision: Array<number>(32).fill(1),
      restartInFlight: true,
      retriedError: "startup failed",
    };
    onTestFinished(() => {
      retryFixture = undefined;
    });
    const props = { ...baseProps, startedBefore: true, canRestartAgent: true };
    const { rerender } = render(<StructuredView {...props} acpWorkerState="running" sessionStopped={false} />);
    rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped />);
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
    expect(document.getElementById("composer-reason-s1")?.textContent).toBe("Sends when claude is ready.");
  });

  it("offers Start after a durable Stop during Retry, not the startup composer copy", () => {
    retryFixture = {
      ...emptyAcpState(),
      sessionAssigned: true,
      nativeSnapshotSeq: 1,
      promptWakeEligible: true,
      restartInFlight: true,
      retriedError: "startup failed",
    };
    onTestFinished(() => {
      retryFixture = undefined;
    });
    const props = { ...baseProps, startedBefore: true, canRestartAgent: true };
    const { rerender } = render(<StructuredView {...props} acpWorkerState="running" sessionStopped />);
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    expect(document.getElementById("composer-reason-s1")?.textContent).toBe("Sends when claude is ready.");
    rerender(<StructuredView {...props} acpWorkerState="running" sessionStopped={false} />);
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    rerender(<StructuredView {...props} acpWorkerState="absent" sessionStopped />);
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    expect(screen.getByText("claude is stopped")).toBeTruthy();
    expect((screen.getByRole("button", { name: "Start" }) as HTMLButtonElement).disabled).toBe(false);
    expect(document.getElementById("composer-reason-s1")?.textContent).toBe(
      "claude is stopped: Send starts it, then sends.",
    );
  });
});
