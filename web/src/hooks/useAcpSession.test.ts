// @vitest-environment jsdom

import { act, fireEvent, render as renderView, renderHook, waitFor, within } from "@testing-library/react";
import { createElement, useLayoutEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";

import { useCancelEscalation } from "../components/acp/useCancelEscalation";
import { BackgroundAgentsPanel } from "../components/acp/BackgroundAgentsPanel";
import { StopSession } from "../components/acp/subagents/StopSession";
import { emptyAcpState, nativeInputAvailable, type SubagentRecord, type PromptAttachmentInput } from "../lib/acpTypes";
import {
  PENDING_DONE_KEY_PREFIX,
  PENDING_KEY_PREFIX,
  QUEUE_CLEAR_PAUSE_KEY_PREFIX,
  STATE_TTL_MS,
  STORAGE_KEY_PREFIX,
  getLiveQueueCount,
} from "../lib/acpStateStorage";
import {
  listServerQueue,
  reportAcpInteraction,
  setSessionSnooze,
  WRITE_RECEIPT_DEADLINE_MS,
  type ServerQueuedPrompt,
} from "../lib/api";
import { RUNTIME_PROTOCOL_VERSION } from "../lib/generated/runtimeProtocol";
import { onSendFailure } from "../lib/sendFailure";
import { reportError } from "../lib/toastBus";
import type { SessionResponse } from "../lib/types";
import { cacheGet, cacheSet, loadPersistedState } from "./acpSession/stateCache";
import { ACP_DIAL_TIMEOUT_MS, ACP_MAX_RETRIES, ACP_WS_STALE_MS, acpRetryDelayMs } from "./acpSession/useAcpConnection";
import { RESUME_HIDDEN_MIN_MS } from "./domEvents";
import {
  FakeWebSocket,
  currentControlSnapshot,
  flushAsync,
  installAcpFakes,
  json,
  lastSocket,
  profileWrapper,
  sockets,
  type Call,
  type Route,
} from "./__tests__/acpHarness";
import { useQueuedCounts } from "./useAcpQueueCount";
import {
  clearAcpCache,
  pendingRowIds,
  pendingRowsChanged,
  reserveSendPlace,
  useAcpSession,
  type PromptSendOutcome,
} from "./useAcpSession";

vi.mock("../lib/api", async (importActual) => {
  const actual = await importActual<typeof import("../lib/api")>();
  return {
    ...actual,
    reportAcpInteraction: vi.fn(),
    listServerQueue: vi.fn(actual.listServerQueue),
    setSessionSnooze: vi.fn(actual.setSessionSnooze),
  };
});
vi.mock("../lib/toastBus", { spy: true });

type HookArgs = Parameters<typeof useAcpSession>;

let calls: Call[];

beforeEach(() => {
  localStorage.clear();
  clearAcpCache();
  calls = installAcpFakes();
});

afterEach(() => {
  Reflect.deleteProperty(document, "visibilityState");
  vi.useRealTimers();
  vi.unstubAllGlobals();
  clearAcpCache();
});

function render(...args: HookArgs) {
  return renderHook(() => useAcpSession(...args), { wrapper: profileWrapper });
}

async function openSessionWithReceipt(receipt: Parameters<typeof currentControlSnapshot>[1], ...args: HookArgs) {
  const hook = render(...args);
  await flushAsync();
  lastSocket().open();
  await flushAsync();
  lastSocket().message(currentControlSnapshot(hook.result.current.state, receipt));
  return hook;
}

async function openSession(...args: HookArgs) {
  return openSessionWithReceipt({ ready: true }, ...args);
}

const posts = (fragment: string) => calls.filter((c) => c.method === "POST" && c.url.includes(fragment));

describe("durable Stop during startup Retry", () => {
  it("retires the owning session's Retry only after a non-stopped row was seen", () => {
    const hook = renderHook(
      ({ stopped }: { stopped: boolean }) => useAcpSession("retry-stop", "running", null, null, undefined, stopped),
      { wrapper: profileWrapper, initialProps: { stopped: true } },
    );
    const firstEpoch = hook.result.current.state.restartEpoch;
    act(() => hook.result.current.markRestartStarted(firstEpoch, "first failure"));
    expect(hook.result.current.state.restartInFlight).toBe(true);
    hook.rerender({ stopped: false });
    expect(hook.result.current.state.restartInFlight).toBe(true);
    hook.rerender({ stopped: true });
    expect(hook.result.current.state.restartInFlight).toBe(false);
    expect(hook.result.current.state.workerStopped).toBe(true);
    const nextEpoch = hook.result.current.state.restartEpoch;
    act(() => hook.result.current.markRestartStarted(nextEpoch, "next failure"));
    expect(hook.result.current.state.restartInFlight).toBe(true);
    hook.rerender({ stopped: true });
    expect(hook.result.current.state.restartInFlight).toBe(true);
    hook.rerender({ stopped: false });
    hook.rerender({ stopped: true });
    expect(hook.result.current.state.restartInFlight).toBe(false);
    expect(hook.result.current.state.restartEpoch).toBe(nextEpoch + 1);
    hook.unmount();
  });

  it.each(["same", "replacement"] as const)("does not settle a pending Retry on socket close: %s", async (change) => {
    const confirmed = { id: 1, runtimeEpoch: "A", confirmed: true };
    const hook = renderHook(
      ({ stopped }: { stopped: boolean }) =>
        useAcpSession(
          "retry-stop-pending",
          stopped ? "absent" : "resuming",
          null,
          null,
          undefined,
          stopped,
          "A",
          stopped ? confirmed : undefined,
          7,
        ),
      { wrapper: profileWrapper, initialProps: { stopped: false } },
    );
    await flushAsync();
    lastSocket().open();
    await flushAsync();
    const pending = currentControlSnapshot(hook.result.current.state, { ready: false, wakeEligible: true }, 1);
    pending.state.establishment_revision = Array<number>(32).fill(1);
    lastSocket().message(pending);
    await flushAsync();
    const firstEpoch = hook.result.current.state.restartEpoch;
    act(() => hook.result.current.markRestartStarted(firstEpoch, "startup failed"));
    hook.rerender({ stopped: true });
    expect(hook.result.current.state.restartInFlight).toBe(true);
    lastSocket().drop();
    expect(hook.result.current.state.nativeSnapshotSeq).toBeNull();
    expect(hook.result.current.state.restartInFlight).toBe(true);
    expect(hook.result.current.state.restartEpoch).toBe(firstEpoch);

    act(() => hook.result.current.manualReconnect());
    await flushAsync();
    lastSocket().open();
    await flushAsync();
    const current = currentControlSnapshot(hook.result.current.state, { ready: false, wakeEligible: true }, 2);
    current.state.establishment_revision = Array<number>(32).fill(change === "same" ? 1 : 2);
    lastSocket().message(current);
    await flushAsync();
    expect(hook.result.current.state.restartInFlight).toBe(true);
    const settled = currentControlSnapshot(hook.result.current.state, { ready: false, wakeEligible: false }, 3);
    settled.state.establishment_revision = null;
    lastSocket().message(settled);
    await flushAsync();
    expect(hook.result.current.state.restartInFlight).toBe(change !== "same");
    expect(hook.result.current.state.workerStopped).toBe(change === "same");
    hook.unmount();
  });
});

describe("Original decision authority", () => {
  it.each(["approval", "elicitation"] as const)(
    "rechecks %s authority when an edited or held request submits",
    async (kind) => {
      calls = installAcpFakes(({ method }) => (method === "POST" ? new Response(null, { status: 204 }) : undefined));
      const { result } = await openSessionWithReceipt({ ready: false }, "original-decision");
      const snapshot = currentControlSnapshot(result.current.state, { ready: false });
      snapshot.state.original_decision_nonces = ["original"];
      lastSocket().message(snapshot);
      await flushAsync();
      const submit = (nonce: string) =>
        kind === "approval"
          ? result.current.resolveApproval(nonce, "Allow")
          : result.current.resolveElicitation(nonce, { action: "cancel" });
      expect(nativeInputAvailable(result.current.state)).toBe(false);
      await act(async () => {
        await expect(submit("historical")).rejects.toThrow();
      });
      expect(posts("/acp/approvals/")).toHaveLength(0);
      expect(posts("/acp/elicitations/")).toHaveLength(0);
      await act(async () => {
        await submit("original");
      });
      expect(posts(kind === "approval" ? "/acp/approvals/" : "/acp/elicitations/")).toHaveLength(1);
      lastSocket().message(currentControlSnapshot(result.current.state, { ready: false }));
      await flushAsync();
      await act(async () => {
        await expect(submit("original")).rejects.toThrow();
      });
      expect(posts(kind === "approval" ? "/acp/approvals/" : "/acp/elicitations/")).toHaveLength(1);
    },
  );
});

describe("reconnect (#1130)", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    FakeWebSocket.closeFiresOnClose = true;
  });

  it("backs off after a close, then resets once a socket opens", async () => {
    const { result } = render("sess-1");
    await flushAsync();
    sockets[0]!.drop();
    expect(result.current).toMatchObject({ reconnecting: true, retryCount: 1 });

    await act(() => vi.advanceTimersByTimeAsync(acpRetryDelayMs(1)));
    await flushAsync();
    expect(sockets).toHaveLength(2);
    sockets[1]!.open();
    expect(result.current).toMatchObject({ reconnecting: false, retryCount: 0 });
  });

  it("stops after the retry limit and dials again on manualReconnect", async () => {
    const { result } = render("sess-2");
    await flushAsync();
    for (let attempt = 1; attempt <= ACP_MAX_RETRIES; attempt++) {
      lastSocket().drop();
      if (attempt < ACP_MAX_RETRIES) {
        await act(() => vi.advanceTimersByTimeAsync(acpRetryDelayMs(attempt)));
        await flushAsync();
      }
    }
    lastSocket().drop();
    expect(result.current).toMatchObject({ reconnecting: false, retryCount: ACP_MAX_RETRIES });

    const before = sockets.length;
    act(() => result.current.manualReconnect());
    await flushAsync();
    expect(sockets).toHaveLength(before + 1);
    expect(result.current.retryCount).toBe(0);
  });

  it("dials with the protocol version", async () => {
    render("sess-protocol");
    await flushAsync();
    expect(new URL(lastSocket().url).searchParams.get("protocol")).toBe(String(RUNTIME_PROTOCOL_VERSION));
  });

  it.each([
    ["an older hello", { kind: "protocol", version: RUNTIME_PROTOCOL_VERSION - 1 }],
    ["a legacy snapshot first", { kind: "reduced_state", state: { background_tasks: ["legacy"] } }],
  ])("refuses a peer that opens with %s", async (_name, first) => {
    FakeWebSocket.closeFiresOnClose = true;
    const { result } = render("sess-peer-mismatch");
    await flushAsync();
    lastSocket().openRaw();
    lastSocket().message(first);
    await flushAsync();
    expect(result.current.status).not.toBe("open");
    expect(result.current.hasEverOpened).toBe(false);
    expect(result.current.state.backgroundTasks ?? []).toEqual([]);
    expect(lastSocket().readyState).toBe(FakeWebSocket.CLOSED);
  });

  it("drops a replay response that lands after the dial timeout and a newer socket row", async () => {
    const row = { id: "row-1", kind: "user_prompt", at: "t" };
    const pending: Array<() => void> = [];
    calls = installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const rows = url.includes("view=rows") ? [{ ...row, text: "stale" }] : [];
      return new Promise<Response>((resolve) => {
        pending.push(() => resolve(json({ frames: [], rows, lost: false, highest_seq: 1, next_cursor: 1 })));
      });
    });
    const { result } = render("sess-late-replay");
    await flushAsync();
    await act(() => vi.advanceTimersByTimeAsync(ACP_DIAL_TIMEOUT_MS));
    await flushAsync();
    expect(sockets).toHaveLength(1);
    sockets[0]!.open();
    sockets[0]!.message({ kind: "transcript_delta", delta: { Append: { ...row, text: "fresh" } } });
    expect(result.current.state.activity).toMatchObject([{ id: "row-1", text: "fresh" }]);

    pending.forEach((release) => release());
    await flushAsync();
    expect(result.current.state.activity).toMatchObject([{ id: "row-1", text: "fresh" }]);
  });

  it("abandons a socket stuck connecting and backs off", async () => {
    const { result } = render("sess-hung-connect");
    await flushAsync();
    await act(() => vi.advanceTimersByTimeAsync(ACP_DIAL_TIMEOUT_MS));
    expect(sockets[0]!.readyState).toBe(FakeWebSocket.CLOSED);
    expect(result.current).toMatchObject({ reconnecting: true, retryCount: 1 });
    await act(() => vi.advanceTimersByTimeAsync(acpRetryDelayMs(1)));
    await flushAsync();
    expect(sockets).toHaveLength(2);
  });

  it.each([
    ["OPEN", true],
    ["CONNECTING", false],
  ])("redials a socket still %s when the page returns from a long hide", async (_state, openFirst) => {
    if (openFirst) await openSession("sess-resume-open");
    else {
      render("sess-resume-connecting");
      await flushAsync();
    }
    const before = sockets.length;
    const first = lastSocket();
    act(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
      document.dispatchEvent(new Event("visibilitychange"));
      vi.advanceTimersByTime(RESUME_HIDDEN_MIN_MS);
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await flushAsync();
    expect(first.readyState).toBe(FakeWebSocket.CLOSED);
    expect(sockets.length).toBe(before + 1);
  });

  it("redials on pageshow after a pagehide without a visibilitychange", async () => {
    await openSession("sess-resume-pagehide");
    const first = lastSocket();
    act(() => {
      window.dispatchEvent(new Event("pagehide"));
      vi.advanceTimersByTime(RESUME_HIDDEN_MIN_MS);
      window.dispatchEvent(new Event("pageshow"));
    });
    await flushAsync();
    expect(first.readyState).toBe(FakeWebSocket.CLOSED);
    expect(sockets).toHaveLength(2);
  });

  it("keeps an OPEN socket through a short hide", async () => {
    await openSession("sess-resume-short");
    const first = lastSocket();
    act(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
      document.dispatchEvent(new Event("visibilitychange"));
      vi.advanceTimersByTime(RESUME_HIDDEN_MIN_MS - 1);
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await flushAsync();
    expect(first.readyState).toBe(FakeWebSocket.OPEN);
    expect(sockets).toHaveLength(1);
  });

  it("does not show a stale retry count while redialing after resume", async () => {
    const { result } = render("sess-resume");
    await flushAsync();
    sockets[0]!.drop();
    expect(result.current.reconnecting).toBe(true);
    act(() => {
      document.dispatchEvent(new Event("visibilitychange"));
    });
    expect(result.current).toMatchObject({ reconnecting: false, retryCount: 0, status: "connecting" });
  });
});

describe("liveness watchdog (#2287)", () => {
  beforeEach(() => vi.useFakeTimers());

  it("redials a stale OPEN socket", async () => {
    await openSession("sess-zombie");
    await act(() => vi.advanceTimersByTimeAsync(ACP_WS_STALE_MS + 15000));
    await flushAsync();
    expect(sockets[0]!.readyState).toBe(FakeWebSocket.CLOSED);
    expect(sockets.length).toBeGreaterThanOrEqual(2);
  });

  it("leaves a socket alone while heartbeats arrive", async () => {
    await openSession("sess-alive");
    for (let i = 0; i < 4; i++) {
      await act(() => vi.advanceTimersByTimeAsync(30000));
      sockets[0]!.message({ kind: "heartbeat" });
    }
    await flushAsync();
    expect(sockets).toHaveLength(1);
    expect(sockets[0]!.readyState).toBe(FakeWebSocket.OPEN);
  });
});

describe("persisted state hydration", () => {
  it.each([
    ["resumes from a persisted lastSeq", 0, 4242],
    ["ignores an entry older than the TTL", STATE_TTL_MS + 1000, 0],
  ])("%s", async (_label, age, since) => {
    const state = { ...emptyAcpState(), lastSeq: 4242 };
    localStorage.setItem(`${STORAGE_KEY_PREFIX}sess`, JSON.stringify({ savedAt: Date.now() - age, state }));
    const replay = json({ frames: [], lost: false, highest_seq: since });
    installAcpFakes(({ url }) => (url.includes("/acp/replay") ? replay.clone() : undefined));
    render("sess");
    await flushAsync();
    expect(sockets).toHaveLength(1);
    const params = new URL(sockets[0]!.url).searchParams;
    expect(params.get("since")).toBe(String(since));
    expect(params.has("projection")).toBe(false);
    expect(params.has("frames")).toBe(false);
  });

  it("reports no snapshot for cached pending state until each dial's first reduced_state", async () => {
    const sid = "sess-snapshot-gate";
    const elicitation = {
      mode: "url" as const,
      nonce: "n1",
      message: "Sign in",
      url: "https://auth.example.com/",
      elicitation_id: "el-1",
      requested_at: "2026-01-01T00:00:00Z",
      resolved: null,
    };
    cacheSet(sid, { ...emptyAcpState(), lastSeq: 3, pendingElicitations: [elicitation] });
    vi.useFakeTimers();
    FakeWebSocket.closeFiresOnClose = true;
    const snapshot = {
      kind: "reduced_state",
      seq: 3,
      state: {
        agent: "claude",
        model: "m",
        mode: "default",
        current_plan: null,
        in_flight_tool: null,
        pending_approvals: [],
        pending_elicitations: [],
        thinking: null,
        rate_limit: null,
        available_commands: [],
        available_modes: [],
        current_mode_id: null,
        turn_active: false,
        cancelling: false,
        compacting: false,
      },
    };
    const { result } = render(sid);
    await flushAsync();
    sockets[0]!.open();
    expect(result.current.state.pendingElicitations).toHaveLength(1);
    expect(result.current.snapshotSeen).toBe(false);

    sockets[0]!.message(snapshot);
    expect(result.current.snapshotSeen).toBe(true);
    expect(result.current.state.pendingElicitations).toHaveLength(0);

    sockets[0]!.drop();
    expect(result.current.snapshotSeen).toBe(false);
    await act(() => vi.advanceTimersByTimeAsync(acpRetryDelayMs(1)));
    await flushAsync();
    sockets[1]!.open();
    expect(result.current.snapshotSeen).toBe(false);
    sockets[1]!.message(snapshot);
    expect(result.current.snapshotSeen).toBe(true);

    sockets[1]!.message({ kind: "lagged", skipped: 2 });
    expect(result.current.snapshotSeen).toBe(false);
    sockets[1]!.message(snapshot);
    expect(result.current.snapshotSeen).toBe(true);
  });
});

describe("bounded reset snapshot (#6787)", () => {
  const row = (id: string) => ({ id, kind: "user_prompt" as const, at: "t", text: id });
  const ids = (r: { current: { state: { activity: { id: string }[] } } }) => r.current.state.activity.map((a) => a.id);
  const cached = (sid: string, lastSeq: number, activity: ReturnType<typeof row>[]) =>
    localStorage.setItem(
      `${STORAGE_KEY_PREFIX}${sid}`,
      JSON.stringify({
        savedAt: Date.now(),
        state: { ...emptyAcpState(), lastSeq, oldestSeq: 1, activity: activity.map((r) => ({ ...r })) },
      }),
    );
  const snapshot = (rows: string[], seq: number, baseSeq: number, hasMoreHistory: boolean) => ({
    kind: "transcript_snapshot",
    rows: rows.map(row),
    seq,
    base_seq: baseSeq,
    has_more_history: hasMoreHistory,
  });
  // The tail request is the only `before=` rows read on a dial that starts from a cached cursor.
  const tailFake = (tailIds: string[], failTail: "reject" | false = false) => {
    const tailCalls: string[] = [];
    installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const params = new URL(url, "http://x").searchParams;
      const rows = params.get("view") === "rows";
      if (params.has("before")) {
        tailCalls.push(url);
        if (failTail) throw new TypeError("network down");
      }
      return json({
        frames: [],
        rows: rows && params.has("before") ? tailIds.map(row) : [],
        lost: false,
        highest_seq: params.has("before") ? 2000 : 100,
        next_cursor: params.has("before") ? 1500 : 100,
        has_more: params.has("before"),
      });
    });
    return tailCalls;
  };

  it("drops the stale cached rows and reloads the tail when history is bounded", async () => {
    cached("sess-bounded", 100, [row("old-1"), row("old-2")]);
    const tailCalls = tailFake(["tail-1", "snap-1"]);
    const { result } = await openSession("sess-bounded");
    expect(ids(result)).toEqual(["old-1", "old-2"]);
    tailCalls.length = 0;

    lastSocket().message(snapshot(["snap-1", "snap-2"], 2000, 1900, true));
    await vi.waitFor(async () => {
      await flushAsync();
      expect(ids(result)).toEqual(["tail-1", "snap-1", "snap-2"]);
    });
    expect(tailCalls.length).toBeGreaterThan(0);
    expect(result.current.state.oldestSeq).toBe(1500);
    expect(result.current.hasMoreOlder).toBe(true);
  });

  it("keeps the snapshot, with base_seq as the older-page hint, when the tail request rejects", async () => {
    cached("sess-bounded-reject", 100, [row("old-1")]);
    tailFake([], "reject");
    const { result } = await openSession("sess-bounded-reject");

    lastSocket().message(snapshot(["snap-1", "snap-2"], 2000, 1900, true));
    await vi.waitFor(async () => {
      await flushAsync();
      expect(ids(result)).toEqual(["snap-1", "snap-2"]);
    });
    expect(result.current.state.oldestSeq).toBe(1901);
    expect(result.current.hasMoreOlder).toBe(true);
  });

  it("leaves sparse snapshot rows to paging when the tail scan began below the snapshot head", async () => {
    cached("sess-sparse-tail", 100, [row("old-1")]);
    installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const params = new URL(url, "http://x").searchParams;
      const tail = params.has("before");
      return json({
        frames: [],
        rows: tail && params.get("view") === "rows" ? [row("tail-1"), row("tail-2")] : [],
        lost: false,
        highest_seq: tail ? 2600 : 100,
        next_cursor: tail ? 2401 : 100,
        has_more: tail,
      });
    });
    const { result } = await openSession("sess-sparse-tail");

    lastSocket().message(snapshot(["snap-1", "snap-2"], 2500, 2000, true));
    await vi.waitFor(async () => {
      await flushAsync();
      expect(ids(result)).toEqual(["tail-1", "tail-2"]);
    });
    expect(result.current.state.oldestSeq).toBe(2401);
  });

  it("takes the older cursor and has_more from the rows response, not the frames response", async () => {
    cached("sess-split-cursor", 100, [row("old-1")]);
    installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const params = new URL(url, "http://x").searchParams;
      const tail = params.has("before");
      const rows = params.get("view") === "rows";
      return json({
        frames: [],
        rows: tail && rows ? [row("tail-1")] : [],
        lost: false,
        highest_seq: tail ? 2000 : 100,
        next_cursor: tail ? (rows ? 1800 : 1500) : 100,
        has_more: tail && !rows,
      });
    });
    const { result } = await openSession("sess-split-cursor");

    lastSocket().message(snapshot(["tail-1", "snap-1"], 2000, 1900, true));
    await vi.waitFor(async () => {
      await flushAsync();
      expect(ids(result)).toEqual(["tail-1", "snap-1"]);
    });
    expect(result.current.state.oldestSeq).toBe(1800);
    expect(result.current.hasMoreOlder).toBe(false);
  });

  it("keeps the rows held when the snapshot is not a bounded reset", async () => {
    cached("sess-resume", 100, [row("old-1"), row("old-2")]);
    const tailCalls = tailFake(["tail-1"]);
    const { result } = await openSession("sess-resume");
    expect(new URL(lastSocket().url).searchParams.get("since")).toBe("100");
    tailCalls.length = 0;

    lastSocket().message(snapshot(["old-2", "new-1"], 110, 100, false));
    await flushAsync();
    expect(ids(result)).toEqual(["old-1", "old-2", "new-1"]);
    expect(tailCalls).toHaveLength(0);
    expect(result.current.state.oldestSeq).toBe(1);
  });
});

