// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { useReducer } from "react";

import { emptyAcpState, type AcpEvent } from "../../../lib/acpTypes";

import { reducer, type Action } from "../../../hooks/acpSession/reducer";

import { isNewSessionStarting } from "../startupWait";

import type { AcpState, Approval, Elicitation, ReducedState } from "../../../lib/acpTypes";

import { setServerDown } from "../../../lib/connectionState";

import { clearAcpCache, useAcpSession } from "../../../hooks/useAcpSession";

import { flushAsync, installAcpFakes, json, lastSocket, profileWrapper } from "../../../hooks/__tests__/acpHarness";

import { ApprovalCard } from "../ApprovalCard";

import { AskUserQuestionCard } from "../AskUserQuestionCard";

import { sessionState } from "../sessionState";
import { StoppedCard } from "../StateCard";
import { pickWorkerStoppedVariant } from "../workerStoppedBanner";
import { SessionBanners, StartupWaitLine, TrashedWorkerStoppedBanner } from "../SessionBanners";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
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
                    onResolve={(decision, optionId) => acp.resolveApproval(approval.nonce, decision, optionId)}
                  />
                ))}
                {acp.state.pendingElicitations.map((elicitation) => (
                  <AskUserQuestionCard
                    key={elicitation.nonce}
                    elicitation={elicitation}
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
          const approval: Approval = {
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
          lastSocket().message({
            session_id: sessionId,
            seq: 1,
            event: { UserPromptSent: { text: "request A" } },
          });
          lastSocket().message({
            session_id: sessionId,
            seq: 2,
            event:
              kind === "approval" ? { ApprovalRequested: { approval } } : { ElicitationRequested: { elicitation } },
          });
          // Pending cards are daemon-folded control state, not a client fold
          // of the raw request event. Establish the actual card before failure.
          lastSocket().message({
            kind: "reduced_state",
            seq: 2,
            state: requested,
          });
          await flushAsync();
          expect(
            (
              screen.getByRole("button", {
                name: buttonName,
              }) as HTMLButtonElement
            ).disabled,
          ).toBe(false);
          expect(latest.pendingApprovals.map((card) => card.nonce)).toEqual(kind === "approval" ? [nonce] : []);
          expect(latest.pendingElicitations.map((card) => card.nonce)).toEqual(kind === "elicitation" ? [nonce] : []);
          expect(attempts).toBe(0);
          lastSocket().message({
            session_id: sessionId,
            seq: 3,
            event: { PromptRuntimeError: { message: canonical, evidence } },
          });
          lastSocket().message({
            session_id: sessionId,
            seq: 4,
            event: { Stopped: { reason: "prompt_failed" } },
          });
          lastSocket().message({
            kind: "reduced_state",
            seq: 4,
            state: {
              ...requested,
              turn_active: false,
              operation_error: evidence,
            },
          });
          await flushAsync();
          expect(screen.getByText(canonical)).toBeTruthy();
          if (kind === "elicitation") {
            fireEvent.change(screen.getByPlaceholderText("Type your answer"), {
              target: { value: "retained answer" },
            });
          }
          fireEvent.click(screen.getByRole("button", { name: buttonName }));
          const noun = kind === "approval" ? "approval" : "question";
          const message =
            failure === "http"
              ? `Could not resolve ${noun} (503). INTERACTION_HTTP_FAILURE`
              : `Network error resolving ${noun}: offline request`;
          expect(await screen.findByText(message)).toBeTruthy();
          await waitFor(() =>
            expect(
              (
                screen.getByRole("button", {
                  name: buttonName,
                }) as HTMLButtonElement
              ).disabled,
            ).toBe(false),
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
    const pending = screen.getByRole("button", {
      name: "Restoring…",
    }) as HTMLButtonElement;
    expect(pending.disabled).toBe(true);
    fireEvent.click(pending);
    expect(onRestore).toHaveBeenCalledTimes(1);
  });
});

describe("SessionBanners login-required startup error command and profile", () => {
  it("hands the command and profile of the error to the login it starts", async () => {
    const fetchSpy = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      json: async () => ({
        login_id: "login-1",
        url: "https://login.example.test/authorize?code=true",
      }),
    });
    vi.stubGlobal("fetch", fetchSpy);
    render(
      <SessionBanners
        sessionId="s-1"
        tool="personal"
        state={{
          ...emptyAcpState(),
          startupError: "sandbox login required for personal: run `aoe sandbox login --tool personal --command claude`",
          startupCause: {
            kind: "sandbox_login_required",
            command: "claude",
            profile: "work",
          },
        }}
        acpWorkerState="absent"
        trashedAt={null}
        archivedAt={null}
        snoozedUntil={null}
        dismissError={() => {}}
      />,
    );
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
      vi.fn((query: string) => ({
        matches: reduce && query.includes("reduce"),
        media: query,
      })),
    );
  afterEach(() => vi.unstubAllGlobals());

  it.each([
    ["a successful restart starts the count again", 200, "0:01", null],
    [
      "a failed restart keeps Restart and says why",
      409,
      "0:31",
      "Restart failed: Server returned 409. worker_not_stopped",
    ],
  ])("offers Restart once the handshake bound has passed: %s", async (_label, status, elapsedAfter, failure) => {
    vi.useFakeTimers();
    reducedMotion(true);
    const spawn = vi.fn().mockResolvedValue({
      ok: status === 200,
      status,
      headers: new Headers(),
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
        onRestarted={onRestarted}
      />,
    );
    const restart = () => screen.queryByRole("button", { name: "Restart Claude Code" });
    act(() => vi.advanceTimersByTime(29_000));
    expect(restart()).toBeNull();
    act(() => vi.advanceTimersByTime(1_000));
    await act(async () => {
      fireEvent.click(restart()!);
    });
    expect(spawn).toHaveBeenCalledTimes(1);
    expect(spawn.mock.calls[0]![0]).toBe("/api/sessions/s1/acp/restart");
    act(() => vi.advanceTimersByTime(1_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe(elapsedAfter);
    expect(restart() === null).toBe(failure === null);
    expect(screen.queryByTestId("startup-wait-restart-error")?.textContent ?? null).toBe(failure);
    expect(onRestarted.mock.calls).toEqual(failure === null ? [[3]] : []);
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
    function Owner({
      worker,
      sessionStopped,
      agent,
    }: {
      worker: "absent" | "stopping" | "running" | "resuming";
      sessionStopped: boolean;
      agent: string;
    }) {
      const [state, send] = useReducer(reducer, reducer(emptyAcpState(), frame(1, { UserPromptSent: { text: "hi" } })));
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
        serverDown: false,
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
            onRestartFailed={(epoch, message) => send({ kind: "restart_failed", epoch, message })}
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

  it("keeps the restarted startup clock through stale stopping and absent list rows", async () => {
    const owner = renderOwner(true);
    act(() => vi.advanceTimersByTime(15_000));
    owner.poll("absent", true);
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    act(() => vi.advanceTimersByTime(15_000));
    owner.poll("running");
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    fireEvent.click(screen.getByRole("button", { name: "Restart Claude Code" }));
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
    expect(screen.getByRole("button", { name: "Restart Claude Code" })).not.toBeNull();
    owner.dispatch(frame(3, { Stopped: { reason: "user_stopped" } }));
    owner.poll("absent", true);
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    act(() => vi.advanceTimersByTime(20_000));
    owner.poll("resuming");
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:00");
    owner.dispatch(frame(4, { AcpSessionAssigned: { acp_session_id: "acp-2" } }));
    owner.poll("running");
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
  });

  it.each([false, true])("keeps the startup clock after force end turn (replacement: %s)", async (replacement) => {
    const owner = renderOwner();
    if (replacement) {
      act(() => vi.advanceTimersByTime(30_000));
      fireEvent.click(screen.getByRole("button", { name: "Restart Claude Code" }));
      owner.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
      await owner.respond(200, "");
      owner.poll("running");
    }
    act(() => vi.advanceTimersByTime(30_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    owner.dispatch(frame(replacement ? 3 : 2, { Stopped: { reason: "user_forced" } }));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    expect(screen.getByRole("button", { name: "Restart Claude Code" })).not.toBeNull();
  });

  it("starts a fresh clock when the Agent switches during a replacement start", async () => {
    const owner = renderOwner();
    act(() => vi.advanceTimersByTime(30_000));
    fireEvent.click(screen.getByRole("button", { name: "Restart Claude Code" }));
    owner.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
    await owner.respond(200, "");
    owner.poll("running");
    act(() => vi.advanceTimersByTime(40_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:40");
    owner.dispatch(frame(3, { Stopped: { reason: "user_stopped" } }));
    owner.dispatch(
      frame(4, {
        AgentSwitched: { from: "claude", to: "codex", reason: "manual" },
      }),
    );
    owner.poll("running", false, "Codex");
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:00");
    expect(screen.queryByRole("button", { name: "Restart Codex" })).toBeNull();
    act(() => vi.advanceTimersByTime(30_000));
    expect(screen.getByRole("button", { name: "Restart Codex" })).not.toBeNull();
  });

  it("tells the startup error banner to send again when the replacement fails before the restart answers", async () => {
    const owner = renderOwner();
    act(() => vi.advanceTimersByTime(30_000));
    fireEvent.click(screen.getByRole("button", { name: "Restart Claude Code" }));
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
});

describe("SessionBanners Retry", () => {
  const frame = (seq: number, event: AcpEvent): Action => ({
    kind: "frame",
    frame: { session_id: "s1", seq, event },
  });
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
    function Owner({ sessionStopped, worker }: { sessionStopped: boolean; worker: "running" | "absent" }) {
      const history = previouslyAssigned
        ? reducer(emptyAcpState(), frame(1, { AcpSessionAssigned: { acp_session_id: "acp-1" } }))
        : emptyAcpState();
      const [state, send] = useReducer(
        reducer,
        reducer(
          history,
          frame(previouslyAssigned ? 2 : 1, {
            AgentStartupError: { message: FIRST },
          }),
        ),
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
          onRestartFailed={(epoch, message) => send({ kind: "restart_failed", epoch, message })}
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
      poll: (sessionStopped: boolean, worker: "running" | "absent" = sessionStopped ? "absent" : "running") =>
        rerender(<Owner sessionStopped={sessionStopped} worker={worker} />),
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

  it("keeps a previously assigned Session's Retry clock after force end turn", async () => {
    const owner = renderFailed(true);
    fireEvent.click(screen.getByTestId("startup-error-banner-retry"));
    await owner.respond(200, "");
    act(() => vi.advanceTimersByTime(30_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    owner.dispatch(frame(3, { Stopped: { reason: "user_forced" } }));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:30");
    expect(screen.getByRole("button", { name: "Restart Claude Code" })).not.toBeNull();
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
    } else {
      owner.poll(false);
    }
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:00");
  });

  it.each<[string, (owner: ReturnType<typeof renderFailed>) => Promise<void>, string | null]>([
    [
      "the Agent starting ends the line",
      async (o) => {
        await o.respond(200, "");
        o.dispatch(frame(2, { AcpSessionAssigned: { acp_session_id: "acp-2" } }));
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
        o.dispatch(
          frame(2, {
            AgentStartupError: {
              message: "restart spawn failed: capacity full",
            },
          }),
        );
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
});
