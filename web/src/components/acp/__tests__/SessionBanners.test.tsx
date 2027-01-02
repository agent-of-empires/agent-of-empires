// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { sessionState } from "../sessionState";
import { StoppedCard } from "../StateCard";
import { pickWorkerStoppedVariant } from "../workerStoppedBanner";
import { SessionBanners, StartupWaitLine, TrashedWorkerStoppedBanner } from "../SessionBanners";
import { applyEvent, applyReducedState, emptyAcpState, nativeInputAvailable } from "../../../lib/acpTypes";
import type {
  AcpEvent,
  AcpState,
  Approval,
  Elicitation,
  EstablishmentRevision,
  IntegrationLostReason,
  ReducedState,
} from "../../../lib/acpTypes";
import { setServerDown } from "../../../lib/connectionState";
import { clearAcpCache, useAcpSession } from "../../../hooks/useAcpSession";
import {
  currentControlSnapshot,
  flushAsync,
  installAcpFakes,
  json,
  lastSocket,
  profileWrapper,
} from "../../../hooks/__tests__/acpHarness";
import { ApprovalCard } from "../ApprovalCard";
import { AskUserQuestionCard } from "../AskUserQuestionCard";
import { reducer, type Action } from "../../../hooks/acpSession/reducer";
import { useRetryStop } from "../../../hooks/acpSession/useRetryStop";
import { useReducer } from "react";
import { isNewSessionStarting } from "../startupWait";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

function pendingApproval(nonce: string): Approval {
  return {
    nonce,
    destructive: false,
    requested_at: "2026-01-01T00:00:00Z",
    tool_call: {
      id: "pending-tool",
      name: "Bash",
      kind: "execute",
      args_preview: "{}",
      started_at: "2026-01-01T00:00:00Z",
    },
  };
}

describe("operation and interaction error banners", () => {
  it.each([
    undefined,
    null,
    {
      source: "local_prompt_result",
      operation: "prompt",
      runtime: "unknown",
      observed_at_ms: 100,
    },
  ] as const)("reveals the retained operation failure after an interaction retry succeeds (%j)", (evidence) => {
    const snapshot = currentControlSnapshot(
      { ...emptyAcpState(), pendingApprovals: [pendingApproval("pending-card")] },
      { ready: true },
    );
    let state = applyEvent(applyReducedState(emptyAcpState(), snapshot.state, snapshot.unchanged, snapshot.seq), {
      session_id: "s",
      seq: 1,
      event: { PromptRuntimeError: { message: "canonical operation failure", evidence } },
    });
    state = reducer(state, {
      kind: "error",
      message: "approval HTTP request failed",
      target: { kind: "approval", nonce: "pending-card" },
    });
    const props = {
      sessionId: "s",
      canRestart: false,
      acpWorkerState: "running" as const,
      startingAgent: null,
      trashedAt: null,
      archivedAt: null,
      snoozedUntil: null,
      startingAgent: null,
      recreateContainer: { block: "not_sandboxed" as const, title: "" },
      dismissError: vi.fn(),
    };
    const { rerender } = render(<SessionBanners {...props} state={state} />);
    expect(screen.getByText("approval HTTP request failed")).toBeTruthy();
    expect(screen.queryByText("canonical operation failure")).toBeNull();
    state = reducer(state, { kind: "approval_resolved_locally", nonce: "pending-card" });
    rerender(<SessionBanners {...props} state={state} />);
    expect(screen.getByText("canonical operation failure")).toBeTruthy();
    expect(screen.queryByText("approval HTTP request failed")).toBeNull();
    expect(state.lastErrorEvidence).toEqual(evidence ?? null);
  });
});

describe("interaction card retries through the session hook", () => {
  beforeEach(() => {
    localStorage.clear();
    clearAcpCache();
    setServerDown(false);
  });
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    clearAcpCache();
    localStorage.clear();
  });

  for (const kind of ["approval", "elicitation"] as const) {
    for (const failure of ["http", "network"] as const) {
      it.each(["success", "already-resolved"] as const)(
        `${kind} ${failure} failure enables retry and reveals the canonical error after %s`,
        async (confirmation) => {
          const sessionId = "interaction-retry";
          const nonce = "pending-card";
          const path = kind === "approval" ? "approvals" : "elicitations";
          let attempts = 0;
          const calls = installAcpFakes((call) => {
            if (call.method !== "POST" || !call.url.endsWith(`/acp/${path}/${nonce}`)) return undefined;
            attempts += 1;
            if (attempts === 1) {
              if (failure === "network") throw new TypeError("offline request");
              return new Response("INTERACTION_HTTP_FAILURE", { status: 503 });
            }
            return confirmation === "success" ? json({}) : new Response(`No pending ${kind} ${nonce}`, { status: 404 });
          });
          let latest!: AcpState;
          function InteractionSession() {
            const acp = useAcpSession(sessionId);
            latest = acp.state;
            return (
              <>
                <SessionBanners
                  sessionId={sessionId}
                  state={acp.state}
                  acpWorkerState="running"
                  canRestart={false}
                  startingAgent={null}
                  trashedAt={null}
                  archivedAt={null}
                  snoozedUntil={null}
                  dismissError={acp.dismissError}
                />
                {acp.state.pendingApprovals.map((approval) => (
                  <ApprovalCard
                    key={approval.nonce}
                    approval={approval}
                    canDecide={nativeInputAvailable(acp.state)}
                    onResolve={(decision, optionId) => acp.resolveApproval(approval.nonce, decision, optionId)}
                  />
                ))}
                {acp.state.pendingElicitations
                  .filter((e) => e.mode === "form")
                  .map((elicitation) => (
                    <AskUserQuestionCard
                      key={elicitation.nonce}
                      elicitation={elicitation}
                      canDecide={nativeInputAvailable(acp.state)}
                      onResolve={(resolution) => acp.resolveElicitation(elicitation.nonce, resolution)}
                    />
                  ))}
              </>
            );
          }
          render(<InteractionSession />, { wrapper: profileWrapper });
          await flushAsync();
          lastSocket().open();
          await flushAsync();
          const approval = pendingApproval(nonce);
          const elicitation: Elicitation = {
            mode: "form",
            nonce,
            message: "Answer the question",
            tool_call_id: null,
            requested_at: "2026-01-01T00:00:00Z",
            resolved: null,
            questions: [
              {
                field_key: "answer",
                title: null,
                description: null,
                required: true,
                kind: "free_text",
                options: [],
                default: "yes",
              },
            ],
          };
          const canonical = "canonical operation failure";
          const evidence = {
            source: "local_prompt_result",
            operation: "prompt",
            runtime: "unknown",
            observed_at_ms: 100,
          } as const;
          const requested: ReducedState = {
            connection_ready: true,
            agent: "claude",
            model: null,
            mode: "Default",
            current_plan: null,
            in_flight_tool: null,
            pending_approvals: kind === "approval" ? [approval] : [],
            pending_elicitations: kind === "elicitation" ? [elicitation] : [],
            thinking: null,
            rate_limit: null,
            available_commands: [],
            available_modes: [],
            current_mode_id: null,
            turn_active: true,
            cancelling: false,
            compacting: false,
            operation_error: null,
          };
          const buttonName = kind === "approval" ? "Allow" : "Submit";
          lastSocket().message({ session_id: sessionId, seq: 1, event: { UserPromptSent: { text: "request A" } } });
          lastSocket().message({
            session_id: sessionId,
            seq: 2,
            event:
              kind === "approval" ? { ApprovalRequested: { approval } } : { ElicitationRequested: { elicitation } },
          });
          // Pending cards are daemon-folded control state, not a client fold
          // of the raw request event. Establish the actual card before failure.
          lastSocket().message({ kind: "reduced_state", seq: 2, state: requested });
          await flushAsync();
          expect((screen.getByRole("button", { name: buttonName }) as HTMLButtonElement).disabled).toBe(false);
          expect(latest.pendingApprovals.map((card) => card.nonce)).toEqual(kind === "approval" ? [nonce] : []);
          expect(latest.pendingElicitations.map((card) => card.nonce)).toEqual(kind === "elicitation" ? [nonce] : []);
          expect(attempts).toBe(0);
          lastSocket().message({
            session_id: sessionId,
            seq: 3,
            event: { PromptRuntimeError: { message: canonical, evidence } },
          });
          lastSocket().message({ session_id: sessionId, seq: 4, event: { Stopped: { reason: "prompt_failed" } } });
          lastSocket().message({
            kind: "reduced_state",
            seq: 4,
            state: { ...requested, turn_active: false, operation_error: evidence },
          });
          await flushAsync();
          expect(screen.getByText(canonical)).toBeTruthy();
          if (kind === "elicitation") {
            fireEvent.change(screen.getByPlaceholderText("Type your answer"), { target: { value: "retained answer" } });
          }
          fireEvent.click(screen.getByRole("button", { name: buttonName }));
          const noun = kind === "approval" ? "approval" : "question";
          const message =
            failure === "http"
              ? `Could not resolve ${noun} (503). INTERACTION_HTTP_FAILURE`
              : `Network error resolving ${noun}: offline request`;
          expect(await screen.findByText(message)).toBeTruthy();
          await waitFor(() =>
            expect((screen.getByRole("button", { name: buttonName }) as HTMLButtonElement).disabled).toBe(false),
          );
          if (kind === "approval") {
            for (const name of ["Always", "Deny"]) {
              expect((screen.getByRole("button", { name }) as HTMLButtonElement).disabled).toBe(false);
            }
          }
          if (failure === "http") expect(screen.queryByText(/Network error resolving/)).toBeNull();
          expect(screen.queryByText(canonical)).toBeNull();
          expect(latest.lastError).toBe(canonical);
          expect(latest.lastErrorEvidence).toEqual(evidence);
          expect(latest.interactionError?.target).toEqual({ kind, nonce });
          fireEvent.click(screen.getByRole("button", { name: buttonName }));
          await waitFor(() => expect(screen.queryByRole("button", { name: buttonName })).toBeNull());
          expect(screen.getByText(canonical)).toBeTruthy();
          expect(screen.queryByText(message)).toBeNull();
          expect(latest.lastError).toBe(canonical);
          expect(latest.lastErrorEvidence).toEqual(evidence);
          expect(latest.interactionError).toBeNull();
          expect(latest.pendingApprovals).toHaveLength(0);
          expect(latest.pendingElicitations).toHaveLength(0);
          const resolutions = calls.filter(
            (call) => call.method === "POST" && call.url.endsWith(`/acp/${path}/${nonce}`),
          );
          expect(resolutions).toHaveLength(2);
          expect(resolutions[1]!.body).toBe(resolutions[0]!.body);
          expect(JSON.parse(resolutions[1]!.body!)).toEqual(
            kind === "approval" ? { decision: "Allow" } : { action: "accept", answers: { answer: "retained answer" } },
          );
        },
      );
    }
  }
});