describe("recent-first cold open + loadOlder (#2236)", () => {
  const prompt = (seq: number) => ({ session_id: "sess-rf", seq, event: { UserPromptSent: { text: `p${seq}` } } });
  const page = (seqs: number[], next: number | null, hasMore: boolean) => {
    const frames = seqs.map(prompt);
    const rows = seqs.map((seq) => ({ id: `user-seq-${seq}`, kind: "user_prompt", at: "t", text: `p${seq}` }));
    return json({ frames, rows, lost: false, highest_seq: 10, next_cursor: next, has_more: hasMore });
  };
  const caps = {
    session_id: "sess-rf",
    seq: 1,
    event: { PromptCapabilities: { image: true, audio: false, embedded_context: true } },
  };
  const replay: Route = ({ url }) => {
    if (!url.includes("/acp/replay")) return undefined;
    const before = Number(new URL(url, "http://x").searchParams.get("before") ?? NaN);
    if (before <= 10) return page([2, 3, 4, 5], 2, false);
    if (before > 10) return page([6, 7, 8, 9, 10], 6, true);
    return json({ frames: [caps], rows: [], lost: false, highest_seq: 10, next_cursor: 1, has_more: true });
  };
  const ids = (seqs: number[]) => seqs.map((s) => `user-seq-${s}`);

  it("renders the tail, backfills the handshake, then prepends older history", async () => {
    installAcpFakes(replay);
    const { result } = render("sess-rf");
    await flushAsync();
    expect(result.current.state.activity.map((r) => r.id)).toEqual(ids([6, 7, 8, 9, 10]));
    expect(result.current.hasMoreOlder).toBe(true);
    expect(result.current.state.promptCapabilities).toEqual({
      image: true,
      audio: false,
      embeddedContext: true,
      steering: false,
    });
    expect(result.current.state.oldestSeq).toBe(6);

    await act(() => result.current.loadOlder());
    expect(result.current.state.activity.map((r) => r.id)).toEqual(ids([2, 3, 4, 5, 6, 7, 8, 9, 10]));
    expect(result.current.state.oldestSeq).toBe(2);
    expect(result.current.hasMoreOlder).toBe(false);
  });

  it("drops stale rows, control state and cursor when the socket reports the cursor outside retained history", async () => {
    vi.useFakeTimers();
    FakeWebSocket.closeFiresOnClose = true;
    const staleRow = { id: "stale-row", kind: "user_prompt", at: "t", text: "stale" } as const;
    cacheSet("sess-cursor-lost", {
      ...emptyAcpState(),
      lastSeq: 900,
      oldestSeq: 40,
      activity: [staleRow],
    });
    let hangForward = false;
    let hungForwardRequests = 0;
    const tailCalls: string[] = [];
    installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const params = new URL(url, "http://x").searchParams;
      const rows = params.get("view") === "rows";
      if (params.has("since")) {
        if (hangForward) {
          hungForwardRequests += 1;
          return new Promise<Response>(() => {});
        }
        return json({ frames: [], rows: rows ? [] : null, lost: false, highest_seq: 900 });
      }
      if (rows) tailCalls.push(url);
      return json({
        frames: [],
        rows: rows ? [{ id: "tail-row", kind: "user_prompt", at: "t", text: "tail" }] : null,
        lost: false,
        highest_seq: 50,
        next_cursor: 1,
        has_more: false,
      });
    });
    const { result } = await openSession("sess-cursor-lost");
    lastSocket().message({
      kind: "reduced_state",
      seq: 900,
      state: {
        agent: "claude",
        model: "test-model",
        mode: "default",
        current_plan: null,
        in_flight_tool: null,
        pending_approvals: [],
        pending_elicitations: [],
        thinking: null,
        rate_limit: null,
        available_commands: [],
        available_modes: [],
        current_mode_id: null,
        turn_active: true,
        cancelling: false,
        compacting: false,
      },
    });
    hangForward = true;
    lastSocket().message({ kind: "lagged", skipped: 3 });
    await vi.waitFor(() => expect(hungForwardRequests).toBeGreaterThan(0));
    await flushAsync();
    expect(result.current.state).toMatchObject({ lagged: true, turnActive: true });
    expect(result.current.state.activity.map((r) => r.id)).toEqual(["stale-row"]);

    lastSocket().message({ kind: "cursor_outside_retained_history", since: 900 });
    await vi.waitFor(async () => {
      await flushAsync();
      expect(result.current.state.activity.map((r) => r.id)).toEqual(["tail-row"]);
    });
    expect(tailCalls).toHaveLength(1);
    expect(result.current.state).toMatchObject({ lagged: false, turnActive: false });
    expect(result.current.state.activity.map((r) => r.id)).toEqual(["tail-row"]);

    hangForward = false;
    lastSocket().drop();
    await act(() => vi.advanceTimersByTimeAsync(acpRetryDelayMs(1)));
    await flushAsync();
    expect(lastSocket().url).toContain("/acp/ws?since=50&handoffs=1&");
  });

  it("keeps a live retry when lag recovery's page, read before it, arrives after it", async () => {
    const sid = "sess-lag-retry";
    const prompt = { id: "p1", kind: "user_prompt", at: "t", text: "lost" } as const;
    const handoff_failure = { outcome: "refused", reason: "worker gone", attempt: 4 } as const;
    const first = { ...prompt, prompt_seq: 4, handoff_failure };
    cacheSet(sid, { ...emptyAcpState(), lastSeq: 5, oldestSeq: 1 });
    const release = Promise.withResolvers<void>();
    let lagging = false;
    let heldRequests = 0;
    installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const rows = new URL(url, "http://x").searchParams.get("view") === "rows" ? [first] : null;
      const page = json({ frames: [], rows, lost: false, highest_seq: 5 });
      if (!lagging) return page;
      heldRequests += 1;
      return release.promise.then(() => page);
    });
    const { result } = await openSession(sid);
    const shown = () => result.current.state.activity.map((r) => [r.promptSeq, r.notSent]);
    await vi.waitFor(() => expect(shown()).toEqual([[4, true]]));

    const event = { PromptHandoffFailed: { row_id: "p1", failure: handoff_failure } };
    lastSocket().message({ session_id: sid, seq: 5, event });
    lagging = true;
    lastSocket().message({ kind: "lagged", skipped: 3 });
    await vi.waitFor(() => expect(heldRequests).toBe(2));
    const retried = { ...prompt, prompt_seq: 60 };
    lastSocket().message({ kind: "transcript_delta", seq: 60, delta: { Patch: { id: "p1", row: retried } } });
    expect(shown()).toEqual([[60, undefined]]);

    release.resolve();
    await vi.waitFor(() => expect(result.current.state.lagged).toBe(false));
    expect(shown()).toEqual([[60, undefined]]);
  });

  it("drops an older page still in flight when the cursor reset reloads the tail", async () => {
    let releaseOlder: (res: Response) => void = () => {};
    let olderStarted = false;
    let lost = false;
    installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const params = new URL(url, "http://x").searchParams;
      if (params.get("view") !== "rows")
        return json({
          frames: [],
          rows: null,
          lost: false,
          highest_seq: 10,
          next_cursor: lost ? 40 : 6,
          has_more: true,
        });
      if (params.get("before") === "6") {
        olderStarted = true;
        return new Promise<Response>((resolve) => (releaseOlder = resolve));
      }
      if (!lost) return page([6, 7, 8, 9, 10], 6, true);
      return json({
        frames: [],
        rows: [{ id: "new-tail", kind: "user_prompt", at: "t", text: "new" }],
        lost: false,
        highest_seq: 50,
        next_cursor: 40,
        has_more: true,
      });
    });
    const { result } = await openSession("sess-rf");
    expect(result.current.state.oldestSeq).toBe(6);

    let older: Promise<void> = Promise.resolve();
    act(() => {
      older = result.current.loadOlder();
    });
    await vi.waitFor(() => expect(olderStarted).toBe(true));
    expect(result.current.loadingOlder).toBe(true);

    lost = true;
    lastSocket().message({
      kind: "cursor_outside_retained_history",
      since: 900,
    });
    await vi.waitFor(() => expect(result.current.state.activity.map((r) => r.id)).toEqual(["new-tail"]));
    expect(result.current.loadingOlder).toBe(false);

    await act(async () => {
      releaseOlder(page([2, 3, 4, 5], 2, false));
      await older;
    });
    expect(result.current.state.activity.map((r) => r.id)).toEqual(["new-tail"]);
    expect(result.current.state.oldestSeq).toBe(40);
    expect(result.current.hasMoreOlder).toBe(true);
  });

  describe("snapshot after a lost cursor", () => {
    const row = (id: string) => ({ id, kind: "user_prompt", at: "t", text: id });
    const ids = (r: { current: { state: { activity: { id: string }[] } } }) =>
      r.current.state.activity.map((a) => a.id);

    type TailFailure = "none" | "not-ok";

    type TailShape = { rows?: string[]; rowsHead?: number; framesHead?: number };

    async function setup(initialFailure: TailFailure = "none", shape: TailShape = {}) {
      const { rows: tailIds = ["t2"], rowsHead = 50, framesHead = 50 } = shape;
      let failure = initialFailure;
      let lost = false;
      let tailStarted = false;
      let releaseTail: () => void = () => {};
      const gate = new Promise<void>((resolve) => (releaseTail = resolve));
      let gateTail = false;
      installAcpFakes(({ url }) => {
        if (!url.includes("/acp/replay")) return undefined;
        const params = new URL(url, "http://x").searchParams;
        const rows = params.get("view") === "rows";
        if (!lost) return json({ frames: [], rows: rows ? [] : null, lost: false, highest_seq: 1 });
        const body = () => {
          if (failure === "not-ok") return new Response("boom", { status: 500 });
          return json({
            frames: [],
            rows: rows ? tailIds.map(row) : null,
            lost: false,
            highest_seq: rows ? rowsHead : framesHead,
            next_cursor: 40,
            has_more: false,
          });
        };
        if (!gateTail) return body();
        tailStarted = true;
        return gate.then(body);
      });
      const hook = await openSession("sess-snap");
      const loseCursor = async (hold: boolean) => {
        lost = true;
        gateTail = hold;
        lastSocket().message({ kind: "cursor_outside_retained_history", since: 900 });
        if (hold) await vi.waitFor(() => expect(tailStarted).toBe(true));
      };
      return { ...hook, loseCursor, releaseTail: () => releaseTail(), setFailure: (f: TailFailure) => (failure = f) };
    }

    it("keeps the tail copy of a row when the snapshot was read before the tail head", async () => {
      const { result, loseCursor } = await setup();
      await loseCursor(false);
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2"]));

      lastSocket().message({
        kind: "transcript_snapshot",
        seq: 45,
        rows: [{ ...row("t2"), text: "partial" }, row("t3")],
      });
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2", "t3"]));
      expect(result.current.state.activity[0]!.text).toBe("t2");
    });

    it("lets a snapshot read after the tail head win and appends newer rows", async () => {
      const { result, loseCursor } = await setup();
      await loseCursor(false);
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2"]));

      lastSocket().message({
        kind: "transcript_snapshot",
        seq: 55,
        rows: [{ ...row("t2"), text: "newer" }, row("t3")],
      });
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2", "t3"]));
      expect(result.current.state.activity[0]!.text).toBe("newer");
    });

    it("places a held snapshot around the tail, rows newer than the tail rows head after it", async () => {
      const { result, loseCursor, releaseTail } = await setup();
      await loseCursor(true);

      lastSocket().message({ kind: "transcript_snapshot", rows: [row("t1"), row("t2"), row("t3")] });
      lastSocket().message({ kind: "transcript_delta", seq: 51, delta: { Append: row("live") } });
      await flushAsync();
      expect(ids(result)).toEqual([]);

      releaseTail();
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2", "t3", "live"]));
    });

    it("drops held deltas the tail already covers and applies the newer ones", async () => {
      const { result, loseCursor, releaseTail } = await setup("none", { rows: ["t2", "covered"] });
      await loseCursor(true);

      lastSocket().message({
        kind: "transcript_delta",
        seq: 50,
        delta: { Append: { ...row("covered"), text: "stale" } },
      });
      lastSocket().message({ kind: "transcript_delta", seq: 51, delta: { Append: row("newer") } });
      await flushAsync();
      expect(ids(result)).toEqual([]);

      releaseTail();
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2", "covered", "newer"]));
      expect(JSON.stringify(result.current.state.activity)).not.toContain("stale");
    });

    it("applies a held delta past the rows head even when the frames head covers it", async () => {
      const { result, loseCursor, releaseTail } = await setup("none", { rowsHead: 49, framesHead: 50 });
      await loseCursor(true);

      lastSocket().message({ kind: "transcript_delta", seq: 50, delta: { Append: row("missed") } });
      await flushAsync();

      releaseTail();
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2", "missed"]));
    });

    it("keeps every held delta when the snapshot fallback applies", async () => {
      const { result, loseCursor, releaseTail } = await setup("not-ok");
      await loseCursor(true);

      lastSocket().message({ kind: "transcript_snapshot", rows: [row("t1"), row("t2")] });
      lastSocket().message({ kind: "transcript_delta", seq: 50, delta: { Append: row("old") } });
      lastSocket().message({ kind: "transcript_delta", seq: 51, delta: { Append: row("newer") } });
      await flushAsync();

      releaseTail();
      await vi.waitFor(() => expect(ids(result)).toEqual(["t1", "t2", "old", "newer"]));
    });

    it("applies a late snapshot when a second recovery's tail fails after a first one succeeded", async () => {
      const { result, loseCursor, setFailure } = await setup();
      await loseCursor(false);
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2"]));

      setFailure("not-ok");
      await loseCursor(false);
      await flushAsync();

      lastSocket().message({ kind: "transcript_snapshot", rows: [row("t1"), row("t2"), row("t3")] });
      await vi.waitFor(() => expect(ids(result)).toEqual(["t1", "t2", "t3"]));
    });
  });

  describe("lost-cursor recovery stalls", () => {
    const row = (id: string) => ({ id, kind: "user_prompt", at: "t", text: id });
    const ids = (r: { current: { state: { activity: { id: string }[] } } }) =>
      r.current.state.activity.map((a) => a.id);

    // Requests matching `hang` stay pending until their signal aborts, like a stalled fetch.
    async function setup(hang: "tail" | "handshake") {
      let lost = false;
      let hung = 0;
      installAcpFakes(({ url }) => {
        if (!url.includes("/acp/replay")) return undefined;
        const params = new URL(url, "http://x").searchParams;
        const rows = params.get("view") === "rows";
        if (!lost) return json({ frames: [], rows: rows ? [] : null, lost: false, highest_seq: 1 });
        return json({
          frames: [],
          rows: rows ? [row("t2")] : null,
          lost: false,
          highest_seq: 50,
          next_cursor: 40,
          has_more: true,
        });
      });
      const inner = fetch;
      vi.stubGlobal("fetch", (input: RequestInfo | URL, init?: RequestInit) => {
        const params = new URL(String(input), "http://x").searchParams;
        const stalled = hang === "tail" ? params.has("before") : params.get("since") === "0";
        if (!lost || !stalled) return inner(input, init);
        hung += 1;
        return new Promise<Response>((_, reject) =>
          init?.signal?.addEventListener("abort", () => reject(init.signal?.reason)),
        );
      });
      const hook = await openSession("sess-stall");
      const loseCursor = () => {
        lost = true;
        lastSocket().message({ kind: "cursor_outside_retained_history", since: 900 });
      };
      return { ...hook, loseCursor, hung: () => hung };
    }

    it("applies a live delta once the tail commits while the handshake is still pending", async () => {
      const { result, loseCursor, hung } = await setup("handshake");
      loseCursor();
      await vi.waitFor(() => expect(hung()).toBe(1));
      expect(ids(result)).toEqual(["t2"]);

      lastSocket().message({ kind: "transcript_delta", delta: { Append: row("live") } });
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2", "live"]));
    });

    it("applies the snapshot fallback and held deltas when the tail request stalls past the timeout", async () => {
      vi.useFakeTimers();
      const { result, loseCursor, hung } = await setup("tail");
      loseCursor();
      await flushAsync();
      expect(hung()).toBeGreaterThan(0);

      lastSocket().message({ kind: "transcript_snapshot", rows: [row("t1"), row("t2")] });
      lastSocket().message({ kind: "transcript_delta", delta: { Append: row("live") } });
      await flushAsync();
      expect(ids(result)).toEqual([]);

      await act(() => vi.advanceTimersByTimeAsync(ACP_DIAL_TIMEOUT_MS));
      await flushAsync();
      expect(ids(result)).toEqual(["t1", "t2", "live"]);
    });
  });
});

describe("persist flush on cleanup", () => {
  const storedKey = (id: string) => `${STORAGE_KEY_PREFIX}${id}`;
  const seed = (id: string) => cacheSet(id, { ...emptyAcpState(), lastSeq: 7 });

  it("writes pending state on unmount, before the throttle expires", async () => {
    installAcpFakes();
    seed("sess-unmount");
    const { unmount } = render("sess-unmount");
    await flushAsync();
    expect(localStorage.getItem(storedKey("sess-unmount"))).toBeNull();
    unmount();
    expect(JSON.parse(localStorage.getItem(storedKey("sess-unmount"))!).state.lastSeq).toBe(7);
  });

  it("persists a queue confirmation at once, so another window cannot read the row as unconfirmed", async () => {
    const id = "sess-confirm";
    const queuedAt = "2026-01-01T00:00:00.000Z";
    installAcpFakes(({ url, method }) =>
      url.endsWith("/queue") && method === "POST"
        ? json({ id: "u1", seq: 1, text: "u1", created_at: queuedAt })
        : undefined,
    );
    cacheSet(id, { ...emptyAcpState(), queuedPrompts: [{ id: "u1", text: "u1", queuedAt, pending: true }] });
    installAcpFakes(({ url, method }) =>
      method === "POST" && url.endsWith("/queue")
        ? json({ id: "u1", seq: 1, text: "u1", created_at: queuedAt })
        : undefined,
    );
    const hook = render(id, "running");
    await flushAsync();
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
    await waitFor(() => expect(hook.result.current.state.queuedPrompts).toMatchObject([{ id: "u1", pending: false }]));
    expect(JSON.parse(localStorage.getItem(storedKey(id))!).state.queuedPrompts).toMatchObject([
      { id: "u1", pending: false },
    ]);
    hook.unmount();
  });
});

describe("pendingRowsChanged", () => {
  const queuedAt = "2026-01-01T00:00:00.000Z";
  const row = (id: string, pending?: boolean) => ({ id, text: id, queuedAt, pending });
  const withRows = (...rows: ReturnType<typeof row>[]) => ({ ...emptyAcpState(), queuedPrompts: rows });

  it("flags an enqueue, and a confirmation by row identity even when another row is enqueued in the same render", () => {
    const before = pendingRowIds(withRows(row("a", true)));
    expect(pendingRowsChanged(before, withRows(row("a", false), row("b", true)))).toBe(true);
    expect(pendingRowsChanged(before, withRows(row("a", true), row("b", true)))).toBe(true);
    expect(pendingRowsChanged(before, withRows())).toBe(true);
    expect(pendingRowsChanged(before, withRows(row("a", true)))).toBe(false);
    expect(pendingRowsChanged(before, withRows(row("a", true), row("c", false)))).toBe(false);
  });
});

describe("sendPrompt outcomes", () => {
  // A caller that has to follow this one send waits for the row the prompt lands under, so the
  // id has to come back with the submission, and a refusal has to come back as one with its
  // reason rather than as an id.
  it.each<[string, () => Response, (outcome: PromptSendOutcome) => void]>([
    [
      "an accepted prompt",
      () => json({ disposition: "sent" }, 202),
      (outcome) => {
        const { prompt_id: sent } = JSON.parse(posts("/acp/prompt")[0]!.body!) as { prompt_id: string };
        expect(outcome).toEqual({ kind: "accepted", promptId: sent, queued: false });
      },
    ],
    [
      "a parked prompt",
      () => json({ disposition: "queued", queued_id: "q-parked" }, 202),
      (outcome) => expect(outcome).toEqual({ kind: "accepted", promptId: "q-parked", queued: true }),
    ],
    [
      "a refused prompt",
      () => new Response("no", { status: 400 }),
      (outcome) =>
        expect(outcome).toMatchObject({ kind: "unsent", text: "hello", message: "Could not send prompt (400). no" }),
    ],
    [
      "a refused prompt with a JSON body",
      () => json({ error: "sandbox_required", message: "sandbox.required is on" }, 409),
      (outcome) =>
        expect(outcome).toMatchObject({
          kind: "unsent",
          message: "Could not send prompt (409). sandbox.required is on",
        }),
    ],
    [
      "a failed prompt",
      () => new Response("boom", { status: 500 }),
      (outcome) => expect(outcome).toMatchObject({ kind: "uncertain", message: "Could not send prompt (500). boom" }),
    ],
  ])("reports the outcome for %s", async (_label, respond, check) => {
    calls = installAcpFakes(({ url }) => (url.includes("/acp/prompt") ? respond() : undefined));
    const { result, unmount } = await openSession("s-1");
    let outcome: PromptSendOutcome = { kind: "refused", message: null };
    await act(async () => {
      outcome = await result.current.sendPrompt("hello");
    });
    check(outcome);
    unmount();
  });

  // A replayed receipt can record the row's removal, so the prompt never runs and its row
  // never lands; reporting an id would leave the caller waiting for a turn that cannot come.
  it("reports a cleared receipt as a refusal", async () => {
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/prompt") ? json({ disposition: "replayed", outcome: "cleared" }, 202) : undefined,
    );
    const { result, unmount } = await openSession("s-1");
    let outcome: PromptSendOutcome = { kind: "refused", message: null };
    await act(async () => {
      outcome = await result.current.sendPrompt("hello");
    });
    expect(outcome).toEqual({ kind: "refused", message: "This message was removed before it was sent." });
    unmount();
  });

  it.each([
    ["worker_not_ready", []],
    ["boom", [["s-1", false]]],
  ])("a 503 %s says the send failed only if it is not queued again", async (reason, said) => {
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/prompt") ? new Response(reason, { status: 503 }) : undefined,
    );
    const onFailure = vi.fn();
    const stop = onSendFailure(onFailure);
    const { result, unmount } = await openSession("s-1");
    await act(() => result.current.sendPrompt("hello"));
    expect(onFailure.mock.calls).toEqual(said);
    stop();
    unmount();
  });

  it("reports a cleared queue receipt as a refusal", async () => {
    calls = installAcpFakes(({ url, method, body }) => {
      if (url.includes("/acp/prompt")) return new Response("worker_not_ready", { status: 503 });
      if (url.endsWith("/queue") && method === "POST") return json({ id: JSON.parse(body!).id, cleared: true });
      return undefined;
    });
    const { result, unmount } = await openSession("s-1");
    let outcome: PromptSendOutcome = { kind: "refused", message: null };
    await act(async () => {
      outcome = await result.current.sendPrompt("hello");
    });
    expect(outcome).toEqual({ kind: "refused", message: "This message was removed before it was sent." });
    unmount();
  });

  it("reports a refused queue POST as a refusal", async () => {
    calls = installAcpFakes(({ url, method }) => {
      if (url.includes("/acp/prompt")) return new Response("worker_not_ready", { status: 503 });
      if (url.endsWith("/queue") && method === "POST") return new Response("no", { status: 500 });
      return undefined;
    });
    const { result, unmount } = await openSession("s-1");
    let outcome: PromptSendOutcome = { kind: "refused", message: null };
    await act(async () => {
      outcome = await result.current.sendPrompt("hello");
    });
    expect(outcome.kind).toBe("refused");
    unmount();
  });

  // The refused-launch guard only matters while the prompt's own answer is outstanding.
  it.each([
    ["dispatched", () => json({ disposition: "sent" }, 202)],
    ["queued", () => json({ disposition: "queued", queued_id: "srv-q" }, 202)],
    ["rejected", () => new Response("no", { status: 400 })],
    ["a 500", () => new Response("boom", { status: 500 })],
    [
      "a network exception",
      () => {
        throw new TypeError("Failed to fetch");
      },
    ],
  ])("keeps no recovery record once a prompt was %s", async (_label, respond) => {
    calls = installAcpFakes(({ url }) => (url.includes("/acp/prompt") ? respond() : undefined));
    const { result, unmount } = await openSession("s-1");
    await act(() => result.current.sendPrompt("one"));
    await act(() => result.current.sendPrompt("two"));
    expect(result.current.state.promptRecoveries).toEqual({});
    unmount();
  });

  it.each([
    ["a 500", 1, () => new Response("boom", { status: 500 })],
    [
      "a network exception",
      2,
      () => {
        throw new TypeError("Failed to fetch");
      },
    ],
  ])("%s does not leave the spinner latched (#3417)", async (_label, attempts, respond) => {
    calls = installAcpFakes(({ url }) => (url.includes("/acp/prompt") ? respond() : undefined));
    const { result, unmount } = await openSession("s-1");
    await act(() => result.current.sendPrompt("hello"));
    expect(posts("/acp/prompt")).toHaveLength(attempts);
    expect(result.current.state.turnActive).toBe(false);
    unmount();
    expect(sockets.every((s) => s.readyState === FakeWebSocket.CLOSED)).toBe(true);
  });

  // Only a refused send names its row for the caller to drop or label. One that may have reached the Daemon (no
  // answer after the same-id retry, or a 5xx) keeps its row, labelled unconfirmed, and nothing goes back.
  it.each([
    ["dispatched", "accepted", () => json({ disposition: "sent" }, 202)],
    ["refused with a 400", "unsent", () => new Response("no", { status: 400 })],
    ["a 500", "uncertain", () => new Response("boom", { status: 500 })],
    [
      "a network exception",
      "uncertain",
      () => {
        throw new TypeError("Failed to fetch");
      },
    ],
  ])("reports a prompt that was %s as %s", async (_label, kind, respond) => {
    calls = installAcpFakes(({ url }) => (url.includes("/acp/prompt") ? respond() : undefined));
    const { result, unmount } = await openSession("s-1");
    let outcome: PromptSendOutcome | undefined;
    await act(async () => {
      outcome = await result.current.sendPrompt("hello");
    });
    expect(outcome?.kind).toBe(kind);
    if (outcome?.kind === "unsent") {
      const rowId = JSON.parse(posts("/acp/prompt")[0]!.body!).prompt_id;
      expect(outcome).toEqual({
        kind: "unsent",
        text: "hello",
        attachments: undefined,
        rowId,
        message: "Could not send prompt (400). no",
        reason: "Refused (400): no",
      });
      expect(result.current.state.optimisticRows.map((r) => r.id)).toContain(rowId);
    }
    if (outcome?.kind === "uncertain") {
      const rowId = JSON.parse(posts("/acp/prompt")[0]!.body!).prompt_id;
      expect(outcome).toMatchObject({ kind: "uncertain", rowId });
      expect(result.current.state.optimisticRows.find((r) => r.id === rowId)).toMatchObject({
        text: "hello",
        unconfirmed: true,
      });
    }
    unmount();
  });

  it("drops a restored unsent prompt's row, or keeps it labelled Not sent", async () => {
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/prompt") ? new Response("no", { status: 400 }) : undefined,
    );
    const { result, unmount } = await openSession("s-1");
    const unsentRow = async (text: string) => {
      let outcome: PromptSendOutcome | undefined;
      await act(async () => {
        outcome = await result.current.sendPrompt(text);
      });
      return outcome?.kind === "unsent" ? outcome.rowId! : "";
    };
    const dropped = await unsentRow("one");
    act(() => result.current.restoreUnsentPrompt(dropped));
    expect(result.current.state.optimisticRows.some((r) => r.id === dropped)).toBe(false);
    const labelled = await unsentRow("two");
    act(() => result.current.markPromptNotSent(labelled, "two"));
    expect(result.current.state.optimisticRows.find((r) => r.id === labelled)).toMatchObject({
      text: "two",
      notSent: true,
    });
    unmount();
  });

  const SHOT = { kind: "image" as const, mimeType: "image/png", name: "shot.png", dataB64: "AQID" };

  it("keeps a send refused before it had a row as a Not sent row, with its attachments, sending nothing", async () => {
    calls = installAcpFakes(() => undefined);
    const { result, unmount } = await openSession("s-1");
    // 1534 bytes end in two padding characters; counted as data they make 1536, which reads 2 KB, not 1 KB.
    const padded = { ...SHOT, name: "padded.png", dataB64: "A".repeat(2046) + "==" };
    act(() => result.current.keepNotSent("wake me up", [SHOT, padded]));
    const kept = result.current.state.optimisticRows.find((r) => r.text === "wake me up");
    expect(kept).toMatchObject({
      kind: "user_prompt",
      notSent: true,
      attachments: [
        { name: "shot.png", size: 3 },
        { name: "padded.png", size: 1534 },
      ],
    });
    expect(result.current.state.inflightPromptIds).not.toContain(kept!.id);
    expect(posts("/acp/prompt")).toHaveLength(0);
    unmount();
  });

  // With persistent views off, a send can outlive its view, and the view's cached state can go 32 Sessions later.
  it.each([
    ["Not sent", 400, { notSent: true }],
    ["Not confirmed", null, { unconfirmed: true }],
  ] as const)(
    "keeps a send as %s when its view is gone and its state was evicted before the answer",
    async (_label, status, label) => {
      const id = `s-evicted-${status ?? "lost"}`;
      let answer: () => void = () => {};
      const answered = new Promise<void>((resolve) => (answer = resolve));
      calls = installAcpFakes(async ({ url }) => {
        if (!url.includes("/acp/prompt")) return undefined;
        await answered;
        if (status) return new Response("refused", { status });
        throw new TypeError("network down");
      });
      const hook = await openSession(id);
      let sending: Promise<PromptSendOutcome> = Promise.resolve({ kind: "refused", message: null });
      act(() => {
        sending = hook.result.current.sendPrompt("ship it", [SHOT]);
      });
      await flushAsync();
      const { markPromptNotSent } = hook.result.current;
      hook.unmount();
      for (let i = 0; i < 32; i++) cacheSet(`s-evicted-other-${i}`, emptyAcpState());
      answer();
      const outcome = await act(() => sending);
      // As AcpRuntime does with no composer mounted.
      if (outcome.kind === "unsent") markPromptNotSent(outcome.rowId!, outcome.text, outcome.attachments);
      const row = cacheGet(id)?.optimisticRows.find((r) => r.text === "ship it");
      expect(row).toMatchObject({ ...label, attachments: [{ name: "shot.png" }] });
      // A reload keeps its text and says its attachment wasn't kept.
      expect(loadPersistedState(id)?.optimisticRows.find((r) => r.id === row!.id)).toMatchObject({
        ...label,
        text: "ship it",
        attachmentsNotKept: 1,
      });
    },
  );

  // A marked send says why on its row, not in the strip, and keeps it across the next send and a leave and reopen.
  it.each(["next send", "leave and reopen"] as const)(
    "a send that may have reached the Daemon says why on its row after the %s, and the strip stays clear",
    async (after) => {
      const id = `s-failed-send-${after.replaceAll(" ", "-")}`;
      calls = installAcpFakes(({ url, body }) => {
        if (!url.includes("/acp/prompt")) return undefined;
        if (JSON.parse(body!).text === "hello") return new Response("boom", { status: 500 });
        return json({ disposition: "sent" }, 202);
      });
      let hook = await openSession(id);
      const outcome = await act(() => hook.result.current.sendPrompt("hello"));
      const rowId = "rowId" in outcome ? outcome.rowId! : "";
      expect(hook.result.current.state.interactionError).toBeNull();
      if (after === "next send") await act(async () => void (await hook.result.current.sendPrompt("next")));
      if (after === "leave and reopen") {
        hook.unmount();
        hook = await openSession(id);
      }
      expect(hook.result.current.state.interactionError).toBeNull();
      expect(hook.result.current.state.optimisticRows.find((r) => r.id === rowId)).toMatchObject({
        text: "hello",
        unconfirmed: true,
        sendFailure: "Error 500: boom",
      });
      hook.unmount();
    },
  );

  it.each([
    ["after a first attempt that got no answer", "uncertain", true],
    ["with no earlier attempt", "unsent", false],
  ] as const)("reports a 401 %s as %s", async (_label, want, lostFirst) => {
    let attempts = 0;
    calls = installAcpFakes(({ url }) => {
      if (!url.includes("/acp/prompt")) return undefined;
      attempts += 1;
      if (lostFirst && attempts === 1) throw new TypeError("response lost");
      return new Response("device revoked", { status: 401 });
    });
    const hook = await openSession(`s-retry-401-${want}`);
    let outcome: PromptSendOutcome | undefined;
    await act(async () => {
      outcome = await hook.result.current.sendPrompt("hello");
    });
    expect(outcome?.kind).toBe(want);
    expect(attempts).toBe(lostFirst ? 2 : 1);
    const sent = hook.result.current.state.optimisticRows.find((r) => r.text === "hello");
    expect(sent?.unconfirmed ?? false).toBe(want === "uncertain");
    hook.unmount();
  });

  it("keeps a replayed delivery_unknown row labelled Not confirmed when the queue lists nothing", async () => {
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/prompt") ? json({ disposition: "replayed", outcome: "delivery_unknown" }, 202) : undefined,
    );
    const { result } = await openSession("s-replayed-unknown");
    const outcome = await act(() => result.current.sendPrompt("hello"));
    expect(outcome).toMatchObject({ kind: "uncertain" });
    expect(result.current.state.optimisticRows).toMatchObject([{ text: "hello", unconfirmed: true }]);
  });

  it("keeps a queued reset visible when a fresh submission replays an uncertain handoff", async () => {
    const reply = Promise.withResolvers<Response>();
    const rows: ServerQueuedPrompt[] = [];
    calls = installAcpFakes(({ url, method, body }) => {
      if (method === "GET" && url.endsWith("/queue")) return json(rows);
      if (method === "DELETE" && url.includes("/queue/")) {
        const headers = { "AoE-Error-Code": "queue_clear_not_saved" };
        return new Response("the queue change could not be saved; try again", { status: 500, headers });
      }
      if (url.includes("/acp/prompt")) {
        if (rows.length) return reply.promise;
        const { prompt_id: id, text } = JSON.parse(body!) as { prompt_id: string; text: string };
        rows.push({ id, text, seq: 1, created_at: "2026-01-01T00:00:00.000Z" });
        throw new TypeError("queue response lost");
      }
      return undefined;
    });
    const { result } = await openSession("sess-held-reset-replay");
    let sending: ReturnType<typeof result.current.sendPrompt> = Promise.resolve({ kind: "refused", message: "" });
    act(() => {
      sending = result.current.sendPrompt("/clear");
    });
    await waitFor(() => {
      expect(posts("/acp/prompt")).toHaveLength(2);
      expect(result.current.state.turnActive).toBe(false);
      expect(result.current.state.queuedPrompts).toMatchObject([{ id: rows[0]!.id, text: "/clear" }]);
    });
    await flushAsync();
    let outcome: Awaited<typeof sending> | undefined;
    const lists = () => calls.filter((call) => call.method === "GET" && call.url.endsWith("/queue")).length;
    const listed = lists();
    rows[0]!.held = true;
    await act(async () => {
      reply.resolve(json({ disposition: "replayed", outcome: "delivery_unknown" }, 202));
      outcome = await sending;
    });
    expect(outcome).toMatchObject({ kind: "uncertain" });
    await waitFor(() => {
      expect(lists()).toBeGreaterThan(listed);
      expect(result.current.state.queuedPrompts).toMatchObject([{ id: rows[0]!.id, text: "/clear", held: true }]);
      expect(result.current.state.interactionError).toBeNull();
    });
    act(() => result.current.removeQueuedPrompt(rows[0]!.id));
    expect(result.current.state.queuedPrompts).toMatchObject([{ id: rows[0]!.id, held: true }]);
    await waitFor(() =>
      expect(result.current.state.interactionError?.message).toBe(
        "Could not remove the queued message. It may still be sent.",
      ),
    );
  });

  it.each([204, 403, 500])("keeps the held row visible until Clear all settles with %i", async (status) => {
    const reply = Promise.withResolvers<Response>();
    const createdAt = "2026-01-01T00:00:00.000Z";
    const rows: ServerQueuedPrompt[] = [
      { id: "reset", text: "/clear", held: true, seq: 0, created_at: createdAt },
      { id: "after", text: "follow-up", seq: 1, created_at: createdAt },
    ];
    calls = installAcpFakes(({ url, method }) => {
      if (!url.endsWith("/queue")) return;
      if (method === "GET") return json(rows);
      if (method === "PATCH") return reply.promise;
    });
    const { result } = await openSession(`sess-held-clear-${status}`);
    const queue = () => result.current.state.queuedPrompts;
    const expected = [{ id: "reset", held: true }, { id: "after" }];
    await waitFor(() => expect(queue()).toMatchObject(expected));

    act(() => result.current.clearQueue(rows.map((q) => q.id)));
    await waitFor(() => expect(calls.some((c) => c.method === "PATCH" && c.url.endsWith("/queue"))).toBe(true));
    const pending = queue();

    const listed = vi.mocked(listServerQueue).mock.calls.length;
    if (status === 204) rows.splice(0);
    await act(async () => reply.resolve(new Response(null, { status })));
    expect(pending).toMatchObject([{ id: "reset", held: true }]);
    if (status === 204) {
      await waitFor(() => expect(queue()).toEqual([]));
    } else {
      if (status === 500) {
        await waitFor(() => expect(result.current.queueClearState).toBe("resumable"));
        expect(queue()).toMatchObject([{ id: "reset", held: true }]);
        act(() => result.current.resumeAfterClear());
      } else {
        expect(reportError).toHaveBeenCalledWith("Could not clear queued messages. Try again.");
      }
      await waitFor(() => {
        expect(vi.mocked(listServerQueue).mock.calls.length).toBeGreaterThan(listed);
        expect(queue()).toMatchObject(expected);
      });
    }
  });

  it.each(["cleared", "delivery_unknown"])("reuses the ID through retry and a %s queue receipt", async (outcome) => {
    let attempts = 0;
    calls = installAcpFakes(({ url, method, body }) => {
      if (url.includes("/acp/prompt")) {
        if (attempts++ === 0) throw new TypeError("response lost");
        return new Response("worker_not_ready", { status: 503 });
      }
      if (url.endsWith("/queue") && method === "POST") return json({ id: JSON.parse(body!).id, [outcome]: true });
      return undefined;
    });
    const { result } = await openSession("s-1");
    const sent = await act(() => result.current.sendPrompt("same content", [SHOT]));
    await flushAsync();
    const [first, retry] = posts("/acp/prompt");
    const id = JSON.parse(first!.body!).prompt_id;
    expect(id).toBeTruthy();
    expect(retry?.body).toEqual(first!.body);
    expect(posts("/queue").map((call) => JSON.parse(call.body!))).toMatchObject([
      { id, text: "same content", attachments: [{ name: SHOT.name, data: SHOT.dataB64 }] },
    ]);
    expect(result.current.state.queuedPrompts).toEqual([]);
    if (outcome === "delivery_unknown") {
      expect(sent).toMatchObject({
        kind: "uncertain",
        rowId: id,
        message: expect.stringMatching(/could not confirm delivery/i),
      });
      expect(result.current.state.optimisticRows).toMatchObject([
        { id, text: "same content", unconfirmed: true, attachments: [{ name: SHOT.name, size: 3 }] },
      ]);
    } else {
      expect(sent).toMatchObject({ kind: "refused" });
      expect(result.current.state.optimisticRows).toEqual([]);
      expect(result.current.state.interactionError).toBeNull();
    }

    await act(() => result.current.sendPrompt("same content"));
    await flushAsync();
    const nextId = JSON.parse(posts("/acp/prompt")[2]!.body!).prompt_id;
    expect(nextId).toBeTruthy();
    expect(nextId).not.toBe(id);
    expect(JSON.parse(posts("/queue")[1]!.body!)).toMatchObject({ id: nextId, text: "same content" });
  });

  it.each(["removed", "cleared"] as const)(
    "does not revive a %s fallback after a late unknown receipt",
    async (action) => {
      const reply = Promise.withResolvers<Response>();
      const started = Promise.withResolvers<string>();
      const removalAnswer = Promise.withResolvers<Response>();
      const removalRequested = Promise.withResolvers<void>();
      calls = installAcpFakes(({ url, method, body }) => {
        if (url.includes("/acp/prompt")) return new Response("worker_not_ready", { status: 503 });
        if (url.endsWith("/queue") && method === "POST") {
          started.resolve(JSON.parse(body!).id);
          return reply.promise;
        }
        if (method === "DELETE" || method === "PATCH") {
          removalRequested.resolve();
          return removalAnswer.promise;
        }
      });
      const sessionId = `s-late-unknown-${action}`;
      const hook = await openSession(sessionId);
      let sending!: Promise<PromptSendOutcome>;
      act(() => void (sending = hook.result.current.sendPrompt("hello")));
      const id = await started.promise;
      await waitFor(() => expect(hook.result.current.state.queuedPrompts).toMatchObject([{ id, text: "hello" }]));
      act(() =>
        action === "removed" ? hook.result.current.removeQueuedPrompt(id) : hook.result.current.clearQueue([id]),
      );
      // The Daemon has confirmed the removal before the earlier queue response reaches the browser.
      await removalRequested.promise;
      removalAnswer.resolve(new Response(null, { status: 204 }));
      await flushAsync(50);
      await act(async () => reply.resolve(json({ id, delivery_unknown: true })));
      expect(await sending).toMatchObject({ kind: "refused" });
      expect(hook.result.current.state.queuedPrompts).toEqual([]);
      expect(hook.result.current.state.optimisticRows).toEqual([]);
      expect(hook.result.current.state.interactionError).toBeNull();
      hook.unmount();
    },
  );

  describe("auto-wake (#1581)", () => {
    const failingWake =
      (suffix: string): Route =>
      ({ url, method }) => {
        if (url.endsWith(suffix) && method === "PATCH") return new Response("simulated failure", { status: 500 });
        if (url.includes("/acp/prompt")) return json({ disposition: "queued", queued_id: "srv-queued-1" }, 202);
        return undefined;
      };
    const queuedPrompt: Route = ({ url }) =>
      url.includes("/acp/prompt") ? json({ disposition: "queued", queued_id: "srv-queued-1" }, 202) : undefined;
    const patches = (suffix: string) => calls.filter((c) => c.method === "PATCH" && c.url.endsWith(suffix));

    it("wakes a snoozed session before sending", async () => {
      calls = installAcpFakes(queuedPrompt);
      const { result } = await openSessionWithReceipt(
        { ready: false, wakeEligible: true },
        "sess-wake",
        "absent",
        null,
        "2099-01-01T00:00:00Z",
      );
      await flushAsync();
      await act(() => result.current.sendPrompt("wake me up"));
      await flushAsync();
      expect(patches("/snooze").map((c) => JSON.parse(c.body!))).toEqual([{ minutes: null }]);
      expect(result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["wake me up"]);
    });

    // #4116: sending never unarchives; the user must unarchive first.
    it.each([
      ["archived", null],
      ["archived and snoozed", "2099-01-01T00:00:00Z"],
    ])("refuses to send to an %s session", async (_label, snoozed) => {
      calls = installAcpFakes(queuedPrompt);
      const { result } = render("sess-archived", "absent", "2026-01-01T00:00:00Z", snoozed);
      await flushAsync();
      let outcome: PromptSendOutcome | undefined;
      await act(async () => {
        outcome = await result.current.sendPrompt("wake me up");
      });
      expect(outcome).toEqual({
        kind: "unsent",
        text: "wake me up",
        attachments: undefined,
        rowId: null,
        message: "session is archived; unarchive it first",
        reason: "This session is archived",
      });
      await flushAsync();
      expect(calls.filter((c) => c.method === "PATCH")).toHaveLength(0);
      expect(posts("/acp/prompt")).toHaveLength(0);
    });

    it("sends nothing when the snooze wake fails", async () => {
      calls = installAcpFakes(failingWake("/snooze"));
      const { result } = await openSessionWithReceipt(
        { ready: false, wakeEligible: true },
        "sess-wake-fail",
        "absent",
        null,
        "2099-01-01T00:00:00Z",
      );
      await flushAsync();
      let outcome: PromptSendOutcome | undefined;
      await act(async () => {
        outcome = await result.current.sendPrompt("wake me up");
      });
      expect(outcome).toMatchObject({
        kind: "unsent",
        text: "wake me up",
        rowId: null,
        message: expect.stringMatching(/wake/i),
      });
      await flushAsync();
      expect(posts("/acp/prompt")).toHaveLength(0);
      expect(result.current.state.queuedPrompts).toHaveLength(0);
      expect(outcome).toMatchObject({ reason: "Could not wake this session" });
    });
  });

  // The 409 names the `command` its recovery needs; the banner starts the login with it.
  it("keeps the command of a 409 login-required prompt for the banner's login", async () => {
    const message = "sandbox login required for personal: run `aoe sandbox login --tool personal --command claude`";
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/prompt")
        ? json(
            {
              error: "sandbox_login_required",
              message,
              tool: "personal",
              command: "claude",
              profile: "work",
              queued_id: "0b6f1c1e-3c55-4b8e-9a51-2f3d4c5b6a79",
            },
            409,
          )
        : undefined,
    );
    const { result } = await openSessionWithReceipt(
      { ready: false, wakeEligible: true },
      "sess-login-command",
      "absent",
      null,
      null,
    );
    await act(() => result.current.sendPrompt("after the login"));
    await flushAsync();
    expect(result.current.state.startupError).toBe(message);
    expect(result.current.state.startupCause).toEqual({
      kind: "sandbox_login_required",
      command: "claude",
      profile: "work",
    });
  });

  // A failing `before_start` hook: the daemon kept the prompt (502 with a queue id). It is a queue
  // row, not a rejected send, so a retry does not enqueue it twice, and the banner says so in plain
  // words without the daemon's text.
  it("treats a 502 before_start_hook_failed prompt with a queued_id as queued, with a plain message", async () => {
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/prompt")
        ? json(
            {
              error: "before_start_hook_failed",
              message: "the before_start hook failed",
              queued_id: "5d1f0a52-9e0b-4a47-8d0e-6f1b2c3d4e5f",
            },
            502,
          )
        : undefined,
    );
    const { result } = await openSessionWithReceipt(
      { ready: false, wakeEligible: true },
      "sess-hook-failed",
      "absent",
      null,
      null,
    );
    await act(() => result.current.sendPrompt("once the hook works"));
    await flushAsync();
    expect(result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["once the hook works"]);
    expect(result.current.state.lastError).toBeNull();
    expect(result.current.state.startupError).toMatch(/before_start hook failed; your message is queued/);
    expect(result.current.state.startupError).not.toMatch(/502|\{/);
    // Not a login: the banner offers no Log in action for a hook the user has to fix.
    expect(result.current.state.startupCause).toBeNull();
  });

  // A 503 that is not `worker_not_ready` is a real failure: it keeps its banner and the prompt
  // is not silently parked on the queue.
  it("does not re-enqueue a 503 that is not worker_not_ready", async () => {
    calls = installAcpFakes(({ url, method }) => {
      if (url.includes("/acp/replay")) return json({ frames: [], lost: false, highest_seq: 0 });
      if (url.includes("/acp/prompt")) return new Response("worker_capacity_full (8/8)", { status: 503 });
      if (url.includes("/queue") && method === "GET") return json([]);
      return undefined;
    });
    const { result } = await openSession("sess-capacity", "running", null, null);
    await flushAsync();
    await act(() => result.current.sendPrompt("no room at the inn"));
    await flushAsync();
    expect(posts("/queue")).toHaveLength(0);
    expect(result.current.state.optimisticRows.find((r) => r.text === "no room at the inn")?.sendFailure).toMatch(
      /capacity/i,
    );
  });

  // A newer stop refused the prompt's start: a non-retryable 409, so the prompt is refused, saying why, and is never
  // re-queued, where it could be delivered after a later start.
  it("rejects a 409 resume_failed prompt without queueing it", async () => {
    calls = installAcpFakes(({ url, method }) => {
      if (url.includes("/acp/replay")) return json({ frames: [], lost: false, highest_seq: 0 });
      if (url.includes("/acp/prompt")) {
        return new Response("stop_fenced: the session was stopped again; start it to send this message", {
          status: 409,
          headers: { "AoE-Error-Code": "resume_failed" },
        });
      }
      if (url.includes("/queue") && method === "GET") return json([]);
      return undefined;
    });
    const { result } = await openSessionWithReceipt(
      { ready: false, wakeEligible: true },
      "sess-stop-fenced",
      "absent",
      null,
      null,
    );
    await flushAsync();
    let outcome: PromptSendOutcome | undefined;
    await act(async () => {
      outcome = await result.current.sendPrompt("too late");
    });
    await flushAsync();
    expect(posts("/queue")).toHaveLength(0);
    expect(outcome).toMatchObject({ kind: "unsent", reason: expect.stringMatching(/^Refused \(409\): stop_fenced/) });
  });

  // The armed park is the one a weekly limit produces (#3688 covers only the redelivery cap).
  describe.each([
    ["rate_limit_exhausted_retries", "cap"],
    ["rate_limited", "armed"],
  ] as const)("rate-limit park: %s", (reason, tag) => {
    const parked =
      (isParked: boolean): Route =>
      ({ url, method }) => {
        if (url.includes("/acp/replay")) {
          const frames = isParked ? [{ session_id: `sess-${tag}`, seq: 1, event: { Stopped: { reason } } }] : [];
          return json({ frames, lost: false, highest_seq: frames.length });
        }
        if (url.includes("/acp/prompt")) return new Response("worker_not_ready", { status: 503 });
        if (url.includes("/queue") && method === "GET") return json([]);
        return undefined;
      };

    // Replay is display history. Only a current canonical projection declares a park.
    it.each([[true], [false]])("canonical parked=%s re-enqueues a 503'd prompt", async (isParked) => {
      calls = installAcpFakes(parked(isParked));
      const { result } = await openSessionWithReceipt(
        {
          ready: false,
          wakeEligible: true,
          rateLimitPark: isParked ? (tag === "cap" ? "exhausted" : "armed") : "none",
        },
        `sess-${tag}`,
        "running",
        null,
        null,
      );
      await flushAsync();
      expect(result.current.state[tag === "cap" ? "rateLimitRetriesExhausted" : "rateLimitParked"]).toBe(isParked);
      await act(() => result.current.sendPrompt("try again after the park"));
      await flushAsync();
      expect(posts("/queue")).toHaveLength(1);
      expect(result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["try again after the park"]);
    });

    it("offers Send now on a row stranded behind the park", async () => {
      installAcpFakes(parked(true));
      const { result } = await openSessionWithReceipt(
        { ready: false, wakeEligible: true, rateLimitPark: tag === "cap" ? "exhausted" : "armed" },
        `sess-${tag}-send`,
        "absent",
        null,
        null,
      );
      expect(result.current.status).toBe("open");
      expect(result.current.canSendQueuedNow).toBe(true);
    });
  });
});

