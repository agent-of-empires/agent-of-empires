// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { useReducer } from "react";

import { emptyAcpState, type AcpEvent } from "../../../lib/acpTypes";
import { reducer, type Action } from "../../../hooks/acpSession/reducer";
import { isNewSessionStarting } from "../startupWait";
import { sessionState } from "../sessionState";
import { StoppedCard } from "../StateCard";
import { pickWorkerStoppedVariant } from "../workerStoppedBanner";
import {
  ScheduledWakeupBanner,
  SessionBanners,
  SnoozedWorkerStoppedBanner,
  StartupWaitLine,
  TrashedWorkerStoppedBanner,
  WorkerRestartingBanner,
} from "../SessionBanners";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("SnoozedWorkerStoppedBanner", () => {
  it.each([
    ["2099-01-01T00:00:00Z", /2099|2098/],
    // Unparseable timestamps render raw instead of "Invalid Date".
    ["not-a-date", /not-a-date/],
  ])("renders the wake time for %s", (snoozedUntil, wake) => {
    render(<SnoozedWorkerStoppedBanner sessionId="abc-123" snoozedUntil={snoozedUntil} />);
    const text = screen.getByTestId("acp-snoozed-banner-abc-123").textContent;
    expect(text).toMatch(wake);
    expect(text).not.toContain("Invalid Date");
  });
});