describe("TrashedWorkerStoppedBanner", () => {
  it("disables Restore while pending so a double-click cannot fire twice", () => {
    const onRestore = vi.fn(() => new Promise<boolean>(() => {}));
    render(<TrashedWorkerStoppedBanner sessionId="sess-9" onRestore={onRestore} />);
    fireEvent.click(screen.getByRole("button", { name: "Restore" }));
    const pending = screen.getByRole("button", { name: "Restoring…" }) as HTMLButtonElement;
    expect(pending.disabled).toBe(true);
    fireEvent.click(pending);
    expect(onRestore).toHaveBeenCalledTimes(1);
  });

  it.each([
    ["resolves false", () => Promise.resolve(false)],
    ["rejects", () => Promise.reject(new Error("boom"))],
  ])("resets the pending state when restore %s", async (_label, impl) => {
    render(<TrashedWorkerStoppedBanner sessionId="sess-9" onRestore={vi.fn(impl)} />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Restore" }));
    });
    await waitFor(() =>
      expect((screen.getByRole("button", { name: "Restore" }) as HTMLButtonElement).disabled).toBe(false),
    );
  });
});

describe("SessionBanners login-required startup error", () => {
  it("logs in the tool of the session it belongs to", async () => {
    const fetchSpy = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      json: async () => ({ login_id: "login-1", url: "https://login.example.test/authorize?code=true" }),
    });
    vi.stubGlobal("fetch", fetchSpy);
    render(
      <SessionBanners
        sessionId="s-1"
        tool="claude-personal"
        state={{
          ...emptyAcpState(),
          startupError: "sandbox login required for claude-personal: run `aoe sandbox login --tool claude-personal`",
          startupCause: { kind: "sandbox_login_required" },
        }}
        acpWorkerState="absent"
        trashedAt={null}
        archivedAt={null}
        snoozedUntil={null}
        startingAgent={null}
        dismissError={() => {}}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Log in" }));
    await waitFor(() =>
      expect(fetchSpy).toHaveBeenCalledWith(
        "/api/sandbox/login",
        expect.objectContaining({
          body: expect.stringMatching(/^\{"force":false,"tool":"claude-personal","lease":"[0-9a-f]{32}"\}$/),
        }),
      ),
    );
  });
});

describe("SessionBanners login-required startup error command and profile", () => {
  it.each([false, true])("hands session-specific details to login with recovery=%s", async (hasRecovery) => {
    const fetchSpy = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      json: async () => ({ login_id: "login-1", url: "https://login.example.test/authorize?code=true" }),
    });
    vi.stubGlobal("fetch", fetchSpy);
    render(
      <SessionBanners
        sessionId="s-1"
        tool="personal"
        canRestart
        state={{
          ...emptyAcpState(),
          startupError: "sandbox login required for personal: run `aoe sandbox login --tool personal --command claude`",
          startupCause: { kind: "sandbox_login_required", command: "claude", profile: "work" },
          recovery: hasRecovery
            ? {
                reason: "operation_failed",
                diagnostic: "Sandbox login required.",
                evidence: null,
                runtime: "acp_transport_closed",
                work_in_progress: false,
                uncertainty: null,
                guidance: "Log in before restarting.",
                actions: { attach: false, retry_operation: false, restart_same: true, stop: false, fresh: false },
                expected: "login-selection",
                observe_expected: null,
              }
            : null,
        }}
        acpWorkerState="absent"
        trashedAt={null}
        archivedAt={null}
        snoozedUntil={null}
        startingAgent={null}
        dismissError={() => {}}
      />,
    );
    if (hasRecovery) {
      expect(screen.getByTestId("session-recovery")).toBeTruthy();
      expect(screen.queryByTestId("startup-error-banner-retry")).toBeNull();
    }
    fireEvent.click(screen.getByRole("button", { name: "Log in" }));
    await waitFor(() =>
      expect(fetchSpy).toHaveBeenCalledWith(
        "/api/sandbox/login",
        expect.objectContaining({
          body: expect.stringMatching(
            /^\{"force":false,"tool":"personal","command":"claude","profile":"work","lease":"[0-9a-f]{32}"\}$/,
          ),
        }),
      ),
    );
  });
});