describe("server queue", () => {
  let serverQueue: Map<string, ServerQueuedPrompt>;
  let otherQueues: Map<string, Map<string, ServerQueuedPrompt>>;
  let serverBusy: boolean;
  let workerDown: boolean;
  let promptPostHeld: Promise<void> | null;
  let promptFailures: Map<string, number | "network">;
  // Outcomes of prompt ids the Daemon already has.
  let admitted: Map<string, string>;
  // Set to hold the queue list's response until it resolves.
  let queueListHeld: Promise<void> | null;
  let queueListStarted: (() => void) | null;
  let queueListFails: boolean;
  // Set to hold each queue POST's response until it resolves.
  let queuePostHeld: Promise<void> | null;
  let queuePostStarted: (() => void) | null;
  // Rows the Daemon delivers as soon as their first POST commits.
  let deliveredOnPost: Set<string>;
  // Holds a POST before it commits, so a DELETE meanwhile finds nothing.
  let queuePostUncommitted: Promise<void> | null;
  /** A status: a proxy answers with it in place of the Daemon. */
  let dropQueuePostReply: boolean | number;
  // Texts whose queue POST the Daemon refuses.
  let queuePostRefused: Set<string>;
  // Holds a removal before it is applied.
  let queueRemovalHeld: Promise<void> | null;
  // One per request, then "ok". "lost" removes the row and loses the reply, "late" removes it
  // and never answers, "stalled" never answers; a status or "network" leaves the row queued.
  // A number is the Daemon's own answer; "sign-in" and "proxy ..." are not.
  let queueRemovalReplies: ("ok" | "lost" | "late" | "stalled" | "network" | "sign-in" | `proxy ${number}` | number)[];
  // Rows a removal took out, which keep reports as cleared.
  let clearedIds: Set<string>;
  // Removal tokens a keep withdrew, and those whose DELETE took its row. A keep waits for
  // queueKeepHeld when set; the first queueKeepFailures get queueKeepFailure, and the rest 405
  // when there is no such route.
  let withdrawnRemovals: Set<string>;
  let usedRemovals: Set<string>;
  let noKeepRoute: boolean;
  /** When a "late" DELETE answers after all. */
  let queueRemovalLate: Promise<void>;
  let queueRemovalOffline: boolean;
  let queueKeepHeld: Promise<void> | null;
  let queueKeepFailures: number;
  let queueKeepFailure: () => Response;
  let clearReply: "ok" | "refused" | "lost" | "network" | number;
  let promptReplyHeld: Promise<void> | null;
  // Holds a PATCH before it is applied.
  let queuePatchHeld: Promise<void> | null;
  let queuePatchRefusal: { status: number; message: string } | null;
  const row = (id: string, text: string, extra: Partial<ServerQueuedPrompt> = {}): ServerQueuedPrompt => ({
    id,
    seq: serverQueue.size,
    text,
    created_at: "2026-01-01T00:00:00.000Z",
    ...extra,
  });

  beforeEach(() => {
    serverQueue = new Map();
    otherQueues = new Map();
    serverBusy = false;
    workerDown = false;
    promptPostHeld = null;
    promptFailures = new Map();
    admitted = new Map();
    queueListHeld = null;
    queueListStarted = null;
    queueListFails = false;
    queuePostHeld = null;
    queuePostStarted = null;
    deliveredOnPost = new Set();
    queuePostUncommitted = null;
    dropQueuePostReply = false;
    queuePostRefused = new Set();
    queueRemovalHeld = null;
    queueRemovalReplies = [];
    withdrawnRemovals = new Set();
    usedRemovals = new Set();
    noKeepRoute = false;
    queueRemovalLate = new Promise(() => {});
    queueRemovalOffline = false;
    clearedIds = new Set();
    queueKeepHeld = null;
    queueKeepFailures = 0;
    queueKeepFailure = () => new Response("unavailable", { status: 503 });
    clearReply = "ok";
    promptReplyHeld = null;
    queuePatchHeld = null;
    queuePatchRefusal = null;
    vi.mocked(reportAcpInteraction).mockClear();
    vi.mocked(listServerQueue).mockClear();
    vi.mocked(reportError).mockClear();
    calls = installAcpFakes(({ url, method, body }) => {
      const sessionId = url.split("/")[3] ?? "";
      const queue = otherQueues.get(sessionId) ?? serverQueue;
      if (url.includes("/queue")) {
        const item = url.match(/\/queue\/([^/?]+)/)?.[1];
        if (method === "GET") {
          queueListStarted?.();
          if (queueListFails) return new Response("unavailable", { status: 503 });
          const list = () => json([...queue.values()].sort((a, b) => a.seq - b.seq));
          return queueListHeld ? queueListHeld.then(list) : list();
        }
        if (method === "POST" && url.endsWith("/keep")) {
          const { removals } = JSON.parse(body!) as { removals: string[] };
          if (queueKeepFailures > 0) {
            queueKeepFailures -= 1;
            return queueKeepFailure();
          }
          if (noKeepRoute) return new Response(null, { status: 405 });
          const answer = () => {
            for (const token of removals) withdrawnRemovals.add(token);
            const prompt = decodeURIComponent(item!);
            return json({ queued: queue.has(prompt), cleared: !queue.has(prompt) && clearedIds.has(prompt) });
          };
          return queueKeepHeld ? queueKeepHeld.then(answer) : answer();
        }
        if (method === "POST" && queuePostUncommitted) {
          const parsed = JSON.parse(body!) as { id: string; text: string };
          const held = queuePostUncommitted;
          queuePostStarted?.();
          return held.then(() => {
            const saved = queue.get(parsed.id) ?? row(parsed.id, parsed.text);
            queue.set(parsed.id, saved);
            if (dropQueuePostReply) {
              const status = dropQueuePostReply;
              dropQueuePostReply = false;
              if (typeof status === "number") return new Response("not from the Daemon", { status });
              throw new TypeError("enqueue reply lost");
            }
            return json(saved);
          });
        }
        if (method === "POST") {
          const parsed = JSON.parse(body!) as { id: string; text: string };
          if (queuePostRefused.has(parsed.text)) return new Response("the queue is full", { status: 409 });
          const saved = queue.get(parsed.id) ?? row(parsed.id, parsed.text);
          queue.set(parsed.id, saved);
          queuePostStarted?.();
          if (deliveredOnPost.delete(parsed.id)) queue.delete(parsed.id);
          return queuePostHeld ? queuePostHeld.then(() => json(saved)) : json(saved);
        }
        if (method === "PATCH" && item) {
          const apply = () => {
            const existing = queue.get(decodeURIComponent(item));
            if (!existing) return new Response("queued prompt not found", { status: 404 });
            if (queuePatchRefusal) return new Response(queuePatchRefusal.message, { status: queuePatchRefusal.status });
            existing.text = (JSON.parse(body!) as { text: string }).text;
            return new Response(null, { status: 204 });
          };
          return queuePatchHeld ? queuePatchHeld.then(apply) : apply();
        }
        if ((method === "DELETE" && item) || (method === "PATCH" && !item)) {
          const apply = () => {
            if (item) {
              const token = new URL(url, "http://dashboard").searchParams.get("removal");
              if (token && withdrawnRemovals.has(token)) {
                return new Response(null, { status: 409, headers: { "AoE-Error-Code": "queue_removal_withdrawn" } });
              }
              if (queueRemovalOffline) throw new TypeError("connection lost");
              if (!noKeepRoute && token && usedRemovals.has(token)) return new Response(null, { status: 204 });
              const reply = queueRemovalReplies.shift() ?? "ok";
              if (reply === "stalled") return new Promise<Response>(() => {});
              if (reply === "network") throw new TypeError("connection lost");
              if (reply === "sign-in") return new Response("<!doctype html>", { status: 200 });
              if (typeof reply === "string" && reply.startsWith("proxy")) {
                return new Response("not from the Daemon", { status: Number(reply.slice(6)) });
              }
              if (typeof reply === "number") {
                const code = { 403: "read_only", 500: "queue_clear_not_saved" }[reply];
                const headers = code ? { "AoE-Error-Code": code } : undefined;
                if (reply === 401) return json({ error: "login_required" }, 401);
                return new Response(reply === 404 ? "queued prompt not found" : "no", { status: reply, headers });
              }
              if (!queue.delete(decodeURIComponent(item))) {
                return new Response("queued prompt not found", { status: 404 });
              }
              clearedIds.add(decodeURIComponent(item));
              if (token) usedRemovals.add(token);
              if (reply === "late") return queueRemovalLate.then(() => new Response(null, { status: 204 }));
              if (reply === "lost") throw new TypeError("response lost");
            } else {
              if (clearReply === "network") throw new Error("connection lost");
              if (typeof clearReply === "number") return new Response("clear failed", { status: clearReply });
              if (clearReply === "refused") {
                return new Response("queue write failed", {
                  status: 500,
                  headers: { "AoE-Error-Code": "queue_clear_not_saved" },
                });
              }
              const { remove_ids: ids } = JSON.parse(body!) as { remove_ids: string[] };
              for (const id of ids) queue.delete(id);
              if (clearReply === "lost") throw new TypeError("response lost");
            }
            return new Response(null, { status: 204 });
          };
          return queueRemovalHeld ? queueRemovalHeld.then(apply) : apply();
        }
        return new Response(null, { status: 204 });
      }
      const promptText = url.includes("/acp/prompt") && body ? (JSON.parse(body).text as string) : "";
      const failure = promptFailures.get(promptText);
      if (failure) {
        if (failure !== "network") promptFailures.delete(promptText);
        const fail = () => {
          if (failure === "network") throw new TypeError("Failed to fetch");
          return new Response("rejected", { status: failure });
        };
        return promptPostHeld ? promptPostHeld.then(fail) : fail();
      }
      const outcome = url.includes("/acp/prompt") && body ? admitted.get(JSON.parse(body).prompt_id) : undefined;
      if (outcome) return json({ disposition: "replayed", outcome }, 202);
      if (url.includes("/acp/prompt") && workerDown) {
        const notReady = () => new Response("worker_not_ready", { status: 503 });
        return promptPostHeld ? promptPostHeld.then(notReady) : notReady();
      }
      if (url.includes("/acp/prompt") && body && JSON.parse(body).queued_prompt_id) {
        // The daemon consumes the named row, or reports it already delivered.
        const consumed = queue.delete(JSON.parse(body).queued_prompt_id);
        return consumed ? json({ disposition: "sent" }, 202) : new Response("queued_prompt_gone", { status: 409 });
      }
      if (url.includes("/acp/prompt") && serverBusy) {
        const parsed = JSON.parse(body!) as { prompt_id: string; text: string };
        const apply = () => {
          queue.set(parsed.prompt_id, row(parsed.prompt_id, parsed.text, { seq: queue.size }));
          const reply = () => json({ disposition: "queued", queued_id: parsed.prompt_id }, 202);
          return promptReplyHeld ? promptReplyHeld.then(reply) : reply();
        };
        return promptPostHeld ? promptPostHeld.then(apply) : apply();
      }
      if (url.includes("/acp/prompt")) {
        const sent = () => json({ disposition: "sent" }, 202);
        return promptPostHeld ? promptPostHeld.then(sent) : sent();
      }
      return undefined;
    });
  });

  const textsOnServer = (queue = serverQueue) => [...queue.values()].map((prompt) => prompt.text);
  const clearRequests = (sessionId: string) =>
    calls.filter((call) => call.method === "PATCH" && call.url === `/api/sessions/${sessionId}/queue`);

  it.each([
    { via: "/acp/prompt", fallback: false, clearFails: false, expected: ["in flight", "after clear"] },
    { via: "/queue fallback", fallback: true, clearFails: false, expected: ["after clear"] },
    { via: "a refused Clear", fallback: false, clearFails: true, expected: ["shown", "in flight", "after clear"] },
  ])("orders earlier and later sends through $via across a remount", async ({ fallback, clearFails, expected }) => {
    const id = `sess-clear-admission-${fallback}-${clearFails}`;
    serverBusy = true;
    workerDown = fallback;
    clearReply = clearFails ? 403 : "ok";
    serverQueue.set("old", row("old", "shown"));
    const hook = await openSession(id);
    const older = Promise.withResolvers<void>();
    const clear = Promise.withResolvers<void>();
    if (fallback) queuePostUncommitted = older.promise;
    else promptPostHeld = older.promise;
    queueRemovalHeld = clear.promise;
    let next: Promise<void> | undefined;
    let reopened: typeof hook;
    const earlier = hook.result.current.sendPrompt("in flight");
    try {
      await waitFor(() => expect(posts(fallback ? "/queue" : "/acp/prompt")).toHaveLength(1));
      await waitFor(() => expect(hook.result.current.state.queuedPrompts).toHaveLength(fallback ? 2 : 1));
      const selection = hook.result.current.state.queuedPrompts.map((q) => q.id);
      act(() => hook.result.current.clearQueue(selection));
      hook.unmount();
      reopened = await openSession(id);
      next = reopened.result.current.sendPrompt("after clear");
      await flushAsync();
      expect(clearRequests(id)).toHaveLength(1);
      expect(posts("/acp/prompt")).toHaveLength(1);

      await act(async () => older.resolve());
      await waitFor(() => expect(clearRequests(id)).toHaveLength(1));
      expect(textsOnServer()).toEqual(["shown", "in flight"]);
      expect(JSON.parse(clearRequests(id)[0]!.body!)).toEqual({ remove_ids: selection });
      await waitFor(() =>
        expect(reopened.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(fallback ? [] : ["in flight"]),
      );
      expect(posts("/acp/prompt")).toHaveLength(1);
    } finally {
      await act(async () => {
        older.resolve();
        clear.resolve();
        await earlier;
        await next;
      });
    }
    expect(textsOnServer()).toEqual(expected);
    expect(posts(fallback ? "/queue" : "/acp/prompt")).toHaveLength(2);
    await waitFor(() =>
      expect(reopened.result.current.state.queuedPrompts.map((prompt) => prompt.text)).toEqual(expected),
    );
  });

  it("ends the wait for an issued Clear and requires a new submit after its late confirmation", async () => {
    vi.useFakeTimers();
    const id = "sess-clear-delete-timeout";
    serverQueue.set("old", row("old", "already queued"));
    serverBusy = true;
    const hook = await openSession(id);
    const release = Promise.withResolvers<void>();
    queueRemovalHeld = release.promise;
    try {
      act(() => hook.result.current.clearQueue(["old"]));
      await flushAsync();
      expect(clearRequests(id)).toHaveLength(1);
      const sent = hook.result.current.sendPrompt("new draft");
      await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
      expect(hook.result.current.queueClearState).toBe("unconfirmed");
      await sent;
      await hook.result.current.sendPrompt("new draft");
      expect(posts("/acp/prompt")).toEqual([]);
    } finally {
      await act(async () => release.resolve());
    }
    expect(hook.result.current.queueClearState).toBeNull();
    expect(textsOnServer()).toEqual([]);
    expect(posts("/acp/prompt")).toEqual([]);
    await act(() => hook.result.current.sendPrompt("new draft"));
    expect(textsOnServer()).toEqual(["new draft"]);
  });

  it("lets a held upload commit after Clear is refused", async () => {
    workerDown = true;
    clearReply = 403;
    const id = "sess-clear-stalled-fallback-refused";
    const hook = await openSession(id);
    const post = Promise.withResolvers<void>();
    queuePostUncommitted = post.promise;
    const sent = hook.result.current.sendPrompt("keep local fallback");
    await waitFor(() => expect(posts("/queue")).toHaveLength(1));
    const upload = vi
      .mocked(fetch)
      .mock.calls.find(([url, init]) => String(url).endsWith("/queue") && init?.method === "POST");
    const selection = hook.result.current.state.queuedPrompts.map((q) => q.id);
    act(() => hook.result.current.clearQueue(selection));
    try {
      await waitFor(() => expect(reportError).toHaveBeenCalledWith(expect.stringMatching(/could not clear/i)));
      expect(upload?.[1]?.signal?.aborted).toBe(false);
    } finally {
      await act(async () => {
        post.resolve();
        await sent;
      });
    }
    expect(textsOnServer()).toEqual(["keep local fallback"]);
    expect(hook.result.current.state.queuedPrompts).toMatchObject([{ text: "keep local fallback", pending: false }]);
  });

  it.each([408, 503, "network"] as const)("re-lists after resuming from an ambiguous %s result", async (error) => {
    const id = `sess-clear-uncertain-${error}`;
    serverQueue.set("old", row("old", "cached row"));
    const hook = await openSession(id);
    await waitFor(() =>
      expect(hook.result.current.state.queuedPrompts.map((prompt) => prompt.text)).toEqual(["cached row"]),
    );
    clearReply = error;
    act(() => hook.result.current.clearQueue(["old"]));
    await waitFor(() => expect(hook.result.current.queueClearState).toBe("resumable"));
    hook.unmount();
    const reopened = await openSession(id);
    expect(reopened.result.current.queueClearState).toBe("resumable");
    await expect(reopened.result.current.sendPrompt("/compact")).resolves.toMatchObject({
      kind: "unsent",
      text: "/compact",
      rowId: null,
      message: "Clear is unconfirmed. Your message was not sent.",
    });

    serverQueue.clear();
    serverQueue.set("current", row("current", "current server row"));
    act(() => reopened.result.current.resumeAfterClear());
    expect(reopened.result.current.state.queuedPrompts).toEqual([]);
    await waitFor(() =>
      expect(reopened.result.current.state.queuedPrompts.map((prompt) => prompt.text)).toEqual(["current server row"]),
    );
    expect(clearRequests(id).map((req) => JSON.parse(req.body!))).toEqual([
      { remove_ids: ["old"] },
      { remove_ids: ["old"] },
    ]);
    expect(posts("/acp/prompt")).toEqual([]);
  });

  it("lists and admits another session's prompts while a clear is pending", async () => {
    serverQueue.set("old", row("old", "in A"));
    const a = await openSession("sess-clear-a");
    const bQueue = new Map([["existing", row("existing", "already in B's queue")]]);
    otherQueues.set("sess-clear-b", bQueue);
    serverBusy = true;
    const clear = Promise.withResolvers<void>();
    queueRemovalHeld = clear.promise;
    try {
      act(() => a.result.current.clearQueue(["old"]));
      await waitFor(() => expect(clearRequests("sess-clear-a")).toHaveLength(1));
      const b = await openSession("sess-clear-b");
      await waitFor(() =>
        expect(b.result.current.state.queuedPrompts.map((prompt) => prompt.text)).toEqual(["already in B's queue"]),
      );
      act(() => void b.result.current.sendPrompt("another session"));
      await waitFor(() => expect(textsOnServer(bQueue)).toEqual(["already in B's queue", "another session"]));
      await waitFor(() =>
        expect(b.result.current.state.queuedPrompts.map((prompt) => prompt.text)).toEqual(textsOnServer(bQueue)),
      );
    } finally {
      await act(async () => clear.resolve());
    }
    expect(textsOnServer(bQueue)).toEqual(["already in B's queue", "another session"]);
  });

  const promptTexts = (sessionId?: string) =>
    posts("/acp/prompt")
      .filter((call) => !sessionId || call.url.includes(`/${sessionId}/`))
      .map((call) => (JSON.parse(call.body!) as { text: string }).text);
  const timesPosted = (text: string) =>
    [...posts("/acp/prompt"), ...posts("/queue")].filter((call) => JSON.parse(call.body!).text === text).length;
  const waitingTexts = (hook: Awaited<ReturnType<typeof openSession>>) =>
    hook.result.current.state.queuedPrompts.filter((prompt) => prompt.waiting).map((prompt) => prompt.text);

  function sendingFrom(hook: Awaited<ReturnType<typeof openSession>>) {
    const sends: Promise<PromptSendOutcome>[] = [];
    return {
      send: (text: string, attachments?: PromptAttachmentInput[]) => {
        act(() => {
          const sent = hook.result.current.sendPrompt(text, attachments);
          sent.catch(() => {});
          sends.push(sent);
        });
      },
      settled: () => Promise.allSettled(sends),
    };
  }

  async function holdFirstWhileSecondWaits(hook: Awaited<ReturnType<typeof openSession>>) {
    const first = Promise.withResolvers<void>();
    const { send, settled } = sendingFrom(hook);
    promptPostHeld = first.promise;
    send("first");
    await waitFor(() => expect(promptTexts()).toEqual(["first"]));
    promptPostHeld = null;
    send("second");
    await flushAsync();
    expect(promptTexts()).toEqual(["first"]);
    expect(hook.result.current.state.queuedPrompts.filter((prompt) => prompt.waiting)).toMatchObject([
      { text: "second", pending: true },
    ]);
    return {
      send,
      answerFirst: () => act(async () => first.resolve()),
      finish: () =>
        act(async () => {
          first.resolve();
          await settled();
        }),
      settled,
    };
  }

  const imageOf = (characters: number): PromptAttachmentInput => ({
    kind: "image",
    mimeType: "image/png",
    name: "shot.png",
    dataB64: "A".repeat(characters),
  });

  // Why the earlier one failed is its outcome's to say (refused) or its labelled row's (may have run), not the strip's.
  it.each([
    { answer: "accepted", setup: () => void (serverBusy = true), onServer: ["first", "second"], why: null },
    {
      answer: "refused with a 4xx",
      setup: () => void promptFailures.set("first", 422),
      onServer: [],
      why: "Refused (422): rejected",
    },
    {
      answer: "failed with a 5xx",
      setup: () => void promptFailures.set("first", 500),
      onServer: [],
      why: "Error 500: rejected",
    },
    {
      answer: "lost to a network error",
      setup: () => void promptFailures.set("first", "network"),
      onServer: [],
      why: "No answer from the Daemon",
      posted: ["first", "first", "second"],
    },
  ])("holds the next prompt as a waiting row until the earlier one is $answer, and says why", async (row) => {
    row.setup();
    const hook = await openSession(`sess-ordered-${row.answer.replace(/\W+/g, "-")}`);
    const { answerFirst, finish, settled } = await holdFirstWhileSecondWaits(hook);
    try {
      await answerFirst();
      await waitFor(() => expect(promptTexts()).toEqual(row.posted ?? ["first", "second"]));
      expect(waitingTexts(hook)).toEqual([]);
    } finally {
      await finish();
    }
    expect(textsOnServer()).toEqual(row.onServer);
    const [first] = await settled();
    const outcome = first?.status === "fulfilled" ? first.value : null;
    const labelled = hook.result.current.state.optimisticRows.find((r) => r.text === "first");
    expect(outcome?.kind === "unsent" ? outcome.reason : (labelled?.sendFailure ?? null)).toBe(row.why);
    expect(hook.result.current.state.interactionError).toBeNull();
  });

  it("holds the next prompt until the earlier one's /queue fallback commits", async () => {
    workerDown = true;
    const hook = await openSession("sess-ordered-fallback");
    const fallback = Promise.withResolvers<void>();
    queuePostUncommitted = fallback.promise;
    const { answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
    try {
      await answerFirst();
      await waitFor(() => expect(posts("/queue")).toHaveLength(1));
      await flushAsync();
      expect(promptTexts()).toEqual(["first"]);
      await act(async () => fallback.resolve());
      await waitFor(() => expect(promptTexts()).toEqual(["first", "second"]));
    } finally {
      fallback.resolve();
      await finish();
    }
    expect(textsOnServer()).toEqual(["first", "second"]);
  });

  it("sends the next prompt when the earlier one can't wake a snoozed session, and says why for that one", async () => {
    serverBusy = true;
    const wake = Promise.withResolvers<SessionResponse | null>();
    vi.mocked(setSessionSnooze)
      .mockReturnValueOnce(wake.promise)
      .mockResolvedValueOnce({} as SessionResponse);
    const hook = await openSession("sess-ordered-wake", "running", null, "2099-01-01T00:00:00Z");
    const { send, settled } = sendingFrom(hook);
    try {
      send("first");
      send("second");
      await waitFor(() => expect(waitingTexts(hook)).toEqual(["second"]));
      await act(async () => wake.resolve(null));
      await waitFor(() => expect(promptTexts()).toEqual(["second"]));
      const [first] = await act(settled);
      expect(first).toMatchObject({
        status: "fulfilled",
        value: { kind: "unsent", reason: "Could not wake this session" },
      });
    } finally {
      await act(async () => {
        wake.resolve(null);
        await settled();
      });
    }
  });

  it("sends the next prompt when the earlier send throws", async () => {
    serverBusy = true;
    const hook = await openSession("sess-ordered-throw");
    vi.mocked(reportAcpInteraction).mockImplementationOnce(() => {
      throw new Error("interaction failed");
    });
    const { answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
    try {
      await answerFirst();
      await waitFor(() => expect(textsOnServer()).toEqual(["first", "second"]));
    } finally {
      await finish();
    }
  });

  it.each([
    { name: "a text-only message", attachments: undefined, limit: WRITE_RECEIPT_DEADLINE_MS },
    {
      name: "a message with 25000 base64 characters of attachments",
      attachments: [imageOf(10_000), imageOf(15_000)],
      limit: WRITE_RECEIPT_DEADLINE_MS + 100,
    },
  ])(
    "sends the next prompt $limit ms after $name starts, and shows a late answer once",
    async ({ attachments, limit }) => {
      vi.useFakeTimers();
      serverBusy = true;
      const hook = await openSession(`sess-limit-${limit}`);
      const held = Promise.withResolvers<void>();
      const { send, settled } = sendingFrom(hook);
      promptPostHeld = held.promise;
      try {
        send("first", attachments);
        await flushAsync();
        expect(promptTexts()).toEqual(["first"]);
        promptPostHeld = null;
        send("second");
        await act(() => vi.advanceTimersByTimeAsync(limit - 1));
        expect(promptTexts()).toEqual(["first"]);
        await act(() => vi.advanceTimersByTimeAsync(1));
        expect(promptTexts()).toEqual(["first", "second"]);
        send("third");
        expect(promptTexts()).toEqual(["first", "second", "third"]);

        await act(async () => held.resolve());
        await act(async () => void (await settled()));
        await flushAsync();
        expect(promptTexts()).toEqual(["first", "second", "third"]);
        expect(posts("/queue")).toEqual([]);
        expect(textsOnServer().sort()).toEqual(["first", "second", "third"]);
        expect(hook.result.current.state.queuedPrompts.map((prompt) => prompt.text).sort()).toEqual([
          "first",
          "second",
          "third",
        ]);
      } finally {
        await act(async () => {
          held.resolve();
          await settled();
        });
      }
    },
  );

  it.each([
    {
      change: "edits",
      run: async (acp: ReturnType<typeof useAcpSession>, rowId: string) =>
        expect(await acp.editQueuedPrompt(rowId, "second edited")).toBe(true),
      shown: ["second edited"],
      posted: ["first", "second edited", "third"],
      outcome: { kind: "accepted", edited: "second edited" },
    },
    {
      change: "removes",
      run: (acp: ReturnType<typeof useAcpSession>, rowId: string) => acp.removeQueuedPrompt(rowId),
      shown: [],
      posted: ["first", "third"],
      outcome: { kind: "refused" },
    },
  ])(
    "$change a waiting prompt without asking the Daemon, and a third prompt still waits",
    async ({ change, run, shown, posted, outcome }) => {
      serverBusy = true;
      const hook = await openSession(`sess-waiting-${change}`);
      const { send, answerFirst, finish, settled } = await holdFirstWhileSecondWaits(hook);
      try {
        const rowId = hook.result.current.state.queuedPrompts[0]!.id;
        await act(async () => void (await run(hook.result.current, rowId)));
        expect(waitingTexts(hook)).toEqual(shown);
        send("third");
        await flushAsync();
        expect(waitingTexts(hook)).toEqual([...shown, "third"]);
        expect(promptTexts()).toEqual(["first"]);

        await answerFirst();
        await waitFor(() => expect(promptTexts()).toEqual(posted));
        const rowRequests = calls.filter(
          (call) => (call.method === "PATCH" || call.method === "DELETE") && call.url.includes("/queue/"),
        );
        expect(rowRequests).toEqual([]);
      } finally {
        await finish();
      }
      expect((await settled())[1]).toMatchObject({ value: outcome });
      expect(textsOnServer()).toEqual(posted);
    },
  );

  it("keeps a hidden waiting prompt in order when clearing only the shown row", async () => {
    serverBusy = true;
    serverQueue.set("shown", row("shown", "shown"));
    const id = "sess-waiting-clear-shown";
    const hook = await openSession(id);
    const { answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
    const hidden = Promise.withResolvers<void>();
    promptPostHeld = hidden.promise;
    try {
      act(() => hook.result.current.clearQueue(["shown"]));
      expect(waitingTexts(hook)).toEqual(["second"]);
      await answerFirst();
      await waitFor(() => expect(promptTexts()).toEqual(["first", "second"]));
      await waitFor(() => expect(textsOnServer()).toEqual(["first"]));
      expect(clearRequests(id).map((c) => JSON.parse(c.body!))).toEqual([{ remove_ids: ["shown"] }]);
    } finally {
      hidden.resolve();
      await finish();
    }
    expect(textsOnServer()).toEqual(["first", "second"]);
  });

  it.each([
    { outcome: "clears", error: null, onServer: ["first", "next"] },
    { outcome: "is refused", error: 403, onServer: ["shown", "first", "next"] },
  ])("never sends a waiting prompt after Clear all $outcome, and sends the next one at once", async (scenario) => {
    serverBusy = true;
    const id = `sess-waiting-clear-${scenario.error}`;
    clearReply = scenario.error ?? "ok";
    serverQueue.set("shown", row("shown", "shown"));
    const hook = await openSession(id);
    const { send, answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
    try {
      const selected = hook.result.current.state.queuedPrompts.map((q) => q.id);
      act(() => hook.result.current.clearQueue(selected));
      await answerFirst();
      await waitFor(() => expect(clearRequests(id)).toHaveLength(1));
      await waitFor(() => expect(hook.result.current.queueClearState).toBeNull());
      expect(hook.result.current.state.queuedPrompts.map((prompt) => prompt.text)).not.toContain("second");
      send("next");
      expect(promptTexts()).toEqual(["first", "next"]);
    } finally {
      await finish();
    }
    expect(textsOnServer()).toEqual(scenario.onServer);
  });

  it.each([
    { outcome: "sends it", failure: undefined },
    { outcome: "marks its failure in the reopened view", failure: 500 },
  ])("a waiting prompt posts once to /acp/prompt after a leave and reopen and $outcome", async ({ failure }) => {
    serverBusy = true;
    const id = `sess-waiting-reopen-${failure}`;
    if (failure) promptFailures.set("second", failure);
    const hook = await openSession(id);
    const { answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
    try {
      hook.unmount();
      const listed = vi.mocked(listServerQueue).mock.calls.length;
      const reopened = await openSession(id);
      await waitFor(() => expect(vi.mocked(listServerQueue).mock.calls.length).toBeGreaterThan(listed));
      expect(waitingTexts(reopened)).toEqual(["second"]);

      await answerFirst();
      await waitFor(() => expect(promptTexts()).toEqual(["first", "second"]));
      expect(posts("/queue")).toEqual([]);
      if (failure) {
        await waitFor(() =>
          expect(reopened.result.current.state.optimisticRows.find((r) => r.text === "second")).toMatchObject({
            unconfirmed: true,
            sendFailure: `Error ${failure}: rejected`,
          }),
        );
      } else {
        expect(textsOnServer()).toEqual(["first", "second"]);
      }
    } finally {
      await finish();
    }
  });

  it("drops a sent prompt's stale waiting row when a reopened view still holds it, instead of re-sending it", async () => {
    const id = "sess-waiting-stale-view";
    const hook = await openSession(id);
    const { answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
    try {
      hook.unmount();
      const readWhileWaiting = cacheGet(id)!;
      await answerFirst();
      await waitFor(() => expect(promptTexts()).toEqual(["first", "second"]));
      cacheSet(id, readWhileWaiting);

      const listed = vi.mocked(listServerQueue).mock.calls.length;
      const reopened = await openSession(id);
      await waitFor(() => expect(vi.mocked(listServerQueue).mock.calls.length).toBeGreaterThan(listed));
      await flushAsync();
      expect(posts("/queue")).toEqual([]);
      expect(reopened.result.current.state.queuedPrompts).toEqual([]);
    } finally {
      await finish();
    }
  });

  it("keeps a waiting text-only prompt across a page reload and sends it once the send ahead has run out", async () => {
    serverBusy = true;
    const id = "sess-waiting-reload";
    const hook = await openSession(id);
    const { finish } = await holdFirstWhileSecondWaits(hook);
    let closeReloaded = () => {};
    // The reload comes after the send ahead's deadline; before it, a page leaves the row to the page that held it.
    const now = Date.now.bind(Date);
    const later = vi.spyOn(Date, "now").mockImplementation(() => now() + WRITE_RECEIPT_DEADLINE_MS + 1000);
    try {
      hook.unmount();
      vi.resetModules();
      const reloadedPage = await import("./useAcpSession");
      const reloaded = renderHook(() => reloadedPage.useAcpSession(id), { wrapper: profileWrapper });
      closeReloaded = reloaded.unmount;
      await flushAsync();
      expect(reloaded.result.current.state.queuedPrompts).toMatchObject([{ text: "second", pending: true }]);
      expect(reloaded.result.current.state.queuedPrompts[0]!.waiting).toBeFalsy();
      expect(timesPosted("second")).toBe(0);

      lastSocket().open();
      lastSocket().message(currentControlSnapshot(reloaded.result.current.state, { ready: true }));
      await waitFor(() => expect(textsOnServer()).toEqual(["second"]));
      expect(timesPosted("second")).toBe(1);
    } finally {
      later.mockRestore();
      closeReloaded();
      await finish();
    }
  });

  // Send again takes its place at the click and reads its files; "second" is sent meanwhile.
  async function secondWaitsBehindPlace(hook: Awaited<ReturnType<typeof openSession>>, id: string) {
    const place = reserveSendPlace(id, "p-resent", 60_000);
    const { send, settled } = sendingFrom(hook);
    send("second");
    await act(() => flushAsync());
    expect(promptTexts()).toEqual([]);
    expect(waitingTexts(hook)).toEqual(["second"]);
    return { place, send, settled: () => act(async () => void (await settled())) };
  }

  it("holds a prompt sent while Send again reads its files as waiting, and sends it after the resend", async () => {
    const id = "sess-place-order";
    const hook = await openSession(id);
    const { place, settled } = await secondWaitsBehindPlace(hook, id);
    expect(hook.result.current.resending).toEqual(["p-resent"]);
    expect(place.claim()).toBe(true);
    act(() => void hook.result.current.sendPrompt("resent", undefined, place).catch(() => {}));
    await waitFor(() => expect(promptTexts()).toEqual(["resent", "second"]));
    expect(waitingTexts(hook)).toEqual([]);
    await waitFor(() => expect(hook.result.current.resending).toEqual([]));
    await settled();
  });

  it("keeps a row waiting behind Send again in order when a second page opens, and it goes once", async () => {
    serverBusy = true;
    const id = "sess-place-second-page";
    const hook = await openSession(id);
    const { place, settled } = await secondWaitsBehindPlace(hook, id);
    vi.resetModules();
    const secondPage = await import("./useAcpSession");
    const second = renderHook(() => secondPage.useAcpSession(id), { wrapper: profileWrapper });
    try {
      await flushAsync();
      expect(second.result.current.state.queuedPrompts).toMatchObject([{ text: "second", pending: true }]);
      lastSocket().open();
      await act(() => flushAsync());
      // The second page has replayed its stored rows and left the held one.
      expect(textsOnServer()).toEqual([]);
      expect(place.claim()).toBe(true);
      act(() => void hook.result.current.sendPrompt("resent", undefined, place).catch(() => {}));
      await waitFor(() => expect(textsOnServer()).toEqual(["resent", "second"]));
      expect(timesPosted("second")).toBe(1);
    } finally {
      second.unmount();
      place.release();
      await settled();
    }
  });

  // A reload `shiftMs` after the steps, while a row is still held behind the first page's send.
  async function reload(id: string, shiftMs: number) {
    const now = Date.now.bind(Date);
    const later = vi.spyOn(Date, "now").mockImplementation(() => now() + shiftMs);
    onTestFinished(() => later.mockRestore());
    vi.resetModules();
    const page = await import("./useAcpSession");
    const reloaded = renderHook(() => page.useAcpSession(id), { wrapper: profileWrapper });
    onTestFinished(() => reloaded.unmount());
    await flushAsync();
    lastSocket().open();
    await flushAsync();
    lastSocket().message(currentControlSnapshot(reloaded.result.current.state, { ready: true }));
    await act(() => flushAsync());
    return reloaded;
  }

  it("makes a send after a reload wait behind a row still held from before it", async () => {
    serverBusy = true;
    const id = "sess-reload-then-send";
    const hook = await openSession(id);
    // The hold below runs out on fake time; real time still runs, for waitFor.
    vi.useFakeTimers({ shouldAdvanceTime: true });
    onTestFinished(() => void vi.useRealTimers());
    const { finish } = await holdFirstWhileSecondWaits(hook);
    onTestFinished(() => finish());
    hook.unmount();
    // 5 s later, so the hold runs out here 5 s before the first page, still in this process, would post second itself.
    const reloaded = await reload(id, 5000);
    act(() => void reloaded.result.current.sendPrompt("third").catch(() => {}));
    await act(() => flushAsync());
    expect(waitingTexts(reloaded)).toEqual(["third"]);
    expect([timesPosted("second"), timesPosted("third")]).toEqual([0, 0]);
    expect(reloaded.result.current.sendsHeld, "so the composer keeps a message with files").toBe(true);
    // The view goes, as a switch to Terminal unmounts it, and the hold runs out: with no view to replay second, third
    // waits too.
    reloaded.unmount();
    await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS - 4000);
    await act(() => flushAsync());
    expect([timesPosted("second"), timesPosted("third")]).toEqual([0, 0]);
    // A view comes back and replays second, and third follows it.
    const page = await import("./useAcpSession");
    const back = renderHook(() => page.useAcpSession(id), { wrapper: profileWrapper });
    onTestFinished(() => back.unmount());
    await flushAsync();
    lastSocket().open();
    await flushAsync();
    lastSocket().message(currentControlSnapshot(back.result.current.state, { ready: true }));
    await waitFor(() => expect(timesPosted("third")).toBe(1));
    const sent = () =>
      calls.flatMap((c) =>
        c.method === "POST" && /\/(acp\/prompt|queue)$/.test(c.url) ? [JSON.parse(c.body!).text] : [],
      );
    expect(sent().filter((t) => t === "second" || t === "third")).toEqual(["second", "third"]);
    await waitFor(() => expect(back.result.current.sendsHeld).toBe(false));
  });

  it.each(["before the hold runs out", "while the row waits for a view"])(
    "retires a held row another tab finished %s, and sends the row behind it",
    async (when) => {
      serverBusy = true;
      const id = `sess-reload-finished-${when.split(" ").at(-1)}`;
      const hook = await openSession(id);
      vi.useFakeTimers({ shouldAdvanceTime: true });
      onTestFinished(() => void vi.useRealTimers());
      const { finish } = await holdFirstWhileSecondWaits(hook);
      onTestFinished(() => finish());
      hook.unmount();
      const reloaded = await reload(id, 5000);
      const second = reloaded.result.current.state.queuedPrompts.find((q) => q.text === "second")!;
      act(() => void reloaded.result.current.sendPrompt("third").catch(() => {}));
      await act(() => flushAsync());
      expect(waitingTexts(reloaded)).toEqual(["third"]);
      // What another tab writes when it removes or confirms the row, as its storage event.
      const otherTabFinishes = () => {
        const key = `${PENDING_DONE_KEY_PREFIX}${id}:${second.id}`;
        const newValue = JSON.stringify({ savedAt: Date.now() });
        localStorage.setItem(key, newValue);
        window.dispatchEvent(new StorageEvent("storage", { key, newValue }));
      };
      if (when.startsWith("before")) otherTabFinishes();
      else reloaded.unmount();
      await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS - 4000);
      await act(() => flushAsync());
      if (!when.startsWith("before")) {
        expect(timesPosted("third"), "waits for the view").toBe(0);
        otherTabFinishes();
      }
      await waitFor(() => expect(timesPosted("third")).toBe(1));
      expect(timesPosted("second")).toBe(0);
      if (when.startsWith("before"))
        expect(reloaded.result.current.state.queuedPrompts.some((q) => q.id === second.id)).toBe(false);
    },
  );

  it("resumes a held row a closed view left waiting, once a later view reconnects, and sends the row behind it once", async () => {
    serverBusy = true;
    const id = "sess-reload-remount-drop";
    const hook = await openSession(id);
    vi.useFakeTimers({ shouldAdvanceTime: true });
    onTestFinished(() => void vi.useRealTimers());
    const { finish } = await holdFirstWhileSecondWaits(hook);
    onTestFinished(() => finish());
    hook.unmount();
    const reloaded = await reload(id, 5000);
    act(() => void reloaded.result.current.sendPrompt("third").catch(() => {}));
    await act(() => flushAsync());
    // To Terminal and back while the hold runs, then the connection drops across its end.
    reloaded.unmount();
    const page = await import("./useAcpSession");
    const back = renderHook(() => page.useAcpSession(id), { wrapper: profileWrapper });
    onTestFinished(() => back.unmount());
    const ready = async () => {
      await flushAsync();
      lastSocket().open();
      await flushAsync();
      lastSocket().message(currentControlSnapshot(back.result.current.state, { ready: true }));
    };
    await ready();
    act(() => lastSocket().drop());
    await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS - 4000);
    await act(() => flushAsync());
    expect(timesPosted("second")).toBe(0);
    act(() => back.result.current.manualReconnect());
    await ready();
    await waitFor(() => expect(timesPosted("third")).toBe(1));
    const sent = calls
      .filter((c) => c.method === "POST" && (c.url.endsWith("/queue") || c.url.endsWith("/acp/prompt")))
      .map((c) => (JSON.parse(c.body!) as { text: string }).text);
    expect(sent.filter((text) => text === "second" || text === "third")).toEqual(["second", "third"]);
    await waitFor(() => expect(back.result.current.sendsHeld).toBe(false));
  });

  it("sends the row behind a held one whose replay fails after a view comes back, and keeps the failed one to retry", async () => {
    serverBusy = true;
    const id = "sess-reload-replay-fails";
    const hook = await openSession(id);
    vi.useFakeTimers({ shouldAdvanceTime: true });
    onTestFinished(() => void vi.useRealTimers());
    const { finish } = await holdFirstWhileSecondWaits(hook);
    onTestFinished(() => finish());
    hook.unmount();
    const reloaded = await reload(id, 5000);
    act(() => void reloaded.result.current.sendPrompt("third").catch(() => {}));
    await act(() => flushAsync());
    // The view goes, the hold runs out, and second waits for a view to replay it.
    reloaded.unmount();
    await vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS - 4000);
    await act(() => flushAsync());
    expect(timesPosted("third")).toBe(0);
    queuePostRefused.add("second");
    const page = await import("./useAcpSession");
    const back = renderHook(() => page.useAcpSession(id), { wrapper: profileWrapper });
    onTestFinished(() => back.unmount());
    await flushAsync();
    lastSocket().open();
    await flushAsync();
    lastSocket().message(currentControlSnapshot(back.result.current.state, { ready: true }));
    await waitFor(() => expect(timesPosted("third")).toBe(1));
    // Kept, not posted, for Retry.
    expect(back.result.current.state.queuedPrompts.filter((q) => q.text === "second")).toMatchObject([
      { pending: true },
    ]);
    await waitFor(() => expect(back.result.current.sendsHeld).toBe(false));
  });

  it("holds a row behind a Send again place for as long as the place's upload may take", async () => {
    const id = "sess-place-upload";
    const hook = await openSession(id);
    const before = Date.now();
    const place = reserveSendPlace(id, "p-resent", 10_000, undefined, 2_500_000);
    const { send, settled } = sendingFrom(hook);
    onTestFinished(async () => {
      place.release();
      await act(async () => void (await settled()));
    });
    send("second");
    await act(() => flushAsync());
    // The read, then the write deadline and 2,500,000 base64 characters at 250 a millisecond.
    const [row] = hook.result.current.state.queuedPrompts;
    expect(row!.holdUntil! - before).toBeGreaterThanOrEqual(10_000 + WRITE_RECEIPT_DEADLINE_MS + 10_000);
  });

  it("keeps two rows behind Send again in order when a reload comes after the later one's own time", async () => {
    const id = "sess-reload-two-behind";
    const hook = await openSession(id);
    const { place, send, settled } = await secondWaitsBehindPlace(hook, id);
    onTestFinished(async () => {
      place.release();
      await settled();
    });
    send("third");
    await act(() => flushAsync());
    expect(waitingTexts(hook)).toEqual(["second", "third"]);
    hook.unmount();
    // Past the write deadline of "third" alone, but not the place ahead of "second".
    const reloaded = await reload(id, WRITE_RECEIPT_DEADLINE_MS + 5000);
    expect(reloaded.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["second", "third"]);
    expect([timesPosted("second"), timesPosted("third")]).toEqual([0, 0]);
  });

  it.each(["before", "after"])(
    "keeps a prompt sent %s a later Send again gives up waiting behind the earlier one",
    async (when) => {
      const id = `sess-place-middle-${when}`;
      const hook = await openSession(id);
      const first = reserveSendPlace(id, "p-first", 60_000);
      const middle = reserveSendPlace(id, "p-middle", 60_000);
      const { send, settled } = sendingFrom(hook);
      if (when === "before") send("third");
      act(() => middle.release());
      expect(hook.result.current.resending).toEqual(["p-first"]);
      if (when === "after") send("third");
      await act(() => flushAsync());
      expect(promptTexts()).toEqual([]);
      expect(waitingTexts(hook)).toEqual(["third"]);
      expect(first.claim()).toBe(true);
      act(() => void hook.result.current.sendPrompt("resent", undefined, first).catch(() => {}));
      await waitFor(() => expect(promptTexts()).toEqual(["resent", "third"]));
      await act(async () => void (await settled()));
    },
  );

  it.each(["on an archived Session", "while the connection is down"])(
    "gives up a claimed Send again place refused %s, so a later send goes",
    async (how) => {
      const id = `sess-place-refused-${how.split(" ").at(-1)}`;
      const archived = how.includes("archived");
      const hook = renderHook(({ archivedAt }) => useAcpSession(id, "running", archivedAt), {
        wrapper: profileWrapper,
        initialProps: { archivedAt: archived ? "2026-12-27T00:00:00Z" : (null as string | null) },
      });
      const ready = async () => {
        await flushAsync();
        lastSocket().open();
        await flushAsync();
        lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
      };
      await ready();
      const place = reserveSendPlace(id, "p-resent", 60_000);
      expect(place.claim()).toBe(true);
      // The files are read; then the connection drops before the send.
      if (!archived) act(() => lastSocket().drop());
      const refused = await act(() => hook.result.current.sendPrompt("resent", undefined, place));
      expect(refused.kind).toBe("unsent");
      if (archived) hook.rerender({ archivedAt: null });
      else {
        act(() => hook.result.current.manualReconnect());
        await ready();
      }
      const { send, settled } = sendingFrom(hook);
      send("next");
      await waitFor(() => expect(promptTexts()).toEqual(["next"]));
      await act(async () => void (await settled()));
    },
  );

  it("gives a Send again place up at its deadline, sending the waiting prompt once; a late claim fails", async () => {
    const id = "sess-place-deadline";
    const hook = await openSession(id);
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    onTestFinished(() => void vi.useRealTimers());
    const expired = vi.fn();
    const place = reserveSendPlace(id, "p-resent", 1_000, expired);
    const { send, settled } = sendingFrom(hook);
    send("second");
    await act(() => vi.advanceTimersByTimeAsync(999));
    expect(waitingTexts(hook)).toEqual(["second"]);
    expect(promptTexts()).toEqual([]);
    expect(expired).not.toHaveBeenCalled();
    await act(() => vi.advanceTimersByTimeAsync(1));
    vi.useRealTimers();
    await waitFor(() => expect(promptTexts()).toEqual(["second"]));
    expect(hook.result.current.resending).toEqual([]);
    expect(place.claim()).toBe(false);
    place.release();
    expect(expired).toHaveBeenCalledOnce();
    await act(async () => void (await settled()));
    expect(timesPosted("second")).toBe(1);
  });

  it.each(["page reload", "leave and reopen"])(
    "re-sends an edited waiting prompt whose /queue fallback failed after a %s, under the same id",
    async (how) => {
      serverBusy = true;
      const id = `sess-waiting-fallback-${how.replaceAll(" ", "-")}`;
      const hook = await openSession(id);
      const { answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
      const fallback = Promise.withResolvers<void>();
      let closeReopened = () => {};
      try {
        const rowId = hook.result.current.state.queuedPrompts[0]!.id;
        await act(async () => void (await hook.result.current.editQueuedPrompt(rowId, "second edited")));
        workerDown = true;
        queuePostUncommitted = fallback.promise;
        await answerFirst();
        await waitFor(() => expect(posts("/queue")).toHaveLength(1));
        await act(async () => fallback.reject(new TypeError("Failed to fetch")));
        await finish();
        expect(textsOnServer()).toEqual(["first"]);
        queuePostUncommitted = null;

        hook.unmount();
        let useSession = useAcpSession;
        if (how === "page reload") {
          vi.resetModules();
          useSession = (await import("./useAcpSession")).useAcpSession;
        }
        const reopened = renderHook(() => useSession(id), { wrapper: profileWrapper });
        closeReopened = reopened.unmount;
        await flushAsync();
        lastSocket().open();
        lastSocket().message(currentControlSnapshot(reopened.result.current.state, { ready: true }));
        await waitFor(() => expect(textsOnServer()).toEqual(["first", "second edited"]));
        const promptId = JSON.parse(posts("/acp/prompt")[1]!.body!).prompt_id;
        expect(posts("/queue").map((call) => JSON.parse(call.body!))).toMatchObject([
          { id: promptId, text: "second edited" },
          { id: promptId, text: "second edited" },
        ]);
      } finally {
        closeReopened();
        await finish();
      }
    },
  );

  it("never re-sends a waiting prompt to /queue when the socket opens behind another row's slow re-send", async () => {
    serverBusy = true;
    const id = "sess-waiting-first-open";
    const unconfirmed = { id: "u1", text: "unconfirmed", queuedAt: "2026-01-01T00:00:00.000Z", pending: true };
    const state = { ...emptyAcpState(), queuedPrompts: [unconfirmed] };
    localStorage.setItem(`${STORAGE_KEY_PREFIX}${id}`, JSON.stringify({ savedAt: Date.now(), state }));
    const hook = render(id);
    await flushAsync();
    const resend = Promise.withResolvers<void>();
    queuePostHeld = resend.promise;
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
    const { answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
    try {
      await waitFor(() => expect(posts("/queue")).toHaveLength(1));
      await answerFirst();
      await waitFor(() => expect(promptTexts()).toEqual(["first", "second"]));
      const listed = vi.mocked(listServerQueue).mock.calls.length;
      await act(async () => resend.resolve());
      await waitFor(() => expect(vi.mocked(listServerQueue).mock.calls.length).toBeGreaterThan(listed));
      expect(posts("/queue").map((call) => JSON.parse(call.body!).text)).toEqual(["unconfirmed"]);
    } finally {
      resend.resolve();
      await finish();
    }
  });

  it("lends the sidebar its queue count only from the queue list after an open until the close", async () => {
    const id = "sess-live-count";
    const persisted = ["p1", "p2", "p3"].map((pid) => ({ id: pid, text: pid, queuedAt: "2026-01-01T00:00:00.000Z" }));
    localStorage.setItem(
      `${STORAGE_KEY_PREFIX}${id}`,
      JSON.stringify({ savedAt: Date.now(), state: { ...emptyAcpState(), queuedPrompts: persisted } }),
    );
    serverQueue.set("q1", row("q1", "held"));
    const hook = render(id);
    await flushAsync();
    // The persisted copy is on screen but isn't the Daemon's queue.
    expect(hook.result.current.state.queuedPrompts).toHaveLength(3);
    expect(getLiveQueueCount(id)).toBeUndefined();

    const list = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queueListHeld = list.promise;
    queueListStarted = started.resolve;
    lastSocket().open();
    await started.promise;
    // Open, but the Daemon's list hasn't arrived: the persisted copy still isn't lent.
    expect(getLiveQueueCount(id)).toBeUndefined();
    queueListHeld = null;
    list.resolve();
    await waitFor(() => expect(getLiveQueueCount(id)).toBe(1));

    // A row queued here counts before any session list could report it.
    serverBusy = true;
    lastSocket().message({ session_id: id, seq: 1, event: { UserPromptSent: { text: "kick" } } });
    await flushAsync();
    lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
    await flushAsync();
    act(() => void hook.result.current.sendPrompt("follow-up"));
    await flushAsync();
    expect(getLiveQueueCount(id)).toBe(2);

    lastSocket().drop();
    await flushAsync();
    expect(getLiveQueueCount(id)).toBeUndefined();

    act(() => hook.result.current.manualReconnect());
    await flushAsync();
    lastSocket().open();
    await flushAsync();
    expect(getLiveQueueCount(id)).toBe(2);
    hook.unmount();
    expect(getLiveQueueCount(id)).toBeUndefined();
  });

  it("falls back to the Daemon's count when a queue list fails, and re-lists when the polled count changes", async () => {
    const id = "sess-polled";
    const persisted = ["p1", "p2"].map((pid) => ({ id: pid, text: pid, queuedAt: "2026-01-01T00:00:00.000Z" }));
    localStorage.setItem(
      `${STORAGE_KEY_PREFIX}${id}`,
      JSON.stringify({ savedAt: Date.now(), state: { ...emptyAcpState(), queuedPrompts: persisted } }),
    );
    serverQueue.set("q1", row("q1", "first"));
    queueListFails = true;
    const hook = renderHook(
      ({ polled }: { polled: number }) => ({
        acp: useAcpSession(id, "running", null, null, polled),
        chip: useQueuedCounts([{ id, queued_count: polled } as SessionResponse]),
      }),
      { wrapper: profileWrapper, initialProps: { polled: 1 } },
    );
    await flushAsync();
    lastSocket().open();
    await waitFor(() => expect(listServerQueue).toHaveBeenCalledTimes(1));
    // The hook's continuation was registered on this promise first, so it has run once this settles.
    await act(async () => {
      await vi.mocked(listServerQueue).mock.results[0]!.value;
    });
    expect(getLiveQueueCount(id)).toBeUndefined();
    expect(hook.result.current.chip).toEqual([1]);
    // The rows on screen are still the persisted copy, so changing them lends no count either.
    expect(hook.result.current.acp.state.queuedPrompts.map((q) => q.id)).toEqual(["p1", "p2"]);
    act(() => hook.result.current.acp.removeQueuedPrompt("p1"));
    expect(getLiveQueueCount(id)).toBeUndefined();
    expect(hook.result.current.chip).toEqual([1]);

    // Another tab queues a row; the next poll reports it and this tab re-lists.
    queueListFails = false;
    serverQueue.set("q2", row("q2", "from another tab"));
    hook.rerender({ polled: 2 });
    await waitFor(() => expect(getLiveQueueCount(id)).toBe(2));
    expect(hook.result.current.chip).toEqual([2]);
    expect(hook.result.current.acp.state.queuedPrompts.map((q) => q.text)).toEqual(["first", "from another tab"]);

    // A refresh that fails after a list succeeded stops lending this tab's now stale count.
    queueListFails = true;
    serverQueue.set("q3", row("q3", "third"));
    hook.rerender({ polled: 3 });
    await waitFor(() => expect(getLiveQueueCount(id)).toBeUndefined());
    expect(hook.result.current.chip).toEqual([3]);
    expect(hook.result.current.acp.state.queuedPrompts.map((q) => q.text)).toEqual(["first", "from another tab"]);
    queueListFails = false;
    hook.rerender({ polled: 4 });
    await waitFor(() => expect(getLiveQueueCount(id)).toBe(3));
    hook.unmount();
  });

  it.each([
    ["edit", (acp: ReturnType<typeof useAcpSession>) => void acp.editQueuedPrompt("q1", "edited"), ["edited"]],
    ["removal", (acp: ReturnType<typeof useAcpSession>) => acp.removeQueuedPrompt("q1"), []],
    ["clear", (acp: ReturnType<typeof useAcpSession>) => acp.clearQueue(["q1"]), []],
  ])("lists up-to-date rows after a pending %s commits", async (name, mutate, expected) => {
    const id = "sess-pending-write";
    serverQueue.set("q1", row("q1", "original"));
    const hook = renderHook(({ polled }: { polled: number }) => useAcpSession(id, "running", null, null, polled), {
      wrapper: profileWrapper,
      initialProps: { polled: 0 },
    });
    await flushAsync();
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
    await waitFor(() => expect(hook.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["original"]));

    // An in-flight write must not let hydration display old rows.
    const commit = Promise.withResolvers<void>();
    if (name === "edit") queuePatchHeld = commit.promise;
    else queueRemovalHeld = commit.promise;
    act(() => mutate(hook.result.current));
    await waitFor(() => expect(calls.some((c) => c.method === (name === "removal" ? "DELETE" : "PATCH"))).toBe(true));
    const snapshot = [...serverQueue.values()].map((r) => ({ ...r }));
    if (name !== "clear") vi.mocked(listServerQueue).mockImplementationOnce(async () => snapshot);
    vi.mocked(listServerQueue).mockClear();
    hook.rerender({ polled: 1 });
    try {
      await flushAsync();
      expect(listServerQueue).toHaveBeenCalledTimes(name === "clear" ? 0 : 1);
      serverQueue.set("q2", row("q2", "added by another client"));
    } finally {
      await act(async () => commit.resolve());
    }
    await waitFor(() =>
      expect(hook.result.current.state.queuedPrompts.map((q) => q.text)).toEqual([
        ...expected,
        "added by another client",
      ]),
    );
    await waitFor(() => expect(listServerQueue).toHaveBeenCalledTimes(name === "clear" ? 1 : 2));
    hook.unmount();
  });

  it.each([
    { reply: "refused", recovery: "same mount" },
    { reply: "refused", recovery: "authority restored" },
    { reply: "lost", recovery: "reload" },
    { reply: "lost", recovery: "reload after a stale tab edit" },
    { reply: "lost", recovery: "reopen with unreadable storage" },
    { reply: "lost", recovery: "reload then reopen with unreadable storage" },
  ] as const)(
    "handles a $reply Clear after deferring a pending prompt during queue migration ($recovery)",
    async ({ reply, recovery }) => {
      const id = `sess-pending-clear-${reply}-${recovery.replaceAll(" ", "-")}`;
      const staleEdit = recovery === "reload after a stale tab edit";
      const queuedPrompts = ["A", "B", "C"].map((id) => ({
        id,
        text: id,
        queuedAt: "2026-01-01T00:00:00.000Z",
        pending: true,
      }));
      cacheSet(id, { ...emptyAcpState(), queuedPrompts });
      const firstPost = Promise.withResolvers<void>();
      const started = Promise.withResolvers<void>();
      // A commits after the read-only list and before Clear, with its receipt still outstanding.
      queuePostHeld = firstPost.promise;
      queuePostStarted = started.resolve;
      const hook = await openSession(id);
      await started.promise;
      queuePostHeld = null;
      queuePostStarted = null;

      let editFromOtherTab: (() => void) | undefined;
      if (staleEdit) {
        vi.resetModules();
        const otherTab = await import("./acpSession/stateCache");
        const stale = otherTab.cacheGet(id)!;
        editFromOtherTab = () => {
          otherTab.cacheSet(id, {
            ...stale,
            queuedPrompts: stale.queuedPrompts.map((q) => (q.id === "B" ? { ...q, text: "edited in another tab" } : q)),
          });
          otherTab.flushPersist(id);
        };
      }
      const finish = Promise.withResolvers<void>();
      queueRemovalHeld = finish.promise;
      clearReply = reply;
      act(() => hook.result.current.clearQueue(["A", "B"]));
      await flushAsync();
      expect(clearRequests(id)).toHaveLength(1);
      firstPost.resolve();
      const postIds = () => posts("/queue").map((c) => JSON.parse(c.body!).id as string);
      await waitFor(() => expect(serverQueue.has("C")).toBe(true));
      expect(postIds()).toEqual(["A", "C"]);
      await waitFor(() => expect(clearRequests(id)).toHaveLength(1));
      editFromOtherTab?.();
      if (recovery === "authority restored") {
        lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: false }));
      }
      finish.resolve();

      if (reply === "refused") {
        if (recovery === "authority restored") {
          await waitFor(() => expect(hook.result.current.queueClearState).toBeNull());
          await flushAsync();
          expect(postIds()).toEqual(["A", "C"]);
          lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
        }
        await waitFor(() => expect(reportError).toHaveBeenCalledWith(expect.stringMatching(/could not clear/i)));
        await waitFor(() => expect(serverQueue.has("B")).toBe(true));
        await waitFor(() =>
          expect(hook.result.current.state.queuedPrompts.find((q) => q.id === "B")?.pending).toBeFalsy(),
        );
        expect(postIds()).toEqual(["A", "C", "B"]);
      } else {
        await waitFor(() => expect(hook.result.current.queueClearState).toBe("resumable"));
        act(() => hook.result.current.resumeAfterClear());
        await waitFor(() => expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["C", "B"]));
        expect(hook.result.current.state.queuedPrompts[1]?.clearPending).toBe(true);
        hook.unmount();
        expect(loadPersistedState(id)?.queuedPrompts.find((q) => q.id === "B")).toMatchObject({
          pending: true,
          text: staleEdit ? "edited in another tab" : "B",
        });
        const samePage = recovery === "reopen with unreadable storage";
        const reloadThenFail = recovery === "reload then reopen with unreadable storage";
        let useReopenedAcpSession = useAcpSession;
        if (!samePage) {
          vi.resetModules();
          useReopenedAcpSession = (await import("./useAcpSession")).useAcpSession;
        }
        const lists = () => calls.filter((c) => c.method === "GET" && c.url.endsWith("/queue")).length;
        const reopenAndCheck = async () => {
          const listed = lists();
          const again = renderHook(() => useReopenedAcpSession(id), { wrapper: profileWrapper });
          await flushAsync();
          lastSocket().open();
          lastSocket().message(currentControlSnapshot(again.result.current.state, { ready: true }));
          await waitFor(() => expect(lists()).toBeGreaterThan(listed));
          expect(postIds()).toEqual(["A", "C"]);
          expect(again.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["C", "B"]);
          expect(again.result.current.state.queuedPrompts[1]?.clearPending).toBe(true);
          again.unmount();
        };
        if (reloadThenFail) await reopenAndCheck();

        const getItem = Storage.prototype.getItem;
        const storage =
          samePage || reloadThenFail
            ? vi.spyOn(Storage.prototype, "getItem").mockImplementation(function (this: Storage, key) {
                if (key.startsWith(QUEUE_CLEAR_PAUSE_KEY_PREFIX)) throw new DOMException("Denied", "SecurityError");
                return getItem.call(this, key);
              })
            : undefined;
        try {
          await reopenAndCheck();
        } finally {
          storage?.mockRestore();
        }
        expect(clearRequests(id).map((c) => JSON.parse(c.body!))).toEqual([
          { remove_ids: ["A", "B"] },
          { remove_ids: ["A", "B"] },
        ]);
      }
    },
  );

  it("only replays skipped rows after their last shared pause ends and no done mark exists", async () => {
    const id = "sess-overlapping-clears";
    const queuedPrompts = ["A", "B"].map((id) => ({
      id,
      text: id,
      queuedAt: "2026-01-01T00:00:00.000Z",
      pending: true,
    }));
    cacheSet(id, { ...emptyAcpState(), queuedPrompts });
    const first = `${QUEUE_CLEAR_PAUSE_KEY_PREFIX}${id}:first`;
    const second = `${QUEUE_CLEAR_PAUSE_KEY_PREFIX}${id}:second`;
    const pause = JSON.stringify({ savedAt: Date.now(), ids: ["A", "B"] });
    localStorage.setItem(first, pause);
    localStorage.setItem(second, pause);
    const release = async (key: string) => {
      localStorage.removeItem(key);
      await act(async () => {
        window.dispatchEvent(new StorageEvent("storage", { key, oldValue: pause, storageArea: localStorage }));
      });
    };
    const hook = await openSession(id);
    await waitFor(() => expect(getLiveQueueCount(id)).toBe(2));
    await release(first);
    expect(posts("/queue")).toHaveLength(0);
    localStorage.setItem(`${PENDING_DONE_KEY_PREFIX}${id}:B`, JSON.stringify({ savedAt: Date.now() }));
    await release(second);
    expect(posts("/queue").map((call) => JSON.parse(call.body!).id)).toEqual(["A"]);
    expect(hook.result.current.state.queuedPrompts.find((q) => q.id === "A")?.pending).toBe(false);
  });

  it("replays a skipped row on reconnect when the other tab's Clear was refused while closed", async () => {
    const id = "sess-clear-refused-offline";
    cacheSet(id, {
      ...emptyAcpState(),
      queuedPrompts: [{ id: "A", text: "A", queuedAt: "2026-01-01T00:00:00.000Z", pending: true }],
    });
    const key = `${QUEUE_CLEAR_PAUSE_KEY_PREFIX}${id}:other-tab`;
    const pause = JSON.stringify({ savedAt: Date.now(), ids: ["A"] });
    localStorage.setItem(key, pause);
    const hook = await openSession(id);
    await waitFor(() => expect(getLiveQueueCount(id)).toBe(1));
    expect(posts("/queue")).toHaveLength(0);

    act(() => lastSocket().drop());
    localStorage.removeItem(key);
    await act(async () => {
      window.dispatchEvent(new StorageEvent("storage", { key, oldValue: pause, storageArea: localStorage }));
    });
    expect(posts("/queue")).toHaveLength(0);

    act(() => hook.result.current.manualReconnect());
    await flushAsync();
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
    await waitFor(() => expect(posts("/queue").map((call) => JSON.parse(call.body!).id)).toEqual(["A"]));
  });

  it("keeps the queue intact when a selected pending pause cannot be stored", async () => {
    const sessionId = "sess-clear-quota";
    const queuedPrompts = ["A", "B", "C"].map((id) => ({
      id,
      text: id,
      queuedAt: "2026-01-01T00:00:00.000Z",
      pending: true,
    }));
    cacheSet(sessionId, { ...emptyAcpState(), queuedPrompts });
    const held = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostUncommitted = held.promise;
    queuePostStarted = started.resolve;
    const hook = await openSession(sessionId);
    await started.promise;
    queuePostUncommitted = null;
    queuePostStarted = null;
    clearReply = "lost";

    const key = `${PENDING_KEY_PREFIX}${sessionId}:C`;
    expect(localStorage.getItem(key)).not.toBeNull();
    const setItem = Storage.prototype.setItem;
    const storage = vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, k, value) {
      if (k.startsWith(`${QUEUE_CLEAR_PAUSE_KEY_PREFIX}${sessionId}:`)) {
        throw new DOMException("Full", "QuotaExceededError");
      }
      setItem.call(this, k, value);
    });
    try {
      act(() => hook.result.current.clearQueue(["A", "B", "C"]));
      held.resolve();
      await waitFor(() => expect(reportError).toHaveBeenCalledWith(expect.stringMatching(/could not clear/i)));
      expect(clearRequests(sessionId)).toHaveLength(0);
      expect(reportError).toHaveBeenCalledWith(expect.stringMatching(/browser storage/i));
      await waitFor(() => expect([...serverQueue.keys()].sort()).toEqual(["A", "B", "C"]));
      expect(
        posts("/queue")
          .map((c) => JSON.parse(c.body!).id)
          .sort(),
      ).toEqual(["A", "B", "C"]);
    } finally {
      storage.mockRestore();
    }
  });

  it("clears both a stored row and a selected offline row without resending it", async () => {
    const id = "sess-clear-offline";
    serverQueue.set("A", row("A", "stored"));
    cacheSet(id, {
      ...emptyAcpState(),
      queuedPrompts: [{ id: "C", text: "offline", queuedAt: "2026-01-01T00:00:00.000Z", pending: true }],
    });
    const post = Promise.withResolvers<void>();
    queuePostUncommitted = post.promise;
    const hook = await openSession(id);
    await waitFor(() => expect(posts("/queue")).toHaveLength(1));
    post.reject(new TypeError("offline"));
    await waitFor(() => expect(getLiveQueueCount(id)).toBe(2));
    queuePostUncommitted = null;

    act(() => hook.result.current.clearQueue(hook.result.current.state.queuedPrompts.map((q) => q.id)));
    await waitFor(() => expect(hook.result.current.queueClearState).toBeNull());
    expect(clearRequests(id).map((c) => JSON.parse(c.body!))).toEqual([{ remove_ids: ["A", "C"] }]);
    expect(textsOnServer()).toEqual([]);
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    hook.unmount();
    const reopened = await openSession(id);
    await waitFor(() => expect(getLiveQueueCount(id)).toBe(0));
    expect(posts("/queue")).toHaveLength(1);
    expect(reopened.result.current.state.queuedPrompts).toEqual([]);
  });

  it.each([false, true])(
    "refreshes other devices' rows when replay after a refused Clear stalls (upload: %s)",
    async (upload) => {
      const id = `sess-clear-replay-timeout-${upload}`;
      const queuedPrompts = ["A", "B", "C"].map((id) => ({
        id,
        text: id,
        attachments:
          id === "B" && upload
            ? [{ kind: "resource" as const, mimeType: "text/plain", dataB64: "A".repeat(125_000) }]
            : undefined,
        queuedAt: "2026-01-01T00:00:00.000Z",
        pending: true,
      }));
      cacheSet(id, { ...emptyAcpState(), queuedPrompts });
      const first = Promise.withResolvers<void>();
      const refusal = Promise.withResolvers<void>();
      queuePostUncommitted = first.promise;
      queueRemovalHeld = refusal.promise;
      const hook = await openSession(id);
      await waitFor(() => expect(posts("/queue")).toHaveLength(1));
      clearReply = 403;
      const inner = fetch;
      const replay = Promise.withResolvers<AbortSignal | null | undefined>();
      vi.stubGlobal("fetch", (url: RequestInfo | URL, init?: RequestInit) => {
        if (init?.method !== "POST" || !String(url).endsWith("/queue")) return inner(url, init);
        replay.resolve(init.signal);
        return new Promise<Response>((_, reject) =>
          init.signal?.addEventListener("abort", () => reject(init.signal?.reason)),
        );
      });
      vi.useFakeTimers();
      act(() => hook.result.current.clearQueue(["A", "B", "C"]));
      serverQueue.set("other", row("other", "from another device"));
      await act(async () => first.resolve());
      expect(clearRequests(id)).toHaveLength(1);
      await act(async () => refusal.resolve());
      const signal = await replay.promise;
      await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
      expect(signal?.aborted).toBe(!upload);
      expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toContain("other");
      expect(hook.result.current.state.queuedPrompts.find((q) => q.id === "B")?.pending).toBe(true);
      if (upload) await act(() => vi.advanceTimersByTimeAsync(1000));
      expect(signal?.aborted).toBe(true);
      await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    },
  );

  it.each([false, true])("clears the selection while a fresh enqueue stalls (stored: %s)", async (stored) => {
    const id = `sess-clear-stalled-${stored}`;
    serverQueue.set("old", row("old", "stored"));
    const hook = await openSession(id);
    workerDown = true;
    const inner = fetch;
    const started = Promise.withResolvers<string>();
    vi.stubGlobal("fetch", (url: RequestInfo | URL, init?: RequestInit) => {
      if (init?.method !== "POST" || !String(url).endsWith("/queue")) return inner(url, init);
      const { id, text } = JSON.parse(String(init.body));
      if (stored) serverQueue.set(id, row(id, text));
      started.resolve(id);
      return new Promise<Response>((_, reject) =>
        init.signal?.addEventListener("abort", () => reject(init.signal?.reason)),
      );
    });
    const sent = hook.result.current.sendPrompt("selected");
    const selected = await started.promise;
    const ids = ["old", selected];
    await waitFor(() => expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(ids));
    vi.stubGlobal("fetch", inner);
    act(() => hook.result.current.clearQueue(ids));
    await waitFor(() => expect(hook.result.current.queueClearState).toBeNull());
    await act(() => sent);
    expect(clearRequests(id).map((call) => JSON.parse(call.body!))).toEqual([{ remove_ids: ids }]);
    expect(serverQueue.size).toBe(0);
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    expect(hook.result.current.state.lastError).toBeNull();
    await act(() => hook.result.current.sendPrompt("later"));
    expect(textsOnServer()).toEqual(["later"]);
  });

  it("retries a failed queue list a bounded number of times, and stops on success or cleanup", async () => {
    vi.useFakeTimers();
    const id = "sess-list-retry";
    const lists = () => calls.filter((c) => c.method === "GET" && c.url.includes("/queue")).length;
    queueListFails = true;
    const hook = renderHook(({ polled }: { polled: number }) => useAcpSession(id, "running", null, null, polled), {
      wrapper: profileWrapper,
      initialProps: { polled: 1 },
    });
    await flushAsync();
    lastSocket().open();
    await flushAsync();
    expect(lists()).toBe(1);
    // The server recovers while the poll keeps reporting the same count.
    await act(() => vi.advanceTimersByTimeAsync(1999));
    expect(lists()).toBe(1);
    await act(() => vi.advanceTimersByTimeAsync(1));
    expect(lists()).toBe(2);
    queueListFails = false;
    serverQueue.set("q1", row("q1", "recovered"));
    await act(() => vi.advanceTimersByTimeAsync(5000));
    expect(lists()).toBe(3);
    expect(hook.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["recovered"]);
    expect(getLiveQueueCount(id)).toBe(1);
    // Past every delay, but short of the socket's staleness timeout.
    await act(() => vi.advanceTimersByTimeAsync(20_000));
    expect(lists()).toBe(3);

    // Failing every time, it gives up after its last delay until the next trigger.
    queueListFails = true;
    hook.rerender({ polled: 2 });
    await flushAsync();
    expect(lists()).toBe(4);
    await act(() => vi.advanceTimersByTimeAsync(2000 + 5000 + 15000));
    expect(lists()).toBe(7);
    await act(() => vi.advanceTimersByTimeAsync(20_000));
    expect(lists()).toBe(7);

    // A pending retry ends with the effect.
    hook.rerender({ polled: 3 });
    await flushAsync();
    expect(lists()).toBe(8);
    hook.unmount();
    await act(() => vi.advanceTimersByTimeAsync(60_000));
    expect(lists()).toBe(8);
  });

  it.each([
    ["opens another Session", "switch"],
    ["closes it", "unmount"],
  ] as const)("confirms a re-sent row in its Session's stored state when the user %s mid-POST", async (_, leave) => {
    const a = `sess-left-${leave}`;
    const queuedAt = "2026-01-01T00:00:00.000Z";
    const state = {
      ...emptyAcpState(),
      queuedPrompts: [{ id: "u1", text: "u1", queuedAt, pending: true }],
    };
    localStorage.setItem(`${STORAGE_KEY_PREFIX}${a}`, JSON.stringify({ savedAt: Date.now(), state }));
    const first = renderHook(({ id }: { id: string }) => useAcpSession(id, "running"), {
      wrapper: profileWrapper,
      initialProps: { id: a },
    });
    await flushAsync();
    const post = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostHeld = post.promise;
    queuePostStarted = started.resolve;
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(first.result.current.state, { ready: true }));
    await started.promise;
    // The user leaves A; the Daemon then delivers u1 before its response arrives.
    if (leave === "switch") first.rerender({ id: "sess-elsewhere" });
    else first.unmount();
    await flushAsync();
    serverQueue.delete("u1");
    queuePostHeld = null;
    post.resolve();
    await waitFor(() => expect(cacheGet(a)?.queuedPrompts).toMatchObject([{ id: "u1", pending: false }]));
    if (leave === "switch") first.unmount();

    const lists = () => calls.filter((c) => c.method === "GET" && c.url.includes("/queue") && c.url.includes(a)).length;
    const listed = lists();
    const again = render(a);
    await flushAsync();
    lastSocket().open();
    await waitFor(() => expect(lists()).toBeGreaterThan(listed));
    await waitFor(() => expect(again.result.current.state.queuedPrompts).toEqual([]));
    expect(posts("/queue").map((c) => JSON.parse(c.body!).id)).toEqual(["u1"]);
    expect(serverQueue.has("u1")).toBe(false);
    again.unmount();
  });

  it("runs one re-send per Session across a close and reopen mid-POST, so a delivered row isn't posted again", async () => {
    const a = "sess-remount";
    const queuedAt = "2026-01-01T00:00:00.000Z";
    const pending = ["A", "B", "C"].map((id) => ({ id, text: id, queuedAt, pending: true }));
    const state = { ...emptyAcpState(), queuedPrompts: pending };
    localStorage.setItem(`${STORAGE_KEY_PREFIX}${a}`, JSON.stringify({ savedAt: Date.now(), state }));
    const postIds = () => posts("/queue").map((c) => JSON.parse(c.body!).id as string);
    const lists = () => calls.filter((c) => c.method === "GET" && c.url.includes("/queue") && c.url.includes(a)).length;
    deliveredOnPost.add("B");
    const first = render(a);
    await flushAsync();
    const post = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostHeld = post.promise;
    queuePostStarted = started.resolve;
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(first.result.current.state, { ready: true }));
    await started.promise;
    queuePostHeld = null;
    queuePostStarted = null;
    // The user closes and reopens A while A's first POST is held.
    first.unmount();
    const again = render(a);
    await flushAsync();
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(again.result.current.state, { ready: true }));
    await flushAsync();
    const listed = lists();
    post.resolve();
    // The reopened hook lists only after every re-send for A has settled.
    await waitFor(() => expect(lists()).toBeGreaterThan(listed));
    const shown = () => again.result.current.state.queuedPrompts;
    await waitFor(() => expect(shown().map((q) => q.id)).toEqual(["A", "C"]));
    expect(shown().some((q) => q.pending)).toBe(false);
    expect(postIds()).toEqual(["A", "B", "C"]);
    expect([...serverQueue.keys()]).toEqual(["A", "C"]);
    again.unmount();
  });

  it.each([
    ["single removal", "remove", ["A", "C"]],
    ["Clear 2 shown", "clear", ["C"]],
    ["Clear all", "all", []],
    ["refused Clear all", "refuse", ["A", "B", "C"]],
  ] as const)("skips pending rows targeted by %s while an earlier re-send POST is held", async (_, action, kept) => {
    const a = `sess-removed-${action}`;
    const queuedAt = "2026-01-01T00:00:00.000Z";
    const pending = ["A", "B", "C"].map((id) => ({ id, text: id, queuedAt, pending: true }));
    localStorage.setItem(
      `${STORAGE_KEY_PREFIX}${a}`,
      JSON.stringify({ savedAt: Date.now(), state: { ...emptyAcpState(), queuedPrompts: pending } }),
    );
    const postIds = () => posts("/queue").map((c) => JSON.parse(c.body!).id as string);
    const lists = () => calls.filter((c) => c.method === "GET" && c.url.includes("/queue") && c.url.includes(a)).length;
    const hook = render(a);
    await flushAsync();
    const post = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostUncommitted = post.promise;
    queuePostStarted = started.resolve;
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
    await started.promise;
    queuePostUncommitted = null;
    queuePostStarted = null;
    if (action === "refuse") clearReply = 403;
    act(() =>
      action === "remove"
        ? hook.result.current.removeQueuedPrompt("B")
        : hook.result.current.clearQueue(action === "clear" ? ["A", "B"] : ["A", "B", "C"]),
    );
    const listed = lists();
    post.resolve();
    await waitFor(() => expect(lists()).toBeGreaterThan(listed));
    await waitFor(() => expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(kept));
    expect(postIds()).toEqual(action === "refuse" ? kept : action === "all" ? ["A"] : ["A", "C"]);
    expect([...serverQueue.keys()]).toEqual(kept);
    hook.unmount();
  });

  it("deletes a re-sent row again when the user removes it while its POST is in flight", async () => {
    const a = "sess-removed-in-flight";
    const queuedAt = "2026-01-01T00:00:00.000Z";
    localStorage.setItem(
      `${STORAGE_KEY_PREFIX}${a}`,
      JSON.stringify({
        savedAt: Date.now(),
        state: { ...emptyAcpState(), queuedPrompts: [{ id: "B", text: "B", queuedAt, pending: true }] },
      }),
    );
    const deletes = () => calls.filter((c) => c.method === "DELETE" && c.url.includes("/queue/B")).length;
    const lists = () => calls.filter((c) => c.method === "GET" && c.url.includes("/queue") && c.url.includes(a)).length;
    const hook = render(a);
    await flushAsync();
    const commit = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostUncommitted = commit.promise;
    queuePostStarted = started.resolve;
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
    await started.promise;
    queuePostUncommitted = null;
    queuePostStarted = null;
    // The DELETE reaches the server before B's POST commits, so it finds nothing.
    act(() => hook.result.current.removeQueuedPrompt("B"));
    await waitFor(() => expect(deletes()).toBe(1));
    const listed = lists();
    const redelete = Promise.withResolvers<void>();
    queueRemovalHeld = redelete.promise;
    // Older browsers have no Promise.withResolvers.
    const missing = vi.spyOn(Promise, "withResolvers").mockImplementation(() => {
      throw new TypeError("Promise.withResolvers is not a function");
    });
    onTestFinished(() => missing.mockRestore());
    commit.resolve();
    await waitFor(() => expect(deletes()).toBe(2));
    // The list after the re-send waits for that DELETE, so it can't show B again.
    await flushAsync();
    expect(lists()).toBe(listed);
    queueRemovalHeld = null;
    redelete.resolve();
    await waitFor(() => expect(lists()).toBeGreaterThan(listed));
    expect(serverQueue.has("B")).toBe(false);
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    expect(posts("/queue").map((c) => JSON.parse(c.body!).id)).toEqual(["B"]);
    hook.unmount();
  });

  it.each([
    ["before its POST runs", "before"],
    ["while its POST is in flight", "in-flight"],
    ["while its POST is in flight and the follow-up PATCH fails", "refused"],
  ] as const)("confirms a pending edit only after the server saves it %s", async (_, when) => {
    const a = `sess-edited-${when}`;
    const queuedAt = "2026-01-01T00:00:00.000Z";
    const pending = ["A", "B"].map((id) => ({ id, text: id, queuedAt, pending: true }));
    localStorage.setItem(
      `${STORAGE_KEY_PREFIX}${a}`,
      JSON.stringify({ savedAt: Date.now(), state: { ...emptyAcpState(), queuedPrompts: pending } }),
    );
    const lists = () => calls.filter((c) => c.method === "GET" && c.url.includes("/queue") && c.url.includes(a)).length;
    const hook = render(a);
    await flushAsync();
    const release = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    // Before: A's POST is held after it commits. In flight: B's own POST is held before it commits,
    // so the edit's PATCH finds nothing.
    if (when === "before") queuePostHeld = release.promise;
    else {
      queuePostStarted = () => {
        if (posts("/queue").length === 1) queuePostUncommitted = release.promise;
      };
    }
    const bStarted = () => posts("/queue").some((c) => JSON.parse(c.body!).id === "B");
    if (when === "before") queuePostStarted = started.resolve;
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
    if (when === "before") await started.promise;
    else await waitFor(() => expect(bStarted()).toBe(true));
    queuePostHeld = null;
    queuePostStarted = null;
    queuePostUncommitted = null;
    if (when === "refused") queuePatchRefusal = { status: 500, message: "queue change could not be saved" };
    const saved = vi.fn();
    act(() => void hook.result.current.editQueuedPrompt("B", "B edited").then(saved));
    await waitFor(() => expect(calls.some((c) => c.method === "PATCH")).toBe(true));
    await flushAsync();
    const listed = lists();
    try {
      expect(saved).not.toHaveBeenCalled();
    } finally {
      release.resolve();
    }
    await waitFor(() => expect(saved).toHaveBeenCalledWith(when !== "refused"));
    await waitFor(() => expect(lists()).toBeGreaterThan(listed));
    const expected = when === "refused" ? "B" : "B edited";
    expect(serverQueue.get("B")?.text).toBe(expected);
    // An edit before the POST runs is posted as is; one in flight is patched after the save.
    const postedB = posts("/queue").filter((c) => JSON.parse(c.body!).id === "B");
    expect(postedB.map((c) => JSON.parse(c.body!).text)).toEqual([when === "before" ? "B edited" : "B"]);
    expect(hook.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["A", expected]);
    hook.unmount();
  });

  describe("a queued row whose enqueue reply was lost", () => {
    const FAILED = "Couldn't queue your message on the server; it may not send. Remove it and try again.";
    const showRow = (id: string, extra: object = {}) =>
      lastSocket().message({
        kind: "transcript_delta",
        seq: 1,
        delta: { Append: { id, kind: "user_prompt", text: "hello", at: "2026-01-01T00:00:00Z", ...extra } },
      });
    const showSent = (id: string, extra: object = {}) =>
      act(async () => {
        lastSocket().message({
          session_id: "s",
          seq: 1,
          event: { UserPromptSent: { text: "hello", prompt_id: id } },
        });
        showRow(id, extra);
      });
    let queueList: () => Response | Promise<Response>;
    beforeEach(() => {
      queueList = () => json([]);
    });

    // Sends through the /queue fallback and holds its reply; `queueReply` answers each POST in turn.
    async function sendHeld(sessionId: string, queueReply: (() => Response | Promise<Response>)[]) {
      const first = Promise.withResolvers<void>();
      calls = installAcpFakes(({ url, method }) => {
        if (url.includes("/acp/prompt")) return new Response("worker_not_ready", { status: 503 });
        if (!url.endsWith("/queue")) return undefined;
        if (method === "GET") return queueList();
        const reply = queueReply.shift()!;
        return posts("/queue").length > 1 ? reply() : first.promise.then(reply);
      });
      const hook = await openSession(sessionId);
      act(() => void hook.result.current.sendPrompt("hello"));
      await waitFor(() => expect(posts("/queue")).toHaveLength(1));
      const queued = () => hook.result.current.state.queuedPrompts;
      const id = queued()[0]!.id;
      return { hook, id, queued, answer: () => act(async () => first.resolve()) };
    }
    const lost = () => {
      throw new TypeError("Failed to fetch");
    };
    const delivered = () => json({ id: "any", delivered: true });

    it.each([
      ["after the reply was lost", false, {}],
      ["before the reply was lost", true, {}],
      ["as part of a merged prompt", false, { merged: true }],
    ])("leaves the queue once the Daemon confirms the prompt the transcript shows, %s", async (_label, early, opts) => {
      const { hook, id, queued, answer } = await sendHeld(`sess-lost-enqueue-${early}-${"merged" in opts}`, [
        lost,
        delivered,
      ]);
      const show = () => ("merged" in opts ? showSent("lead", { merged_prompt_ids: [id] }) : showSent(id));
      if (early) {
        await show();
        // The enqueue is still out, so nothing is decided yet.
        expect(queued()).toMatchObject([{ id, pending: true }]);
        expect(posts("/queue")).toHaveLength(1);
        await answer();
      } else {
        await answer();
        await waitFor(() => expect(hook.result.current.state.interactionError?.message).toBe(FAILED));
        expect(queued()).toMatchObject([{ id, pending: true }]);
        await show();
      }
      await waitFor(() => expect(queued()).toEqual([]));
      expect(posts("/queue").map((c) => JSON.parse(c.body!).id)).toEqual([id, id]);
      await waitFor(() => expect(hook.result.current.state.interactionError).toBeNull());
      hook.unmount();
    });

    it("stays queued when its transcript row is from a handoff the worker never took", async () => {
      let id = "";
      const requeued = () => {
        const saved = { id, seq: 1, text: "hello", created_at: "2026-01-01T00:00:00.000Z" };
        queueList = () => json([saved]);
        return json(saved);
      };
      const sent = await sendHeld("sess-lost-enqueue-requeue", [lost, lost, requeued]);
      id = sent.id;
      await showSent(id);
      await sent.answer();
      await waitFor(() => expect(posts("/queue")).toHaveLength(2));
      await flushAsync();
      expect(sent.queued()).toMatchObject([{ id, pending: true }]);

      // The next turn change asks again.
      await act(async () =>
        lastSocket().message({ session_id: "s", seq: 2, event: { Stopped: { reason: "end_turn" } } }),
      );
      await waitFor(() => expect(posts("/queue")).toHaveLength(3));
      await waitFor(() => expect(sent.queued()[0]!.pending).toBeFalsy());
      await flushAsync();
      expect(sent.queued()).toMatchObject([{ id, text: "hello" }]);
      sent.hook.unmount();
    });

    it.each([
      ["delivered", { id: "any", delivered: true }],
      ["cleared", { id: "any", cleared: true }],
    ])("does not come back from a queue list read before the Daemon answered %s", async (outcome, answered) => {
      const { hook, id, queued, answer } = await sendHeld(`sess-lost-enqueue-stale-${outcome}`, [
        lost,
        () => json(answered),
      ]);
      await answer();
      const listed = Promise.withResolvers<void>();
      const stale = Promise.withResolvers<void>();
      queueList = () => {
        queueList = () => json([]);
        listed.resolve();
        const read = [{ id, seq: 1, text: "hello", created_at: "2026-01-01T00:00:00.000Z" }];
        return stale.promise.then(() => json(read));
      };
      await showSent(id);
      await listed.promise;
      await waitFor(() => expect(queued()).toEqual([]));
      await act(async () => stale.resolve());
      await flushAsync();
      expect(queued()).toEqual([]);
      hook.unmount();
    });

    it("still shows a row the Daemon holds because it could not confirm its delivery", async () => {
      const asked = Promise.withResolvers<void>();
      const { hook, id, queued, answer } = await sendHeld("sess-lost-enqueue-held", [
        lost,
        () => asked.promise.then(() => json({ id: "any", delivery_unknown: true })),
      ]);
      await answer();
      const held = { id, seq: 1, text: "hello", created_at: "2026-01-01T00:00:00.000Z", held: true };
      queueList = () => json([held]);
      await showSent(id);
      await waitFor(() => expect(queued()).toMatchObject([{ id, held: true }]));
      await waitFor(() => expect(posts("/queue")).toHaveLength(2));
      await act(async () => asked.resolve());
      await waitFor(() => expect(hook.result.current.state.interactionError?.message).toMatch(/could not confirm/));
      await waitFor(() => expect(queued()).toMatchObject([{ id, held: true }]));
      hook.unmount();
    });

    it("keeps the notice of another row whose enqueue failed", async () => {
      const second = Promise.withResolvers<void>();
      const { hook, id, queued, answer } = await sendHeld("sess-lost-enqueue-two", [
        lost,
        () => second.promise.then(lost),
        delivered,
        delivered,
      ]);
      const notice = () => hook.result.current.state.interactionError?.message;
      await answer();
      await waitFor(() => expect(notice()).toBe(FAILED));
      act(() => void hook.result.current.sendPrompt("other"));
      await waitFor(() => expect(posts("/queue")).toHaveLength(2));
      await showSent(queued()[1]!.id);
      await act(async () => second.resolve());
      await waitFor(() => expect(queued().map((q) => q.id)).toEqual([id]));
      await flushAsync();
      expect(notice()).toBe(FAILED);

      await act(async () => showRow(id));
      await waitFor(() => expect(queued()).toEqual([]));
      await waitFor(() => expect(notice()).toBeUndefined());
      hook.unmount();
    });

    it("is not asked about again once its enqueue was answered", async () => {
      const { hook, id, queued, answer } = await sendHeld("sess-answered-enqueue", [delivered]);
      await showSent(id);
      await answer();
      await waitFor(() => expect(queued()).toEqual([]));
      await flushAsync();
      expect(posts("/queue")).toHaveLength(1);
      hook.unmount();
    });
  });

  it("retries an explicit edit made before a lost enqueue reply", async () => {
    const sessionId = "sess-edit-before-lost-reply";
    const hook = await openSession(sessionId);
    const commit = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostUncommitted = commit.promise;
    queuePostStarted = started.resolve;
    dropQueuePostReply = true;
    workerDown = true;
    act(() => void hook.result.current.sendPrompt("original"));
    await started.promise;
    await waitFor(() =>
      expect(hook.result.current.state.queuedPrompts).toMatchObject([{ text: "original", pending: true }]),
    );
    queuePostUncommitted = null;
    queuePostStarted = null;
    const id = hook.result.current.state.queuedPrompts[0]!.id;
    let editing = Promise.resolve(false);
    act(() => {
      editing = hook.result.current.editQueuedPrompt(id, "edited");
    });
    await flushAsync();
    expect(calls.filter((call) => call.method === "PATCH")).toHaveLength(1);
    expect(serverQueue.has(id)).toBe(false);
    expect(hook.result.current.state.queuedPrompts[0]).toMatchObject({ pendingEdit: true, text: "edited" });

    hook.unmount();
    commit.resolve();
    expect(await editing).toBe(false);
    await waitFor(() => expect(serverQueue.get(id)?.text).toBe("original"));
    const reopened = await openSession(sessionId);
    await waitFor(() => expect(serverQueue.get(id)?.text).toBe("edited"));
    expect(posts("/queue").map((call) => JSON.parse(call.body!))).toMatchObject([
      { id, text: "original" },
      { id, text: "edited" },
    ]);
    expect(calls.filter((call) => call.method === "PATCH")).toHaveLength(2);
    await waitFor(() => {
      expect(reopened.result.current.state.queuedPrompts).toMatchObject([{ id, text: "edited" }]);
      expect(reopened.result.current.state.queuedPrompts[0]?.pending).toBeFalsy();
    });
  });

  it("allows only one explicit save at a time for a queued row", async () => {
    const id = "first";
    serverQueue.set(id, row(id, "original"));
    const { result } = await openSession("sess-edit-one-save");
    await waitFor(() => expect(result.current.state.queuedPrompts).toMatchObject([{ text: "original" }]));
    const release = Promise.withResolvers<void>();
    queuePatchHeld = release.promise;
    const patches = () => calls.filter((call) => call.method === "PATCH").map((call) => JSON.parse(call.body!).text);
    let first = Promise.resolve(false);
    try {
      act(() => {
        first = result.current.editQueuedPrompt(id, "first edit");
      });
      await waitFor(() => expect(patches()).toEqual(["first edit"]));
      queuePatchHeld = null;
      act(() => {
        void result.current.editQueuedPrompt(id, "later edit");
      });
      expect(patches()).toEqual(["first edit"]);
      expect(serverQueue.get(id)?.text).toBe("original");
    } finally {
      await act(async () => {
        release.resolve();
        await first;
      });
    }
    await waitFor(() => expect(serverQueue.get(id)?.text).toBe("first edit"));
    await act(async () => {
      expect(await result.current.editQueuedPrompt(id, "later edit")).toBe(true);
    });
    expect(patches()).toEqual(["first edit", "later edit"]);
    expect(serverQueue.get(id)?.text).toBe("later edit");
  });

  it.each([
    ["a held row", 409, "Remove the original row and submit the edit as a new prompt."],
    ["a storage failure", 500, "The Daemon could not save the queued prompt edit."],
    ["a drained row", 404, "The queued prompt has left the queue."],
  ])("keeps the server's queue after an edit is rejected due to %s", async (_, status, message) => {
    serverQueue.set("reset", row("reset", "/clear"));
    const hook = await openSession("sess-held-edit");
    await waitFor(() => expect(hook.result.current.state.queuedPrompts).toMatchObject([{ text: "/clear" }]));
    const release = Promise.withResolvers<void>();
    queuePatchHeld = release.promise;
    queuePatchRefusal = {
      status,
      message: status === 409 ? message : "the queue change could not be saved; try again",
    };
    let editing = Promise.resolve(false);
    act(() => {
      editing = hook.result.current.editQueuedPrompt("reset", "replacement");
    });
    expect(hook.result.current.state.queuedPrompts).toMatchObject([{ text: "replacement" }]);
    if (status === 404) serverQueue.delete("reset");
    await act(async () => {
      release.resolve();
      expect(await editing).toBe(false);
    });
    await waitFor(() => {
      expect(hook.result.current.state.queuedPrompts).toMatchObject(
        status === 404 ? [] : [{ id: "reset", text: "/clear" }],
      );
      expect(hook.result.current.state.interactionError?.message).toBe(message);
    });
  });

  it.each(["retired", "newer edit"])("reconciles an accepted queue POST with a %s", async (scenario) => {
    const sessionId = `sess-reconcile-${scenario}`;
    const saved = row("q", "original");
    serverQueue.set(saved.id, saved);
    localStorage.setItem(
      `${STORAGE_KEY_PREFIX}${sessionId}`,
      JSON.stringify({
        savedAt: Date.now(),
        state: {
          ...emptyAcpState(),
          queuedPrompts: [
            { id: saved.id, text: "first edit", queuedAt: saved.created_at, pending: true, pendingEdit: true },
          ],
        },
      }),
    );
    if (scenario === "retired") {
      deliveredOnPost.add(saved.id);
      const hook = await openSession(sessionId);
      await waitFor(() => expect(calls.some((call) => call.method === "PATCH")).toBe(true));
      await waitFor(() => expect(hook.result.current.state.queuedPrompts).toEqual([]));
      expect(hook.result.current.state.interactionError).toBeNull();
      return;
    }

    const release = Promise.withResolvers<void>();
    queuePatchHeld = release.promise;
    const hook = await openSession(sessionId);
    const patchTexts = () => calls.filter((call) => call.method === "PATCH").map((call) => JSON.parse(call.body!).text);
    try {
      await waitFor(() => expect(patchTexts()).toEqual(["first edit"]));
      queuePatchHeld = null;
      act(() => void hook.result.current.editQueuedPrompt(saved.id, "latest edit"));
      await waitFor(() => expect(serverQueue.get(saved.id)?.text).toBe("latest edit"));
      const listed = () => calls.filter((call) => call.method === "GET" && call.url.endsWith("/queue")).length;
      const before = listed();
      release.resolve();
      await waitFor(() => expect(listed()).toBeGreaterThan(before));
      expect(serverQueue.get(saved.id)?.text).toBe("latest edit");
      await waitFor(() => {
        expect(hook.result.current.state.queuedPrompts).toMatchObject([{ text: "latest edit" }]);
        expect(hook.result.current.state.queuedPrompts[0]?.pending).toBeFalsy();
      });
    } finally {
      release.resolve();
    }
  });

  const REMOVE_FAILED = "Could not remove the queued message. It may still be sent.";

  it.each([
    ["two refusals", { replies: [500, 500] }, true],
    ["no connection", { replies: ["network", "network"] }, true],
    ["two refusals and no readable queue", { replies: [500, 500], listFails: true }, true],
    ["one refusal, then works", { replies: [500] }, false],
    ["a lost reply", { replies: ["lost"] }, false],
    ["a row that was already delivered", { replies: [], delivered: true }, false],
    ["a held row that is already gone", { replies: [], delivered: true, held: true }, false],
  ] as const)("a removal that meets %s", async (name, { replies, ...opts }, reported) => {
    const { listFails, delivered, held } = { listFails: false, delivered: false, held: false, ...opts };
    serverQueue.set("q1", row("q1", "first", held ? { held } : {}));
    const hook = await openSession(`sess-remove-${name.replaceAll(" ", "-")}`);
    const shown = () => hook.result.current.state.queuedPrompts.map((q) => q.id);
    await waitFor(() => expect(shown()).toEqual(["q1"]));

    queueRemovalReplies = [...replies];
    queueListFails = listFails;
    if (delivered) serverQueue.delete("q1");
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await flushAsync();

    if (reported) await waitFor(() => expect(hook.result.current.state.interactionError?.message).toBe(REMOVE_FAILED));
    else expect(hook.result.current.state.interactionError).toBeNull();
    await waitFor(() => expect(shown()).toEqual(reported ? ["q1"] : []));
    expect(queueRemovalReplies).toEqual([]);
    hook.unmount();
  });

  it("reports a removal whose retry gets no answer once the deadline passes", async () => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession("sess-remove-stalled");
    queueRemovalReplies = [500, "stalled"];
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await flushAsync();
    expect(hook.result.current.state.interactionError).toBeNull();
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect(hook.result.current.state.interactionError?.message).toBe(REMOVE_FAILED);
    expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["q1"]);
    hook.unmount();
  });

  it("reports a failed removal while the row's POST is unanswered, and drops the row once the POST lands", async () => {
    const post = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostHeld = post.promise;
    queuePostStarted = started.resolve;
    workerDown = true;
    const hook = await openSession("sess-remove-during-post");
    let sending!: Promise<PromptSendOutcome>;
    act(() => void (sending = hook.result.current.sendPrompt("run the tests")));
    await started.promise;
    const shown = () => hook.result.current.state.queuedPrompts;
    await waitFor(() => expect(shown()).toHaveLength(1));

    queueRemovalReplies = [500, 500];
    await act(async () => hook.result.current.removeQueuedPrompt(shown()[0]!.id));
    await waitFor(() => expect(hook.result.current.state.interactionError?.message).toBe(REMOVE_FAILED));
    expect(shown()).toHaveLength(1);
    await act(async () => post.resolve());

    expect(await sending).toMatchObject({ kind: "refused" });
    await waitFor(() => expect(shown()).toEqual([]));
    expect(serverQueue.size).toBe(0);
    hook.unmount();
  });

  it("keeps an edit made to a row that came back after its removal failed", async () => {
    const post = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostHeld = post.promise;
    queuePostStarted = started.resolve;
    workerDown = true;
    const hook = await openSession("sess-remove-then-edit");
    let sending!: Promise<PromptSendOutcome>;
    act(() => void (sending = hook.result.current.sendPrompt("run the tests")));
    await started.promise;
    const shown = () => hook.result.current.state.queuedPrompts;
    await waitFor(() => expect(shown()).toHaveLength(1));
    const id = shown()[0]!.id;

    queueRemovalReplies = [500, 500];
    await act(async () => hook.result.current.removeQueuedPrompt(id));
    await waitFor(() => expect(hook.result.current.state.interactionError?.message).toBe(REMOVE_FAILED));
    await act(async () => void hook.result.current.editQueuedPrompt(id, "run the lint"));
    await act(async () => post.resolve());

    expect(await sending).toMatchObject({ kind: "accepted" });
    await flushAsync();
    expect([...serverQueue.values()].map((r) => r.text)).toEqual(["run the lint"]);
    expect(shown().map((q) => q.text)).toEqual(["run the lint"]);
    hook.unmount();
  });

  it("holds an edit while the DELETE that follows a late POST is in flight", async () => {
    const post = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostHeld = post.promise;
    queuePostStarted = started.resolve;
    workerDown = true;
    const hook = await openSession("sess-remove-after-post");
    let sending!: Promise<PromptSendOutcome>;
    act(() => void (sending = hook.result.current.sendPrompt("run the tests")));
    await started.promise;
    const shown = () => hook.result.current.state.queuedPrompts;
    await waitFor(() => expect(shown()).toHaveLength(1));
    const id = shown()[0]!.id;

    queueRemovalReplies = [500, 500];
    await act(async () => hook.result.current.removeQueuedPrompt(id));
    await waitFor(() => expect(hook.result.current.state.interactionError?.message).toBe(REMOVE_FAILED));
    const removal = Promise.withResolvers<void>();
    queueRemovalHeld = removal.promise;
    await act(async () => post.resolve());
    await waitFor(() => expect(calls.filter((c) => c.method === "DELETE")).toHaveLength(3));
    let saved: boolean | undefined;
    await act(async () => void (saved = await hook.result.current.editQueuedPrompt(id, "run the lint")));
    expect(saved).toBe(false);

    await act(async () => removal.resolve());
    await sending;
    await flushAsync();
    expect(calls.filter((c) => c.method === "PATCH")).toHaveLength(0);
    expect(shown()).toEqual([]);
    hook.unmount();
  });

  it("withdraws a removal that gets no answer, then saves an edit the late DELETE cannot remove", async () => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession("sess-remove-late");
    const release = Promise.withResolvers<void>();
    queueRemovalHeld = release.promise;
    const keep = Promise.withResolvers<void>();
    queueKeepHeld = keep.promise;
    const shown = () => hook.result.current.state.queuedPrompts.map((q) => q.id);
    const edit = async (text: string) => {
      let saved: boolean | undefined;
      await act(async () => void (saved = await hook.result.current.editQueuedPrompt("q1", text)));
      return saved;
    };
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    // Another tab queues a row; the re-list after the deadline must not wait for the DELETE.
    serverQueue.set("q2", row("q2", "second"));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect(hook.result.current.state.interactionError?.message).toBe(REMOVE_FAILED);
    expect(shown()).toEqual(["q1", "q2"]);
    expect(hook.result.current.state.unresolvedRemovals).toEqual(["q1"]);
    expect(await edit("refused")).toBe(false);
    expect(calls.filter((c) => c.method === "PATCH")).toHaveLength(0);

    await act(async () => keep.resolve());
    await flushAsync();
    expect(hook.result.current.state.unresolvedRemovals).toEqual([]);
    expect(await edit("first, edited")).toBe(true);
    await act(async () => release.resolve());
    await flushAsync();
    expect(shown()).toEqual(["q1", "q2"]);
    expect(serverQueue.get("q1")?.text).toBe("first, edited");
    expect(hook.result.current.state.interactionError?.message).toBe(REMOVE_FAILED);
    hook.unmount();
  });

  it.each([
    ["still queued", true],
    ["gone", false],
  ] as const)("settles an unanswered removal by asking whether the row is %s", async (_, queued) => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession(`sess-remove-keep-${queued}`);
    queueRemovalHeld = new Promise<void>(() => {});
    const keep = Promise.withResolvers<void>();
    queueKeepHeld = keep.promise;
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    if (!queued) serverQueue.delete("q1");

    await act(async () => keep.resolve());
    await flushAsync();
    expect(calls.filter((c) => c.method === "DELETE")).toHaveLength(1);
    expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(queued ? ["q1"] : []);
    expect(hook.result.current.state.interactionError?.message ?? null).toBe(queued ? REMOVE_FAILED : null);
    expect(hook.result.current.state.unresolvedRemovals).toEqual([]);
    hook.unmount();
  });

  it.each([
    ["the Daemon's 503", 503],
    ["a proxy's 403", 403],
    ["a router's 404", 404],
    ["a maintenance page's 405", 405],
    ["an empty 405", 405, null],
    ["a sign-in page", 200],
    ["a queued answer without cleared", 200, '{"queued":true}'],
    ["a not-queued answer without cleared", 200, '{"queued":false}'],
  ])(
    "holds an unanswered removal past %s to keep, until the Daemon answers",
    async (_, status, body = "<!doctype html>") => {
      vi.useFakeTimers();
      queueKeepFailure = () => new Response(body, { status });
      serverQueue.set("q1", row("q1", "first"));
      const hook = await openSession(`sess-remove-keep-retry-${status}-${body?.length}`);
      queueRemovalHeld = new Promise<void>(() => {});
      queueKeepFailures = 1;
      const keeps = () => calls.filter((c) => c.method === "POST" && c.url.endsWith("/keep")).length;
      await act(async () => hook.result.current.removeQueuedPrompt("q1"));
      await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
      await flushAsync();
      expect(keeps()).toBe(1);
      expect(hook.result.current.state.unresolvedRemovals).toEqual(["q1"]);

      await act(() => vi.advanceTimersByTimeAsync(2000));
      await flushAsync();
      expect(keeps()).toBe(2);
      expect(hook.result.current.state.unresolvedRemovals).toEqual([]);
      let saved: boolean | undefined;
      await act(async () => void (saved = await hook.result.current.editQueuedPrompt("q1", "edited")));
      expect(saved).toBe(true);
      expect(serverQueue.get("q1")?.text).toBe("edited");
      hook.unmount();
    },
  );

  it("asks keep once when the Daemon itself refuses, and leaves the row held", async () => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession("sess-remove-keep-refused");
    queueRemovalHeld = new Promise<void>(() => {});
    queueKeepFailures = Number.POSITIVE_INFINITY;
    queueKeepFailure = () => new Response("{}", { status: 403, headers: { "AoE-Error-Code": "read_only" } });
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(10 * WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect(calls.filter((c) => c.url.endsWith("/keep"))).toHaveLength(1);
    expect(hook.result.current.state.unresolvedRemovals).toEqual(["q1"]);
    hook.unmount();
  });

  it.each([
    ["its late answer", "answer"],
    ["keep", "keep"],
  ] as const)("clears the row when its removal is confirmed by %s", async (_, by) => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const id = `sess-remove-drop-${by}`;
    const hook = await openSession(id);
    const release = Promise.withResolvers<void>();
    if (by === "answer") {
      queueRemovalHeld = release.promise;
      queueKeepHeld = new Promise<void>(() => {});
    } else {
      queueRemovalReplies = ["late"];
    }
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    await act(async () => release.resolve());
    await flushAsync();
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    expect(hook.result.current.state.interactionError).toBeNull();
    hook.unmount();
  });

  it("settles by the DELETE's late answer, and stops asking, when keep never succeeds", async () => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession("sess-remove-no-keep");
    const release = Promise.withResolvers<void>();
    queueRemovalHeld = release.promise;
    queueKeepFailures = Number.POSITIVE_INFINITY;
    const keeps = () => calls.filter((c) => c.method === "POST" && c.url.endsWith("/keep")).length;
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS + 2000));
    await flushAsync();
    expect(keeps()).toBe(2);

    await act(async () => release.resolve());
    await flushAsync();
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    expect(hook.result.current.state.unresolvedRemovals).toEqual([]);
    await act(() => vi.advanceTimersByTimeAsync(60_000));
    expect(keeps()).toBe(2);
    hook.unmount();
  });

  it("asks keep one request at a time, and ends it when the DELETE answers", async () => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession("sess-remove-keep-stalls");
    const removal = Promise.withResolvers<void>();
    queueRemovalHeld = removal.promise;
    queueKeepHeld = new Promise<void>(() => {});
    const open = () =>
      vi
        .mocked(fetch)
        .mock.calls.filter(([url]) => String(url).endsWith("/keep"))
        .map(([, init]) => !init!.signal!.aborted);
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    expect(open()).toEqual([true]);
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    expect(open()).toEqual([false]);
    await act(() => vi.advanceTimersByTimeAsync(2000));
    expect(open()).toEqual([false, true]);

    await act(async () => removal.resolve());
    await flushAsync();
    expect(open()).toEqual([false, false]);
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    hook.unmount();
  });

  it.each([
    ["succeeds", ["ok"], 1, []],
    ["fails, and the second one succeeds", [500, "ok"], 2, []],
    ["fails, and so does the second one", [500, 500], 2, ["q1"]],
  ] as const)("without a keep route, ends the hold when a late DELETE %s", async (_, replies, deletes, left) => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession(`sess-remove-no-keep-route-${replies.join("-")}`);
    noKeepRoute = true;
    const release = Promise.withResolvers<void>();
    queueRemovalHeld = release.promise;
    queueRemovalReplies = [...replies];
    const state = () => hook.result.current.state;
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS + 60_000));
    await flushAsync();
    expect(state().unresolvedRemovals).toEqual(["q1"]);

    await act(async () => release.resolve());
    await flushAsync();
    expect(calls.filter((c) => c.method === "DELETE")).toHaveLength(deletes);
    expect(state().unresolvedRemovals).toEqual([]);
    expect(state().queuedPrompts.map((q) => q.id)).toEqual(left);
    expect(state().interactionError?.message).toBe(left.length ? REMOVE_FAILED : undefined);
    if (left.length) {
      let saved: boolean | undefined;
      await act(async () => void (saved = await hook.result.current.editQueuedPrompt("q1", "edited")));
      expect(saved).toBe(true);
    }
    hook.unmount();
  });

  it("without a keep route, keeps the hold when the second DELETE after a late failure has no answer", async () => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession("sess-remove-no-keep-second-lost");
    noKeepRoute = true;
    const release = Promise.withResolvers<void>();
    queueRemovalHeld = release.promise;
    queueRemovalReplies = [500, "network"];
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS + 5000));
    await act(async () => release.resolve());
    await flushAsync();
    expect(calls.filter((c) => c.method === "DELETE")).toHaveLength(2);
    expect(hook.result.current.state.unresolvedRemovals).toEqual(["q1"]);
    hook.unmount();
  });

  it("asks keep what became of the row when its withdrawal ran but the reply was lost", async () => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession("sess-remove-withdrawn-late");
    const release = Promise.withResolvers<void>();
    queueRemovalHeld = release.promise;
    queueKeepFailures = 1;
    queueKeepFailure = () => {
      const { removals } = JSON.parse(calls.at(-1)!.body!) as { removals: string[] };
      for (const token of removals) withdrawnRemovals.add(token);
      throw new TypeError("response lost");
    };
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await act(async () => release.resolve());
    await flushAsync();
    expect(hook.result.current.state.unresolvedRemovals).toEqual(["q1"]);

    serverQueue.delete("q1");
    await act(() => vi.advanceTimersByTimeAsync(2000));
    await flushAsync();
    expect(hook.result.current.state).toMatchObject({
      queuedPrompts: [],
      unresolvedRemovals: [],
      interactionError: null,
    });
    hook.unmount();
  });

  it("asks keep about the second DELETE after a late failure too, until the Daemon answers", async () => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession("sess-remove-second-lost");
    noKeepRoute = true;
    const release = Promise.withResolvers<void>();
    queueRemovalHeld = release.promise;
    queueRemovalReplies = [500, "network"];
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS + 5000));
    await act(async () => release.resolve());
    await flushAsync();
    expect(hook.result.current.state.unresolvedRemovals).toEqual(["q1"]);

    noKeepRoute = false;
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect(withdrawnRemovals.size).toBe(2);
    expect(hook.result.current.state.unresolvedRemovals).toEqual([]);
    let saved: boolean | undefined;
    await act(async () => void (saved = await hook.result.current.editQueuedPrompt("q1", "edited")));
    expect(saved).toBe(true);
    hook.unmount();
  });

  /** A send whose two removals failed while its POST was out; the POST then lands. */
  async function removedDuringPost(sessionId: string, after: (id: string) => void) {
    vi.useFakeTimers();
    const post = Promise.withResolvers<void>();
    queuePostHeld = post.promise;
    workerDown = true;
    const hook = await openSession(sessionId);
    let sending!: Promise<PromptSendOutcome>;
    act(() => void (sending = hook.result.current.sendPrompt("run the tests")));
    await flushAsync();
    const id = hook.result.current.state.queuedPrompts[0]!.id;
    queueRemovalReplies = [500, 500];
    await act(async () => hook.result.current.removeQueuedPrompt(id));
    await flushAsync();
    after(id);
    await act(async () => post.resolve());
    await flushAsync();
    queuePostHeld = null;
    const deletes = () => calls.filter((c) => c.method === "DELETE").map((c) => c.url);
    const keeps = () => calls.filter((c) => c.url.endsWith("/keep"));
    expect(deletes()).toHaveLength(3);
    return { hook, sending, id, deletes, keeps };
  }
  const REMOVED = { kind: "refused", message: "This message was removed before it was sent." };

  it.each([
    ["never arrives", "stalled"],
    ["ran and its answer is lost", "late"],
  ] as const)("sends the removal after a late POST again, under its token, when it %s", async (_, reply) => {
    const { hook, sending, id, deletes, keeps } = await removedDuringPost(`sess-after-post-${reply}`, () => {
      queueRemovalReplies = [reply];
    });
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS + 2000));
    await flushAsync();
    expect(deletes()).toHaveLength(4);
    expect(deletes()[3]).toBe(deletes()[2]);
    expect(keeps()).toEqual([]);
    expect(await sending).toEqual(REMOVED);
    expect(serverQueue.has(id)).toBe(false);
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    hook.unmount();
  });

  it("lets the removal after a late POST take the row between its deadline and the next one", async () => {
    const landing = Promise.withResolvers<void>();
    const { hook, sending, id, deletes } = await removedDuringPost("sess-after-post-gap", () => {
      queueRemovalHeld = landing.promise;
    });
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    // A row still queued here could be delivered: nothing may have withdrawn the DELETE.
    await act(async () => landing.resolve());
    await flushAsync();
    expect(serverQueue.has(id)).toBe(false);
    expect(await sending).toEqual(REMOVED);
    expect(deletes()).toHaveLength(3);
    hook.unmount();
  });

  it("never withdraws the removal after a late POST, and lets later sends go on while it is unanswered", async () => {
    const { hook, sending, id, deletes, keeps } = await removedDuringPost("sess-after-post-unresolved", () => {
      queueRemovalReplies = ["stalled"];
    });
    queueRemovalOffline = true;
    const next = hook.result.current.sendPrompt("and the lint");
    await act(() => vi.advanceTimersByTimeAsync(2 * WRITE_RECEIPT_DEADLINE_MS - 1));
    expect([...serverQueue.values()].map((q) => q.text)).toEqual(["run the tests"]);
    await act(() => vi.advanceTimersByTimeAsync(1));
    await flushAsync();
    expect((await sending).kind).not.toBe("refused");
    expect((await next).kind).not.toBe("refused");
    expect([...serverQueue.values()].map((q) => q.text)).toEqual(["run the tests", "and the lint"]);
    // Still being removed: no edit, and never a keep, which would let the row be delivered.
    expect(hook.result.current.state.unresolvedRemovals).toEqual([id]);
    await act(() => vi.advanceTimersByTimeAsync(4 * WRITE_RECEIPT_DEADLINE_MS));
    expect(serverQueue.has(id)).toBe(true);

    queueRemovalOffline = false;
    await act(() => vi.advanceTimersByTimeAsync(3 * WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect([...serverQueue.values()].map((q) => q.text)).toEqual(["and the lint"]);
    expect(new Set(deletes().slice(2)).size).toBe(1);
    expect(keeps()).toEqual([]);
    expect(hook.result.current.state.unresolvedRemovals).toEqual([]);
    expect(hook.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["and the lint"]);
    hook.unmount();
  });

  it.each([
    ["sends it again after a lost connection", ["network"], 4, false],
    ["sends it again after a proxy gave up", ["proxy 504"], 4, false],
    ["sends it again after a retry that asked for a sign-in", ["network", 401], 5, false],
    ["holds the row when a retry is refused and the first has no answer", ["network", 403], 4, true],
  ] as const)("after a late POST, %s", async (_, replies, deletesLeft, queued) => {
    const { hook, id, deletes, keeps } = await removedDuringPost(`sess-after-post-again-${replies.join("-")}`, () => {
      queueRemovalReplies = [...replies];
    });
    await act(() => vi.advanceTimersByTimeAsync(10 * WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect(serverQueue.has(id)).toBe(queued);
    expect(deletes()).toHaveLength(deletesLeft);
    expect(keeps()).toEqual([]);
    expect(hook.result.current.state.unresolvedRemovals).toEqual(queued ? [id] : []);
    hook.unmount();
  });

  it.each([
    ["takes the row", "ok", []],
    ["fails", 500, ["run the tests"]],
  ] as const)("keeps watching the first DELETE after a refused retry, until it %s", async (_, end, left) => {
    const landing = Promise.withResolvers<void>();
    const { hook, sending, id, deletes } = await removedDuringPost(`sess-after-post-refused-${end}`, () => {
      queueRemovalHeld = landing.promise;
    });
    queueRemovalHeld = null;
    queueRemovalReplies = [403, end];
    await act(() => vi.advanceTimersByTimeAsync(10 * WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect(deletes()).toHaveLength(4);
    expect((await sending).kind).not.toBe("refused");
    expect(hook.result.current.state.unresolvedRemovals).toEqual([id]);

    await act(async () => landing.resolve());
    await flushAsync();
    expect([...serverQueue.values()].map((q) => q.text)).toEqual(left);
    expect(hook.result.current.state.unresolvedRemovals).toEqual([]);
    hook.unmount();
  });

  it.each([
    ["both", ["network", "network"]],
    ["the first of its two", ["network", 500]],
    ["the second of its two", [500, "network"]],
    ["one of its two, the other refused,", ["network", 403]],
    ["the first of its two, to a proxy's own 500,", ["proxy 500", 500]],
    ["the first of its two, to a proxy's own 403,", ["proxy 403", 500]],
    ["the first of its two, to a proxy's own 429,", ["proxy 429", 500]],
    ["both, the second to a sign-in page,", ["network", "sign-in"]],
    ["both, the second to a router's 404,", ["network", "proxy 404"]],
  ] as const)("without a keep route, holds a row whose removal lost the answer to %s DELETEs", async (_, replies) => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession(`sess-remove-no-keep-lost-${replies.join("-")}`);
    noKeepRoute = true;
    queueRemovalReplies = [...replies];
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(20_000));
    await flushAsync();
    // One of them may still run, and nothing else is sent that could take the row.
    expect(calls.filter((c) => c.method === "DELETE")).toHaveLength(2);
    expect(hook.result.current.state.unresolvedRemovals).toEqual(["q1"]);
    let saved: boolean | undefined;
    await act(async () => void (saved = await hook.result.current.editQueuedPrompt("q1", "edited")));
    expect(saved).toBe(false);

    // It can still be removed.
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await flushAsync();
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    hook.unmount();
  });

  it("holds edits after a removal whose connections were lost, until keep withdraws it", async () => {
    serverQueue.set("q1", row("q1", "first"));
    const hook = await openSession("sess-remove-network");
    const keep = Promise.withResolvers<void>();
    queueKeepHeld = keep.promise;
    queueRemovalReplies = ["network", "network"];
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await waitFor(() => expect(hook.result.current.state.unresolvedRemovals).toEqual(["q1"]));
    await act(async () => keep.resolve());
    await waitFor(() => expect(hook.result.current.state.unresolvedRemovals).toEqual([]));
    expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["q1"]);
    expect(withdrawnRemovals.size).toBe(2);
    hook.unmount();
  });

  it("removes a prompt whose POST and removals all lost their answers in one outage", async () => {
    vi.useFakeTimers();
    const post = Promise.withResolvers<void>();
    queuePostUncommitted = post.promise;
    dropQueuePostReply = true;
    workerDown = true;
    const hook = await openSession("sess-outage");
    let sending!: Promise<PromptSendOutcome>;
    act(() => void (sending = hook.result.current.sendPrompt("run the tests")));
    await flushAsync();
    const id = hook.result.current.state.queuedPrompts[0]!.id;
    queueRemovalReplies = ["network", "network"];
    queueKeepHeld = post.promise;
    await act(async () => hook.result.current.removeQueuedPrompt(id));
    await act(async () => post.resolve());
    await flushAsync();
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect(await sending).toEqual(REMOVED);
    expect(serverQueue.has(id)).toBe(false);
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    hook.unmount();
  });

  it.each([
    ["removed", true],
    ["delivered", false],
  ])(
    "reports an uncertain send while its cleanup is open, until the Daemon says the row was %s",
    async (_, cleared) => {
      vi.useFakeTimers();
      const post = Promise.withResolvers<void>();
      queuePostUncommitted = post.promise;
      dropQueuePostReply = true;
      workerDown = true;
      const hook = await openSession(`sess-outage-long-${cleared}`);
      let sending!: Promise<PromptSendOutcome>;
      act(() => void (sending = hook.result.current.sendPrompt("run the tests")));
      await flushAsync();
      const id = hook.result.current.state.queuedPrompts[0]!.id;
      queueRemovalOffline = true;
      queueKeepHeld = new Promise<void>(() => {});
      await act(async () => hook.result.current.removeQueuedPrompt(id));
      await act(async () => post.resolve());
      await flushAsync();
      // Another tab clears the row, or the worker takes it, while this one has no connection.
      serverQueue.delete(id);
      if (cleared) clearedIds.add(id);
      await act(() => vi.advanceTimersByTimeAsync(2 * WRITE_RECEIPT_DEADLINE_MS));
      await flushAsync();
      expect(await sending).toMatchObject({ kind: "uncertain", message: expect.stringContaining("may still be sent") });

      queueRemovalOffline = false;
      queueKeepHeld = null;
      await act(() => vi.advanceTimersByTimeAsync(2 * WRITE_RECEIPT_DEADLINE_MS));
      await flushAsync();
      expect(hook.result.current.state.unresolvedRemovals).toEqual([]);
      hook.unmount();
    },
  );

  it.each([
    ["another tab removed it", { cleared: true, keep: true }, "refused"],
    ["it was delivered", { cleared: false, keep: true }, "accepted"],
    ["a Daemon without keep cannot say", { cleared: true, keep: false }, "uncertain"],
  ] as const)("asks why the row is gone after a late POST: %s", async (_, { cleared, keep }, kind) => {
    const { hook, sending, deletes } = await removedDuringPost(`sess-after-post-gone-${kind}`, (id) => {
      noKeepRoute = !keep;
      if (cleared) clearedIds.add(id);
      serverQueue.delete(id);
    });
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect((await sending).kind).toBe(kind);
    expect(deletes()).toHaveLength(3);
    expect(hook.result.current.state.unresolvedRemovals).toEqual([]);
    hook.unmount();
  });

  it("reports an uncertain send at once on keep's 405, and asks keep again once it is back", async () => {
    const { hook, sending, keeps } = await removedDuringPost("sess-after-post-405", (removed) => {
      noKeepRoute = true;
      clearedIds.add(removed);
      serverQueue.delete(removed);
    });
    expect((await sending).kind).toBe("uncertain");
    expect(keeps()).toHaveLength(1);

    noKeepRoute = false;
    await act(() => vi.advanceTimersByTimeAsync(2000));
    await flushAsync();
    expect(keeps()).toHaveLength(2);
    hook.unmount();
  });

  it.each([
    ["loses its reply", true],
    ["gets a proxy's 403", 403],
  ])("reports an uncertain send when its POST %s and its removal fails", async (_, reply) => {
    vi.useFakeTimers();
    const post = Promise.withResolvers<void>();
    queuePostUncommitted = post.promise;
    dropQueuePostReply = reply;
    workerDown = true;
    const hook = await openSession(`sess-post-${reply}-remove-fails`);
    let sending!: Promise<PromptSendOutcome>;
    act(() => void (sending = hook.result.current.sendPrompt("run the tests")));
    await flushAsync();
    const id = hook.result.current.state.queuedPrompts[0]!.id;
    queueRemovalReplies = [500, 500, 500];
    await act(async () => hook.result.current.removeQueuedPrompt(id));
    await act(async () => post.resolve());
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect((await sending).kind).toBe("uncertain");
    hook.unmount();
  });

  it.each([
    ["before the enqueue reply is lost", true, true],
    ["before the enqueue reply arrives", true, false],
    ["after the enqueue reply was lost", false, true],
    ["after the enqueue reply arrived", false, false],
  ])("on a Daemon without keep, a removal confirmed %s ends the send as removed", async (_, first, lost) => {
    vi.useFakeTimers();
    const [reply, confirmed] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
    queuePostHeld = reply.promise;
    workerDown = true;
    noKeepRoute = true;
    const hook = await openSession(`sess-confirmed-removal-${first}-${lost}`);
    let sending!: Promise<PromptSendOutcome>;
    act(() => void (sending = hook.result.current.sendPrompt("run the tests")));
    await flushAsync();
    const id = hook.result.current.state.queuedPrompts[0]!.id;
    queueRemovalReplies = first ? ["ok"] : ["late", "stalled"];
    queueRemovalLate = confirmed.promise;
    await act(async () => hook.result.current.removeQueuedPrompt(id));
    await flushAsync();
    expect(serverQueue.has(id)).toBe(false);
    await act(async () => (lost ? reply.reject(new TypeError("response lost")) : reply.resolve()));
    await flushAsync();
    // The one after the enqueue goes out only while the first is not confirmed.
    expect(calls.filter((c) => c.method === "DELETE")).toHaveLength(first ? 1 : 2);
    await act(async () => confirmed.resolve());
    await act(() => vi.advanceTimersByTimeAsync(3 * WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect(await sending).toEqual(REMOVED);
    expect(hook.result.current.state).toMatchObject({ queuedPrompts: [], unresolvedRemovals: [] });
    hook.unmount();
  });

  it("reports an uncertain send while the user's own removal has no answer and the one after the POST fails", async () => {
    vi.useFakeTimers();
    const post = Promise.withResolvers<void>();
    queuePostUncommitted = post.promise;
    workerDown = true;
    noKeepRoute = true;
    const hook = await openSession("sess-after-post-own-open");
    let sending!: Promise<PromptSendOutcome>;
    act(() => void (sending = hook.result.current.sendPrompt("run the tests")));
    await flushAsync();
    const id = hook.result.current.state.queuedPrompts[0]!.id;
    queueRemovalReplies = ["network", "network", 500, 500, 500, 500];
    await act(async () => hook.result.current.removeQueuedPrompt(id));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await act(async () => post.resolve());
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    expect(hook.result.current.state.unresolvedRemovals).toEqual([id]);
    expect((await sending).kind).toBe("uncertain");
    hook.unmount();
  });

  it("learns that a cut-off retry took the row from the next one", async () => {
    const { hook, sending, id, deletes, keeps } = await removedDuringPost("sess-after-post-cut", () => {
      queueRemovalReplies = ["stalled", "late"];
    });
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS + 2000));
    expect(serverQueue.has(id)).toBe(false);
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS + 5000));
    await flushAsync();
    expect(deletes()).toHaveLength(5);
    expect(keeps()).toEqual([]);
    expect((await sending).kind).not.toBe("refused");
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    hook.unmount();
  });

  it.each([
    ["has no keep", 405],
    ["refuses it", 403],
  ])("waits for the first DELETE's late answer when a Daemon that %s says the row is gone", async (_, status) => {
    const answer = Promise.withResolvers<void>();
    const { hook, sending, deletes } = await removedDuringPost(`sess-after-post-late-${status}`, () => {
      noKeepRoute = true;
      queueKeepFailures = Number.POSITIVE_INFINITY;
      queueKeepFailure = () => new Response(null, { status, headers: { "AoE-Error-Code": "cityhall_mode" } });
      queueRemovalReplies = ["late"];
      queueRemovalLate = answer.promise;
    });
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS + 2000));
    await flushAsync();
    expect(deletes()).toHaveLength(4);
    await act(async () => answer.resolve());
    await flushAsync();
    expect(await sending).toEqual(REMOVED);
    hook.unmount();
  });

  it("lets the next send through once the removal after a late POST fails late", async () => {
    const failing = Promise.withResolvers<void>();
    const { hook, sending, id } = await removedDuringPost("sess-after-post-fails", () => {
      noKeepRoute = true;
      queueRemovalHeld = failing.promise;
      queueRemovalReplies = [500];
    });
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await act(async () => failing.resolve());
    await flushAsync();
    expect((await sending).kind).toBe("accepted");
    expect(hook.result.current.state.unresolvedRemovals).toEqual([]);
    await act(async () => void hook.result.current.sendPrompt("and the lint"));
    await flushAsync();
    expect([...serverQueue.values()].map((q) => q.text)).toEqual(["run the tests", "and the lint"]);
    expect(serverQueue.has(id)).toBe(true);
    hook.unmount();
  });

  it("clears only its own warning when an unanswered removal settles", async () => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    serverQueue.set("q2", row("q2", "second"));
    const hook = await openSession("sess-remove-late-other");
    queueRemovalHeld = new Promise<void>(() => {});
    const keep = Promise.withResolvers<void>();
    queueKeepHeld = keep.promise;
    await act(async () => hook.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    queueRemovalHeld = null;
    queueRemovalReplies = [500, 500];
    await act(async () => hook.result.current.removeQueuedPrompt("q2"));
    await flushAsync();
    expect(hook.result.current.state.interactionError?.message).toBe(REMOVE_FAILED);

    serverQueue.delete("q1");
    await act(async () => keep.resolve());
    await flushAsync();
    expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["q2"]);
    expect(hook.result.current.state.interactionError?.message).toBe(REMOVE_FAILED);
    hook.unmount();
  });

  it("shows a held removal again in a state rebuilt from the cache", async () => {
    vi.useFakeTimers();
    serverQueue.set("q1", row("q1", "first"));
    const sid = "sess-remove-rebuilt";
    const first = await openSession(sid);
    queueRemovalHeld = new Promise<void>(() => {});
    queueKeepHeld = new Promise<void>(() => {});
    await act(async () => first.result.current.removeQueuedPrompt("q1"));
    await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
    await flushAsync();
    first.unmount();
    cacheSet(sid, { ...cacheGet(sid)!, unresolvedRemovals: [] });

    const second = await openSession(sid);
    expect(second.result.current.state.unresolvedRemovals).toEqual(["q1"]);
    second.unmount();
  });

  // The caller would otherwise follow an id whose turn never comes.
  it.each(["before its POST starts", "and its POST reply is lost", "by the retry after its POST"])(
    "reports a queued send as refused when it is removed %s",
    async (when) => {
      const id = `sess-removed-send-${when.replaceAll(" ", "-")}`;
      const gate = Promise.withResolvers<void>();
      const started = Promise.withResolvers<void>();
      queuePostUncommitted = gate.promise;
      queuePostStarted = started.resolve;
      dropQueuePostReply = when === "and its POST reply is lost";
      workerDown = true;
      if (when === "before its POST starts") {
        const queuedPrompts = [{ id: "old", text: "old", queuedAt: "2026-01-01T00:00:00.000Z", pending: true }];
        const state = { ...emptyAcpState(), queuedPrompts };
        localStorage.setItem(`${STORAGE_KEY_PREFIX}${id}`, JSON.stringify({ savedAt: Date.now(), state }));
      }
      const hook = await openSession(id);
      let sending!: Promise<PromptSendOutcome>;
      act(() => void (sending = hook.result.current.sendPrompt("run the tests")));
      await started.promise;
      const sent = () => hook.result.current.state.queuedPrompts.find((q) => q.text === "run the tests");
      await waitFor(() => expect(sent()).toBeDefined());

      act(() => hook.result.current.removeQueuedPrompt(sent()!.id));
      await waitFor(() => expect(calls.some((call) => call.method === "DELETE")).toBe(true));
      await act(async () => gate.resolve());

      expect(await sending).toEqual({ kind: "refused", message: "This message was removed before it was sent." });
      hook.unmount();
    },
  );

  it("re-POSTs only unconfirmed cached rows; a confirmed row the server drained stays gone", async () => {
    const queuedAt = "2026-01-01T00:00:00.000Z";
    const state = {
      ...emptyAcpState(),
      queuedPrompts: [
        { id: "drained", text: "already delivered", queuedAt, pending: false },
        { id: "unsent", text: "never reached server", queuedAt, pending: true },
      ],
    };
    localStorage.setItem(`${STORAGE_KEY_PREFIX}sess-cached`, JSON.stringify({ savedAt: Date.now(), state }));
    const { result } = await openSession("sess-cached");
    expect(posts("/queue").map((c) => JSON.parse(c.body!).id)).toEqual(["unsent"]);
    expect(serverQueue.has("drained")).toBe(false);
    expect(result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["unsent"]);
  });

  it.each([
    ["legacy", false],
    ["legacy", true],
    ["lost", false],
    ["lost", true],
  ] as const)(
    "holds cached intent across %s refusal, then migrates on governed=%s eligibility",
    async (refusal, governed) => {
      const id = `sess-cache-${refusal}-${governed}`;
      const queuedAt = "2026-01-01T00:00:00.000Z";
      localStorage.setItem(
        `${STORAGE_KEY_PREFIX}${id}`,
        JSON.stringify({
          savedAt: Date.now(),
          state: {
            ...emptyAcpState(),
            connectionReady: true,
            nativeSnapshotSeq: 42,
            queuedPrompts: [
              { id: "unsent", text: "cached intent", queuedAt, pending: true },
              { id: "drained", text: "already delivered", queuedAt, pending: false },
            ],
          },
        }),
      );
      const { result } = render(id);
      await flushAsync();
      lastSocket().open();
      await flushAsync();
      expect(calls.some((call) => call.method === "GET" && call.url.includes("/queue"))).toBe(true);
      expect(posts("/queue")).toHaveLength(0);
      expect(result.current.state.queuedPrompts).toMatchObject([{ id: "unsent", pending: true }]);

      lastSocket().message(
        currentControlSnapshot(result.current.state, {
          ready: false,
          unavailable: refusal === "lost" ? { source: "native", cause: "stdout_eof", phase: "established" } : null,
        }),
      );
      await flushAsync();
      expect(posts("/queue")).toHaveLength(0);
      expect(result.current.state.queuedPrompts).toMatchObject([{ id: "unsent", pending: true }]);

      lastSocket().message(
        currentControlSnapshot(result.current.state, {
          ready: !governed,
          wakeEligible: governed,
        }),
      );
      await flushAsync();
      expect(posts("/queue").map((call) => JSON.parse(call.body!).id)).toEqual(["unsent"]);
      expect(result.current.state.queuedPrompts).toMatchObject([{ id: "unsent" }]);
      expect(result.current.state.queuedPrompts[0]?.pending).not.toBe(true);
      expect(serverQueue.has("drained")).toBe(false);
      expect(posts("/acp/prompt")).toHaveLength(0);

      lastSocket().message(currentControlSnapshot(result.current.state, { ready: !governed, wakeEligible: governed }));
      await flushAsync();
      expect(posts("/queue")).toHaveLength(1);
    },
  );

  it("does not replay migrated input after a lost POST response", async () => {
    const id = "sess-migration-response-lost";
    const state = {
      ...emptyAcpState(),
      queuedPrompts: [{ id: "lost", text: "send once", queuedAt: "2026-01-01T00:00:00.000Z", pending: true }],
    };
    localStorage.setItem(`${STORAGE_KEY_PREFIX}${id}`, JSON.stringify({ savedAt: Date.now(), state }));
    const post = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostHeld = post.promise;
    queuePostStarted = started.resolve;
    const hook = renderHook(({ polled }) => useAcpSession(id, "running", null, null, polled), {
      wrapper: profileWrapper,
      initialProps: { polled: 0 },
    });
    await flushAsync();
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
    await started.promise;
    expect(serverQueue.delete("lost")).toBe(true);
    queuePostHeld = null;
    post.reject(new TypeError("response lost"));
    await flushAsync();
    const before = calls.filter((call) => call.method === "GET" && call.url.includes("/queue")).length;
    hook.rerender({ polled: 1 });
    await waitFor(() =>
      expect(calls.filter((call) => call.method === "GET" && call.url.includes("/queue")).length).toBeGreaterThan(
        before,
      ),
    );
    expect(posts("/queue")).toHaveLength(1);
    expect(serverQueue.has("lost")).toBe(false);
  });

  describe("sendQueuedNow", () => {
    async function sendNow(id: string, prepare: () => void = () => {}) {
      const { result } = await openSession(`sess-${id}`);
      const queued = result.current.state.queuedPrompts.find((q) => q.id === id)!;
      prepare();
      calls.length = 0;
      await act(() => result.current.sendQueuedNow(queued));
      await flushAsync();
      return result;
    }
    const deletes = () => calls.filter((c) => c.method === "DELETE");

    it("names the row in the send so the daemon consumes it and keeps its sender", async () => {
      serverQueue.set("t1", row("t1", "text only"));
      await sendNow("t1");
      expect(deletes()).toHaveLength(0);
      const sent = posts("/acp/prompt");
      expect(sent).toHaveLength(1);
      expect(JSON.parse(sent[0]!.body!)).toMatchObject({ text: "text only", queued_prompt_id: "t1" });
      expect(serverQueue.has("t1")).toBe(false);
    });

    it("leaves a row whose attachment bytes live only on the server", async () => {
      const attachments = [{ id: "a", kind: "image" as const, mime_type: "image/png", name: "s.png", size: 9 }];
      serverQueue.set("img", row("img", "caption", { attachments }));
      const result = await sendNow("img");
      expect([deletes(), posts("/acp/prompt")]).toEqual([[], []]);
      expect(result.current.state.queuedPrompts.map((q) => q.id)).toContain("img");
    });

    it("keeps the one server row when the send is refused, instead of queueing a copy", async () => {
      serverQueue.set("w1", row("w1", "waiting"));
      const result = await sendNow("w1", () => (workerDown = true));
      expect(posts("/queue")).toHaveLength(0);
      expect(serverQueue.has("w1")).toBe(true);
      expect(result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["w1"]);
    });

    it.each([
      [500, "Could not send prompt (500). rejected"],
      [400, "Could not send prompt (400). rejected"],
    ])("says why in the strip when a %s fails it, since no row is labelled", async (status, error) => {
      serverQueue.set("f1", row("f1", "failing"));
      const result = await sendNow("f1", () => promptFailures.set("failing", status));
      expect(result.current.state.interactionError?.message).toBe(error);
      expect(result.current.state.optimisticRows).toEqual([]);
      expect(result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["f1"]);
      await act(() => result.current.sendPrompt("next"));
      expect(result.current.state.interactionError).toBeNull();
    });

    it("says why in the strip of a view reopened while the send was out", async () => {
      serverQueue.set("f2", row("f2", "failing"));
      promptFailures.set("failing", 400);
      const held = Promise.withResolvers<void>();
      promptPostHeld = held.promise;
      const first = await openSession("sess-f2");
      const queued = first.result.current.state.queuedPrompts.find((q) => q.id === "f2")!;
      calls.length = 0;
      const send = first.result.current.sendQueuedNow(queued);
      await waitFor(() => expect(posts("/acp/prompt")).toHaveLength(1));
      first.unmount();
      const reopened = await openSession("sess-f2");
      await act(async () => {
        held.resolve();
        await send;
      });
      await flushAsync();
      expect(reopened.result.current.state.interactionError?.message).toBe("Could not send prompt (400). rejected");
      expect(reopened.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["f2"]);
    });

    it("drops the row quietly when the drain claimed it first", async () => {
      serverQueue.set("r1", row("r1", "raced"));
      const result = await sendNow("r1", () => serverQueue.delete("r1"));
      expect(posts("/queue")).toHaveLength(0);
      expect(result.current.state.queuedPrompts.map((q) => q.id)).not.toContain("r1");
      expect(result.current.state.lastError).toBeNull();
      expect(result.current.state.interactionError).toBeNull();
    });
  });
});