describe("TrashedWorkerStoppedBanner", () => {
  it("renders the read-only trash notice without Restore when onRestore is omitted", () => {
    render(<TrashedWorkerStoppedBanner sessionId="sess-9" />);
    expect(screen.getByTestId("acp-trashed-banner-sess-9")).toBeTruthy();
    expect(screen.getByText("Session in trash")).toBeTruthy();
    expect(screen.getByText(/read-only/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Restore" })).toBeNull();
  });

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

describe("WorkerRestartingBanner", () => {
  const GENERIC = "Restarting structured view worker";
  const UNRESPONSIVE = "Agent stopped responding to cancel";
  const ORPHANED = "Agent finished but didn't notify the daemon";
  it.each([
    [false, false, GENERIC],
    [true, false, UNRESPONSIVE],
    [false, true, ORPHANED],
    // Both can briefly be set during a cancel-escalation race; orphaned wins.
    [true, true, ORPHANED],
  ])("unresponsive=%s orphaned=%s renders %s", (agentUnresponsive, agentOrphaned, expected) => {
    const { container } = render(
      <WorkerRestartingBanner agentUnresponsive={agentUnresponsive} agentOrphaned={agentOrphaned} />,
    );
    for (const copy of [GENERIC, UNRESPONSIVE, ORPHANED]) {
      expect(container.textContent?.includes(copy)).toBe(copy === expected);
    }
  });
});

describe("SessionBanners startup error beside an incompatible adapter", () => {
  it("leaves a refused adapter's paired startup error to its card, and shows any other startup error", () => {
    const refusal: AcpEvent[] = [
      {
        IncompatibleAgent: {
          detail: {
            kind: "unsupported_protocol_version",
            expected: "ProtocolVersion(1)",
            received: "ProtocolVersion(2)",
          },
        },
      },
      { AgentStartupError: { message: "the adapter speaks ACP protocol 2; this aoe speaks 1" } },
    ];
    const cases: Array<[string, AcpEvent[], boolean]> = [
      ["adapter refused, as the Daemon sends it", refusal, false],
      ["a startup error alone", [{ AgentStartupError: { message: "spawn failed: claude-agent-acp exited 1" } }], true],
    ];
    for (const [label, events, banner] of cases) {
      const state = events.reduce(
        (s, event, i): ReturnType<typeof emptyAcpState> =>
          reducer(s, { kind: "frame", frame: { session_id: "s-1", seq: i + 1, event } }),
        emptyAcpState(),
      );
      render(
        <SessionBanners
          sessionId="s-1"
          state={state}
          acpWorkerState="absent"
          trashedAt={null}
          archivedAt={null}
          snoozedUntil={null}
          dismissError={() => {}}
        />,
      );
      expect(screen.queryByTestId("startup-error-banner") !== null, label).toBe(banner);
      cleanup();
    }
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
  it("hands the command and profile of the error to the login it starts", async () => {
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
        state={{
          ...emptyAcpState(),
          startupError: "sandbox login required for personal: run `aoe sandbox login --tool personal --command claude`",
          startupCause: { kind: "sandbox_login_required", command: "claude", profile: "work" },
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

describe("ScheduledWakeupBanner", () => {
  it("shows Waking… once fired, then self-dismisses after the grace window", () => {
    vi.useFakeTimers();
    const { container } = render(
      <ScheduledWakeupBanner wakeAt={new Date(Date.now() - 1_000).toISOString()} reason="fallback" />,
    );
    expect(container.textContent).toContain("Waking…");
    act(() => {
      vi.advanceTimersByTime(10_000);
    });
    expect(container.textContent).toBe("");
  });

  it("keeps the countdown while the wake is still in the future", () => {
    vi.useFakeTimers();
    const { container } = render(
      <ScheduledWakeupBanner wakeAt={new Date(Date.now() + 120_000).toISOString()} reason="fallback" />,
    );
    act(() => {
      vi.advanceTimersByTime(10_000);
    });
    expect(container.textContent).toContain("Asleep until");
  });
});

describe("StartupWaitLine", () => {
  const line = () => screen.getByTestId("startup-wait-line");
  const reducedMotion = (reduce: boolean) =>
    vi.stubGlobal(
      "matchMedia",
      vi.fn((query: string) => ({ matches: reduce && query.includes("reduce"), media: query })),
    );
  afterEach(() => vi.unstubAllGlobals());

  it("names the Agent and counts up, then says it's still starting, with no duration", () => {
    vi.useFakeTimers();
    reducedMotion(false);
    render(<StartupWaitLine sessionId="s1" agent="Claude Code" queuedPending={false} canRestart />);
    expect(line().textContent).toContain("Starting Claude Code… You can type now.");
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:00");
    act(() => vi.advanceTimersByTime(6_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:06");
    act(() => vi.advanceTimersByTime(9_000));
    expect(line().textContent).toContain("Still starting Claude Code…");
    expect(line().textContent).not.toContain("You can type now");
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("0:15");
    act(() => vi.advanceTimersByTime(60_000));
    expect(screen.getByTestId("startup-wait-elapsed").textContent).toBe("1:15");
    for (const promise of [/few seconds/, /minute/, /30 seconds/, /will send/]) {
      expect(line().textContent).not.toMatch(promise);
    }
    // The count isn't announced: nothing in the line is a live region.
    expect(line().querySelector("[aria-live], [role=status], [role=alert]")).toBeNull();
    expect(line().getAttribute("aria-live")).toBeNull();
  });

  it.each([
    ["animates the breathe frames", false],
    ["holds one visible frame under reduced motion", true],
  ])("%s", (_label, reduce) => {
    vi.useFakeTimers();
    reducedMotion(reduce);
    const { unmount } = render(<StartupWaitLine sessionId="s1" agent="Codex" queuedPending={false} canRestart />);
    const glyph = () => line().firstElementChild!.textContent;
    const first = glyph();
    act(() => vi.advanceTimersByTime(180 * 4));
    if (reduce) {
      expect(first).toBe("⣿");
      expect(glyph()).toBe("⣿");
      // Only the elapsed tick runs.
      expect(vi.getTimerCount()).toBe(1);
    } else {
      expect(glyph()).not.toBe(first);
      expect(vi.getTimerCount()).toBe(2);
    }
    unmount();
    expect(vi.getTimerCount()).toBe(0);
  });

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
        queuedPending={false}
        canRestart
        restartEpoch={restartEpoch}
        onRestarted={onRestarted}
      />
    );
    const { rerender } = render(line(0));
    act(() => vi.advanceTimersByTime(30_000));
    fireEvent.click(screen.getByRole("button", { name: "Restart Claude Code" }));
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
  function renderOwner() {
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
    function Owner() {
      const [state, send] = useReducer(reducer, reducer(emptyAcpState(), frame(1, { UserPromptSent: { text: "hi" } })));
      dispatch = send;
      const connection = {
        status: "open",
        hasEverOpened: true,
        reconnecting: false,
        retryCount: 0,
        maxRetries: 7,
      } as const;
      const startingAgent = isNewSessionStarting(state, connection, "resuming", false) ? "Claude Code" : null;
      const { card } = sessionState({
        agent: "Claude Code",
        incompatible: false,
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
            acpWorkerState="resuming"
            trashedAt={null}
            archivedAt={null}
            snoozedUntil={null}
            dismissError={vi.fn()}
          />
          {card === "stopped" && (
            <StoppedCard
              start={{ state: "idle", respawn: async () => true }}
              agent="Claude Code"
              restartFailure={state.restartFailure}
              canRestart
              canSend
            />
          )}
        </>
      );
    }
    render(<Owner />);
    act(() => vi.advanceTimersByTime(30_000));
    fireEvent.click(screen.getByRole("button", { name: "Restart Claude Code" }));
    return {
      dispatch: (action: Action) => act(() => dispatch(action)),
      respond: (status: number, body: string) =>
        act(async () => respond({ ok: status < 400, status, text: () => Promise.resolve(body) })),
    };
  }
  const restartFailure = () => screen.queryByTestId("worker-stopped-restart-failure")?.textContent ?? null;

  it.each([
    [500, "restart spawn failed: boom"],
    // A 4xx can follow the stop too; the unmounted line is what says so.
    [409, "session changed during restart preflight; retry the restart"],
  ])("names a restart that failed with %i after its stop on the Stopped card", async (status, body) => {
    const owner = renderOwner();
    owner.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
    await owner.respond(status, body);
    expect(screen.queryByTestId("startup-wait-line")).toBeNull();
    expect(screen.getByRole("button", { name: "Start" })).toBeTruthy();
    expect(restartFailure()).toBe(
      `Restart failed: Server returned ${status}. ${body} Any message you sent was stopped. Send it again once Claude Code starts.`,
    );
  });

  it("tells the startup error banner to send again when the replacement fails before the restart answers", async () => {
    const owner = renderOwner();
    owner.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
    owner.dispatch(
      frame(3, { AgentStartupError: { message: 'Failed to start structured view agent "claude": boom' } }),
    );
    await owner.respond(500, "restart spawn failed: boom");
    expect(screen.getByTestId("startup-error-banner-sent-stopped").textContent).toContain(
      "Send it again once claude is ready.",
    );
    expect(restartFailure()).toBeNull();
  });

  it("leaves a refusal before the stop on the line, not on a later stop's card", async () => {
    const owner = renderOwner();
    await owner.respond(409, "worker_not_stopped: the previous worker has not finished stopping");
    expect(screen.getByTestId("startup-wait-restart-error").textContent).toContain("worker_not_stopped");
    // The user then stops the start themselves.
    owner.dispatch(frame(2, { Stopped: { reason: "user_stopped" } }));
    expect(screen.getByRole("button", { name: "Start" })).toBeTruthy();
    expect(restartFailure()).toBeNull();
  });

  it.each([
    ["says queued messages still go to the replacement", true, "Queued messages are sent once Claude Code is ready."],
    ["has no caption with nothing pending", false, ""],
  ])("Restart %s", (_label, queuedPending, description) => {
    vi.useFakeTimers();
    reducedMotion(true);
    render(
      <StartupWaitLine sessionId="s1" agent="Claude Code" queuedPending={queuedPending} canRestart restartEpoch={0} />,
    );
    act(() => vi.advanceTimersByTime(30_000));
    const describedBy = screen.getByRole("button", { name: "Restart Claude Code" }).getAttribute("aria-describedby");
    expect(describedBy ? document.getElementById(describedBy)?.textContent : "").toBe(description);
    expect(screen.queryByTestId("startup-wait-restart-cost")?.textContent ?? "").toBe(description);
  });
});

describe("SessionBanners Retry", () => {
  const frame = (seq: number, event: AcpEvent): Action => ({ kind: "frame", frame: { session_id: "s1", seq, event } });
  const FIRST =
    'Failed to start structured view agent "claude": acp client error: agent spawn failed: runner closed before Hello';
  const banner = () => screen.queryByTestId("startup-error-banner");
  const line = () => screen.queryByTestId("startup-wait-line");

  /** A Session that ran before and failed to start, owned as StructuredView owns it. */
  function renderFailed() {
    vi.useFakeTimers();
    let respond!: (res: unknown) => void;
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
    function Owner() {
      const [state, send] = useReducer(
        reducer,
        reducer(emptyAcpState(), frame(1, { AgentStartupError: { message: FIRST } })),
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
          startingAgent={isNewSessionStarting(state, connection, "running", true) ? "Claude Code" : null}
          canRestart
          onRestarted={(epoch, retriedError) => send({ kind: "restart_started", epoch, retriedError })}
          onRestartFailed={(epoch, message) => send({ kind: "restart_failed", epoch, message })}
          acpWorkerState="running"
          trashedAt={null}
          archivedAt={null}
          snoozedUntil={null}
          dismissError={vi.fn()}
        />
      );
    }
    render(<Owner />);
    return {
      dispatch: (action: Action) => act(() => dispatch(action)),
      respond: (status: number, body: string) =>
        act(async () => respond({ ok: status < 400, status, text: () => Promise.resolve(body) })),
    };
  }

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
        state={{ ...emptyAcpState(), queuedPrompts: [{ id: "q1", text: "hi", queuedAt: "2026-01-01T00:00:00Z" }] }}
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
});
