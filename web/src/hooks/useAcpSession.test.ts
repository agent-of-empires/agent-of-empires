// @vitest-environment jsdom

import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { emptyAcpState, type PromptAttachmentInput } from "../lib/acpTypes";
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
import { reportError } from "../lib/toastBus";
import type { SessionResponse } from "../lib/types";
import { cacheGet, cacheSet, isQueuedReplayBlocked, loadPersistedState } from "./acpSession/stateCache";
import { ACP_DIAL_TIMEOUT_MS, ACP_MAX_RETRIES, ACP_WS_STALE_MS, acpRetryDelayMs } from "./acpSession/useAcpConnection";
import {
  FakeWebSocket,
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
  subscribeQueueDrops,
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
  vi.useRealTimers();
  vi.unstubAllGlobals();
  clearAcpCache();
});

function render(...args: HookArgs) {
  return renderHook(() => useAcpSession(...args), { wrapper: profileWrapper });
}

async function openSession(...args: HookArgs) {
  const hook = render(...args);
  await flushAsync();
  lastSocket().open();
  await flushAsync();
  return hook;
}

const posts = (fragment: string) => calls.filter((c) => c.method === "POST" && c.url.includes(fragment));

describe("reconnect (#1130)", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    FakeWebSocket.closeFiresOnClose = true;
  });

  it.each([
    [1, 1000],
    [2, 2000],
    [5, 16000],
    [6, 30000],
    [0, 1000],
  ])("acpRetryDelayMs(%i) = %i", (attempt, ms) => {
    expect(acpRetryDelayMs(attempt)).toBe(ms);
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

  it("refuses a peer whose first frame is not parseable", async () => {
    FakeWebSocket.closeFiresOnClose = true;
    const { result } = render("sess-peer-malformed");
    await flushAsync();
    lastSocket().openRaw();
    act(() => {
      lastSocket().onmessage?.({ data: "not json" } as MessageEvent);
    });
    await flushAsync();
    expect(result.current.status).not.toBe("open");
    expect(result.current.hasEverOpened).toBe(false);
    expect(result.current.state.backgroundTasks ?? []).toEqual([]);
    expect(lastSocket().readyState).toBe(FakeWebSocket.CLOSED);
  });

  it.each([
    ["123", 123],
    ["a string", "x"],
    ["null", null],
    ["true", true],
  ])("refuses a peer whose first frame is the JSON primitive %s", async (_name, first) => {
    const { result } = render("sess-peer-primitive");
    await flushAsync();
    lastSocket().openRaw();
    expect(() => lastSocket().message(first)).not.toThrow();
    expect(lastSocket().readyState).toBe(FakeWebSocket.CLOSED);
    lastSocket().message({ kind: "protocol", version: RUNTIME_PROTOCOL_VERSION });
    await flushAsync();
    expect(result.current.status).not.toBe("open");
    expect(result.current.hasEverOpened).toBe(false);
  });

  it("applies frames only after a matching hello", async () => {
    const { result } = render("sess-peer-match");
    await flushAsync();
    lastSocket().openRaw();
    expect(result.current.status).not.toBe("open");
    lastSocket().message({ kind: "protocol", version: RUNTIME_PROTOCOL_VERSION });
    expect(result.current.status).toBe("open");
    lastSocket().message({
      kind: "transcript_snapshot",
      rows: [{ id: "r1", kind: "user_prompt", at: "t", text: "hi" }],
      base_seq: 0,
      has_more_history: false,
    });
    expect(result.current.state.activity).toMatchObject([{ id: "r1", text: "hi" }]);
  });

  it("dials anyway when the replay fetch hangs", async () => {
    calls = installAcpFakes((call) => (call.url.includes("/acp/replay") ? new Promise<Response>(() => {}) : undefined));
    FakeWebSocket.closeFiresOnClose = true;
    render("sess-hung-replay");
    await flushAsync();
    expect(sockets).toHaveLength(0);
    await act(() => vi.advanceTimersByTimeAsync(ACP_DIAL_TIMEOUT_MS));
    await flushAsync();
    expect(sockets).toHaveLength(1);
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

  const replayedPrompt = (sid: string, seq: number) => ({
    frame: { session_id: sid, seq, event: { UserPromptSent: { text: `p${seq}` } } },
    row: { id: `user-seq-${seq}`, kind: "user_prompt", at: "t", text: `p${seq}` },
  });

  it("flags history arriving over replay while the socket is down, until a socket opens", async () => {
    const { frame, row } = replayedPrompt("sess-replay-down", 7);
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/replay")
        ? json({ frames: [frame], rows: [row], lost: false, highest_seq: 7, next_cursor: 7 })
        : undefined,
    );
    FakeWebSocket.closeFiresOnClose = true;
    const { result } = render("sess-replay-down");
    await flushAsync();
    sockets[0]!.drop();
    expect(result.current).toMatchObject({ reconnecting: true, replayedWhileDown: true });

    await act(() => vi.advanceTimersByTimeAsync(acpRetryDelayMs(1)));
    await flushAsync();
    sockets[1]!.open();
    expect(result.current.replayedWhileDown).toBe(false);
  });

  // A page that landed stays on screen whatever happens to the later pages.
  it.each<[string, () => Response | Promise<Response>]>([
    ["completes", () => json({ frames: [], rows: [], lost: false, highest_seq: 30, next_cursor: 30 })],
    ["fails", () => new Response("boom", { status: 500 })],
    ["hangs until the dial timeout", () => new Promise<Response>(() => {})],
  ])("flags history replayed forward onto loaded history when the second page %s", async (label, secondPage) => {
    const sid = "sess-replay-loaded";
    const first = replayedPrompt(sid, 6);
    const forward = replayedPrompt(sid, 11);
    let secondPageRequests = 0;
    calls = installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const since = new URL(url, "http://x").searchParams.get("since");
      if (since === null) {
        return json({ frames: [first.frame], rows: [first.row], lost: false, highest_seq: 10, next_cursor: 6 });
      }
      if (Number(since) > 10) {
        secondPageRequests += 1;
        return secondPage();
      }
      return json({
        frames: [forward.frame],
        rows: [forward.row],
        lost: false,
        highest_seq: 30,
        next_cursor: 11,
        has_more: true,
      });
    });
    FakeWebSocket.closeFiresOnClose = true;
    const { result } = render(sid);
    await flushAsync();
    sockets[0]!.open();
    expect(result.current).toMatchObject({ replayedWhileDown: false, state: { oldestSeq: 6 } });

    sockets[0]!.drop();
    await act(() => vi.advanceTimersByTimeAsync(acpRetryDelayMs(1)));
    // The first page commits only once the replay has gone on to ask for the second.
    await act(() => vi.waitFor(() => expect(secondPageRequests).toBeGreaterThan(0)));
    await flushAsync();
    expect(result.current.state.activity.map((r) => r.id)).toContain(forward.row.id);
    if (label.startsWith("hangs")) {
      expect(sockets).toHaveLength(1);
      expect(result.current.replayedWhileDown).toBe(false);
      await act(() => vi.advanceTimersByTimeAsync(ACP_DIAL_TIMEOUT_MS));
      await flushAsync();
    }
    expect(sockets).toHaveLength(2);
    expect(result.current).toMatchObject({ reconnecting: true, replayedWhileDown: true });
  });

  it("does not flag a reconnect whose replay only repeats the overlap window", async () => {
    const sid = "sess-replay-overlap";
    const known = replayedPrompt(sid, 6);
    calls = installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const since = new URL(url, "http://x").searchParams.get("since");
      // The forward request re-reads an overlap window, so the page repeats a frame already held.
      const next = since === null ? { next_cursor: 6 } : { next_cursor: 10 };
      return json({ frames: [known.frame], rows: [known.row], lost: false, highest_seq: 6, ...next });
    });
    FakeWebSocket.closeFiresOnClose = true;
    const { result } = render(sid);
    await flushAsync();
    sockets[0]!.open();
    sockets[0]!.drop();
    await act(() => vi.advanceTimersByTimeAsync(acpRetryDelayMs(1)));
    await flushAsync();
    expect(sockets).toHaveLength(2);
    for (const socket of sockets) {
      const params = new URL(socket.url).searchParams;
      expect(params.has("projection")).toBe(false);
      expect(params.has("frames")).toBe(false);
    }
    expect(calls.some((c) => new URL(c.url, "http://x").searchParams.has("since"))).toBe(true);
    expect(result.current).toMatchObject({ reconnecting: true, replayedWhileDown: false });
  });

  it("does not flag a replay that brought nothing new", async () => {
    const { result } = render("sess-replay-empty");
    await flushAsync();
    sockets[0]!.drop();
    expect(result.current).toMatchObject({ reconnecting: true, replayedWhileDown: false });
  });

  it("dials without an elevation preflight", async () => {
    render("sess-no-preflight");
    await flushAsync();
    expect(sockets).toHaveLength(1);
    expect(calls.some((c) => c.url.includes("/api/login/status"))).toBe(false);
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

  it("never redials a socket that is still connecting within the dial deadline", async () => {
    render("sess-connecting");
    await flushAsync();
    await act(() => vi.advanceTimersByTimeAsync(ACP_DIAL_TIMEOUT_MS - 1000));
    await flushAsync();
    expect(sockets).toHaveLength(1);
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

describe("background agents in reduced_state", () => {
  it("keeps full background-agent details through reconnect without replayed agent events", async () => {
    const sid = "sess-web-agents";
    let highestSeq = 0;
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/replay")
        ? json({ frames: [], rows: [], lost: false, highest_seq: highestSeq, next_cursor: highestSeq, has_more: false })
        : undefined,
    );
    const { result } = await openSession(sid);
    expect(new URL(lastSocket().url).searchParams.has("projection")).toBe(false);
    lastSocket().message({
      session_id: sid,
      seq: 10,
      event: {
        BackgroundAgentLaunched: {
          agent_id: "agent-1",
          tool_call_id: "tool-1",
          description: "inspect code",
          prompt: "complete original instructions",
          model: "test-model",
          started_at: "2026-01-01T00:00:00Z",
        },
      },
    });
    const tools = [{ name: "Read", title: "complete/file/path", ok: true }];
    lastSocket().message({
      session_id: sid,
      seq: 11,
      event: {
        BackgroundAgentProgress: {
          agent_id: "agent-1",
          status: "running",
          tool_count: 1,
          tools,
          last_tool: "Read",
          last_text: "latest preview",
        },
      },
    });
    await flushAsync();
    expect(result.current.state.backgroundAgents[0]).toMatchObject({
      prompt: "complete original instructions",
      tools,
      lastText: "latest preview",
      endedAt: null,
    });
    lastSocket().message({
      session_id: sid,
      seq: 12,
      event: {
        BackgroundAgentCompleted: {
          agent_id: "agent-1",
          status: "completed",
          tools,
          result: "complete final report",
          ended_at: "2026-01-01T00:00:01Z",
        },
      },
    });
    highestSeq = 12;
    const webSnapshot = {
      kind: "reduced_state",
      seq: highestSeq,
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
        turn_active: false,
        cancelling: false,
        compacting: false,
        background_agents: [
          {
            agent_id: "agent-1",
            tool_call_id: "tool-1",
            description: "inspect code",
            prompt: "complete original instructions",
            model: "test-model",
            status: "completed",
            started_at: "2026-01-01T00:00:00Z",
            ended_at: "2026-01-01T00:00:01Z",
            tool_count: 1,
            tools,
            result: "complete final report",
          },
        ],
      },
    };
    lastSocket().message(webSnapshot);
    await flushAsync();
    expect(result.current.state.backgroundAgents[0]).toMatchObject({
      prompt: "complete original instructions",
      tools,
      status: "completed",
      result: "complete final report",
      endedAt: "2026-01-01T00:00:01Z",
    });
    expect(result.current.state.lastSeq).toBe(highestSeq);
    const agentsBeforeReconnect = result.current.state.backgroundAgents;
    const firstSocket = lastSocket();
    const replayCount = calls.filter((call) => call.url.includes("/acp/replay")).length;

    act(() => result.current.manualReconnect());
    await flushAsync();
    expect(sockets).toHaveLength(2);
    expect(firstSocket.readyState).toBe(FakeWebSocket.CLOSED);
    const params = new URL(lastSocket().url).searchParams;
    expect(params.get("since")).toBe(String(highestSeq));
    expect(params.has("projection")).toBe(false);
    expect(params.has("frames")).toBe(false);
    expect(calls.filter((call) => call.url.includes("/acp/replay")).length).toBeGreaterThan(replayCount);

    lastSocket().open();
    lastSocket().message(webSnapshot);
    await flushAsync();
    expect(result.current.status).toBe("open");
    expect(result.current.state.lastSeq).toBe(highestSeq);
    expect(result.current.state.backgroundAgents).toEqual(agentsBeforeReconnect);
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
  const tailFake = (tailIds: string[], failTail: boolean | "reject" = false) => {
    const tailCalls: string[] = [];
    installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const params = new URL(url, "http://x").searchParams;
      const rows = params.get("view") === "rows";
      if (params.has("before")) {
        tailCalls.push(url);
        if (failTail === "reject") throw new TypeError("network down");
        if (failTail) return new Response("boom", { status: 500 });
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

  it("keeps only the snapshot, with base_seq as the older-page hint, when the tail fails", async () => {
    cached("sess-bounded-fail", 100, [row("old-1"), row("old-2")]);
    tailFake([], true);
    const { result } = await openSession("sess-bounded-fail");

    lastSocket().message(snapshot(["snap-1", "snap-2"], 2000, 1900, true));
    await vi.waitFor(async () => {
      await flushAsync();
      expect(ids(result)).toEqual(["snap-1", "snap-2"]);
    });
    expect(result.current.state.oldestSeq).toBe(1901);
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

  it("drops a snapshot that lies wholly below the reloaded tail", async () => {
    cached("sess-below-tail", 100, [row("old-1")]);
    installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const params = new URL(url, "http://x").searchParams;
      const tail = params.has("before");
      return json({
        frames: [],
        rows: tail && params.get("view") === "rows" ? [row("tail-1"), row("tail-2")] : [],
        lost: false,
        highest_seq: tail ? 5000 : 100,
        next_cursor: tail ? 4001 : 100,
        has_more: tail,
      });
    });
    const { result } = await openSession("sess-below-tail");

    lastSocket().message(snapshot(["snap-1", "snap-2"], 2500, 2000, true));
    await vi.waitFor(async () => {
      await flushAsync();
      expect(ids(result)).toEqual(["tail-1", "tail-2"]);
    });
    expect(result.current.state.oldestSeq).toBe(4001);
  });

  it("drops a snapshot whose head sits right below the reloaded tail", async () => {
    cached("sess-adjacent-tail", 100, [row("old-1")]);
    installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const params = new URL(url, "http://x").searchParams;
      const tail = params.has("before");
      return json({
        frames: [],
        rows: tail && params.get("view") === "rows" ? [row("tail-1"), row("tail-2")] : [],
        lost: false,
        highest_seq: tail ? 2600 : 100,
        next_cursor: tail ? 2501 : 100,
        has_more: tail,
      });
    });
    const { result } = await openSession("sess-adjacent-tail");

    lastSocket().message(snapshot(["snap-1", "snap-2"], 2500, 2000, true));
    await vi.waitFor(async () => {
      await flushAsync();
      expect(ids(result)).toEqual(["tail-1", "tail-2"]);
    });
    expect(result.current.state.oldestSeq).toBe(2501);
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

describe("mid-turn cache recovery (#4530)", () => {
  it("keeps the cached window through delayed catch-up and reconnect without new events", async () => {
    const sid = "sess-stable-warm";
    const rows = Array.from({ length: 6 }, (_, index) => [
      { id: `user-${index}`, kind: "user_prompt" as const, text: `prompt ${index}`, at: "t" },
      { id: `reply-${index}`, kind: "message" as const, text: `reply ${index}`, at: "t" },
    ]).flat();
    localStorage.setItem(
      `${STORAGE_KEY_PREFIX}${sid}`,
      JSON.stringify({
        savedAt: Date.now(),
        state: { ...emptyAcpState(), lastSeq: 1200, oldestSeq: 1, activity: rows },
      }),
    );
    let release!: () => void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    let reads = 0;
    calls = installAcpFakes(async ({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      reads += 1;
      await held;
      const params = new URL(url, "http://x").searchParams;
      let incoming: typeof rows = [];
      if (params.get("view") === "rows") incoming = [{ ...rows[rows.length - 1]!, text: "canonical reply" }];
      return json({ frames: [], rows: incoming, lost: false, highest_seq: 1200, next_cursor: 1200, has_more: false });
    });
    const renders: string[][] = [];
    const { result, unmount } = renderHook(
      () => {
        const session = useAcpSession(sid);
        renders.push(session.state.activity.map((row) => row.id));
        return session;
      },
      { wrapper: profileWrapper },
    );
    await waitFor(() => expect(reads).toBe(2), { timeout: 2000 });
    expect(result.current.state.activity).toEqual(rows);
    await act(async () => release());
    await waitFor(() => expect(result.current.state.activity.at(-1)?.text).toBe("canonical reply"), { timeout: 2000 });
    await waitFor(() => expect(sockets).toHaveLength(1), { timeout: 2000 });
    lastSocket().open();
    expect(result.current.state.activity.map((row) => row.id)).toEqual(rows.map((row) => row.id));
    const firstSocket = lastSocket();
    act(() => result.current.manualReconnect());
    await waitFor(() => expect(reads).toBe(4), { timeout: 2000 });
    await waitFor(() => expect(sockets).toHaveLength(2), { timeout: 2000 });
    lastSocket().open();
    lastSocket().message({ kind: "transcript_snapshot", rows: [], base_seq: 0, has_more_history: false });
    expect(firstSocket.readyState).toBe(FakeWebSocket.CLOSED);
    expect(result.current.state.activity.map((row) => row.id)).toEqual(rows.map((row) => row.id));
    expect(result.current.state.oldestSeq).toBe(1);
    expect(new URL(lastSocket().url).searchParams.get("since")).toBe("1200");
    for (const ids of renders) expect(ids).toEqual(rows.map((row) => row.id));
    unmount();
  });

  it("dials from the cursor the recovery caught up to, not the cached one", async () => {
    const activity = [{ id: "t", kind: "tool_start", text: "t", at: "t" }];
    const state = { ...emptyAcpState(), lastSeq: 900, oldestSeq: 40, activity };
    localStorage.setItem(`${STORAGE_KEY_PREFIX}sess-mid`, JSON.stringify({ savedAt: Date.now(), state }));
    const rows = [
      { id: "u", kind: "user_prompt", at: "t", text: "u" },
      { id: "t2", kind: "tool_start", at: "t", text: "t2" },
    ];
    installAcpFakes(({ url }) => {
      if (!url.includes("/acp/replay")) return undefined;
      const params = new URL(url, "http://x").searchParams;
      const page = params.has("before")
        ? { next_cursor: 2100, has_more: false, rows: params.get("view") === "rows" ? rows : null }
        : { rows: params.get("view") === "rows" ? [] : null };
      return json({ frames: [], lost: false, highest_seq: 3000, ...page });
    });
    render("sess-mid");
    await flushAsync();
    expect(sockets).toHaveLength(1);
    expect(sockets[0]!.url).toContain("/acp/ws?since=3000");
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
    expect(lastSocket().url).toContain("/acp/ws?since=50&");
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

    type TailFailure = "none" | "not-ok" | "rejected";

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
          if (failure === "rejected") throw new Error("network down");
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

    it("drops snapshot rows older than the tail, which loadOlder fetches", async () => {
      const { result, loseCursor } = await setup();
      await loseCursor(false);
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2"]));

      lastSocket().message({ kind: "transcript_snapshot", rows: [row("t0"), row("t1"), row("t2")] });
      await flushAsync();
      expect(ids(result)).toEqual(["t2"]);
    });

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

    it("drops a later lagged-repair snapshot's older rows and appends its newer ones", async () => {
      const { result, loseCursor } = await setup();
      await loseCursor(false);
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2"]));

      lastSocket().message({ kind: "transcript_delta", seq: 51, delta: { Append: row("live") } });
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2", "live"]));

      lastSocket().message({
        kind: "transcript_snapshot",
        rows: [row("t0"), row("t1"), row("t2"), row("live"), row("t3")],
      });
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2", "live", "t3"]));
    });

    it.each<[string, TailFailure]>([
      ["a non-ok response", "not-ok"],
      ["a rejected request", "rejected"],
    ])("falls back to the snapshot when the tail fails with %s, snapshot after", async (_name, failure) => {
      const { result, loseCursor } = await setup(failure);
      await loseCursor(false);
      await flushAsync();

      lastSocket().message({ kind: "transcript_snapshot", rows: [row("t1"), row("t2")] });
      await vi.waitFor(() => expect(ids(result)).toEqual(["t1", "t2"]));
    });

    it.each<[string, TailFailure]>([
      ["a non-ok response", "not-ok"],
      ["a rejected request", "rejected"],
    ])("falls back to the snapshot when the tail fails with %s, snapshot before", async (_name, failure) => {
      const { result, loseCursor, releaseTail } = await setup(failure);
      await loseCursor(true);

      lastSocket().message({ kind: "transcript_snapshot", rows: [row("t1"), row("t2")] });
      await flushAsync();
      expect(ids(result)).toEqual([]);

      releaseTail();
      await vi.waitFor(() => expect(ids(result)).toEqual(["t1", "t2"]));
    });

    it("applies a live delta after the tail, not before it", async () => {
      const { result, loseCursor, releaseTail } = await setup();
      await loseCursor(true);

      lastSocket().message({ kind: "transcript_delta", delta: { Append: row("live") } });
      await flushAsync();
      expect(ids(result)).toEqual([]);

      releaseTail();
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2", "live"]));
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

    it("drops a live delta the tail rows cover once recovery has settled", async () => {
      const { result, loseCursor } = await setup("none", { rows: ["t2", "covered"] });
      await loseCursor(false);
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2", "covered"]));

      lastSocket().message({ kind: "transcript_delta", seq: 50, delta: { Append: row("replayed") } });
      lastSocket().message({ kind: "transcript_delta", seq: 51, delta: { Append: row("newer") } });
      await vi.waitFor(() => expect(ids(result)).toEqual(["t2", "covered", "newer"]));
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

    it("applies a live delta after the snapshot fallback when the tail fails", async () => {
      const { result, loseCursor, releaseTail } = await setup("not-ok");
      await loseCursor(true);

      lastSocket().message({ kind: "transcript_snapshot", rows: [row("t1"), row("t2")] });
      lastSocket().message({ kind: "transcript_delta", delta: { Append: row("live") } });
      await flushAsync();
      expect(ids(result)).toEqual([]);

      releaseTail();
      await vi.waitFor(() => expect(ids(result)).toEqual(["t1", "t2", "live"]));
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

    it("keeps the merged tail and snapshot when a lagged frame aborts the pending handshake", async () => {
      const { result, loseCursor, hung } = await setup("handshake");
      loseCursor();
      lastSocket().message({ kind: "transcript_snapshot", rows: [row("t1"), row("t2")] });
      await vi.waitFor(() => expect(hung()).toBe(1));
      expect(ids(result)).toEqual(["t2"]);

      lastSocket().message({ kind: "lagged", skipped: 1 });
      await flushAsync(20);
      expect(ids(result)).toEqual(["t2"]);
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

  it("resets older-paging state when the session changes", async () => {
    installAcpFakes(replay);
    const { result, rerender } = renderHook(({ id }: { id: string }) => useAcpSession(id), {
      initialProps: { id: "sess-rf" },
    });
    await flushAsync();
    expect(result.current.hasMoreOlder).toBe(true);
    rerender({ id: "sess-rf-2" });
    expect(result.current.loadingOlder).toBe(false);
    await flushAsync(20);
    expect(result.current.hasMoreOlder).toBe(true);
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
    cacheSet(id, { ...emptyAcpState(), queuedPrompts: [{ id: "u1", text: "u1", queuedAt, pending: true }] });
    const hook = render(id, "running");
    await flushAsync();
    lastSocket().open();
    await waitFor(() => expect(hook.result.current.state.queuedPrompts).toMatchObject([{ id: "u1", pending: false }]));
    expect(JSON.parse(localStorage.getItem(storedKey(id))!).state.queuedPrompts).toMatchObject([
      { id: "u1", pending: false },
    ]);
    hook.unmount();
  });

  it("writes the previous session's pending state on a session switch", async () => {
    installAcpFakes();
    seed("sess-a");
    const { rerender } = renderHook(({ id }: { id: string }) => useAcpSession(id), {
      initialProps: { id: "sess-a" },
      wrapper: profileWrapper,
    });
    await flushAsync();
    expect(localStorage.getItem(storedKey("sess-a"))).toBeNull();
    rerender({ id: "sess-b" });
    expect(JSON.parse(localStorage.getItem(storedKey("sess-a"))!).state.lastSeq).toBe(7);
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
  it("identifies the dashboard as the prompt's origin", async () => {
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/prompt") ? json({ disposition: "sent" }, 202) : undefined,
    );
    const { result, unmount } = await openSession("s-1");
    await act(() => result.current.sendPrompt("hello"));
    expect(posts("/acp/prompt")[0]!.headers["X-Aoe-Prompt-Origin"]).toBe("dashboard");
    unmount();
  });

  // A caller that has to follow this one send (voice mode) waits for the row the prompt lands
  // under, so the id has to come back with the submission, and a refusal has to come back as
  // one with its reason rather than as an id.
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
    ["queued", "accepted", () => json({ disposition: "queued", queued_id: "srv-q" }, 202)],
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

  it("drops an unsent prompt's row, or keeps it labelled Not sent", async () => {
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
    act(() => result.current.forgetUnsentPrompt(dropped));
    expect(result.current.state.optimisticRows.map((r) => r.id)).not.toContain(dropped);
    const labelled = await unsentRow("two");
    act(() => result.current.markPromptNotSent(labelled, "two"));
    expect(result.current.state.optimisticRows.find((r) => r.id === labelled)).toMatchObject({
      text: "two",
      notSent: true,
    });
    unmount();
  });

  it("keeps a send refused before it had a row as a Not sent row, with its attachments, sending nothing", async () => {
    calls = installAcpFakes(() => undefined);
    const { result, unmount } = await openSession("s-1");
    const shot = { kind: "image" as const, mimeType: "image/png", name: "shot.png", dataB64: "AQID" };
    act(() => result.current.keepNotSent("wake me up", [shot]));
    const kept = result.current.state.optimisticRows.find((r) => r.text === "wake me up");
    expect(kept).toMatchObject({ kind: "user_prompt", notSent: true, attachments: [{ name: "shot.png" }] });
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
      const shot = { kind: "image" as const, mimeType: "image/png", name: "shot.png", dataB64: "AQID" };
      let sending: Promise<PromptSendOutcome> = Promise.resolve({ kind: "refused", message: null });
      act(() => {
        sending = hook.result.current.sendPrompt("ship it", [shot]);
      });
      await flushAsync();
      const { markPromptNotSent } = hook.result.current;
      hook.unmount();
      for (let i = 0; i < 32; i++) cacheSet(`s-evicted-other-${i}`, emptyAcpState());
      answer();
      let outcome: PromptSendOutcome = { kind: "refused", message: null };
      await act(async () => {
        outcome = await sending;
      });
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
  describe.each([
    ["a 500", 500, { unconfirmed: true, sendFailure: "Error 500: boom" }],
    ["a 400", 400, { notSent: true, sendFailure: "Refused (400): boom" }],
  ] as const)("after a send refused with %s", (_label, status, label) => {
    it.each(["next send", "leave and reopen"] as const)(
      "its labelled row says why after the %s, and the strip stays clear",
      async (after) => {
        const id = `s-failed-send-${status}-${after.replaceAll(" ", "-")}`;
        calls = installAcpFakes(({ url, body }) => {
          if (!url.includes("/acp/prompt")) return undefined;
          if (JSON.parse(body!).text === "hello") return new Response("boom", { status });
          return json({ disposition: "sent" }, 202);
        });
        let hook = await openSession(id);
        let outcome: PromptSendOutcome | undefined;
        await act(async () => {
          outcome = await hook.result.current.sendPrompt("hello");
        });
        const rowId = outcome && "rowId" in outcome ? outcome.rowId! : "";
        // As AcpRuntime does when the composer holds newer text.
        if (outcome?.kind === "unsent")
          act(() =>
            hook.result.current.markPromptNotSent(
              rowId,
              "hello",
              undefined,
              outcome!.kind === "unsent" ? outcome!.reason : "",
            ),
          );
        expect(hook.result.current.state.interactionError).toBeNull();
        if (after === "next send") await act(async () => void (await hook.result.current.sendPrompt("next")));
        if (after === "leave and reopen") {
          hook.unmount();
          hook = await openSession(id);
        }
        expect(hook.result.current.state.interactionError).toBeNull();
        expect(hook.result.current.state.optimisticRows.find((r) => r.id === rowId)).toMatchObject({
          text: "hello",
          ...label,
        });
        hook.unmount();
      },
    );
  });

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

  it("keeps a queued reset visible when a fresh submission replays an uncertain handoff", async () => {
    const reply = Promise.withResolvers<Response>();
    const rows: ServerQueuedPrompt[] = [];
    calls = installAcpFakes(({ url, method, body }) => {
      if (method === "GET" && url.endsWith("/queue")) return json(rows);
      if (method === "DELETE" && url.includes("/queue/")) {
        return new Response("the queue change could not be saved; try again", { status: 500 });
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
    let sending = Promise.resolve();
    act(() => {
      sending = result.current.sendPrompt("/clear");
    });
    await waitFor(() => {
      expect(posts("/acp/prompt")).toHaveLength(2);
      expect(result.current.state.turnActive).toBe(false);
      expect(result.current.state.queuedPrompts).toMatchObject([{ id: rows[0]!.id, text: "/clear" }]);
    });
    await flushAsync();
    const lists = () => calls.filter((call) => call.method === "GET" && call.url.endsWith("/queue")).length;
    const listed = lists();
    rows[0]!.held = true;
    await act(async () => {
      reply.resolve(json({ disposition: "replayed", outcome: "delivery_unknown" }, 202));
      await sending;
    });
    await waitFor(() => {
      expect(lists()).toBeGreaterThan(listed);
      expect(result.current.state.queuedPrompts).toMatchObject([{ id: rows[0]!.id, text: "/clear", held: true }]);
      expect(result.current.state.interactionError?.message).toMatch(/could not confirm delivery/i);
    });
    act(() => result.current.removeQueuedPrompt(rows[0]!.id));
    expect(result.current.state.queuedPrompts).toMatchObject([{ id: rows[0]!.id, held: true }]);
    await waitFor(() => expect(result.current.state.interactionError?.message).toMatch(/could not remove/i));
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
    await act(() => result.current.sendPrompt("same content"));
    await flushAsync();
    const [first, retry] = posts("/acp/prompt");
    const id = JSON.parse(first!.body!).prompt_id;
    expect(id).toBeTruthy();
    expect(retry?.body).toEqual(first!.body);
    expect(posts("/queue").map((call) => JSON.parse(call.body!))).toMatchObject([{ id, text: "same content" }]);
    expect(result.current.state.queuedPrompts).toEqual([]);
    if (outcome === "delivery_unknown") {
      expect(result.current.state.interactionError?.message).toMatch(/could not confirm delivery/i);
    } else {
      expect(result.current.state.interactionError).toBeNull();
    }

    await act(() => result.current.sendPrompt("same content"));
    await flushAsync();
    const nextId = JSON.parse(posts("/acp/prompt")[2]!.body!).prompt_id;
    expect(nextId).toBeTruthy();
    expect(nextId).not.toBe(id);
    expect(JSON.parse(posts("/queue")[1]!.body!)).toMatchObject({ id: nextId, text: "same content" });
  });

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
      const { result } = render("sess-wake", "absent", null, "2099-01-01T00:00:00Z");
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

    it("does not call wake endpoints for a live session", async () => {
      calls = installAcpFakes(queuedPrompt);
      const { result } = render("sess-live", "absent", null, null);
      await flushAsync();
      await act(() => result.current.sendPrompt("just a prompt"));
      await flushAsync();
      expect(calls.filter((c) => c.method === "PATCH")).toHaveLength(0);
      expect(result.current.state.queuedPrompts).toHaveLength(1);
    });

    it("sends nothing when the snooze wake fails", async () => {
      calls = installAcpFakes(failingWake("/snooze"));
      const { result } = render("sess-wake-fail", "absent", null, "2099-01-01T00:00:00Z");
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

  // The daemon kept the prompt for the sandbox login: a queue row, not a rejected send, and the
  // banner says what to run.
  it("treats a 409 login-required prompt with a queued_id as queued and shows the login guidance", async () => {
    const message = `sandbox login required for claude: run \`aoe sandbox login --tool claude\``;
    calls = installAcpFakes(({ url }) =>
      url.includes("/acp/prompt")
        ? json(
            {
              error: "sandbox_login_required",
              message,
              queued_id: "0b6f1c1e-3c55-4b8e-9a51-2f3d4c5b6a79",
            },
            409,
          )
        : undefined,
    );
    const { result } = render("sess-login", "absent", null, null);
    await flushAsync();
    await act(() => result.current.sendPrompt("after the login"));
    await flushAsync();
    expect(result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["after the login"]);
    expect(result.current.state.lastError).toBeNull();
    expect(result.current.state.startupError).toBe(message);
    // The banner offers Log in from this state.
    expect(result.current.state.startupCause).toEqual({ kind: "sandbox_login_required" });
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
    const { result } = render("sess-login-command", "absent", null, null);
    await flushAsync();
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
    const { result } = render("sess-hook-failed", "absent", null, null);
    await flushAsync();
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
    const { result } = render("sess-capacity", "running", null, null);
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
    const { result } = render("sess-stop-fenced", "absent", null, null);
    await flushAsync();
    let outcome: PromptSendOutcome | undefined;
    await act(async () => {
      outcome = await result.current.sendPrompt("too late");
    });
    await flushAsync();
    expect(posts("/queue")).toHaveLength(0);
    expect(outcome).toMatchObject({ kind: "unsent", reason: expect.stringMatching(/^Refused \(409\): stop_fenced/) });
  });

  // Both park kinds are sendable at `dispatch::decide`, and a still-limited spawn answers 503
  // `worker_not_ready`, which re-queues the prompt. The armed park is the one a weekly limit
  // produces (#3688 covers only the redelivery cap).
  describe.each([
    ["rate_limit_exhausted_retries", "rateLimitRetriesExhausted", "cap"],
    ["rate_limited", "rateLimitParked", "armed"],
  ] as const)("rate-limit park: %s", (reason, flag, tag) => {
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

    // The re-queue keys on the daemon's `worker_not_ready`, not on this flag: a park the client
    // has not learned about yet must not cost the prompt, so BOTH rows re-enqueue. The flag is
    // still asserted because `canSendQueuedNow` reads it.
    it.each([[true], [false]])("parked=%s re-enqueues a 503'd prompt", async (isParked) => {
      calls = installAcpFakes(parked(isParked));
      const { result } = render(`sess-${tag}`, "running", null, null);
      await flushAsync();
      expect(result.current.state[flag]).toBe(isParked);
      await act(() => result.current.sendPrompt("try again after the park"));
      await flushAsync();
      expect(posts("/queue")).toHaveLength(1);
      expect(result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["try again after the park"]);
    });

    it("offers Send now on a row stranded behind the park", async () => {
      installAcpFakes(parked(true));
      const { result } = await openSession(`sess-${tag}-send`, "absent", null, null);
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
  let dropQueuePostReply: boolean;
  // Holds a removal before it is applied.
  let queueRemovalHeld: Promise<void> | null;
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
    queueRemovalHeld = null;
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
        if (method === "POST" && queuePostUncommitted) {
          const parsed = JSON.parse(body!) as { id: string; text: string };
          const held = queuePostUncommitted;
          queuePostStarted?.();
          return held.then(() => {
            const saved = queue.get(parsed.id) ?? row(parsed.id, parsed.text);
            queue.set(parsed.id, saved);
            if (dropQueuePostReply) {
              dropQueuePostReply = false;
              throw new TypeError("enqueue reply lost");
            }
            return json(saved);
          });
        }
        if (method === "POST") {
          const parsed = JSON.parse(body!) as { id: string; text: string };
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
              if (!queue.delete(decodeURIComponent(item))) {
                return new Response("queued prompt not found", { status: 404 });
              }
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

  it.each([false, true])(
    "clears a selected row while an unrelated admission stalls (fallback: %s)",
    async (fallback) => {
      const id = `sess-clear-unrelated-${fallback}`;
      serverQueue.set("old", row("old", "already queued"));
      serverBusy = true;
      workerDown = fallback;
      const hook = await openSession(id);
      const earlier = Promise.withResolvers<void>();
      if (fallback) queuePostUncommitted = earlier.promise;
      else promptPostHeld = earlier.promise;
      try {
        act(() => void hook.result.current.sendPrompt("stalled"));
        await flushAsync();
        expect(posts(fallback ? "/queue" : "/acp/prompt")).toHaveLength(1);
        expect(textsOnServer()).toEqual(["already queued"]);
        queuePostUncommitted = null;
        promptPostHeld = null;

        act(() => hook.result.current.clearQueue(["old"]));
        await waitFor(() => expect(hook.result.current.queueClearState).toBeNull());
        expect(clearRequests(id).map((c) => JSON.parse(c.body!))).toEqual([{ remove_ids: ["old"] }]);
        expect(textsOnServer()).toEqual([]);
      } finally {
        await act(async () => earlier.resolve());
      }
      expect(textsOnServer()).toEqual(["stalled"]);
      expect(hook.result.current.state.queuedPrompts.map((prompt) => prompt.text)).toEqual(["stalled"]);
    },
  );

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
    await reopened.result.current.sendPrompt("/compact");
    expect(reportError).toHaveBeenCalledWith("Clear is unconfirmed. Your message was not sent.");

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

  it("offers manual recovery after a timed-out Clear settles without a clear result", async () => {
    vi.useFakeTimers();
    const id = "sess-clear-late-failure";
    serverQueue.set("old", row("old", "already queued"));
    const hook = await openSession(id);
    const release = Promise.withResolvers<void>();
    queueRemovalHeld = release.promise;
    clearReply = 503;
    try {
      act(() => hook.result.current.clearQueue(["old"]));
      await flushAsync();
      expect(clearRequests(id)).toHaveLength(1);
      await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
      act(() => hook.result.current.resumeAfterClear());
      expect(hook.result.current.queueClearState).toBe("unconfirmed");
    } finally {
      await act(async () => release.resolve());
    }
    expect(hook.result.current.queueClearState).toBe("resumable");
    act(() => hook.result.current.resumeAfterClear());
    expect(hook.result.current.queueClearState).toBeNull();
  });

  it("pauses cached retries before Clear and retires them after confirmation", async () => {
    const id = "sess-clear-cached-retry";
    const hook = await openSession(id);
    workerDown = true;
    const reply = Promise.withResolvers<void>();
    const clear = Promise.withResolvers<void>();
    queuePostHeld = reply.promise;
    queueRemovalHeld = clear.promise;
    const sent = hook.result.current.sendPrompt("old fallback");
    try {
      await waitFor(() => expect(posts("/queue")).toHaveLength(1));
      await act(async () => {
        reply.reject(new TypeError("reply lost"));
        await sent;
      });
      expect(textsOnServer()).toEqual(["old fallback"]);
      expect(loadPersistedState(id)?.queuedPrompts).toMatchObject([{ text: "old fallback", pending: true }]);

      const selected = hook.result.current.state.queuedPrompts[0]!.id;
      act(() => hook.result.current.clearQueue([selected]));
      await waitFor(() => expect(clearRequests(id)).toHaveLength(1));
      expect(isQueuedReplayBlocked(id, selected)).toBe(true);
    } finally {
      reply.resolve();
      await act(async () => clear.resolve());
    }
    await waitFor(() => expect(loadPersistedState(id)?.queuedPrompts).toEqual([]));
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

  it("counts a third prompt's wait from when the second prompt starts sending", async () => {
    vi.useFakeTimers();
    serverBusy = true;
    const hook = await openSession("sess-limit-chain");
    const held = Promise.withResolvers<void>();
    const { send, settled } = sendingFrom(hook);
    promptPostHeld = held.promise;
    try {
      send("first");
      send("second");
      await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
      expect(promptTexts()).toEqual(["first", "second"]);
      send("third");
      await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS - 1));
      expect(promptTexts()).toEqual(["first", "second"]);
      await act(() => vi.advanceTimersByTimeAsync(1));
      expect(promptTexts()).toEqual(["first", "second", "third"]);
    } finally {
      await act(async () => {
        held.resolve();
        await settled();
      });
    }
  });

  it.each([
    {
      change: "edits",
      run: async (acp: ReturnType<typeof useAcpSession>, rowId: string) =>
        expect(await acp.editQueuedPrompt(rowId, "second edited")).toBe(true),
      shown: ["second edited"],
      posted: ["first", "second edited", "third"],
    },
    {
      change: "removes",
      run: (acp: ReturnType<typeof useAcpSession>, rowId: string) => acp.removeQueuedPrompt(rowId),
      shown: [],
      posted: ["first", "third"],
    },
  ])(
    "$change a waiting prompt without asking the Daemon, and a third prompt still waits",
    async ({ change, run, shown, posted }) => {
      serverBusy = true;
      const hook = await openSession(`sess-waiting-${change}`);
      const { send, answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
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

  it("sends the next prompt at once after an unconfirmed Clear refused one", async () => {
    serverBusy = true;
    clearReply = 503;
    serverQueue.set("old", row("old", "old"));
    const hook = await openSession("sess-refused-chain");
    const { send, settled } = sendingFrom(hook);
    act(() => hook.result.current.clearQueue(["old"]));
    send("refused");
    await waitFor(() => expect(hook.result.current.queueClearState).toBe("resumable"));
    await act(async () => void (await settled()));
    act(() => hook.result.current.resumeAfterClear());
    send("next");
    expect(promptTexts()).toEqual(["next"]);
    await act(async () => void (await settled()));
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

  it("keeps a waiting text-only prompt across a page reload and sends it when the session opens", async () => {
    serverBusy = true;
    const id = "sess-waiting-reload";
    const hook = await openSession(id);
    const { finish } = await holdFirstWhileSecondWaits(hook);
    let closeReloaded = () => {};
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
      await waitFor(() => expect(textsOnServer()).toEqual(["second"]));
      expect(timesPosted("second")).toBe(1);
    } finally {
      closeReloaded();
      await finish();
    }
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

  it.each([
    { outcome: "queued", queued: ["first", "second"], error: null },
    { outcome: "delivered", queued: ["first"], error: null },
    { outcome: "delivery_unknown", queued: ["first"], error: expect.stringContaining("could not confirm delivery") },
  ])("shows a waiting prompt the Daemon answers as already $outcome in the reopened view", async (replay) => {
    serverBusy = true;
    const id = `sess-waiting-replay-${replay.outcome}`;
    const hook = await openSession(id);
    const { answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
    try {
      hook.unmount();
      const reopened = await openSession(id);
      lastSocket().message({ session_id: id, seq: 1, event: { UserPromptSent: { text: "kick" } } });
      await flushAsync();
      const rowId = reopened.result.current.state.queuedPrompts.find((prompt) => prompt.waiting)!.id;
      admitted.set(rowId, replay.outcome);
      await answerFirst();
      await finish();
      expect(promptTexts()).toEqual(["first", "second"]);
      expect(reopened.result.current.state.queuedPrompts.map((prompt) => prompt.text)).toEqual(replay.queued);
      expect(reopened.result.current.state).toMatchObject({
        optimisticRows: [],
        turnActive: true,
        interactionError: replay.error === null ? null : { message: replay.error },
      });
    } finally {
      await finish();
    }
  });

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
    const { answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
    try {
      lastSocket().open();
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

  it("still sends a Daemon-queued row now, and another session's prompt, while a prompt waits", async () => {
    const id = "sess-waiting-sendnow";
    const otherId = "sess-waiting-sendnow-other";
    serverQueue.set("q1", row("q1", "already queued"));
    otherQueues.set(otherId, new Map());
    serverBusy = true;
    const hook = await openSession(id);
    const capabilities = { image: true, audio: false, embedded_context: true, steering: true };
    act(() => lastSocket().message({ session_id: id, seq: 1, event: { PromptCapabilities: capabilities } }));
    await waitFor(() =>
      expect(hook.result.current.state.queuedPrompts.map((prompt) => prompt.text)).toEqual(["already queued"]),
    );
    const { answerFirst, finish } = await holdFirstWhileSecondWaits(hook);
    try {
      const queued = hook.result.current.state.queuedPrompts.find((prompt) => prompt.id === "q1")!;
      await act(() => hook.result.current.sendQueuedNow(queued));
      expect(promptTexts(id)).toEqual(["first", "already queued"]);
      expect(JSON.parse(posts("/acp/prompt").at(-1)!.body!)).toMatchObject({ queued_prompt_id: "q1" });

      const other = await openSession(otherId);
      await act(() => other.result.current.sendPrompt("other session"));
      expect(promptTexts(otherId)).toEqual(["other session"]);
      expect(promptTexts(id)).toEqual(["first", "already queued"]);

      await answerFirst();
      await waitFor(() => expect(promptTexts(id)).toEqual(["first", "already queued", "second"]));
    } finally {
      await finish();
    }
  });

  async function openBusy(id: string) {
    const hook = await openSession(id);
    serverBusy = true;
    lastSocket().message({ session_id: id, seq: 1, event: { UserPromptSent: { text: "kick" } } });
    await flushAsync();
    expect(hook.result.current.state.turnActive).toBe(true);
    act(() => void hook.result.current.sendPrompt("follow-up"));
    await flushAsync();
    return hook;
  }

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
  ])("keeps a local queue %s when a list issued before it resolves after it", async (name, mutate, expected) => {
    const id = "sess-stale-list";
    serverQueue.set("q1", row("q1", "original"));
    const hook = renderHook(({ polled }: { polled: number }) => useAcpSession(id, "running", null, null, polled), {
      wrapper: profileWrapper,
      initialProps: { polled: 0 },
    });
    await flushAsync();
    lastSocket().open();
    await waitFor(() => expect(hook.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["original"]));

    // The list snapshots the queue when it is issued, then answers after the local mutation.
    const snapshot = [...serverQueue.values()].map((r) => ({ ...r }));
    const answer = Promise.withResolvers<ServerQueuedPrompt[]>();
    vi.mocked(listServerQueue).mockImplementationOnce(() => answer.promise);
    vi.mocked(listServerQueue).mockClear();
    hook.rerender({ polled: 1 });
    await waitFor(() => expect(listServerQueue).toHaveBeenCalledTimes(1));

    act(() => mutate(hook.result.current));
    await waitFor(() => expect(calls.some((c) => c.method === (name === "removal" ? "DELETE" : "PATCH"))).toBe(true));
    await act(async () => {
      answer.resolve(snapshot);
      await answer.promise;
    });
    await flushAsync();

    expect(hook.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(expected);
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

  it("hydrates another session's queue without waiting for a pending write", async () => {
    serverQueue.set("q1", row("q1", "original"));
    const a = renderHook(() => useAcpSession("sess-write-a", "running", null, null, 0), { wrapper: profileWrapper });
    await flushAsync();
    lastSocket().open();
    await waitFor(() => expect(a.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["original"]));

    const commit = Promise.withResolvers<void>();
    queuePatchHeld = commit.promise;
    act(() => void a.result.current.editQueuedPrompt("q1", "edited"));
    await waitFor(() => expect(calls.some((c) => c.method === "PATCH")).toBe(true));

    const b = renderHook(() => useAcpSession("sess-write-b", "running", null, null, 0), { wrapper: profileWrapper });
    await flushAsync();
    lastSocket().open();
    await waitFor(() => expect(b.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["original"]));

    await act(async () => {
      commit.resolve();
      await commit.promise;
    });
    a.unmount();
    b.unmount();
  });

  it.each([
    ["refused", ["A", "hidden", "B"]],
    ["lost", ["hidden", "B"]],
  ] as const)("reads the Daemon queue after a %s Clear reply even without a poll change", async (reply, expected) => {
    const id = `sess-clear-${reply}`;
    serverQueue.set("A", row("A", "shown at click"));
    serverQueue.set("hidden", row("hidden", "not selected"));
    const hook = await openSession(id);
    await waitFor(() => expect(getLiveQueueCount(id)).toBe(2));

    const finish = Promise.withResolvers<void>();
    queueRemovalHeld = finish.promise;
    clearReply = reply;
    act(() => hook.result.current.clearQueue(["A"]));
    await waitFor(() => expect(clearRequests(id)).toHaveLength(1));
    expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["hidden"]);
    expect(getLiveQueueCount(id)).toBe(1);
    serverQueue.set("B", row("B", "added by another client"));
    finish.resolve();

    if (reply === "lost") {
      await waitFor(() => expect(hook.result.current.queueClearState).toBe("resumable"));
      await waitFor(() => expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(expected));
      expect(getLiveQueueCount(id)).toBe(2);
      act(() => hook.result.current.resumeAfterClear());
    } else {
      await waitFor(() => expect(reportError).toHaveBeenCalledWith(expect.stringMatching(/could not clear/i)));
    }
    await waitFor(() => expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(expected));
  });

  it.each([
    { reply: "refused", recovery: "same mount" },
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
      serverQueue.set("A", row("A", "A"));
      const firstPost = Promise.withResolvers<void>();
      const started = Promise.withResolvers<void>();
      queuePostUncommitted = firstPost.promise;
      queuePostStarted = started.resolve;
      const hook = await openSession(id);
      await started.promise;
      queuePostUncommitted = null;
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
      finish.resolve();

      if (reply === "refused") {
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
    await waitFor(() => expect(posts("/queue").map((call) => JSON.parse(call.body!).id)).toEqual(["A"]));
  });

  it("keeps a skipped row eligible when another Clear pauses it before the replay starts", async () => {
    const id = "sess-clear-repaused";
    cacheSet(id, {
      ...emptyAcpState(),
      queuedPrompts: [{ id: "A", text: "A", queuedAt: "2026-01-01T00:00:00.000Z", pending: true }],
    });
    const first = `${QUEUE_CLEAR_PAUSE_KEY_PREFIX}${id}:first`;
    const second = `${QUEUE_CLEAR_PAUSE_KEY_PREFIX}${id}:second`;
    const pause = JSON.stringify({ savedAt: Date.now(), ids: ["A"] });
    localStorage.setItem(first, pause);
    const release = (key: string) => {
      localStorage.removeItem(key);
      window.dispatchEvent(new StorageEvent("storage", { key, oldValue: pause, storageArea: localStorage }));
    };
    await openSession(id);
    await waitFor(() => expect(getLiveQueueCount(id)).toBe(1));
    await act(async () => {
      release(first);
      localStorage.setItem(second, pause);
    });
    await flushAsync();
    expect(posts("/queue")).toHaveLength(0);

    await act(async () => release(second));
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

  it("keeps a cleared row gone when the POST acknowledgment arrives after Clear", async () => {
    const hook = renderHook(
      ({ polled }: { polled: number }) => useAcpSession("sess-clear-before-ack", "running", null, null, polled),
      {
        wrapper: profileWrapper,
        initialProps: { polled: 0 },
      },
    );
    await flushAsync();
    lastSocket().open();
    await waitFor(() => expect(hook.result.current.status).toBe("open"));

    serverBusy = true;
    const reply = Promise.withResolvers<void>();
    promptReplyHeld = reply.promise;
    let submitted!: Promise<void>;
    act(() => {
      submitted = hook.result.current.sendPrompt("accepted but unacknowledged");
    });
    await waitFor(() => expect([...serverQueue.values()].map((q) => q.text)).toEqual(["accepted but unacknowledged"]));
    const [id] = serverQueue.keys();
    hook.rerender({ polled: 1 });
    await waitFor(() => expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual([id]));
    try {
      act(() => hook.result.current.clearQueue([id!]));
      await waitFor(() => expect(hook.result.current.queueClearState).toBeNull());
      expect(hook.result.current.state.queuedPrompts).toEqual([]);
      expect(serverQueue.has(id!)).toBe(false);

      // A confirmed admission cannot block the next Clear while the original reply is held.
      promptReplyHeld = null;
      await act(() => hook.result.current.sendPrompt("later"));
      await waitFor(() => expect(hook.result.current.state.queuedPrompts).toMatchObject([{ text: "later" }]));
      const next = hook.result.current.state.queuedPrompts[0]!.id;
      act(() => hook.result.current.clearQueue([next]));
      await waitFor(() => expect(serverQueue.size).toBe(0));
    } finally {
      await act(async () => {
        reply.resolve();
        await submitted;
      });
    }
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
  });

  it("holds a later follow-up until Clear settles without adding it to the selection", async () => {
    const hook = await openSession("sess-later-fallback");
    const firstPost = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostUncommitted = firstPost.promise;
    queuePostStarted = started.resolve;
    workerDown = true;
    act(() => void hook.result.current.sendPrompt("selected"));
    await started.promise;
    await waitFor(() =>
      expect(hook.result.current.state.queuedPrompts).toMatchObject([{ text: "selected", pending: true }]),
    );
    const selected = hook.result.current.state.queuedPrompts[0]!.id;
    queuePostUncommitted = null;
    queuePostStarted = null;

    const deleteCommit = Promise.withResolvers<void>();
    queueRemovalHeld = deleteCommit.promise;
    act(() => hook.result.current.clearQueue([selected]));
    act(() => void hook.result.current.sendPrompt("later"));
    await flushAsync();
    expect(clearRequests("sess-later-fallback")[0]?.body).toBe(JSON.stringify({ remove_ids: [selected] }));
    await act(async () => firstPost.resolve());
    expect(textsOnServer()).toEqual(["selected"]);
    expect(posts("/acp/prompt")).toHaveLength(1);
    deleteCommit.resolve();
    await waitFor(() => expect(hook.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["later"]));
    expect([...serverQueue.values()].map((q) => q.text)).toEqual(["later"]);
  });

  it("clears the selection despite a lost POST reply and an unavailable queue list", async () => {
    const id = "sess-clear-read-failed";
    serverQueue.set("A", row("A", "stored"));
    const hook = await openSession(id);
    workerDown = true;
    const reply = Promise.withResolvers<void>();
    const committed = Promise.withResolvers<void>();
    queuePostHeld = reply.promise;
    queuePostStarted = committed.resolve;
    await act(async () => {
      const sent = hook.result.current.sendPrompt("lost reply");
      await committed.promise;
      reply.reject(new TypeError("reply lost"));
      await sent;
    });
    const selected = hook.result.current.state.queuedPrompts.map((q) => q.id);
    expect(selected).toEqual([...serverQueue.keys()]);

    queueListFails = true;
    act(() => hook.result.current.clearQueue(selected));
    await waitFor(() => expect(serverQueue.size).toBe(0));
    expect(clearRequests(id).map((c) => JSON.parse(c.body!))).toEqual([{ remove_ids: selected }]);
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

  it("clears a re-sent row once a queue list confirms it despite a lost POST reply", async () => {
    const id = "sess-clear-replay-receipt";
    cacheSet(id, {
      ...emptyAcpState(),
      queuedPrompts: [{ id: "A", text: "cached", queuedAt: "2026-01-01T00:00:00.000Z", pending: true }],
    });
    const reply = Promise.withResolvers<void>();
    queuePostHeld = reply.promise;
    const hook = await openSession(id);
    await waitFor(() => expect(serverQueue.has("A")).toBe(true));
    reply.reject(new TypeError("reply lost"));
    await waitFor(() => expect(getLiveQueueCount(id)).toBe(1));
    expect(hook.result.current.state.queuedPrompts[0]?.pending).toBeFalsy();

    act(() => hook.result.current.clearQueue(["A"]));
    await waitFor(() => expect(hook.result.current.queueClearState).toBeNull());
    expect(clearRequests(id)).toHaveLength(1);
    expect(serverQueue.has("A")).toBe(false);
    expect(posts("/queue")).toHaveLength(1);
  });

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

  it("includes the selected ID when an in-flight enqueue fails without reaching the queue", async () => {
    const hook = await openSession("sess-clear-enqueue-unconfirmed");
    const response = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostUncommitted = response.promise;
    queuePostStarted = started.resolve;
    workerDown = true;
    act(() => void hook.result.current.sendPrompt("selected"));
    await started.promise;
    await waitFor(() =>
      expect(hook.result.current.state.queuedPrompts).toMatchObject([{ text: "selected", pending: true }]),
    );
    const { id } = hook.result.current.state.queuedPrompts[0]!;
    queuePostUncommitted = null;
    queuePostStarted = null;
    act(() => hook.result.current.clearQueue([id]));
    response.reject(new TypeError("response timed out"));

    await waitFor(() => expect(hook.result.current.queueClearState).toBeNull());
    expect(clearRequests("sess-clear-enqueue-unconfirmed").map((c) => JSON.parse(c.body!))).toEqual([
      { remove_ids: [id] },
    ]);
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    expect(serverQueue.has(id)).toBe(false);
    expect(posts("/queue")).toHaveLength(1);
  });

  it("lists remote rows after one deadline while local replays continue in order", async () => {
    vi.useFakeTimers();
    const id = "sess-migration-deadline";
    const queuedPrompts = ["A", "B", "C"].map((id) => ({
      id,
      text: id,
      queuedAt: "2026-01-01T00:00:00.000Z",
      pending: true,
    }));
    cacheSet(id, { ...emptyAcpState(), queuedPrompts });
    serverQueue.set("other", row("other", "other device"));
    const held = Promise.withResolvers<void>();
    queuePostUncommitted = held.promise;
    const hook = await openSession(id);
    const posted = () => posts("/queue").map((c) => JSON.parse(c.body!).id);
    try {
      expect(posted()).toEqual(["A"]);
      queuePostUncommitted = null;
      deliveredOnPost.add("C");
      await act(() => vi.advanceTimersByTimeAsync(WRITE_RECEIPT_DEADLINE_MS));
      expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["other", "A", "B", "C"]);
    } finally {
      await act(async () => held.resolve());
    }
    expect(posted()).toEqual(["A", "B", "C"]);
    expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["other", "A", "B"]);
  });

  it("re-sends each unconfirmed row once when the polled count changes mid-migration, and drops one delivered meanwhile", async () => {
    const id = "sess-migrating";
    const queuedAt = "2026-01-01T00:00:00.000Z";
    const state = {
      ...emptyAcpState(),
      queuedPrompts: ["u1", "u2", "u3"].map((pid) => ({ id: pid, text: pid, queuedAt, pending: true })),
    };
    localStorage.setItem(`${STORAGE_KEY_PREFIX}${id}`, JSON.stringify({ savedAt: Date.now(), state }));
    const hook = renderHook(({ polled }: { polled: number }) => useAcpSession(id, "running", null, null, polled), {
      wrapper: profileWrapper,
      initialProps: { polled: 0 },
    });
    await flushAsync();
    const post = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostHeld = post.promise;
    queuePostStarted = started.resolve;
    lastSocket().open();
    await started.promise;
    // The first POST commits, which moves the poll, and the Daemon delivers it before its response arrives.
    hook.rerender({ polled: 1 });
    await flushAsync();
    serverQueue.delete("u1");
    queuePostHeld = null;
    post.resolve();
    await waitFor(() => expect(hook.result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["u2", "u3"]));
    expect(posts("/queue").map((c) => JSON.parse(c.body!).id)).toEqual(["u1", "u2", "u3"]);
    expect(serverQueue.has("u1")).toBe(false);
    expect(hook.result.current.state.queuedPrompts.every((q) => !q.pending)).toBe(true);
    hook.unmount();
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
    await started.promise;
    queuePostHeld = null;
    queuePostStarted = null;
    // The user closes and reopens A while A's first POST is held.
    first.unmount();
    const again = render(a);
    await flushAsync();
    lastSocket().open();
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
    ["opens another Session", "switch"],
    ["closes it", "unmount"],
  ] as const)("confirms a prompt queued while open in its stored state when the user %s mid-POST", async (_, leave) => {
    const a = `sess-queued-${leave}`;
    const lists = () => calls.filter((c) => c.method === "GET" && c.url.includes("/queue") && c.url.includes(a)).length;
    const first = renderHook(({ id }: { id: string }) => useAcpSession(id, "running"), {
      wrapper: profileWrapper,
      initialProps: { id: a },
    });
    await flushAsync();
    lastSocket().open();
    await flushAsync();
    const post = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    const list = Promise.withResolvers<void>();
    queuePostHeld = post.promise;
    queuePostStarted = started.resolve;
    queueListHeld = list.promise;
    workerDown = true;
    act(() => void first.result.current.sendPrompt("later"));
    await started.promise;
    await waitFor(() =>
      expect(first.result.current.state.queuedPrompts).toMatchObject([{ text: "later", pending: true }]),
    );
    queuePostHeld = null;
    queuePostStarted = null;
    workerDown = false;
    // The user leaves A; the Daemon then delivers the row before its response arrives.
    if (leave === "switch") first.rerender({ id: "sess-elsewhere" });
    else first.unmount();
    await flushAsync();
    serverQueue.clear();
    queueListHeld = null;
    list.resolve();
    post.resolve();
    await waitFor(() => expect(cacheGet(a)?.queuedPrompts).toMatchObject([{ text: "later", pending: false }]));
    if (leave === "switch") first.unmount();

    const listed = lists();
    const again = render(a);
    await flushAsync();
    lastSocket().open();
    await waitFor(() => expect(lists()).toBeGreaterThan(listed));
    await waitFor(() => expect(again.result.current.state.queuedPrompts).toEqual([]));
    expect(posts("/queue")).toHaveLength(1);
    expect(serverQueue.size).toBe(0);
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
    await started.promise;
    queuePostUncommitted = null;
    queuePostStarted = null;
    // The DELETE reaches the server before B's POST commits, so it finds nothing.
    act(() => hook.result.current.removeQueuedPrompt("B"));
    await waitFor(() => expect(deletes()).toBe(1));
    const listed = lists();
    const redelete = Promise.withResolvers<void>();
    queueRemovalHeld = redelete.promise;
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

  it("releases a pending edit after the POST succeeds but its reconciliation fails", async () => {
    const sessionId = "sess-edit-reconcile-refused";
    const { result } = await openSession(sessionId);
    const post = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    workerDown = true;
    queuePostHeld = post.promise;
    queuePostStarted = started.resolve;
    queueListHeld = post.promise;
    queuePatchRefusal = { status: 500, message: "queue change could not be saved" };
    act(() => void result.current.sendPrompt("original"));
    await started.promise;
    await waitFor(() =>
      expect(result.current.state.queuedPrompts).toMatchObject([{ text: "original", pending: true }]),
    );
    const id = result.current.state.queuedPrompts[0]!.id;
    try {
      act(() => {
        void result.current.editQueuedPrompt(id, "replacement");
      });
      await waitFor(() => expect(result.current.state.interactionError?.message).toMatch(/could not save/i));
      expect(result.current.state.queuedPrompts[0]).toMatchObject({ text: "replacement", pendingEdit: true });
    } finally {
      post.resolve();
    }
    await waitFor(() => expect(calls.filter((call) => call.method === "PATCH")).toHaveLength(2));
    await waitFor(() => {
      expect(result.current.state.queuedPrompts).toMatchObject([{ id, text: "original" }]);
      expect(result.current.state.queuedPrompts[0]?.pending).toBeFalsy();
    });
    serverQueue.delete(id);
    act(() => {
      lastSocket().message({ session_id: sessionId, seq: 1, event: { UserPromptSent: { text: "original" } } });
    });
    await waitFor(() => expect(result.current.state.queuedPrompts).toEqual([]));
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

  it("deletes a prompt queued while open again when the user removes it before its POST commits", async () => {
    const a = "sess-queued-removed";
    const lists = () => calls.filter((c) => c.method === "GET" && c.url.includes("/queue") && c.url.includes(a)).length;
    const hook = await openSession(a);
    const commit = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostUncommitted = commit.promise;
    queuePostStarted = started.resolve;
    workerDown = true;
    act(() => void hook.result.current.sendPrompt("later"));
    await started.promise;
    await waitFor(() =>
      expect(hook.result.current.state.queuedPrompts).toMatchObject([{ text: "later", pending: true }]),
    );
    queuePostUncommitted = null;
    queuePostStarted = null;
    workerDown = false;
    const id = hook.result.current.state.queuedPrompts[0]!.id;
    const deletes = () => calls.filter((c) => c.method === "DELETE" && c.url.includes(`/queue/${id}`)).length;
    act(() => hook.result.current.removeQueuedPrompt(id));
    await waitFor(() => expect(deletes()).toBe(1));
    commit.resolve();
    await waitFor(() => expect(deletes()).toBe(2));
    expect(serverQueue.has(id)).toBe(false);
    // The next list doesn't bring it back.
    const listed = lists();
    hook.rerender();
    act(() => hook.result.current.manualReconnect());
    await flushAsync();
    lastSocket().open();
    await waitFor(() => expect(lists()).toBeGreaterThan(listed));
    expect(hook.result.current.state.queuedPrompts).toEqual([]);
    hook.unmount();
  });

  it("reports a confirmed removal and only the cleared ids to a caller waiting on the queue", async () => {
    const id = "sess-queue-drops";
    serverQueue.set("q1", row("q1", "first"));
    serverQueue.set("q2", row("q2", "second"));
    serverQueue.set("q3", row("q3", "kept"));
    const dropped: string[][] = [];
    const unsubscribe = subscribeQueueDrops(id, (promptIds) => dropped.push([...promptIds]));
    const hook = await openSession(id);
    await waitFor(() =>
      expect(hook.result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["first", "second", "kept"]),
    );

    act(() => hook.result.current.removeQueuedPrompt("q1"));
    await waitFor(() => expect(dropped).toEqual([["q1"]]));

    act(() => hook.result.current.clearQueue(["q2"]));
    await waitFor(() => expect(dropped).toEqual([["q1"], ["q2"]]));
    expect(serverQueue.has("q3")).toBe(true);
    unsubscribe();
    hook.unmount();
  });

  it("confirms a re-sent row in the open hook under StrictMode, so a delivered one is dropped", async () => {
    const a = "sess-strict";
    const queuedAt = "2026-01-01T00:00:00.000Z";
    const state = {
      ...emptyAcpState(),
      queuedPrompts: [{ id: "u1", text: "u1", queuedAt, pending: true }],
    };
    localStorage.setItem(`${STORAGE_KEY_PREFIX}${a}`, JSON.stringify({ savedAt: Date.now(), state }));
    const hook = renderHook(() => useAcpSession(a, "running"), { wrapper: profileWrapper, reactStrictMode: true });
    await flushAsync();
    const post = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    queuePostHeld = post.promise;
    queuePostStarted = started.resolve;
    lastSocket().open();
    await started.promise;
    serverQueue.delete("u1");
    queuePostHeld = null;
    const lists = () => calls.filter((c) => c.method === "GET" && c.url.includes("/queue") && c.url.includes(a)).length;
    const listed = lists();
    post.resolve();
    await waitFor(() => expect(lists()).toBeGreaterThan(listed));
    await waitFor(() => expect(hook.result.current.state.queuedPrompts).toEqual([]));
    expect(posts("/queue").map((c) => JSON.parse(c.body!).id)).toEqual(["u1"]);
    hook.unmount();
  });

  it("shows the row the daemon reports when it parks a busy-turn prompt", async () => {
    const { result } = await openBusy("sess-busy");
    expect(posts("/acp/prompt").map((c) => JSON.parse(c.body!).text)).toEqual(["follow-up"]);
    expect(posts("/queue")).toHaveLength(0);
    expect(result.current.state.queuedPrompts).toMatchObject([{ text: "follow-up", pending: false }]);
    expect(reportAcpInteraction).toHaveBeenCalledWith("prompt_queued");
  });

  it("POSTs directly when the session is idle", async () => {
    const { result } = await openSession("sess-idle");
    await act(() => result.current.sendPrompt("send now"));
    expect(posts("/acp/prompt")).toHaveLength(1);
    expect(posts("/queue")).toHaveLength(0);
  });

  it("sends the selected ids for Clear and skips an empty selection", async () => {
    serverQueue.set("hidden", row("hidden", "hidden"));
    const { result } = await openBusy("sess-clear");
    const id = [...serverQueue.values()].find((q) => q.text === "follow-up")!.id;
    act(() => result.current.clearQueue([]));
    act(() => result.current.clearQueue([id]));
    await waitFor(() => expect(result.current.state.queuedPrompts.map((q) => q.id)).toEqual(["hidden"]));
    expect(clearRequests("sess-clear").map((c) => JSON.parse(c.body!))).toEqual([{ remove_ids: [id] }]);
  });

  it("mirrors edit and remove to the server", async () => {
    const { result } = await openBusy("sess-mut");
    const id = result.current.state.queuedPrompts[0]!.id;
    act(() => void result.current.editQueuedPrompt(id, "row edited"));
    act(() => result.current.removeQueuedPrompt(id));
    await flushAsync();
    expect(calls.filter((c) => c.url.includes(`/queue/${encodeURIComponent(id)}`)).map((c) => c.method)).toEqual([
      "PATCH",
      "DELETE",
    ]);
    expect(result.current.state.queuedPrompts).toEqual([]);
  });

  it("hydrates from the server snapshot on connect", async () => {
    serverQueue.set("pre", row("pre", "migrated"));
    const { result } = await openSession("sess-migrate");
    expect(calls.some((c) => c.method === "GET" && c.url.includes("/queue"))).toBe(true);
    expect(result.current.state.queuedPrompts.map((q) => q.text)).toEqual(["migrated"]);
  });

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
      expect(result.current.state.optimisticRows.filter((r) => r.notSent || r.unconfirmed)).toEqual([]);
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

  async function rejectedThenRetry(text: string, blob: () => Response) {
    calls = installAcpFakes(({ url }) => (url.includes("/acp/attachments/") ? blob() : undefined));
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
    const { result } = render("sess-approve");
    await flushAsync();
    await act(() => expect(result.current.resolveApproval("n-1", "Allow")).rejects.toThrow());
    expect(result.current.state.interactionError?.message).toMatch(error);
  });

  it.each([
    ["a 200", () => json({})],
    ["a 404 for an approval already resolved", () => new Response("no pending approval n-1", { status: 404 })],
  ])("resolves on %s", async (_label, respond) => {
    calls = installAcpFakes(({ url }) => (url.includes("/acp/approvals/") ? respond() : undefined));
    const { result } = render("sess-approve");
    await flushAsync();
    await act(() => result.current.resolveApproval("n-1", "Allow", "opt-1"));
    const [post] = posts("/api/sessions/sess-approve/acp/approvals/n-1");
    expect(JSON.parse(post!.body!)).toEqual({ decision: "Allow", option_id: "opt-1" });
    expect(result.current.state.interactionError).toBeNull();
  });
});

describe("setConfigOption", () => {
  it("posts the config id and value", async () => {
    const { result } = render("sess-cfg");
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
    const { result } = render("sess-cfg-fail");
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

describe("restart callbacks", () => {
  it("markRestartStarted and markRestartFailed reach the reducer for the current epoch only", async () => {
    const { result } = await openSession("sess-restart-1");
    const epoch = result.current.state.restartEpoch;
    act(() => result.current.markRestartStarted(epoch));
    expect(result.current.state.restartInFlight).toBe(true);
    act(() => result.current.markRestartFailed(epoch + 1, "stale"));
    expect(result.current.state.restartFailure).toBeNull();
    act(() => result.current.markRestartFailed(epoch, "spawn failed"));
    expect(result.current.state.restartFailure).toBe("spawn failed");
  });
});