describe("retryRejectedPrompt (#5662)", () => {
  const image = { id: "att-1", kind: "image" as const, mime_type: "image/png", name: "shot.png", size: 3 };

  // Node 22's Response.blob() returns a Node Blob, which jsdom's FileReader rejects.
  function blobResponse(bytes: Uint8Array): Response {
    const res = new Response(bytes);
    res.blob = () => Promise.resolve(new Blob([bytes]));
    return res;
  }

  async function rejectedThenRetry(text: string, blob: () => Response, prompt?: () => Response) {
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/attachments/") ? blob() : url.endsWith("/acp/prompt") ? prompt?.() : undefined,
    );
    const { result } = await openSession("s-retry");
    lastSocket().message({
      session_id: "s-retry",
      seq: 5,
      event: { PromptRejected: { reason: "prompt_failed", text, attachments: [image] } },
    });
    await flushAsync();
    const rejected = result.current.state.rejectedPrompts[0]!;
    await act(() => result.current.retryRejectedPrompt(rejected));
    return result;
  }

  it.each([
    ["a captioned image", "look at this"],
    ["an attachment-only prompt", ""],
  ])("resends %s with its stored attachment", async (_label, text) => {
    await rejectedThenRetry(text, () => blobResponse(new Uint8Array([112, 110, 103])));
    expect(calls.some((c) => c.method === "GET" && c.url === "/api/sessions/s-retry/acp/attachments/att-1")).toBe(true);
    const sent = posts("/acp/prompt");
    expect(sent).toHaveLength(1);
    expect(JSON.parse(sent[0]!.body!)).toMatchObject({
      text,
      attachments: [{ kind: "image", mime_type: "image/png", name: "shot.png", data: "cG5n" }],
    });
  });

  it("says why in the strip and drops its row when the Daemon refuses the Retry", async () => {
    const png = () => blobResponse(new Uint8Array([112, 110, 103]));
    const result = await rejectedThenRetry("look at this", png, () => new Response("too long", { status: 400 }));
    expect(posts("/acp/prompt")).toHaveLength(1);
    expect(result.current.state.interactionError?.message).toBe("Could not send prompt (400). too long");
    expect(result.current.state.optimisticRows).toEqual([]);
    expect(result.current.state.rejectedPrompts).toHaveLength(1);
  });

  it("does not resend without an attachment it cannot reload", async () => {
    const result = await rejectedThenRetry("look at this", () => new Response("gone", { status: 404 }));
    expect(posts("/acp/prompt")).toHaveLength(0);
    expect(result.current.state.interactionError?.message).toMatch(/attachments/);
    expect(result.current.state.lastError).toBeNull();
  });
});