describe("StartupWaitLine", () => {
  const reducedMotion = (reduce: boolean) =>
    vi.stubGlobal(
      "matchMedia",
      vi.fn((query: string) => ({ matches: reduce && query.includes("reduce"), media: query })),
    );
  afterEach(() => vi.unstubAllGlobals());
  const startupRevision = (version = 1): EstablishmentRevision => Array<number>(32).fill(version);

  const recoveringLine = (revision: EstablishmentRevision | null, sessionId = "s1") => (
    <StartupWaitLine
      sessionId={sessionId}
      agent="Claude Code"
      sentPending
      queuedPending={false}
      canRestart
      restartEpoch={0}
      establishmentRevision={revision}
    />
  );

  it.each([
    { name: "Retry", kind: "prepared" },
    { name: "Retry", kind: "same" },
    { name: "Start fresh", kind: "fresh" },
  ])("$name ($kind) shows a changed-session refusal without reporting success", async ({ name, kind }) => {
    reducedMotion(true);
    const message = "The session changed before the agent restart finished. Check the session before trying again.";
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue({
        ok: false,
        status: 409,
        text: async () => JSON.stringify({ error: "restart_recovery_refused", message }),
      }),
    );
    const onRestarted = vi.fn();
    render(
      <StartupWaitLine
        sessionId="s1"
        agent="Claude Code"
        queuedPending={false}
        canRestart
        unresolved
        preparedRetry={kind === "prepared"}
        retrySame={kind === "same"}
        restartEpoch={0}
        establishmentRevision={startupRevision()}
        onRestarted={onRestarted}
      />,
    );

    await act(async () => fireEvent.click(screen.getByRole("button", { name, exact: true })));
    if (kind === "fresh") {
      await act(async () => fireEvent.click(screen.getByTestId("startup-fresh-confirm")));
    }

    expect(screen.getByTestId("startup-wait-restart-error").textContent).toBe(message);
    expect(onRestarted).not.toHaveBeenCalled();
  });

  it("refuses Start fresh without a current recovery comparison", () => {
    vi.useFakeTimers();
    reducedMotion(true);
    const post = vi.fn();
    vi.stubGlobal("fetch", post);
    render(recoveringLine(null));
    act(() => vi.advanceTimersByTime(30_000));
    const fresh = screen.getByRole("button", { name: "Start fresh Claude Code" });
    expect((fresh as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(fresh);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(post).not.toHaveBeenCalled();
  });

  it("requires renewed human consent when the recovery attempt changes before confirmation", async () => {
    vi.useFakeTimers();
    reducedMotion(true);
    const post = vi.fn().mockResolvedValue({ ok: true, status: 200, text: async () => "" });
    vi.stubGlobal("fetch", post);
    const before = startupRevision(1);
    const after = startupRevision(2);
    const { rerender } = render(recoveringLine(before));
    act(() => vi.advanceTimersByTime(30_000));
    fireEvent.click(screen.getByRole("button", { name: "Start fresh Claude Code" }));
    expect(post).not.toHaveBeenCalled();
    rerender(recoveringLine(after));
    await act(async () => fireEvent.click(screen.getByTestId("startup-fresh-confirm")));
    expect(post).not.toHaveBeenCalled();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.getByTestId("startup-wait-restart-error").textContent).toContain(
      "The conversation changed. Review Start fresh again.",
    );
    fireEvent.click(screen.getByRole("button", { name: "Start fresh Claude Code" }));
    await act(async () => fireEvent.click(screen.getByTestId("startup-fresh-confirm")));
    expect(post).toHaveBeenCalledTimes(1);
    expect(post.mock.calls[0]![0]).toBe("/api/sessions/s1/acp/restart");
    expect(JSON.parse(post.mock.calls[0]![1].body)).toEqual({
      recovery: { revision: after, action: "fresh" },
    });
  });

  it("invalidates a pending Start fresh confirmation when the selected session changes", async () => {
    vi.useFakeTimers();
    reducedMotion(true);
    const post = vi.fn().mockResolvedValue({ ok: true, status: 200, text: async () => "" });
    vi.stubGlobal("fetch", post);
    const { rerender } = render(recoveringLine(startupRevision(1)));
    act(() => vi.advanceTimersByTime(30_000));
    fireEvent.click(screen.getByRole("button", { name: "Start fresh Claude Code" }));
    expect(screen.getByRole("dialog")).toBeTruthy();
    const next = startupRevision(2);
    rerender(recoveringLine(next, "s2"));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.queryByRole("button", { name: "Start fresh Claude Code" })).toBeNull();
    expect(post).not.toHaveBeenCalled();
    act(() => vi.advanceTimersByTime(30_000));
    fireEvent.click(screen.getByRole("button", { name: "Start fresh Claude Code" }));
    await act(async () => fireEvent.click(screen.getByTestId("startup-fresh-confirm")));
    expect(post).toHaveBeenCalledTimes(1);
    expect(post.mock.calls[0]![0]).toBe("/api/sessions/s2/acp/restart");
    expect(JSON.parse(post.mock.calls[0]![1].body)).toEqual({
      recovery: { revision: next, action: "fresh" },
    });
  });

  it.each([
    ["a successful restart starts the count again", 200, "0:01", null],
    [
      "a failed restart keeps Restart and says why",
      409,
      "0:31",
      "The previous agent has not finished stopping. Try again shortly.",
    ],
  ])("offers Restart once the handshake bound has passed: %s", async (_label, status, elapsedAfter, failure) => {
    vi.useFakeTimers();
    reducedMotion(true);
    const spawn = vi.fn().mockResolvedValue({
      ok: status === 200,
      status,
      text: () => Promise.resolve(status === 200 ? "" : "worker_not_stopped"),
    });
    vi.stubGlobal("fetch", spawn);
    const onRestarted = vi.fn();
    render(
      <StartupWaitLine
        sessionId="s1"
        agent="Claude Code"
        queuedPending={false}
        canRestart
        restartEpoch={3}
        establishmentRevision={startupRevision()}
        onRestarted={onRestarted}
      />,
    );
    const restart = () => screen.queryByRole("button", { name: "Start fresh Claude Code" });
    act(() => vi.advanceTimersByTime(29_000));
    expect(restart()).toBeNull();
    act(() => vi.advanceTimersByTime(1_000));
    fireEvent.click(restart()!);
    expect(spawn).not.toHaveBeenCalled();
    await act(async () => {
      fireEvent.click(screen.getByTestId("startup-fresh-confirm"));
    });
    expect(spawn).toHaveBeenCalledTimes(1);
    expect(spawn.mock.calls[0]![0]).toBe("/api/sessions/s1/acp/restart");
    expect(JSON.parse(spawn.mock.calls[0]![1].body)).toEqual({
      recovery: { revision: startupRevision(), action: "fresh" },
    });
    act(() => vi.advanceTimersByTime(1_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe(elapsedAfter);
    expect(restart() === null).toBe(failure === null);
    expect(screen.queryByTestId("startup-wait-restart-error")?.textContent ?? null).toBe(failure);
    expect(onRestarted.mock.calls).toEqual(failure === null ? [[3]] : []);
  });

  it("acknowledges a restart with the epoch it was requested in", async () => {
    vi.useFakeTimers();
    reducedMotion(true);
    let respond!: (res: unknown) => void;
    vi.stubGlobal(
      "fetch",
      vi.fn(() => new Promise((resolve) => (respond = resolve))),
    );
    const onRestarted = vi.fn();
    const line = (restartEpoch: number) => (
      <StartupWaitLine
        sessionId="s1"
        agent="Claude Code"
        sentPending={false}
        queuedPending={false}
        canRestart
        restartEpoch={restartEpoch}
        establishmentRevision={startupRevision()}
        onRestarted={onRestarted}
      />
    );
    const { rerender } = render(line(0));
    act(() => vi.advanceTimersByTime(30_000));
    fireEvent.click(screen.getByRole("button", { name: "Start fresh Claude Code" }));
    fireEvent.click(screen.getByTestId("startup-fresh-confirm"));
    // The replacement is assigned before the restart request answers.
    rerender(line(1));
    await act(async () => respond({ ok: true, status: 200, text: () => Promise.resolve("") }));
    expect(onRestarted.mock.calls).toEqual([[0]]);
  });

  const frame = (seq: number, event: AcpEvent): Action => ({
    kind: "frame",
    frame: { session_id: "s1", seq, event },
  });
  /** What StructuredView gives SessionBanners and the Stopped card, with a sent prompt waiting on the start and the
   *  restart held. */
  function renderOwner(initiallyStopped = false) {
    vi.useFakeTimers();
    reducedMotion(true);
    let respond!: (res: unknown) => void;
    // Only the restart answers; the startup error banner's own fetches stay pending.
    vi.stubGlobal(
      "fetch",
      vi.fn(
        (url: string) =>
          new Promise((resolve) => {
            if (url.endsWith("/acp/restart")) respond = resolve;
          }),
      ),
    );
    let dispatch!: (action: Action) => void;
    const sent = reducer(emptyAcpState(), frame(1, { UserPromptSent: { text: "hi" } }));
    const snapshot = currentControlSnapshot(sent, { ready: false, wakeEligible: true }, 1);
    snapshot.state.establishment_revision = startupRevision();
    const initialState = reducer(sent, snapshot);
    function Owner({
      worker,
      sessionStopped,
      agent,
    }: {
      worker: "absent" | "stopping" | "running" | "resuming";
      sessionStopped: boolean;
      agent: string;
    }) {
      const [state, send] = useReducer(reducer, initialState);
      dispatch = send;
      const connection = {
        status: "open",
        hasEverOpened: true,
        reconnecting: false,
        retryCount: 0,
        maxRetries: 7,
      } as const;
      const startingAgent = isNewSessionStarting(state, connection, worker, false) ? agent : null;
      const { card } = sessionState({
        agent,
        incompatible: null,
        containerGone: null,
        readOnly: false,
        conversationUnresolved: false,
        serverDown: false,
        offline: false,
        waitingFor: startingAgent,
        workerStarting: state.workerRestarting,
        workerDown: state.workerStopped,
        stopped:
          pickWorkerStoppedVariant({
            workerStopped: state.workerStopped,
            startupError: state.startupError,
            trashedAt: null,
            archivedAt: null,
            snoozedUntil: null,
          }) === "generic",
      });
      return (
        <>
          <SessionBanners
            sessionId="s1"
            state={state}
            startingAgent={startingAgent}
            canRestart
            onRestarted={(epoch) => send({ kind: "restart_started", epoch })}
            onRestartFailed={(epoch, message, code) => send({ kind: "restart_failed", epoch, message, code })}
            acpWorkerState={worker}
            sessionStopped={sessionStopped}
            trashedAt={null}
            archivedAt={null}
            snoozedUntil={null}
            dismissError={vi.fn()}
          />
          {card === "stopped" && (
            <StoppedCard
              start={{ state: "idle", respawn: async () => true }}
              agent={agent}
              restartFailure={state.restartFailure}
              canRestart
              canSend
            />
          )}
        </>
      );
    }
    const { rerender } = render(<Owner worker="resuming" sessionStopped={initiallyStopped} agent="Claude Code" />);
    return {
      poll: (worker: "absent" | "stopping" | "running" | "resuming", sessionStopped = false, agent = "Claude Code") =>
        rerender(<Owner worker={worker} sessionStopped={sessionStopped} agent={agent} />),
      dispatch: (action: Action) => act(() => dispatch(action)),
      respond: (status: number, body: string) =>
        act(async () =>
          respond({
            ok: status < 400,
            status,
            text: () => Promise.resolve(body),
          }),
        ),
    };
  }
  const restartFailure = () => screen.queryByTestId("worker-stopped-restart-failure")?.textContent ?? null;
  const startFresh = () => {
    fireEvent.click(screen.getByRole("button", { name: "Start fresh Claude Code" }));
    fireEvent.click(screen.getByTestId("startup-fresh-confirm"));
  };

  it("shows a replacement capacity refusal on the stopped card", async () => {
    const owner = renderOwner();
    act(() => vi.advanceTimersByTime(30_000));
    startFresh();
    owner.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
    const message = "Too many agents are running. Stop another session, then try again.";
    await owner.respond(503, JSON.stringify({ error: "worker_capacity_full", message }));
    expect(restartFailure()).toContain(`Restart failed: ${message}`);
  });

  it("keeps the restarted startup clock through stale stopping and absent list rows", async () => {
    const owner = renderOwner(true);
    act(() => vi.advanceTimersByTime(15_000));
    owner.poll("absent", true);
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    expect(screen.queryByTestId("conversation-recovery-line")).toBeNull();
    act(() => vi.advanceTimersByTime(15_000));
    owner.poll("running");
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    startFresh();
    owner.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
    await owner.respond(200, "");
    owner.poll("running");
    act(() => vi.advanceTimersByTime(20_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:20");
    owner.poll("stopping");
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    act(() => vi.advanceTimersByTime(5_000));
    owner.poll("absent");
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    act(() => vi.advanceTimersByTime(5_000));
    owner.poll("running");
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    expect(screen.getByRole("button", { name: "Start fresh Claude Code" })).not.toBeNull();
    owner.dispatch(frame(3, { Stopped: { reason: "user_stopped" } }));
    owner.poll("absent", true);
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    act(() => vi.advanceTimersByTime(20_000));
    owner.poll("resuming");
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:00");
    owner.dispatch(frame(4, { AcpSessionAssigned: { acp_session_id: "acp-2" } }));
    expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
    owner.dispatch(currentControlSnapshot(emptyAcpState(), { ready: true }, 4));
    owner.poll("running");
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
  });

  it.each([false, true])("keeps the startup clock after force end turn (replacement: %s)", async (replacement) => {
    const owner = renderOwner();
    if (replacement) {
      act(() => vi.advanceTimersByTime(30_000));
      startFresh();
      owner.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
      await owner.respond(200, "");
      owner.poll("running");
    }
    act(() => vi.advanceTimersByTime(30_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    owner.dispatch(frame(replacement ? 3 : 2, { Stopped: { reason: "user_forced" } }));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    expect(screen.getByRole("button", { name: "Start fresh Claude Code" })).not.toBeNull();
  });

  it("starts a fresh clock when the Agent switches during a replacement start", async () => {
    const owner = renderOwner();
    act(() => vi.advanceTimersByTime(30_000));
    startFresh();
    owner.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
    await owner.respond(200, "");
    owner.poll("running");
    act(() => vi.advanceTimersByTime(40_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:40");
    owner.dispatch(frame(3, { Stopped: { reason: "user_stopped" } }));
    owner.dispatch(frame(4, { AgentSwitched: { from: "claude", to: "codex", reason: "manual" } }));
    owner.poll("running", false, "Codex");
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:00");
    expect(screen.queryByRole("button", { name: "Start fresh Codex" })).toBeNull();
    act(() => vi.advanceTimersByTime(30_000));
    expect(screen.getByRole("button", { name: "Start fresh Codex" })).not.toBeNull();
  });

  it("tells the startup error banner to send again when the replacement fails before the restart answers", async () => {
    const owner = renderOwner();
    act(() => vi.advanceTimersByTime(30_000));
    startFresh();
    owner.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
    owner.dispatch(
      frame(3, {
        AgentStartupError: {
          message: 'Failed to start structured view agent "claude": boom',
        },
      }),
    );
    await owner.respond(500, "restart spawn failed: boom");
    expect(screen.getByTestId("startup-error-banner-sent-stopped").textContent).toContain(
      "Send it again once claude is ready.",
    );
    expect(restartFailure()).toBeNull();
  });

  it("does not attribute a late refusal to the agent chosen after the request", async () => {
    const owner = renderOwner();
    act(() => vi.advanceTimersByTime(30_000));
    startFresh();
    owner.dispatch(frame(2, { AgentSwitched: { from: "claude", to: "codex", reason: "manual" } }));
    owner.poll("running", false, "Codex");
    owner.dispatch(frame(3, { AgentStartupError: { message: 'Failed to start structured view agent "codex": boom' } }));
    await owner.respond(500, "restart spawn failed: old agent");
    expect(screen.getByTestId("startup-error-banner")).toBeTruthy();
    expect(screen.queryByTestId("startup-error-banner-sent-stopped")).toBeNull();
  });

  it("leaves a refusal before the stop on the line, not on a later stop's banner", async () => {
    const owner = renderOwner();
    act(() => vi.advanceTimersByTime(30_000));
    startFresh();
    await owner.respond(409, "worker_not_stopped: the previous worker has not finished stopping");
    expect(screen.getByTestId("startup-wait-restart-error").textContent).toBe(
      "The previous agent has not finished stopping. Try again shortly.",
    );
    // The user then stops the start themselves.
    owner.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
    expect(screen.getByRole("button", { name: "Start" })).toBeTruthy();
    expect(restartFailure()).toBeNull();
  });

  it.each([
    [
      "keeps a sent message that has not reached the agent",
      true,
      false,
      "Unsent messages stay queued. Messages already delivered are not sent again.",
    ],
    ["keeps queued messages", false, true, "Unsent messages stay queued."],
    [
      "distinguishes delivery when both kinds of message are pending",
      true,
      true,
      "Unsent messages stay queued. Messages already delivered are not sent again.",
    ],
    ["does not mention messages when none are pending", false, false, ""],
  ])("Start fresh %s", (_label, sentPending, queuedPending, description) => {
    vi.useFakeTimers();
    reducedMotion(true);
    render(
      <StartupWaitLine
        sessionId="s1"
        agent="Claude Code"
        sentPending={sentPending}
        queuedPending={queuedPending}
        canRestart
        restartEpoch={0}
        establishmentRevision={startupRevision()}
      />,
    );
    act(() => vi.advanceTimersByTime(30_000));
    const fresh = screen.getByRole("button", { name: "Start fresh Claude Code" });
    expect(screen.queryByRole("button", { name: "Retry", exact: true })).toBeNull();
    const describedBy = fresh.getAttribute("aria-describedby");
    expect(describedBy ? document.getElementById(describedBy)?.textContent : "").toBe(description);
    expect(screen.queryByTestId("startup-wait-restart-cost")?.textContent ?? "").toBe(description);
    fireEvent.click(fresh);
    expect(screen.getByRole("dialog").querySelector("p")?.textContent?.trim()).toBe(
      [
        "Start a fresh Claude Code conversation? This stops the current start. Any saved messages stay visible, but the new conversation starts without the old context.",
        description,
      ]
        .filter(Boolean)
        .join(" "),
    );
  });
});

describe("SessionBanners Retry", () => {
  const frame = (seq: number, event: AcpEvent): Action => ({ kind: "frame", frame: { session_id: "s1", seq, event } });
  const FIRST =
    'Failed to start structured view agent "claude": acp client error: agent spawn failed: runner closed before Hello';
  const banner = () => screen.queryByTestId("startup-error-banner");
  const line = () => screen.queryByTestId("startup-wait-line");

  /** A Session that ran before and failed to start, owned as StructuredView owns it. */
  function renderFailed(previouslyAssigned = false) {
    vi.useFakeTimers();
    let respond!: (res: unknown) => void;
    vi.stubGlobal(
      "fetch",
      vi.fn(
        (url: string) =>
          new Promise((resolve) => {
            if (url.endsWith("/acp/restart") || url.endsWith("/acp/spawn")) respond = resolve;
          }),
      ),
    );
    let dispatch!: (action: Action) => void;
    function Owner({
      sessionStopped,
      worker,
      stop,
    }: {
      sessionStopped: boolean;
      worker: "running" | "absent";
      stop?: boolean;
    }) {
      const history = previouslyAssigned
        ? reducer(emptyAcpState(), currentControlSnapshot(emptyAcpState(), { ready: true }, 1))
        : emptyAcpState();
      // The old receipt was real, but cannot authorize writes to this replacement.
      const disconnected = previouslyAssigned ? reducer(history, { kind: "native_authority_pending" }) : history;
      const [state, send] = useReducer(
        reducer,
        reducer(disconnected, frame(previouslyAssigned ? 2 : 1, { AgentStartupError: { message: FIRST } })),
      );
      useRetryStop(
        "s1",
        sessionStopped,
        state,
        send,
        "daemon",
        stop === undefined ? undefined : { id: 1, runtimeEpoch: "daemon", confirmed: stop },
      );
      dispatch = send;
      const connection = {
        status: "open",
        hasEverOpened: true,
        reconnecting: false,
        retryCount: 0,
        maxRetries: 7,
      } as const;
      return (
        <SessionBanners
          sessionId="s1"
          state={state}
          startingAgent={isNewSessionStarting(state, connection, worker, true) ? "Claude Code" : null}
          canRestart
          onRestarted={(epoch, retriedError) => send({ kind: "restart_started", epoch, retriedError })}
          onRestartFailed={(epoch, message, code) => send({ kind: "restart_failed", epoch, message, code })}
          acpWorkerState={worker}
          sessionStopped={sessionStopped}
          trashedAt={null}
          archivedAt={null}
          snoozedUntil={null}
          dismissError={vi.fn()}
        />
      );
    }
    const { rerender } = render(<Owner sessionStopped={false} worker="running" />);
    return {
      poll: (
        sessionStopped: boolean,
        worker: "running" | "absent" = sessionStopped ? "absent" : "running",
        stop?: boolean,
      ) => rerender(<Owner sessionStopped={sessionStopped} worker={worker} stop={stop} />),
      dispatch: (action: Action) => act(() => dispatch(action)),
      respond: (status: number, body: string, headerCodes: readonly string[] = []) => {
        const headers = new Headers();
        for (const code of headerCodes) headers.append("AoE-Error-Code", code);
        return act(async () => respond({ ok: status < 400, status, headers, text: () => Promise.resolve(body) }));
      },
    };
  }

  it.each([
    [409, "spawn_cancelled: spawn failed: concurrent shutdown", ["spawn_cancelled"], true],
    [409, "restart_in_progress: misleading agent text", ["spawn_cancelled"], true],
    [409, JSON.stringify({ error: "other_failure", message: "concurrent shutdown" }), ["spawn_cancelled"], true],
    [409, "spawn_cancelled: agent text", [], false],
    [409, JSON.stringify({ error: "spawn_cancelled", message: "concurrent shutdown" }), [], false],
    [409, "worker_not_ready: worker missing", ["worker_not_ready"], false],
    [409, "spawn_cancelled: ambiguous", ["spawn_cancelled", "spawn_cancelled"], false],
    [409, "spawn_cancelled: other refusal", ["worker_not_ready"], false],
    [500, "spawn_cancelled: unrelated failure", ["spawn_cancelled"], false],
    [500, JSON.stringify({ error: "spawn_cancelled", message: "other failure" }), [], false],
  ] as const)(
    "only retires the cancelled Retry after its confirmed Stop (%i, %s)",
    async (status, body, headers, retired) => {
      const owner = renderFailed(true);
      owner.poll(false, "absent");
      fireEvent.click(screen.getByTestId("startup-error-banner-retry"));
      owner.poll(false, "running", false);
      await owner.respond(status, body, headers);
      expect(screen.getByTestId("startup-error-banner")).toBeTruthy();
      owner.poll(true, "absent", false);
      expect(screen.getByTestId("startup-error-banner")).toBeTruthy();
      owner.poll(true, "absent", true);
      expect(screen.queryByTestId("startup-error-banner") === null).toBe(retired);
      expect(line()).toBeNull();
    },
  );

  it("keeps a previously assigned Session's Retry clock after force end turn", async () => {
    const owner = renderFailed(true);
    fireEvent.click(screen.getByTestId("startup-error-banner-retry"));
    await owner.respond(200, "");
    act(() => vi.advanceTimersByTime(30_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    owner.dispatch(frame(3, { Stopped: { reason: "user_forced" } }));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    expect(screen.getByRole("button", { name: "Start fresh Claude Code" })).not.toBeNull();
  });

  it.each([false, true])("retires a Retry clock after durable Stop (new Retry: %s)", async (newRetry) => {
    const owner = renderFailed(true);
    owner.poll(true, "running");
    fireEvent.click(screen.getByTestId("startup-error-banner-retry"));
    owner.dispatch(frame(3, { Stopped: { reason: "user_stopped" } }));
    await owner.respond(200, "");
    act(() => vi.advanceTimersByTime(15_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:15");
    owner.poll(false);
    act(() => vi.advanceTimersByTime(15_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    owner.dispatch(frame(4, { Stopped: { reason: "user_stopped" } }));
    owner.poll(true);
    expect(line()).toBeNull();
    act(() => vi.advanceTimersByTime(30_000));
    owner.poll(true);
    expect(line()).toBeNull();
    if (newRetry) {
      owner.dispatch(frame(5, { AgentStartupError: { message: FIRST } }));
      fireEvent.click(screen.getByTestId("startup-error-banner-retry"));
      await owner.respond(200, "");
      expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:00");
    } else {
      owner.poll(false);
      expect(line()).toBeNull();
      owner.dispatch(currentControlSnapshot(emptyAcpState(), { ready: true }, 6));
      expect(line()).toBeNull();
    }
  });

  it.each<[string, (owner: ReturnType<typeof renderFailed>) => Promise<void>, string | null]>([
    [
      "the Agent's current input receipt ends the line",
      async (o) => {
        await o.respond(200, "");
        o.dispatch(currentControlSnapshot(emptyAcpState(), { ready: true }, 2));
      },
      null,
    ],
    [
      "the same error brings the banner back saying so",
      async (o) => {
        await o.respond(200, "");
        o.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
        o.dispatch(frame(3, { AgentStartupError: { message: FIRST } }));
      },
      "Same error as before.",
    ],
    [
      "a changed error brings the banner back naming it",
      async (o) => {
        await o.respond(200, "");
        o.dispatch(frame(2, { AgentStartupError: { message: "restart spawn failed: capacity full" } }));
      },
      "It failed differently this time: capacity full",
    ],
    [
      "a refused Retry brings the banner back with the refusal",
      (o) => o.respond(500, "restart spawn failed: capacity full"),
      "It failed differently this time: capacity full",
    ],
    [
      "a refused Retry with an empty body brings the banner back with its status",
      (o) => o.respond(503, ""),
      "It failed differently this time: Server returned 503.",
    ],
  ])("%s", async (_label, settle, changed) => {
    const owner = renderFailed();
    expect([!!banner(), !!line()]).toEqual([true, false]);
    fireEvent.click(screen.getByTestId("startup-error-banner-retry"));
    expect([!!banner(), screen.getByTestId("startup-wait-line").textContent]).toEqual([
      false,
      expect.stringContaining("Starting Claude Code…"),
    ]);
    await settle(owner);
    expect(line()).toBeNull();
    if (changed === null) {
      expect(banner()).toBeNull();
      return;
    }
    expect(screen.getByRole("heading").textContent).toMatch(/still couldn't start$/);
    expect(screen.getByTestId("startup-error-banner-changed").textContent).toBe(changed);
  });

  it.each([
    [503, "worker_capacity_full", "Too many agents are running. Stop another session, then try again."],
    [409, "sandbox_required", "This server only runs agents in a sandbox. Create a session with the sandbox enabled."],
    [403, "agent_not_allowed", 'This server does not allow the agent "claude". Switch to another agent.'],
  ])("shows %s %s without install advice", async (status, error, message) => {
    const owner = renderFailed();
    fireEvent.click(screen.getByTestId("startup-error-banner-retry"));
    await owner.respond(status, JSON.stringify({ error, message }));
    expect(line()).toBeNull();
    expect(banner()?.textContent).toContain(message);
    expect(banner()?.textContent).not.toContain("connector");
    expect(screen.queryByTestId("startup-error-banner-install")).toBeNull();
  });
});

describe("SessionBanners startup line", () => {
  it.each([
    ["offers Restart where the server allows it", true],
    ["keeps only the elapsed line on read-only and CityHall dashboards", false],
  ])("%s", (_label, canRestart) => {
    vi.useFakeTimers();
    render(
      <SessionBanners
        sessionId="s1"
        state={{ ...emptyAcpState(), turnActive: true }}
        startingAgent="Claude Code"
        canRestart={canRestart}
        acpWorkerState="running"
        trashedAt={null}
        archivedAt={null}
        snoozedUntil={null}
        dismissError={vi.fn()}
      />,
    );
    act(() => vi.advanceTimersByTime(31_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:31");
    expect(screen.queryByTestId("startup-wait-restart") !== null).toBe(canRestart);
    expect(screen.queryByTestId("startup-wait-restart-cost") !== null).toBe(canRestart);
  });

  it("never offers legacy startup Restart over a canonical recovery selection", () => {
    vi.useFakeTimers();
    const state = emptyAcpState();
    state.recovery = {
      reason: "operation_failed",
      diagnostic: "The provider could not complete this operation.",
      evidence: {
        source: "local_prompt_result",
        operation: "prompt",
        runtime: "unknown",
        blocking_scope: "operation",
        retryable: true,
        reported_code: -32603,
        observed_at_ms: 10,
      },
      runtime: "acp_transport_ready",
      work_in_progress: false,
      uncertainty: null,
      guidance: "Repair the provider configuration before composing a new operation.",
      actions: { attach: true, retry_operation: true, restart_same: false, stop: false, fresh: false },
      expected: "original-selection",
      observe_expected: null,
    };
    render(
      <SessionBanners
        sessionId="s1"
        state={state}
        startingAgent="Claude Code"
        canRestart
        recoveryCurrent
        acpWorkerState="running"
        trashedAt={null}
        archivedAt={null}
        snoozedUntil={null}
        dismissError={vi.fn()}
      />,
    );
    act(() => vi.advanceTimersByTime(31_000));
    expect(screen.queryByTestId("startup-wait-restart")).toBeNull();
    expect((screen.getByTestId("session-recovery-restart-same") as HTMLButtonElement).disabled).toBe(true);
  });
});

describe("accepted integration-loss snapshot diagnostics", () => {
  const diagnostic = "Agent plugin disconnected";
  const message = "The plugin held back too many messages. Messages accepted by the Daemon stay queued.";
  const banners = (state: AcpState) => (
    <SessionBanners
      sessionId="snapshot-diagnostic"
      state={state}
      startingAgent={null}
      canRestart={false}
      acpWorkerState="running"
      trashedAt={null}
      archivedAt={null}
      snoozedUntil={null}
      dismissError={vi.fn()}
    />
  );
  const snapshot = (
    state: AcpState,
    reason: IntegrationLostReason | null,
    seq: number,
    receipt: Parameters<typeof currentControlSnapshot>[1] = { ready: false },
  ) => {
    const header = currentControlSnapshot(state, receipt, seq);
    const wire = { ...header.state, integration_lost: reason };
    return applyReducedState(state, wire, header.unchanged, header.seq);
  };

  beforeEach(() => setServerDown(false));

  it.each<[IntegrationLostReason, string]>([
    [
      { kind: "contract_violation", detail: "invalid primitive epoch" },
      "The plugin sent an unexpected response: invalid primitive epoch.",
    ],
    [{ kind: "hold_overflow" }, "The plugin held back too many messages."],
    [{ kind: "lease_overflow" }, "The plugin left too many requests open."],
    [{ kind: "proxy_exited" }, "The plugin connection closed."],
  ])("renders snapshot-only reason %j without a raw frame or native authority (%s)", (reason, detail) => {
    const state = snapshot(emptyAcpState(), reason, 20);
    render(banners(state));
    expect(screen.getByRole("alert").textContent).toContain(detail);
    expect(screen.queryByText("Agent connection problem")).toBeNull();
    expect(screen.queryByTestId("startup-error-banner")).toBeNull();
    expect(screen.queryByRole("button", { name: /retry/i })).toBeNull();
    expect(state).toMatchObject({
      connectionReady: false,
      connectionUnavailable: null,
      promptWakeEligible: false,
      nativeSnapshotSeq: 20,
    });
    expect(nativeInputAvailable(state)).toBe(false);
  });

  it.each<[string, Parameters<typeof currentControlSnapshot>[1]]>([
    ["Available", { ready: true }],
    ["governed wake", { ready: false, wakeEligible: true }],
    [
      "qualified native loss",
      {
        ready: false,
        unavailable: { source: "native", cause: "stdout_eof", phase: "established" },
      },
    ],
  ])("keeps integration diagnostics separate from the %s native receipt", (_label, receipt) => {
    const header = currentControlSnapshot(emptyAcpState(), receipt, 20);
    const baseline = applyReducedState(emptyAcpState(), header.state, [], header.seq);
    const state = snapshot(baseline, { kind: "hold_overflow" }, 20, receipt);
    render(banners(state));
    expect(screen.getByText(message)).toBeTruthy();
    expect({
      ready: state.connectionReady,
      unavailable: state.connectionUnavailable,
      wake: state.promptWakeEligible,
    }).toEqual({
      ready: baseline.connectionReady,
      unavailable: baseline.connectionUnavailable,
      wake: baseline.promptWakeEligible,
    });
    expect(nativeInputAvailable(state)).toBe(nativeInputAvailable(baseline));
  });

  it.each<["current reason" | "current clear", IntegrationLostReason | null]>([
    ["current reason", { kind: "hold_overflow" }],
    ["current clear", null],
  ])("protects the %s from covered raw loss/reset history and an older snapshot", (_label, reason) => {
    let state = snapshot(emptyAcpState(), reason, 20);
    const view = render(banners(state));
    const expectDiagnostic = () => {
      if (reason) expect(screen.getByText(message)).toBeTruthy();
      else expect(screen.queryByRole("heading", { name: diagnostic })).toBeNull();
      expect(nativeInputAvailable(state)).toBe(false);
    };
    expectDiagnostic();
    state = applyEvent(state, {
      session_id: "snapshot-diagnostic",
      seq: 5,
      event: { IntegrationLost: { reason: { kind: "contract_violation", detail: "older raw loss" } } },
    });
    view.rerender(banners(state));
    expectDiagnostic();
    state = applyEvent(state, {
      session_id: "snapshot-diagnostic",
      seq: 6,
      event: { UserPromptSent: { text: "older raw prompt" } },
    });
    view.rerender(banners(state));
    expectDiagnostic();
    expect(snapshot(state, { kind: "lease_overflow" }, 19)).toEqual(state);
    for (const [index, connectionReady] of [undefined, false, true].entries()) {
      state = applyEvent(state, {
        session_id: "snapshot-diagnostic",
        seq: 21 + index,
        event: {
          AcpSessionAssigned: {
            acp_session_id: "new-current-native",
            ...(connectionReady === undefined ? {} : { connection_ready: connectionReady }),
            native_subject: null,
          },
        },
      });
      view.rerender(banners(state));
      expectDiagnostic();
      expect(state.integrationLost).toEqual(reason);
    }
    state = snapshot(state, null, 24);
    view.rerender(banners(state));
    expect(screen.queryByRole("heading", { name: diagnostic })).toBeNull();
    expect(state.integrationLost).toBeNull();
    expect(nativeInputAvailable(state)).toBe(false);
  });

  it("keeps raw integration diagnostics when a legacy snapshot omits the optional field", () => {
    const initial = applyEvent(emptyAcpState(), {
      session_id: "snapshot-diagnostic",
      seq: 1,
      event: { IntegrationLost: { reason: { kind: "hold_overflow" } } },
    });
    const header = currentControlSnapshot(initial, { ready: false }, 20);
    delete header.state.integration_lost;
    const state = applyReducedState(initial, header.state, [], header.seq);
    render(banners(state));
    expect(screen.getByText(message)).toBeTruthy();
    expect(nativeInputAvailable(state)).toBe(false);
  });

  it("clears only the current integration diagnostic while preserving unrelated errors", () => {
    let initial = applyEvent(emptyAcpState(), {
      session_id: "snapshot-diagnostic",
      seq: 1,
      event: { AgentStartupError: { message: "Unrelated startup diagnostic" } },
    });
    initial = applyEvent(initial, {
      session_id: "snapshot-diagnostic",
      seq: 2,
      event: { PromptRuntimeError: { message: "Retained operation diagnostic" } },
    });
    initial = reducer(initial, { kind: "error", message: "Retained callback failure" });
    const lost = snapshot(initial, { kind: "hold_overflow" }, 20);
    const view = render(banners(lost));
    expect(screen.getByText(message)).toBeTruthy();
    fireEvent.click(screen.getByTestId("startup-error-banner-details"));
    expect(screen.getByTestId("startup-error-banner-cause").textContent).toBe("Unrelated startup diagnostic");
    expect(screen.getByText("Retained callback failure")).toBeTruthy();
    expect(screen.getByText(message)).toBeTruthy();
    const cleared = snapshot(lost, null, 21);
    view.rerender(banners(cleared));
    expect(screen.queryByRole("heading", { name: diagnostic })).toBeNull();
    expect(cleared.startupError).toBe("Unrelated startup diagnostic");
    expect(cleared.lastError).toBe("Retained operation diagnostic");
    expect(cleared.interactionError).toEqual(initial.interactionError);
    expect(screen.getByTestId("startup-error-banner-cause").textContent).toBe("Unrelated startup diagnostic");
    expect(screen.getByText("Retained callback failure")).toBeTruthy();
    expect(nativeInputAvailable(cleared)).toBe(false);
  });
});

describe("host-only Stop while the same Native constructor is pending", () => {
  afterEach(() => vi.unstubAllGlobals());
  const connection = {
    status: "open" as const,
    hasEverOpened: true,
    reconnecting: false,
    retryCount: 0,
    maxRetries: 5,
  };
  const intent = "5fdcc941-9be3-4f26-ab31-21b612084392";
  const revision = Array.from({ length: 32 }, (_, i) => i) as EstablishmentRevision;
  const props = {
    sessionId: "pending-host-worker",
    acpWorkerState: "running" as const,
    canRestart: true,
    trashedAt: null,
    archivedAt: null,
    snoozedUntil: null,
    dismissError: vi.fn(),
  };

  it.each(["before", "after"] as const)(
    "does not report physical retirement when the host stop arrives %s its live snapshot",
    (order) => {
      const initial = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: true }, 2);
      initial.state.host_prompt_intent = intent;
      initial.state.establishment_revision = revision;
      let state = reducer(emptyAcpState(), initial);
      const stopped = {
        kind: "frame" as const,
        frame: {
          session_id: props.sessionId,
          seq: 3,
          scope: "history_only",
          event: { Stopped: { reason: "user_stopped" } },
        },
      };
      const settled = currentControlSnapshot(state, { ready: false, wakeEligible: true }, 3);
      settled.state.host_prompt_intent = null;
      settled.unchanged.push("establishment_revision");
      delete settled.state.establishment_revision;
      if (order === "before") {
        state = reducer(state, stopped);
        expect(state.hostPromptIntent).toBe(intent);
        expect(state.establishmentRevision).toEqual(revision);
        state = reducer(state, settled);
      } else {
        state = reducer(state, settled);
        state = reducer(state, stopped);
      }
      expect(state.hostPromptIntent).toBeNull();
      expect(state.establishmentRevision).toEqual(revision);
      expect(nativeInputAvailable(state)).toBe(false);
      expect(state.turnActive).toBe(false);
      render(
        <SessionBanners
          {...props}
          state={state}
          startingAgent={isNewSessionStarting(state, connection, "running", false) ? "Claude Code" : null}
        />,
      );
      expect(screen.getByTestId("startup-wait-line")).toBeTruthy();
      expect(screen.queryByText("Structured view worker stopped")).toBeNull();
    },
  );

  it("offers plain Retry only for the daemon's current prepared selection", async () => {
    const post = vi.fn().mockResolvedValue({ ok: true, status: 200, text: async () => "" });
    vi.stubGlobal("fetch", post);
    const snapshot = currentControlSnapshot(emptyAcpState(), { ready: false }, 2);
    snapshot.state.establishment_revision = revision;
    const recovery = (state: AcpState) => (
      <SessionBanners {...props} state={state} startingAgent={null} acpWorkerState="absent" />
    );
    const unresolved = reducer(emptyAcpState(), snapshot);
    const view = render(recovery(unresolved));
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
    expect(screen.getByRole("button", { name: "Start fresh" })).toBeTruthy();

    const prepared = currentControlSnapshot(unresolved, { ready: false }, 2);
    prepared.unchanged.push("establishment_revision");
    delete prepared.state.establishment_revision;
    prepared.state.prepared_retry = true;
    const eligible = reducer(unresolved, prepared);
    view.rerender(recovery(eligible));
    expect(screen.getByRole("button", { name: "Start fresh" })).toBeTruthy();
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Retry" })));
    expect(post).toHaveBeenCalledTimes(1);
    expect(post.mock.calls[0]![0]).toBe(`/api/sessions/${props.sessionId}/acp/restart`);
    expect(JSON.parse(post.mock.calls[0]![1].body)).toEqual({});
    expect(screen.queryByRole("dialog")).toBeNull();

    prepared.state.prepared_retry = false;
    view.rerender(recovery(reducer(eligible, prepared)));
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
    expect(screen.getByRole("button", { name: "Start fresh" })).toBeTruthy();
  });

  it("shows a saved conversation opening without offering recovery", () => {
    const snapshot = currentControlSnapshot(emptyAcpState(), { ready: false }, 2);
    snapshot.state.establishment_revision = revision;
    const state = reducer(emptyAcpState(), snapshot);
    render(
      <SessionBanners
        {...props}
        state={state}
        acpWorkerState="running"
        startingAgent={isNewSessionStarting(state, connection, "running", true) ? "Claude Code" : null}
      />,
    );

    expect(screen.getByTestId("startup-wait-line").textContent).not.toContain("You can type now.");
    expect(screen.queryByTestId("conversation-recovery-line")).toBeNull();
    expect(screen.queryByRole("button", { name: /^(Retry|Start fresh)/ })).toBeNull();
  });

  it("keeps a failed replacement's Retry after a previously usable worker", async () => {
    const post = vi.fn().mockResolvedValue({ ok: true, status: 200, text: async () => "" });
    vi.stubGlobal("fetch", (url: string, init?: RequestInit) =>
      init?.method === "POST" ? post(url, init) : Promise.resolve(json(null)),
    );
    const assigned = reducer(emptyAcpState(), {
      kind: "frame",
      frame: {
        session_id: props.sessionId,
        seq: 1,
        event: { AcpSessionAssigned: { acp_session_id: "previous" } },
      },
    });
    const ready = reducer(assigned, currentControlSnapshot(assigned, { ready: true }, 1));
    expect(nativeInputAvailable(ready)).toBe(true);
    const initial = currentControlSnapshot(ready, { ready: false }, 2);
    initial.state.establishment_revision = revision;
    initial.state.retry_same = true;
    const recovery = (state: AcpState) => (
      <SessionBanners
        {...props}
        state={{ ...state, startupError: "Saved Load refused" }}
        startingAgent={null}
        acpWorkerState="absent"
        onSwitchToTerminal={vi.fn()}
      />
    );
    const eligible = reducer(ready, initial);
    const view = render(recovery(eligible));
    const banner = screen.getByRole("region", { name: "Structured view startup error" });
    expect(banner.textContent).toContain("Saved Load refused");
    expect(banner.textContent).not.toMatch(/retry/i);
    expect(screen.queryByRole("button", { name: "Use Terminal view" })).toBeNull();
    expect(screen.getByText(/start fresh without the earlier context/)).toBeTruthy();
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Retry", exact: true })));
    expect(post).toHaveBeenCalledTimes(1);
    expect(post.mock.calls[0]![0]).toBe(`/api/sessions/${props.sessionId}/acp/restart`);
    expect(JSON.parse(post.mock.calls[0]![1].body)).toEqual({ recovery: { revision, action: "same" } });
    expect(screen.queryByRole("dialog")).toBeNull();

    const blocked = currentControlSnapshot(eligible, { ready: false }, 3);
    blocked.state.establishment_revision = Array<number>(32).fill(2);
    blocked.state.retry_same = false;
    view.rerender(recovery(reducer(eligible, blocked)));
    expect(screen.queryByRole("button", { name: /^Retry/ })).toBeNull();
    expect(screen.getByRole("button", { name: "Start fresh" })).toBeTruthy();
  });

  it("uses queue-preserving recovery for an unresolved selection after native channel loss", async () => {
    const post = vi.fn().mockResolvedValue({ ok: true, status: 200, text: async () => "" });
    vi.stubGlobal("fetch", post);
    const snapshot = currentControlSnapshot(
      emptyAcpState(),
      { ready: false, unavailable: { source: "native", cause: "stdout_eof", phase: "established" } },
      2,
    );
    snapshot.state.establishment_revision = revision;
    snapshot.state.recovery = {
      reason: "channel_unavailable",
      diagnostic: "The agent channel is unavailable.",
      evidence: null,
      runtime: "acp_transport_closed",
      work_in_progress: false,
      uncertainty: null,
      guidance: "Observe the existing transcript.",
      actions: { attach: true, retry_operation: false, restart_same: false, stop: true, fresh: true },
      expected: "lost-channel-selection",
      observe_expected: null,
    };
    const state = reducer(emptyAcpState(), snapshot);
    const recovery = (canRestart: boolean) => (
      <SessionBanners {...props} state={state} startingAgent={null} acpWorkerState="absent" canRestart={canRestart} />
    );
    const view = render(recovery(false));
    expect(screen.queryByRole("button", { name: "Start fresh" })).toBeNull();
    view.rerender(recovery(true));
    expect(screen.queryByTestId("session-recovery-fresh")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Start fresh" }));
    expect(post).not.toHaveBeenCalled();
    await act(async () => fireEvent.click(screen.getByTestId("startup-fresh-confirm")));
    expect(post).toHaveBeenCalledTimes(1);
    expect(post.mock.calls[0]![0]).toBe(`/api/sessions/${props.sessionId}/acp/restart`);
    expect(JSON.parse(post.mock.calls[0]![1].body)).toEqual({ recovery: { revision, action: "fresh" } });
  });

  it("retains the real worker-stop explanation when the live constructor is gone", () => {
    const initial = currentControlSnapshot(emptyAcpState(), { ready: false, wakeEligible: true }, 2);
    initial.state.host_prompt_intent = intent;
    initial.state.establishment_revision = revision;
    let state = reducer(emptyAcpState(), initial);
    state = reducer(state, {
      kind: "frame",
      frame: { session_id: props.sessionId, seq: 3, event: { Stopped: { reason: "user_stopped" } } },
    });
    const retired = currentControlSnapshot(state, { ready: false, wakeEligible: false }, 3);
    retired.state.host_prompt_intent = null;
    retired.state.establishment_revision = null;
    state = reducer(state, retired);
    render(
      <SessionBanners
        {...props}
        state={state}
        acpWorkerState="absent"
        startingAgent={isNewSessionStarting(state, connection, "absent", false) ? "Claude Code" : null}
      />,
    );
    expect(nativeInputAvailable(state)).toBe(false);
    expect(state.hostPromptIntent).toBeNull();
    expect(state.establishmentRevision).toBeNull();
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    expect(state.workerStopped).toBe(true);
  });
});