describe("resolveApproval outcomes", () => {
  it.each([
    ["a 500", () => new Response("boom", { status: 500 }), /Could not resolve approval \(500\)/],
    [
      "a network failure",
      () => {
        throw new TypeError("network down");
      },
      /Network error resolving approval/,
    ],
  ])("rejects and reports %s so the card can retry", async (_label, respond, error) => {
    installAcpFakes(({ url }) => (url.includes("/acp/approvals/") ? respond() : undefined));
    cacheSet("sess-approve", {
      ...emptyAcpState(),
      pendingApprovals: [
        {
          nonce: "n-1",
          destructive: false,
          requested_at: "2026-01-01T00:00:00Z",
          tool_call: {
            id: "pending-tool",
            name: "Bash",
            kind: "execute",
            args_preview: "{}",
            started_at: "2026-01-01T00:00:00Z",
          },
        },
      ],
    });
    const { result } = await openSession("sess-approve");
    await flushAsync();
    await act(() => expect(result.current.resolveApproval("n-1", "Allow")).rejects.toThrow());
    expect(result.current.state.interactionError?.message).toMatch(error);
  });

  it.each([
    ["a 200", () => json({})],
    ["a 404 for an approval already resolved", () => new Response("no pending approval n-1", { status: 404 })],
  ])("resolves on %s", async (_label, respond) => {
    calls = installAcpFakes(({ url }) => (url.includes("/acp/approvals/") ? respond() : undefined));
    const { result } = await openSession("sess-approve");
    await flushAsync();
    await act(() => result.current.resolveApproval("n-1", "Allow", "opt-1"));
    const [post] = posts("/api/sessions/sess-approve/acp/approvals/n-1");
    expect(JSON.parse(post!.body!)).toEqual({ decision: "Allow", option_id: "opt-1" });
    expect(result.current.state.interactionError).toBeNull();
  });
});

describe("setConfigOption", () => {
  it("posts the config id and value", async () => {
    const { result } = await openSession("sess-cfg");
    await flushAsync();
    await act(() => result.current.setConfigOption("model", "claude-sonnet-4-6"));
    const [post] = posts("/api/sessions/sess-cfg/acp/config-option");
    expect(JSON.parse(post!.body!)).toEqual({ config_id: "model", value: "claude-sonnet-4-6" });
  });

  it.each([
    ["a non-OK response", () => new Response("simulated failure", { status: 500 }), /Could not set model/],
    [
      "a network failure",
      () => {
        throw new TypeError("network down");
      },
      /Network error setting model/,
    ],
  ])("clears pending and reports %s", async (_label, respond, error) => {
    installAcpFakes(({ url }) => (url.includes("/acp/config-option") ? respond() : undefined));
    const { result } = await openSession("sess-cfg-fail");
    await flushAsync();
    await act(() => result.current.setConfigOption("model", "claude-sonnet-4-6"));
    expect(result.current.state.pendingConfigOption).toBeNull();
    expect(result.current.state.interactionError?.message).toMatch(error);
  });

  it("is a no-op without a session", async () => {
    const { result } = render("");
    await flushAsync();
    await act(() => result.current.setConfigOption("model", "claude-opus-4-7"));
    expect(calls.filter((c) => c.url.includes("config-option"))).toHaveLength(0);
    expect(result.current.state.pendingConfigOption).toBeNull();
  });

  it("dismisses a switch-failed notice from the stream", async () => {
    const { result } = await openSession("sess-cfg-5");
    lastSocket().message({
      session_id: "sess-cfg-5",
      seq: 1,
      event: { ConfigOptionSwitchFailed: { config_id: "model", value: "claude-sonnet-4-6", reason: "rate limited" } },
    });
    expect(result.current.state.configOptionSwitchFailed?.reason).toBe("rate limited");
    act(() => result.current.dismissConfigOptionSwitchFailed());
    expect(result.current.state.configOptionSwitchFailed).toBeNull();
  });
});

describe("current native admission", () => {
  it.each(["composer", "panel"] as const)(
    "cancels only the live host intent through the %s gesture while Native remains Unknown",
    async (consumer) => {
      const id = "sess-pending-host";
      const intent = "5fdcc941-9be3-4f26-ab31-21b612084392";
      const hook = renderHook(
        () => {
          const acp = useAcpSession(id);
          const escalation = useCancelEscalation(
            id,
            acp.state.promptSeq,
            acp.state.cancelling,
            acp.cancelPrompt,
            acp.forceEndTurn,
          );
          return { acp, escalation };
        },
        { wrapper: profileWrapper },
      );
      await flushAsync();
      lastSocket().open();
      await flushAsync();
      lastSocket().message({
        session_id: id,
        seq: 1,
        event: { UserPromptSent: { text: "accepted host intent" } },
      });
      const snapshot = currentControlSnapshot(hook.result.current.acp.state, { ready: false }, 1);
      snapshot.state.host_prompt_intent = intent;
      lastSocket().message(snapshot);
      await flushAsync();
      expect(nativeInputAvailable(hook.result.current.acp.state)).toBe(false);
      expect(hook.result.current.acp.state.turnActive).toBe(true);
      expect(hook.result.current.acp.state.hostPromptIntent).toBe(intent);
      const panel =
        consumer === "panel"
          ? renderView(createElement(StopSession, { sessionId: id, running: 1 }), { wrapper: profileWrapper })
          : null;
      if (panel) {
        fireEvent.click(panel.getByRole("button", { name: "Stop", exact: true }));
        expect(posts("/acp/cancel")).toEqual([]);
        fireEvent.click(panel.getByRole("button", { name: "Interrupt session" }));
        await flushAsync();
      } else {
        await act(() => hook.result.current.escalation.onCancel());
      }
      const cancels = posts("/acp/cancel");
      expect(cancels).toHaveLength(1);
      expect(cancels[0]).toMatchObject({
        method: "POST",
        url: `/api/sessions/${id}/acp/cancel`,
      });
      expect(JSON.parse(cancels[0]!.body as string)).toEqual({ host_prompt_intent: intent });
      await act(async () => {
        await hook.result.current.acp.cancelSubagent("child");
        await hook.result.current.acp.setConfigOption("model", "not-authorized");
        await hook.result.current.acp.forceEndTurn();
      });
      expect(posts("/subagents/")).toEqual([]);
      expect(posts("/config-option")).toEqual([]);
      expect(posts("/force_end_turn")).toEqual([]);
      expect(nativeInputAvailable(hook.result.current.acp.state)).toBe(false);
      const cleared = currentControlSnapshot(hook.result.current.acp.state, { ready: false }, 2);
      cleared.state.host_prompt_intent = null;
      lastSocket().message(cleared);
      lastSocket().message(snapshot);
      await flushAsync();
      expect(hook.result.current.acp.state.hostPromptIntent).toBeNull();
      await act(() => hook.result.current.acp.cancelPrompt());
      expect(posts("/acp/cancel")).toHaveLength(1);
      panel?.unmount();
      hook.unmount();
      const restored = render(id);
      await flushAsync();
      expect(restored.result.current.state.hostPromptIntent).toBeNull();
      await act(() => restored.result.current.cancelPrompt());
      expect(posts("/acp/cancel")).toHaveLength(1);
      restored.unmount();
    },
  );

  it.each([
    [false, true, 1],
    [true, false, 0],
  ] as const)(
    "admits %s→%s native readiness from the committed active turn before passive effects (%i cancels)",
    async (before, after, expectedCancels) => {
      const id = "sess-native-commit";
      const admission = Promise.withResolvers<Response>();
      calls = installAcpFakes(({ method, url }) => {
        if (method === "POST" && url.endsWith("/acp/cancel")) return admission.promise;
        if (method === "POST" && url.endsWith("/acp/prompt")) return json({ disposition: "sent" }, 202);
        return undefined;
      });
      let armed: boolean | null = null;
      let gesture: Promise<void> | undefined;
      let gestures = 0;
      let observed: { available: boolean; active: boolean; status: string; seq: number; turn: number } | undefined;
      const hook = renderHook(
        () => {
          const acp = useAcpSession(id);
          const escalation = useCancelEscalation(
            id,
            acp.state.promptSeq,
            acp.state.cancelling,
            acp.cancelPrompt,
            acp.forceEndTurn,
          );
          const { onCancel } = escalation;
          // Host layout follows both real hooks, before their passive effects.
          useLayoutEffect(() => {
            if (armed === null || acp.state.connectionReady !== armed) return;
            armed = null;
            gestures += 1;
            observed = {
              available: nativeInputAvailable(acp.state),
              active: acp.state.turnActive,
              status: acp.status,
              seq: acp.state.lastSeq,
              turn: acp.state.promptSeq,
            };
            gesture = onCancel();
          }, [acp.state, acp.status, onCancel]);
          return { acp, escalation };
        },
        { wrapper: profileWrapper },
      );
      await flushAsync();
      lastSocket().open();
      await flushAsync();
      lastSocket().message(currentControlSnapshot(hook.result.current.acp.state, { ready: true }));
      await flushAsync();
      await act(() => hook.result.current.acp.sendPrompt("a genuinely active turn"));
      lastSocket().message({
        session_id: id,
        seq: 1,
        event: { UserPromptSent: { text: "a genuinely active turn" } },
      });
      await flushAsync();
      expect(posts("/acp/prompt")).toHaveLength(1);
      expect(hook.result.current.acp.state.turnActive).toBe(true);
      expect(hook.result.current.acp.state.serverTurnActive).toBe(true);
      const frontier = hook.result.current.acp.state.lastSeq;
      const turn = hook.result.current.acp.state.promptSeq;
      expect(turn).toBeGreaterThan(0);
      lastSocket().message(currentControlSnapshot(hook.result.current.acp.state, { ready: before }, frontier));
      await flushAsync();
      expect(nativeInputAvailable(hook.result.current.acp.state)).toBe(before);
      armed = after;
      lastSocket().message(currentControlSnapshot(hook.result.current.acp.state, { ready: after }, frontier));
      const forceBeforeAcceptance = hook.result.current.escalation.canForceEndTurn;
      await act(async () => {
        admission.resolve(json({}, 202));
        await gesture;
      });
      expect(gestures).toBe(1);
      expect(observed).toEqual({ available: after, active: true, status: "open", seq: frontier, turn });
      expect(posts("/acp/cancel")).toHaveLength(expectedCancels);
      expect(forceBeforeAcceptance).toBe(false);
      expect(hook.result.current.escalation.canForceEndTurn).toBe(after);
      expect(posts("/acp/force_end_turn")).toEqual([]);
      expect(hook.result.current.acp.state.promptSeq).toBe(turn);
      expect(hook.result.current.acp.state.nativeSnapshotSeq).toBe(frontier);
      hook.unmount();
    },
  );

  it("does not treat socket-open as a native receipt or wake permission", async () => {
    const { result, unmount } = render("sess-open-unknown", "absent", null, "2099-01-01T00:00:00Z");
    await flushAsync();
    lastSocket().open();
    await flushAsync();
    await act(async () => {
      expect(await result.current.sendPrompt("retain this unsent intent")).toMatchObject({
        kind: "unsent",
        text: "retain this unsent intent",
      });
      await result.current.setConfigOption("model", "other");
      await result.current.cancelPrompt();
    });
    expect(posts("/acp/prompt")).toEqual([]);
    expect(posts("/queue")).toEqual([]);
    expect(posts("/config-option")).toEqual([]);
    expect(posts("/cancel")).toEqual([]);
    expect(calls.filter((c) => c.method === "PATCH" && c.url.endsWith("/snooze"))).toEqual([]);
    expect(result.current.state.optimisticRows).toEqual([]);
    unmount();
  });

  it("does not wake or queue from generic Unknown, native loss, or a legacy-owner refusal", async () => {
    for (const unavailable of [
      null,
      { source: "native", cause: "stdout_eof", phase: "established" },
      { source: "runner_record", cause: "control_protocol_unknown", phase: "establishing" },
    ] as const) {
      calls = installAcpFakes();
      const { result, unmount } = await openSessionWithReceipt(
        {
          ready: false,
          unavailable,
          wakeEligible: unavailable !== null,
        },
        `sess-refused-${unavailable?.source ?? "unknown"}`,
        "absent",
        null,
        "2099-01-01T00:00:00Z",
      );
      await act(async () => {
        await result.current.sendPrompt("must not wake");
        await result.current.setConfigOption("model", "other");
      });
      expect(posts("/acp/prompt")).toEqual([]);
      expect(posts("/queue")).toEqual([]);
      expect(posts("/config-option")).toEqual([]);
      expect(calls.filter((c) => c.method === "PATCH" && c.url.endsWith("/snooze"))).toEqual([]);
      expect(result.current.canSendQueuedNow).toBe(false);
      unmount();
    }
  });

  it("finishes only its already-authorized snooze intent if its own wake consumes the current eligibility", async () => {
    let queued: ServerQueuedPrompt[] = [];
    calls = installAcpFakes(({ url, method, body }) => {
      if (method === "PATCH" && url.endsWith("/snooze")) {
        lastSocket().message(currentControlSnapshot(emptyAcpState(), { ready: false }));
        return json({});
      }
      if (url.includes("/queue") && method === "GET") return json(queued);
      if (url.includes("/acp/prompt")) {
        queued = [{ id: "governed", seq: 0, text: JSON.parse(body!).text, created_at: "2026-01-01T00:00:00Z" }];
        return json({ disposition: "queued", queued_id: "governed" }, 202);
      }
      return undefined;
    });
    const { result } = await openSessionWithReceipt(
      { ready: false, wakeEligible: true },
      "sess-governed-wake",
      "absent",
      null,
      "2099-01-01T00:00:00Z",
    );
    await act(() => result.current.sendPrompt("one governed intent"));
    expect(posts("/acp/prompt")).toHaveLength(1);
    expect(result.current.state.queuedPrompts.map((row) => row.text)).toEqual(["one governed intent"]);
    await act(() => result.current.setConfigOption("model", "other"));
    expect(posts("/config-option")).toEqual([]);
  });

  it("withdraws the receipt on disconnect without erasing the operation diagnostic", async () => {
    const { result } = await openSession("sess-lost-receipt");
    lastSocket().message({
      session_id: "sess-lost-receipt",
      seq: 1,
      event: { PromptRuntimeError: { message: "canonical request failure" } },
    });
    lastSocket().drop();
    expect(result.current.state.connectionReady).toBe(false);
    expect(result.current.state.nativeSnapshotSeq).toBeNull();
    expect(result.current.state.lastError).toBe("canonical request failure");
  });

  it("retains the existing explicit initial-start queue intent without enabling native controls", async () => {
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/prompt") ? json({ disposition: "queued", queued_id: "starting-intent" }, 202) : undefined,
    );
    const { result } = await openSessionWithReceipt(
      { ready: false, wakeEligible: true },
      "sess-initial-intent",
      "resuming",
    );
    await act(() => result.current.sendPrompt("initial explicit intent"));
    await act(() => result.current.setConfigOption("model", "other"));
    expect(posts("/acp/prompt")).toHaveLength(1);
    expect(posts("/config-option")).toEqual([]);
    expect(result.current.state.queuedPrompts.map((row) => row.text)).toEqual(["initial explicit intent"]);
    expect(result.current.state.connectionReady).toBe(false);
  });
});

describe("live panel cancellation authority", () => {
  const childId = "panel-child";
  const startedAt = "2026-01-01T00:00:00Z";
  const panelElements = (sessionId: string) =>
    createElement(
      "div",
      null,
      ...["desktop background work", "mobile background work"].map((name) =>
        createElement(
          "section",
          { key: name, "aria-label": name },
          createElement(BackgroundAgentsPanel, { sessionId }),
        ),
      ),
    );
  const seedChild = (socket: FakeWebSocket, sessionId: string, seq = 0) => {
    const child: SubagentRecord = {
      session_id: childId,
      parent_session_id: sessionId,
      parent_tool_call_id: "panel-tool",
      state: "running",
      cancel_capable: true,
    };
    socket.message({
      session_id: sessionId,
      seq: seq + 1,
      event: {
        BackgroundAgentLaunched: {
          agent_id: "panel-agent",
          tool_call_id: "panel-tool",
          description: "Linked panel child",
          prompt: "Retained child instructions",
          model: "test-model",
          started_at: startedAt,
        },
      },
    });
    socket.message({
      session_id: sessionId,
      seq: seq + 2,
      event: { SubagentUpdated: { subagent: child, at: startedAt } },
    });
  };

  it.each(["native revocation", "runtime unmount"] as const)(
    "rechecks whole-session authority when confirmation opens before %s",
    async (transition) => {
      const id = "sess-panel-confirmation";
      const hook = await openSession(id);
      seedChild(lastSocket(), id);
      await flushAsync();
      const view = renderView(panelElements(id), { wrapper: profileWrapper });
      const regions = view.getAllByRole("region", { name: /^(desktop|mobile) background work$/ });
      expect(regions).toHaveLength(2);
      for (const region of regions) {
        fireEvent.click(within(region).getByTitle("Interrupt the session and stop running sub-agents"));
        expect(within(region).getByRole("alertdialog")).toBeTruthy();
      }
      expect(posts("/cancel")).toEqual([]);

      if (transition === "native revocation") {
        await act(async () => {
          lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: false }, 20));
        });
        expect(nativeInputAvailable(hook.result.current.state)).toBe(false);
      } else {
        hook.unmount();
      }
      for (const region of regions) {
        fireEvent.click(within(region).getByRole("button", { name: "Interrupt session" }));
      }
      await flushAsync();
      expect(posts("/cancel")).toEqual([]);
      for (const region of regions) {
        expect(within(region).queryByRole("alertdialog")).toBeNull();
      }
      expect(sockets).toHaveLength(1);
      view.unmount();
      if (transition === "native revocation") hook.unmount();
    },
  );

  it.each(["unknown", "disconnected"] as const)(
    "refuses child and whole-turn gestures from both cached panels while %s",
    async (phase) => {
      const id = "sess-panel-refused";
      const hook = await openSessionWithReceipt({ ready: phase !== "unknown" }, id);
      seedChild(lastSocket(), id);
      await flushAsync();
      if (phase === "disconnected") lastSocket().drop();
      expect(nativeInputAvailable(hook.result.current.state)).toBe(false);
      const view = renderView(panelElements(id), { wrapper: profileWrapper });
      const regions = view.getAllByRole("region", { name: /^(desktop|mobile) background work$/ });
      expect(regions).toHaveLength(2);
      for (const region of regions) {
        fireEvent.click(within(region).getByTitle("Stop this sub-agent"));
        expect(posts("/cancel")).toEqual([]);
        fireEvent.click(within(region).getByRole("button", { name: "Stop sub-agent" }));
        await flushAsync();
        const previousRootPosts = posts("/acp/cancel").length;
        fireEvent.click(within(region).getByTitle("Interrupt the session and stop running sub-agents"));
        expect(posts("/acp/cancel")).toHaveLength(previousRootPosts);
        expect(within(region).getByRole("alertdialog").textContent).toContain("interrupts the main agent");
        fireEvent.click(within(region).getByRole("button", { name: "Interrupt session" }));
      }
      await flushAsync();
      expect(posts("/cancel")).toEqual([]);
      for (const region of regions) {
        await waitFor(() =>
          expect(region.textContent).toContain("The agent is not ready. Try again when it is ready."),
        );
      }
      expect(sockets).toHaveLength(1);
      view.unmount();
      hook.unmount();
    },
  );

  it("checks the committed runtime before cached panel publication and permits a fresh Available gesture", async () => {
    const id = "sess-panel-layout";
    let clickAtCommit: (() => void) | undefined;
    const hook = renderHook(
      () => {
        const session = useAcpSession(id);
        useLayoutEffect(() => {
          if (!clickAtCommit || nativeInputAvailable(session.state)) return;
          const click = clickAtCommit;
          clickAtCommit = undefined;
          click();
        }, [session.state, session.status]);
        return session;
      },
      { wrapper: profileWrapper },
    );
    await flushAsync();
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(hook.result.current.state, { ready: true }));
    seedChild(lastSocket(), id);
    await flushAsync();
    const view = renderView(panelElements(id), { wrapper: profileWrapper });
    const region = view.getByRole("region", { name: "desktop background work" });
    fireEvent.click(within(region).getByTitle("Stop this sub-agent"));
    const stop = within(region).getByRole("button", { name: "Stop sub-agent" });
    clickAtCommit = () => stop.click();
    const updateReadiness = (ready: boolean) => {
      const current = hook.result.current.state;
      const snapshot = currentControlSnapshot(current, { ready }, 20);
      snapshot.unchanged.push("background_agents");
      snapshot.state.subagents = current.subagents;
      lastSocket().message(snapshot);
    };
    await act(async () => updateReadiness(false));
    expect(clickAtCommit).toBeUndefined();
    await flushAsync();
    expect(posts("/cancel")).toEqual([]);
    await waitFor(() => expect(region.textContent).toContain("The agent is not ready. Try again when it is ready."));

    await act(async () => updateReadiness(true));
    expect(nativeInputAvailable(hook.result.current.state)).toBe(true);
    fireEvent.click(within(region).getByTitle("Stop this sub-agent"));
    await act(async () => {
      fireEvent.click(within(region).getByRole("button", { name: "Stop sub-agent" }));
    });
    await flushAsync();
    expect(posts("/cancel")).toEqual([
      { method: "POST", url: `/api/sessions/${id}/acp/subagents/${childId}/cancel`, body: null, headers: {} },
    ]);
    await waitFor(() =>
      expect(region.textContent).not.toContain("The agent is not ready. Try again when it is ready."),
    );
    expect(sockets).toHaveLength(1);
    view.unmount();
    hook.unmount();
  });

  it("uses exactly the selected child and root routes from both Available panels without a second socket", async () => {
    const id = "sess-panel-available";
    const hook = await openSession(id);
    seedChild(lastSocket(), id);
    await flushAsync();
    const view = renderView(panelElements(id), { wrapper: profileWrapper });
    for (const region of view.getAllByRole("region", { name: /^(desktop|mobile) background work$/ })) {
      fireEvent.click(within(region).getByTitle("Stop this sub-agent"));
      fireEvent.click(within(region).getByRole("button", { name: "Stop sub-agent" }));
      await flushAsync();
      const previousRootPosts = posts("/acp/cancel").length;
      fireEvent.click(within(region).getByTitle("Interrupt the session and stop running sub-agents"));
      expect(posts("/acp/cancel")).toHaveLength(previousRootPosts);
      expect(within(region).getByRole("alertdialog").textContent).toContain("interrupts the main agent");
      fireEvent.click(within(region).getByRole("button", { name: "Interrupt session" }));
    }
    await flushAsync();
    expect(posts(`/acp/subagents/${childId}/cancel`)).toEqual([
      { method: "POST", url: `/api/sessions/${id}/acp/subagents/${childId}/cancel`, body: null, headers: {} },
      { method: "POST", url: `/api/sessions/${id}/acp/subagents/${childId}/cancel`, body: null, headers: {} },
    ]);
    expect(posts("/acp/cancel")).toEqual([
      { method: "POST", url: `/api/sessions/${id}/acp/cancel`, body: null, headers: {} },
      { method: "POST", url: `/api/sessions/${id}/acp/cancel`, body: null, headers: {} },
    ]);
    expect(sockets).toHaveLength(1);
    view.unmount();
    hook.unmount();
  });

  it("keeps a refused current child cancellation visible in each sibling panel", async () => {
    calls = installAcpFakes(({ method, url }) =>
      method === "POST" && url.endsWith(`/subagents/${childId}/cancel`)
        ? new Response("subagent cannot be cancelled", { status: 409 })
        : undefined,
    );
    const id = "sess-panel-error";
    const hook = await openSession(id);
    seedChild(lastSocket(), id);
    await flushAsync();
    const view = renderView(panelElements(id), { wrapper: profileWrapper });
    for (const region of view.getAllByRole("region", { name: /^(desktop|mobile) background work$/ })) {
      fireEvent.click(within(region).getByTitle("Stop this sub-agent"));
      fireEvent.click(within(region).getByRole("button", { name: "Stop sub-agent" }));
      expect(await within(region).findByText(/Could not stop subagent \(409\)/)).toBeTruthy();
    }
    expect(posts(`/subagents/${childId}/cancel`)).toHaveLength(2);
    view.unmount();
    hook.unmount();
  });

  it.each(["target replacement", "runtime unmount"] as const)(
    "invalidates saved child and whole-turn callbacks after %s without redirecting them",
    async (transition) => {
      const oldId = "sess-panel-old";
      const nextId = transition === "target replacement" ? "sess-panel-new" : oldId;
      const previous = renderHook(({ id }) => useAcpSession(id), {
        initialProps: { id: oldId },
        wrapper: profileWrapper,
      });
      await flushAsync();
      lastSocket().open();
      lastSocket().message(currentControlSnapshot(previous.result.current.state, { ready: true }));
      seedChild(lastSocket(), oldId);
      await flushAsync();
      const savedChild = previous.result.current.cancelSubagent;
      const savedRoot = previous.result.current.cancelPrompt;
      const view = renderView(panelElements(oldId), { wrapper: profileWrapper });
      let current = previous;
      if (transition === "target replacement") {
        previous.rerender({ id: nextId });
      } else {
        previous.unmount();
        current = renderHook(({ id }) => useAcpSession(id), {
          initialProps: { id: nextId },
          wrapper: profileWrapper,
        });
      }
      await flushAsync();
      lastSocket().open();
      lastSocket().message(currentControlSnapshot(current.result.current.state, { ready: true }));
      seedChild(lastSocket(), nextId, current.result.current.state.lastSeq);
      await flushAsync();
      expect(nativeInputAvailable(current.result.current.state)).toBe(true);
      await act(async () => {
        await savedChild(childId);
        await savedRoot();
      });
      expect(posts("/cancel")).toEqual([]);

      view.rerender(panelElements(nextId));
      const region = view.getByRole("region", { name: "mobile background work" });
      fireEvent.click(within(region).getByTitle("Stop this sub-agent"));
      fireEvent.click(within(region).getByRole("button", { name: "Stop sub-agent" }));
      await flushAsync();
      expect(posts("/cancel")).toEqual([
        { method: "POST", url: `/api/sessions/${nextId}/acp/subagents/${childId}/cancel`, body: null, headers: {} },
      ]);
      view.unmount();
      current.unmount();
    },
  );
});
