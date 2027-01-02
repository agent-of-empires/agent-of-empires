// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  applyEvent,
  emptyAcpState,
  nativeInputAvailable,
  canSubmitPromptIntent,
  type AcpEvent,
  type AcpState,
  type ActivityRow,
  type BackgroundAgent,
  type SessionRecovery,
} from "../../lib/acpTypes";
import {
  PENDING_DONE_KEY_PREFIX,
  PENDING_KEY_PREFIX,
  QUEUE_CLEAR_PAUSE_KEY_PREFIX,
  STORAGE_KEY_PREFIX,
  UNSENT_KEY_PREFIX,
} from "../../lib/acpStateStorage";
import {
  cacheGet,
  cacheSet,
  clearAcpCache,
  dropPendingRow,
  evictOldestPersistedAcpState,
  flushPersist,
  isQueuedReplayBlocked,
  loadPersistedState,
  persistQueueClearPause,
  persistState,
  releaseUnsentText,
  useBackgroundAgents,
} from "./stateCache";
import { withOptimisticRows } from "../../components/acp/optimisticRows";
import { reducer } from "./reducer";

const key = (id: string) => STORAGE_KEY_PREFIX + id;
const CURRENT = key("sess-current");
const DAY_MS = 86_400_000;

function writeEntry(id: string, state: Record<string, unknown> = { ...emptyAcpState() }, savedAt = Date.now()) {
  localStorage.setItem(key(id), JSON.stringify({ savedAt, state }));
}

const quotaError = () => new DOMException("The quota has been exceeded.", "QuotaExceededError");

/** From now on, storage refuses what doesn't fit into `chars` more characters. */
function leaveRoom(chars: number) {
  const used = () => Object.entries(localStorage).reduce((sum, [k, v]) => sum + k.length + v.length, 0);
  const limit = used() + chars;
  const { setItem } = Storage.prototype;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, k, value) {
    const old = this.getItem(k);
    if (used() - (old === null ? 0 : k.length + old.length) + k.length + value.length > limit) throw quotaError();
    setItem.call(this, k, value);
  });
}

beforeEach(() => localStorage.clear());
afterEach(() => vi.restoreAllMocks());

describe("loadPersistedState", () => {
  it.each([
    "pendingElicitations",
    "oldestSeq",
    "interactionError",
    "startupCause",
    "unresolvedRemovals",
    "connectionReady",
    "nativeSnapshotSeq",
    "promptWakeEligible",
    "connectionUnavailableNotice",
    "recovery",
    "recoveryNotice",
    "recoverySnapshotSeq",
  ])("backfills %s missing from an older entry", (field) => {
    const legacy: Record<string, unknown> = { ...emptyAcpState() };
    delete legacy[field];
    writeEntry("legacy", legacy);
    expect(loadPersistedState("legacy")).toMatchObject({
      [field]: (emptyAcpState() as unknown as Record<string, unknown>)[field],
    });
  });

  it("resets background tasks that are not valid records and keeps valid ones", () => {
    const valid = {
      taskId: "t-1",
      command: "sleep",
      status: "running",
      exitCode: null,
      startedAt: null,
      endedAt: null,
    };
    for (const [id, tasks, expected] of [
      ["null", [null], []],
      ["status", [{ ...valid, status: "bogus" }], []],
      ["taskId", [{ ...valid, taskId: 1 }], []],
      ["valid", [valid], [valid]],
    ] as const) {
      writeEntry(`bt-${id}`, { ...emptyAcpState(), backgroundTasks: tasks });
      expect(loadPersistedState(`bt-${id}`)?.backgroundTasks).toEqual(expected);
    }
  });

  it("persists canonical failures without persisting transient interaction errors", () => {
    const state = applyEvent(emptyAcpState(), {
      session_id: "s",
      seq: 1,
      event: { PromptRuntimeError: { message: "canonical failure" } },
    });
    persistState("failed", {
      ...state,
      interactionError: { message: "temporary request failure", target: { kind: "elicitation", nonce: "e-1" } },
    });
    const loaded = loadPersistedState("failed");
    expect(loaded?.lastError).toBe("canonical failure");
    expect(loaded?.lastErrorEvidence).toBeNull();
    expect(loaded?.interactionError).toBeNull();
  });

  it("never restores native or governed-wake authority from disk or a retained in-memory view", () => {
    const live = {
      ...emptyAcpState(),
      connectionReady: true,
      nativeSnapshotSeq: 9,
      promptWakeEligible: true,
      lastError: "retained diagnostic",
    };
    writeEntry("poisoned-authority", live);
    const disk = loadPersistedState("poisoned-authority")!;
    expect(nativeInputAvailable(disk)).toBe(false);
    expect(canSubmitPromptIntent(disk)).toBe(false);
    expect(disk.lastError).toBe("retained diagnostic");
    cacheSet("retained-authority", live);
    const retained = cacheGet("retained-authority")!;
    expect(nativeInputAvailable(retained)).toBe(false);
    expect(canSubmitPromptIntent(retained)).toBe(false);
    expect(retained.lastError).toBe("retained diagnostic");
    expect(nativeInputAvailable(live)).toBe(true);
    clearAcpCache("retained-authority");
  });

  it("reopens shared recovery diagnostics without restoring any current recovery permissions", () => {
    const recovery: SessionRecovery = {
      reason: "operation_failed",
      diagnostic: "Original safe diagnostic",
      evidence: null,
      runtime: "acp_transport_ready",
      work_in_progress: false,
      uncertainty: "Delivery is uncertain.",
      guidance: "Inspect the retained conversation.",
      actions: { attach: true, retry_operation: true, restart_same: true, stop: true, fresh: true },
      expected: "ephemeral-selection",
      observe_expected: null,
    };
    const live = { ...emptyAcpState(), recovery, recoveryNotice: recovery, recoverySnapshotSeq: 4 };
    persistState("recovery", live);
    const disk = loadPersistedState("recovery")!;
    cacheSet("recovery-memory", live);
    const memory = cacheGet("recovery-memory")!;
    for (const state of [disk, memory]) {
      expect(state.recovery).toBeNull();
      expect(state.recoverySnapshotSeq).toBeNull();
      expect(state.recoveryNotice?.diagnostic).toBe(recovery.diagnostic);
    }
    clearAcpCache("recovery-memory");
  });
});

describe("loadPersistedState mid-turn cache (#4530)", () => {
  const act = (id: string, kind: ActivityRow["kind"]): ActivityRow => ({ id, kind, text: id, at: "t" }) as ActivityRow;
  const queued = [{ id: "q1", text: "next", queuedAt: "2026-01-01T00:00:00Z" }];
  const configOptions = [
    { id: "model", name: "Model", category: "model", current_value: "opus", options: [] },
  ] as AcpState["configOptions"];
  const backgroundAgents = [{ agentId: "a1", toolCallId: "tc1", status: "running" }] as AcpState["backgroundAgents"];
  const entry = (activity: ActivityRow[], oldestSeq: number) => ({
    ...emptyAcpState(),
    lastSeq: 900,
    oldestSeq,
    activity,
    queuedPrompts: queued,
    configOptions,
    backgroundAgents,
  });

  it.each([
    ["no prompt, older history pending", [act("t", "tool_start")], 40, false],
    ["prompt loaded", [act("u", "user_prompt"), act("t", "tool_start")], 40, true],
    ["no prompt, whole history loaded", [act("t", "tool_start")], 1, true],
  ])("%s", (_name, activity, oldestSeq, kept) => {
    writeEntry("mid", entry(activity, oldestSeq));
    const loaded = loadPersistedState("mid")!;
    expect(loaded.queuedPrompts).toEqual(queued);
    expect(loaded.configOptions).toEqual(configOptions);
    expect(loaded.backgroundAgents).toEqual(backgroundAgents);
    if (kept) expect(loaded).toMatchObject({ lastSeq: 900, oldestSeq, activity });
    else expect(loaded).toMatchObject({ lastSeq: 900, oldestSeq: 0, activity: [] });
  });
});

describe("mid-turn reset keeps usage accounting (#4530)", () => {
  const usage = (amount: number): AcpEvent => ({
    UsageUpdated: { usage: { used: 1, size: 200_000, cost: { amount, currency: "USD" } } },
  });
  const frame = (seq: number, event: AcpEvent) => ({ session_id: "s", seq, event });
  const reopened = () => {
    const activity = [{ id: "t", kind: "tool_start", text: "t", at: "t" }];
    const sessionUsage = { used: 1, size: 200_000, cost: { amount: 2, currency: "USD" } };
    const state = {
      ...emptyAcpState(),
      lastSeq: 900,
      oldestSeq: 40,
      activity,
      sessionUsage,
      usageBaseline: { cost: 10 },
    };
    writeEntry("usage", state);
    return loadPersistedState("usage")!;
  };

  it("folds a boundary after the cached cursor into the cached usage", () => {
    const state = [frame(901, "ConversationCompacted"), frame(902, usage(13))].reduce(applyEvent, reopened());
    expect(state.sessionUsage?.cost?.amount).toBeCloseTo(1, 6);
  });

  it("drops a boundary the cache already accounted for", () => {
    const state = [frame(800, "ConversationCompacted"), frame(801, usage(12))].reduce(applyEvent, reopened());
    expect(state).toMatchObject({ usageBaseline: { cost: 10 }, sessionUsage: { cost: { amount: 2 } } });
  });
});

describe("cacheSet persistence throttle", () => {
  const withSeq = (lastSeq: number): AcpState => ({ ...emptyAcpState(), lastSeq });
  const stored = (id: string) =>
    (JSON.parse(localStorage.getItem(key(id)) ?? "null") as { state: AcpState } | null)?.state;
  const setItem = () => vi.spyOn(Storage.prototype, "setItem");

  beforeEach(() => vi.useFakeTimers());
  afterEach(() => {
    clearAcpCache();
    vi.useRealTimers();
  });

  it("updates memory and notifies synchronously but persists once per window with the latest state", () => {
    const spy = setItem();
    const { result } = renderHook(() => useBackgroundAgents("thr"));
    act(() => cacheSet("thr", withSeq(1)));
    act(() => cacheSet("thr", { ...withSeq(2), backgroundAgents: [{ id: "a" } as unknown as BackgroundAgent] }));
    expect(result.current).toHaveLength(1);
    expect(cacheGet("thr")?.lastSeq).toBe(2);
    expect(spy).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1999);
    expect(spy).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1);
    expect(spy).toHaveBeenCalledTimes(1);
    expect(stored("thr")?.lastSeq).toBe(2);
    cacheSet("thr", withSeq(3));
    vi.advanceTimersByTime(2000);
    expect(spy).toHaveBeenCalledTimes(2);
    expect(stored("thr")?.lastSeq).toBe(3);
  });

  it("reads unflushed state after in-memory eviction, not the older persisted entry", () => {
    writeEntry("evicted", withSeq(1));
    cacheSet("evicted", withSeq(2));
    for (let i = 0; i < 32; i++) cacheSet(`other-${i}`, withSeq(i));
    expect(stored("evicted")?.lastSeq).toBe(1);
    expect(cacheGet("evicted")?.lastSeq).toBe(2);
  });

  it("flushes on pagehide and on a hidden visibilitychange, not a visible one", () => {
    const visibility = vi.spyOn(document, "visibilityState", "get");
    cacheSet("hide", withSeq(5));
    visibility.mockReturnValue("visible");
    document.dispatchEvent(new Event("visibilitychange"));
    expect(stored("hide")).toBeUndefined();
    visibility.mockReturnValue("hidden");
    document.dispatchEvent(new Event("visibilitychange"));
    expect(stored("hide")?.lastSeq).toBe(5);
    cacheSet("gone", withSeq(6));
    window.dispatchEvent(new Event("pagehide"));
    expect(stored("gone")?.lastSeq).toBe(6);
    const spy = setItem();
    vi.advanceTimersByTime(2000);
    expect(spy).not.toHaveBeenCalled();
  });

  it("skips a flush whose snapshot is older than the stored entry (two tabs)", () => {
    vi.setSystemTime(1_000_000);
    cacheSet("tabs", withSeq(1));
    vi.setSystemTime(1_000_500);
    const queued = [{ id: "q1", text: "hello" }] as unknown as AcpState["queuedPrompts"];
    writeEntry("tabs", { ...withSeq(2), queuedPrompts: queued }, 1_000_500);
    vi.setSystemTime(1_002_000);
    flushPersist("tabs");
    expect(stored("tabs")?.lastSeq).toBe(2);
    expect(stored("tabs")?.queuedPrompts).toHaveLength(1);
  });

  it("clearAcpCache cancels pending writes", () => {
    cacheSet("cleared", withSeq(1));
    cacheSet("kept", withSeq(2));
    clearAcpCache("cleared");
    vi.advanceTimersByTime(2000);
    expect(stored("cleared")).toBeUndefined();
    expect(stored("kept")?.lastSeq).toBe(2);
    cacheSet("all", withSeq(3));
    clearAcpCache();
    vi.advanceTimersByTime(2000);
    expect(stored("all")).toBeUndefined();
  });
});

describe("pending queued rows", () => {
  const T = 5_000_000;
  const row = (id: string, extra: Record<string, unknown> = {}) => ({
    id,
    text: id,
    queuedAt: "2026-01-01T00:00:00.000Z",
    pending: true,
    ...extra,
  });
  const withRows = (...rows: ReturnType<typeof row>[]): AcpState => ({
    ...emptyAcpState(),
    lastSeq: 1,
    queuedPrompts: rows,
  });
  const pendingKeys = (id: string) =>
    Object.keys(localStorage)
      .filter((k) => k.startsWith(`${PENDING_KEY_PREFIX}${id}:`))
      .map((k) => k.slice(`${PENDING_KEY_PREFIX}${id}:`.length))
      .sort();
  const writeRow = (id: string, r: ReturnType<typeof row>) =>
    localStorage.setItem(`${PENDING_KEY_PREFIX}${id}:${r.id}`, JSON.stringify({ savedAt: T, row: r }));
  const loadedIds = (id: string) => loadPersistedState(id)?.queuedPrompts.map((q) => q.id);
  const loadedPending = (id: string) =>
    loadPersistedState(id)?.queuedPrompts.map(({ id: rowId, text }) => ({ id: rowId, text }));

  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(T);
  });
  afterEach(() => {
    clearAcpCache();
    vi.useRealTimers();
  });

  it("writes an enqueued row at once, and never into the throttled transcript", () => {
    cacheSet("pr-now", withRows(row("a")));
    expect(pendingKeys("pr-now")).toEqual(["a"]);
    expect(localStorage.getItem(key("pr-now"))).toBeNull();
    flushPersist("pr-now");
    expect(JSON.parse(localStorage.getItem(key("pr-now"))!).state.queuedPrompts).toEqual([]);
  });

  it("keeps the row when a stale snapshot without it is stored, in either order and on a same-millisecond tie", () => {
    cacheSet("pr-o1", withRows(row("a")));
    flushPersist("pr-o1");
    writeEntry("pr-o1", { ...withRows(), lastSeq: 1 }, T);
    expect(loadedIds("pr-o1")).toEqual(["a"]);
    writeEntry("pr-o2", { ...withRows(), lastSeq: 1 }, T);
    cacheSet("pr-o2", withRows(row("a")));
    flushPersist("pr-o2");
    expect(loadedIds("pr-o2")).toEqual(["a"]);
  });

  it("lets removal or confirmation win over a stale transcript that still lists the row", () => {
    cacheSet("pr-gone", withRows(row("a")));
    cacheSet("pr-gone", withRows());
    expect(pendingKeys("pr-gone")).toEqual([]);
    // A stale snapshot from before the removal is stored afterwards: it must not bring the row back.
    persistState("pr-gone", withRows(row("a")), T);
    expect(loadedIds("pr-gone")).toEqual([]);
  });

  it("does not let concurrent additions replace each other, and removes only the rows this tab removed", () => {
    cacheSet("pr-tabs", withRows(row("a")));
    writeRow("pr-tabs", row("b"));
    cacheSet("pr-tabs", withRows(row("a"), row("c")));
    expect(pendingKeys("pr-tabs")).toEqual(["a", "b", "c"]);
    cacheSet("pr-tabs", withRows(row("a", { pending: false }), row("c")));
    expect(pendingKeys("pr-tabs")).toEqual(["b", "c"]);
  });

  it("releases only the refused Clear's pause and retires a pause once its rows finish", () => {
    const sessionId = "pr-overlapping-clears";
    cacheSet(sessionId, withRows(row("a"), row("b"), row("c")));
    const release = persistQueueClearPause(sessionId, ["a", "c"]);
    const other = persistQueueClearPause(sessionId, ["a", "b"]);
    expect(release).not.toBeNull();
    expect(other).not.toBeNull();

    release!();
    const pauses = () =>
      Object.keys(localStorage).filter((k) => k.startsWith(`${QUEUE_CLEAR_PAUSE_KEY_PREFIX}${sessionId}:`));
    const storage = vi.spyOn(Storage.prototype, "key").mockImplementation(() => {
      throw new DOMException("Denied", "SecurityError");
    });
    try {
      expect(isQueuedReplayBlocked(sessionId, "a")).toBe(true);
      expect(isQueuedReplayBlocked(sessionId, "c")).toBe(false);
    } finally {
      storage.mockRestore();
    }
    expect(pauses()).toHaveLength(1);
    cacheSet(sessionId, withRows(row("b"), row("c")));
    expect(isQueuedReplayBlocked(sessionId, "b")).toBe(true);
    expect(pauses()).toHaveLength(1);
    cacheSet(sessionId, withRows(row("c")));
    expect(pauses()).toEqual([]);
    expect(isQueuedReplayBlocked(sessionId, "a")).toBe(true);
    expect(isQueuedReplayBlocked(sessionId, "b")).toBe(true);
  });

  it("keeps an unconfirmed Clear paused while a later edit can still replay", async () => {
    cacheSet("edited", withRows(row("a")));
    cacheSet("expired", withRows(row("a")));
    persistQueueClearPause("edited", ["a"]);
    persistQueueClearPause("expired", ["a"]);
    vi.setSystemTime(T + DAY_MS);
    cacheSet("edited", withRows(row("a", { text: "edited" })));
    vi.setSystemTime(T + 7 * DAY_MS + 1);

    vi.resetModules();
    const reloaded = await import("./stateCache");
    reloaded.sweepExpiredStorage();
    expect(reloaded.loadPersistedState("edited")?.queuedPrompts).toMatchObject([{ id: "a", text: "edited" }]);
    expect(reloaded.isQueuedReplayBlocked("edited", "a")).toBe(true);
    expect(reloaded.loadPersistedState("expired")).toBeUndefined();
    expect(reloaded.isQueuedReplayBlocked("expired", "a")).toBe(false);
  });

  it("persists an edit to a pending row, without recreating a row another tab removed", () => {
    cacheSet("pr-edit", withRows(row("a")));
    cacheSet("pr-edit", withRows(row("a", { text: "edited" })));
    expect(loadedPending("pr-edit")).toEqual([{ id: "a", text: "edited" }]);
    localStorage.removeItem(`${PENDING_KEY_PREFIX}pr-edit:a`);
    cacheSet("pr-edit", withRows(row("a", { text: "edited again" })));
    expect(pendingKeys("pr-edit")).toEqual([]);
  });

  it("stores a row in place of its own transcript when storage is full", () => {
    persistState("pr-full", withRows());
    leaveRoom(0);
    cacheSet("pr-full", withRows(row("a", { text: "x".repeat(400) })));
    expect(localStorage.getItem(key("pr-full"))).toBeNull();
    expect(loadedIds("pr-full")).toEqual(["a"]);
  });

  it("leaves the stored row as it is when storage refuses an edit, also one another tab saves meanwhile", async () => {
    cacheSet("pr-tabs", withRows(row("a", { text: "deploy" })));
    vi.resetModules();
    const otherTab = await import("./stateCache");
    const loaded = otherTab.loadPersistedState("pr-tabs")!;
    const edited = withRows(row("a", { text: "deploy to staging" }));
    leaveRoom(0);
    cacheSet("pr-tabs", edited);
    expect(loadedPending("pr-tabs")).toEqual([{ id: "a", text: "deploy" }]);
    otherTab.cacheSet("pr-tabs", { ...loaded, queuedPrompts: [row("a", { text: "wait" })] });
    cacheSet("pr-tabs", { ...edited, lastSeq: 2 });
    expect(loadedPending("pr-tabs")).toEqual([{ id: "a", text: "wait" }]);
  });

  it("lets no other tab send or bring back a removed row whose mark has no room", async () => {
    cacheSet("pr-emptied", withRows(row("a", { text: "deploy" })));
    vi.resetModules();
    const otherTab = await import("./stateCache");
    const loaded = otherTab.loadPersistedState("pr-emptied")!;
    leaveRoom(0);
    dropPendingRow("pr-emptied", "a");
    expect(otherTab.isQueuedReplayBlocked("pr-emptied", "a")).toBe(true);
    otherTab.cacheSet("pr-emptied", { ...loaded, queuedPrompts: [row("a", { text: "go" })] });
    expect(loadedIds("pr-emptied") ?? []).toEqual([]);
  });

  it("doesn't bring back a row that another tab settles while an edit makes room", () => {
    const text = "x".repeat(400);
    cacheSet("pr-settled", withRows(row("a", { text })));
    persistState("pr-other", withRows());
    leaveRoom(0);
    const { removeItem } = Storage.prototype;
    vi.spyOn(Storage.prototype, "removeItem").mockImplementationOnce(function (this: Storage, k) {
      removeItem.call(this, k);
      dropPendingRow("pr-settled", "a", text);
    });
    cacheSet("pr-settled", withRows(row("a", { text: text + "!" })));
    expect(localStorage.getItem(key("pr-other"))).toBeNull();
    expect(loadPersistedState("pr-settled")).toMatchObject({ queuedPrompts: [], optimisticRows: [{ id: "a", text }] });
  });

  it("doesn't bring back a row that had no room here once another tab stored and settled it", () => {
    leaveRoom(0);
    cacheSet("pr-late", withRows(row("a")));
    vi.restoreAllMocks();
    writeRow("pr-late", row("a"));
    dropPendingRow("pr-late", "a", "a");
    cacheSet("pr-late", { ...withRows(row("a")), lastSeq: 2 });
    expect(loadPersistedState("pr-late")).toMatchObject({
      queuedPrompts: [],
      optimisticRows: [{ id: "a", text: "a" }],
    });
  });

  it("keeps a waiting row in its transcript once the row's own entry is too old to load", async () => {
    cacheSet("pr-week", withRows(row("a"), row("b")));
    // Another tab edited this one, so its text here is outdated.
    writeRow("pr-week", row("b", { text: "edited" }));
    vi.setSystemTime(T + 8 * DAY_MS);
    persistState("pr-week", withRows(row("a"), row("b")));
    expect(pendingKeys("pr-week")).toEqual(["a", "b"]);
    expect(evictOldestPersistedAcpState("")).toBe(false);
    vi.resetModules();
    const reloaded = await import("./stateCache");
    expect(reloaded.loadPersistedState("pr-week")?.queuedPrompts.map((q) => q.id)).toEqual(["a"]);
  });

  it("migrates pending rows from an older transcript before a flush strips them", () => {
    writeEntry("pr-up", withRows(row("a")), T);
    expect(loadedIds("pr-up")).toEqual(["a"]);
    expect(pendingKeys("pr-up")).toEqual(["a"]);
    persistState("pr-up", withRows(row("a")), T + 1);
    expect(loadedIds("pr-up")).toEqual(["a"]);
  });

  it("keeps a legacy row in the transcript until its own entry is durable", () => {
    writeEntry("pr-full", withRows(row("a")), T);
    const spy = vi.spyOn(Storage.prototype, "setItem").mockImplementation((k) => {
      if (k.startsWith(PENDING_KEY_PREFIX)) throw new DOMException("full", "QuotaExceededError");
    });
    expect(loadedIds("pr-full")).toEqual(["a"]);
    spy.mockRestore();
    expect(pendingKeys("pr-full")).toEqual([]);
    persistState("pr-full", withRows(row("a")), T + 1);
    expect(loadedIds("pr-full")).toEqual(["a"]);
  });

  it("does not adopt a legacy row again once another tab confirmed it", async () => {
    writeEntry("pr-done", withRows(row("a")), T);
    expect(loadedIds("pr-done")).toEqual(["a"]);
    cacheSet("pr-done", withRows(row("a", { pending: false })));
    // A second tab (its own module state) opens before the transcript flush and still sees the legacy copy.
    vi.resetModules();
    const tab2 = await import("./stateCache");
    expect(tab2.loadPersistedState("pr-done")?.queuedPrompts).toEqual([]);
    expect(pendingKeys("pr-done")).toEqual([]);
  });

  it("keeps a row's entry until its terminal mark is stored, so a failed mark is retried", async () => {
    writeEntry("pr-mark", withRows(row("a")), T);
    expect(loadedIds("pr-mark")).toEqual(["a"]);
    const spy = vi.spyOn(Storage.prototype, "setItem").mockImplementation((k) => {
      if (k.startsWith(PENDING_DONE_KEY_PREFIX)) throw new DOMException("full", "QuotaExceededError");
    });
    cacheSet("pr-mark", withRows(row("a", { pending: false })));
    spy.mockRestore();
    expect(pendingKeys("pr-mark")).toEqual(["a"]);
    cacheSet("pr-mark", withRows(row("a", { pending: false })));
    expect(pendingKeys("pr-mark")).toEqual([]);
    vi.resetModules();
    const tab2 = await import("./stateCache");
    expect(tab2.loadPersistedState("pr-mark")?.queuedPrompts).toEqual([]);
  });

  it("retries a pending write that failed on quota", () => {
    const spy = vi.spyOn(Storage.prototype, "setItem").mockImplementationOnce(() => {
      throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
    });
    cacheSet("pr-quota", withRows(row("a")));
    expect(pendingKeys("pr-quota")).toEqual([]);
    cacheSet("pr-quota", withRows(row("a")));
    expect(pendingKeys("pr-quota")).toEqual(["a"]);
    spy.mockRestore();
  });

  const rejection = { id: "rejected-7", text: "again", reason: "", rejectedAt: "" };
  const rejected = { ...withRows(), rejectedPrompts: [rejection] };

  it("evicts a transcript only when a replay or entries of their own can bring everything back", () => {
    const { rejectedPrompts: _none, ...older } = withRows(row("a"));
    writeEntry("pr-row", older);
    // An older dashboard marked the dismissal, and saved the transcript again later.
    localStorage.setItem(UNSENT_KEY_PREFIX + "pr-label:d", JSON.stringify({ savedAt: T - 1, dismissed: true }));
    writeEntry("pr-label", { ...withRows(), dismissedLabels: ["d"] }, T);
    writeEntry("pr-rejected", rejected);
    // Dismissed here, and still reported by the Daemon.
    const notice = { id: "n", severity: "warning", title: "", at: "" } as const;
    writeEntry("pr-notice", { ...withRows(), sessionNotices: [notice], dismissedNoticeIds: ["n"] });
    writeEntry("pr-notice-gone", { ...withRows(), dismissedNoticeIds: ["n"] });
    // Too old to load again, so it holds nothing.
    writeEntry("pr-expired", rejected, Date.now() - 8 * DAY_MS);
    writeEntry("pr-malformed", { queuedPrompts: [null] });
    cacheSet("pr-stored", { ...withRows(row("b")), dismissedLabels: ["d"] });
    flushPersist("pr-stored");
    while (evictOldestPersistedAcpState(""));
    const left = Object.keys(localStorage).filter((k) => k.startsWith(STORAGE_KEY_PREFIX));
    expect(left.sort()).toEqual(["pr-label", "pr-notice", "pr-rejected", "pr-row"].map(key));
    expect(loadPersistedState("pr-stored")).toMatchObject({ queuedPrompts: [{ id: "b" }], dismissedLabels: ["d"] });
  });

  it("keeps a transcript that shows a rejected prompt, and evicts it once Retry is saved", () => {
    persistState("pr-retry", rejected);
    expect(evictOldestPersistedAcpState("")).toBe(false);
    persistState("pr-retry", withRows());
    expect(evictOldestPersistedAcpState("")).toBe(true);
    expect(loadPersistedState("pr-retry")).toBeUndefined();
  });

  it.each([
    ["saves an only copy in", ["race-old"]],
    ["removes, then saves,", ["race-new", "race-old"]],
  ])("takes no other than it must when another tab %s the oldest one meanwhile", (_, left) => {
    writeEntry("race-old", undefined, Date.now() - 2000);
    writeEntry("race-new", undefined, Date.now() - 1000);
    const { getItem } = Storage.prototype;
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(function (this: Storage, k) {
      if (k === key("race-new") && left.length > 1) localStorage.removeItem(key("race-old"));
      else if (k === key("race-new")) writeEntry("race-old", rejected);
      const found = getItem.call(this, k);
      if (found === null && k === key("race-old")) writeEntry("race-old");
      return found;
    });
    expect(evictOldestPersistedAcpState("")).toBe(true);
    expect(Object.keys(localStorage).sort()).toEqual(left.map(key));
  });

  it("keeps an edit that another tab saves while its transcript is evicted", async () => {
    vi.resetModules();
    const otherTab = await import("./stateCache");
    persistState("pr-race", withRows());
    const { removeItem } = Storage.prototype;
    leaveRoom(0);
    // The transcript is read for the last time, and not yet removed.
    vi.spyOn(Storage.prototype, "removeItem").mockImplementationOnce(function (this: Storage, k) {
      otherTab.cacheSet("pr-race", withRows(row("a", { pendingEdit: true })));
      otherTab.flushPersist("pr-race");
      removeItem.call(this, k);
    });
    expect(evictOldestPersistedAcpState("")).toBe(true);
    expect(loadedIds("pr-race")).toEqual(["a"]);
  });

  it("never stores attachment rows, and clearAcpCache removes the entries", () => {
    cacheSet("pr-att", withRows(row("a", { attachments: [{ name: "x" }] }), row("b")));
    expect(pendingKeys("pr-att")).toEqual(["b"]);
    clearAcpCache("pr-att");
    expect(pendingKeys("pr-att")).toEqual([]);
  });
});

describe("eviction on quota (#1345)", () => {
  it("evicts the oldest acp-state entry and retries the write", () => {
    writeEntry("sess-old", undefined, Date.now() - DAY_MS);
    writeEntry("sess-new");
    vi.spyOn(Storage.prototype, "setItem").mockImplementationOnce(() => {
      throw quotaError();
    });
    persistState("sess-current", emptyAcpState());
    expect(localStorage.getItem(key("sess-old"))).toBeNull();
    expect(localStorage.getItem(key("sess-new"))).not.toBeNull();
    expect(localStorage.getItem(CURRENT)).not.toBeNull();
  });

  it("never evicts drafts, unrelated keys, or the key being written", () => {
    localStorage.setItem("acp:draft:sess-old", "draft body");
    localStorage.setItem("aoe-resolved-theme", "themedata");
    writeEntry("sess-current", undefined, Date.now() - 2 * DAY_MS);
    expect(evictOldestPersistedAcpState(CURRENT)).toBe(false);

    writeEntry("sess-old", undefined, Date.now() - DAY_MS);
    expect(evictOldestPersistedAcpState(CURRENT)).toBe(true);
    expect(localStorage.getItem(key("sess-old"))).toBeNull();
    expect(localStorage.getItem("acp:draft:sess-old")).toBe("draft body");
    expect(localStorage.getItem("aoe-resolved-theme")).toBe("themedata");
    expect(localStorage.getItem(CURRENT)).not.toBeNull();
  });
});

describe("persistState (#1833)", () => {
  const readQueue = (id: string) =>
    (JSON.parse(localStorage.getItem(key(id))!) as { state: AcpState }).state.queuedPrompts.map((q) => q.id);

  it("drops attachment-bearing queued rows and writes no base64 bytes", () => {
    const attachments = [{ kind: "image" as const, mimeType: "image/png", dataB64: "QUJDREVG", name: "shot.png" }];
    persistState("strip", {
      ...emptyAcpState(),
      queuedPrompts: [
        { id: "q1", text: "plain text", queuedAt: "t" },
        { id: "q2", text: "with image", queuedAt: "t", attachments },
      ],
    });
    expect(localStorage.getItem(key("strip"))).not.toContain("QUJDREVG");
    expect(readQueue("strip")).toEqual(["q1"]);
  });

  it("drops the optimistic overlay, in-flight prompt ids and restart markers", () => {
    const row = { id: "o1", kind: "user_prompt" as const, text: "x", at: "t" };
    persistState("overlay", {
      ...emptyAcpState(),
      optimisticRows: [row],
      inflightPromptIds: ["o1"],
      restartInFlight: true,
      restartFailure: "Server returned 500.",
      restartFailedStart: true,
      retriedError: "boom",
    });
    const { state } = JSON.parse(localStorage.getItem(key("overlay"))!) as { state: AcpState };
    expect([
      state.optimisticRows,
      state.inflightPromptIds,
      state.restartInFlight,
      state.restartFailure,
      state.restartFailedStart,
      state.retriedError,
    ]).toEqual([[], [], false, null, false, null]);
  });

  it("does not store an unresolved removal, also when nothing else is dropped", () => {
    persistState("removal", { ...emptyAcpState(), unresolvedRemovals: ["q1"] });
    const { state } = JSON.parse(localStorage.getItem(key("removal"))!) as { state: AcpState };
    expect(state.unresolvedRemovals).toEqual([]);
  });
});

describe("Not sent and Not confirmed rows", () => {
  const server = (id: string, kind: ActivityRow["kind"] = "message"): ActivityRow => ({
    id,
    kind,
    text: id,
    at: "2026-12-16T10:00:00.000Z",
  });
  const labelled = (id: string, label: "notSent" | "unconfirmed", extra: Partial<ActivityRow> = {}): ActivityRow => ({
    id,
    kind: "user_prompt",
    text: `text of ${id}`,
    at: "2026-12-16T10:01:00.000Z",
    afterId: "a1",
    [label]: true,
    ...extra,
  });
  const withOptimistic = (rows: ActivityRow[], activity: ActivityRow[] = [server("a1")]): AcpState => ({
    ...emptyAcpState(),
    activity,
    optimisticRows: rows,
  });
  const reload = async () => {
    vi.resetModules();
    return import("./stateCache");
  };
  const file = (name: string) => ({
    id: name,
    kind: "image" as const,
    mimeType: "image/png",
    name,
    size: 3,
    url: "data:",
  });
  afterEach(() => clearAcpCache());

  it.each(["notSent", "unconfirmed"] as const)(
    "keeps a %s row across a reload with its text, label and anchor, and says how many attachments weren't kept",
    async (label) => {
      cacheSet(
        "labelled-reload",
        withOptimistic([labelled("p1", label, { attachments: [file("a.png"), file("b.png")] })]),
      );
      const reloaded = await reload();
      const rows = reloaded.loadPersistedState("labelled-reload")?.optimisticRows;
      expect(rows).toEqual([
        {
          id: "p1",
          kind: "user_prompt",
          text: "text of p1",
          at: "2026-12-16T10:01:00.000Z",
          afterId: "a1",
          [label]: true,
          attachmentsNotKept: 2,
        },
      ]);
    },
  );

  it("stores a Not sent row in place of saved transcripts when storage is full", async () => {
    for (const id of ["old-1", "old-2"]) persistState(id, emptyAcpState());
    leaveRoom(0);
    const text = "x".repeat(localStorage.getItem(key("old-1"))!.length);
    cacheSet("labelled-full", withOptimistic([labelled("p1", "notSent", { text })]));
    expect((await reload()).loadPersistedState("labelled-full")?.optimisticRows).toMatchObject([{ id: "p1", text }]);
  });

  /** A page whose waiting prompt "p1" was refused while storage was full, so that only its first entry has the text. */
  async function refusedInFullStorage(id: string) {
    const page = await reload();
    const waiting = { id: "p1", text: "deploy", queuedAt: "2026-12-16T10:00:00.000Z", pending: true };
    page.cacheSet(id, { ...emptyAcpState(), queuedPrompts: [waiting] });
    const queued = await reload();
    queued.loadPersistedState(id);
    leaveRoom(0);
    page.cacheSet(id, emptyAcpState());
    // Its last edit doesn't fit, so the text saved before stays.
    page.dropPendingRow(id, "p1", "x".repeat(400));
    // Now the mark of its removal would fit.
    page.cacheSet(id, withOptimistic([]));
    return { page, queued };
  }

  const textsAfterReload = async (id: string) =>
    (await reload()).loadPersistedState(id)?.optimisticRows.map((r) => r.text) ?? [];

  it("doesn't bring back a Not sent row that another tab dismisses while its entry makes room", async () => {
    const { page } = await refusedInFullStorage("ns-gone");
    vi.restoreAllMocks();
    persistState("ns-other", emptyAcpState());
    leaveRoom(0);
    const { removeItem } = Storage.prototype;
    vi.spyOn(Storage.prototype, "removeItem").mockImplementation(function (this: Storage, k) {
      removeItem.call(this, k);
      if (k === key("ns-other")) releaseUnsentText("ns-gone", "p1");
    });
    const refused = withOptimistic([labelled("p1", "notSent", { text: "deploy" })]);
    page.cacheSet("ns-gone", refused);
    expect(localStorage.getItem(key("ns-other"))).toBeNull();
    page.cacheSet("ns-gone", { ...refused, lastSeq: 2 });
    expect(await textsAfterReload("ns-gone")).toEqual([]);
  });

  it.each([
    ["dismissed here", []],
    ["dismissed later", []],
    ["landed", []],
    ["stored", ["deploy"]],
    ["removed", ["deploy"]],
  ])("keeps a refused waiting prompt's text in full storage unless it is gone: %s", async (how, left) => {
    const id = how.replace(" ", "-");
    const { page, queued } = await refusedInFullStorage(id);
    const refused = withOptimistic([labelled("p1", "notSent", { text: "deploy" })]);
    if (how !== "landed") page.cacheSet(id, refused);
    const other = await reload();
    const loaded = other.loadPersistedState(id)!;
    expect(loaded).toMatchObject({ queuedPrompts: [], optimisticRows: [{ id: "p1", text: "deploy", notSent: true }] });
    if (how === "dismissed here") page.cacheSet(id, withOptimistic([]));
    if (how === "dismissed later") other.cacheSet(id, { ...loaded, optimisticRows: [] });
    if (how === "landed") page.cacheSet(id, withOptimistic([], [server("p1", "user_prompt")]));
    // Another tab still shows it as waiting.
    if (how === "removed") queued.dropPendingRow(id, "p1");
    if (how === "dismissed later" || how === "stored") {
      vi.restoreAllMocks();
      // With room again, this tab stores its row, but brings back none that another tab dismissed.
      page.cacheSet(id, { ...refused, lastSeq: 2 });
    }
    if (how !== "removed") expect(localStorage.getItem(`${PENDING_KEY_PREFIX}${id}:p1`) ?? "").not.toContain("deploy");
    expect(await textsAfterReload(id)).toEqual(left);
  });

  it("drops a dismissed row's copy, so a reload doesn't bring it back", async () => {
    cacheSet("labelled-dismissed", withOptimistic([labelled("p1", "notSent"), labelled("p2", "unconfirmed")]));
    cacheSet("labelled-dismissed", withOptimistic([labelled("p2", "unconfirmed")]));
    const reloaded = await reload();
    expect(reloaded.loadPersistedState("labelled-dismissed")?.optimisticRows.map((r) => r.id)).toEqual(["p2"]);
  });

  it("keeps a row's copy through a history reset, so a reload still shows it", async () => {
    const before = withOptimistic([labelled("p1", "notSent")]);
    cacheSet("labelled-reset", before);
    cacheSet("labelled-reset", reducer(before, { kind: "reset" }));
    expect(localStorage.getItem("aoe:acp-unsent:v1:labelled-reset:p1")).not.toBeNull();
    const reloaded = await reload();
    expect(reloaded.loadPersistedState("labelled-reset")?.optimisticRows.map((r) => r.id)).toEqual(["p1"]);
  });

  it("removes a dismissed row's copy on the next sync when the first removal throws", async () => {
    const key = "aoe:acp-unsent:v1:labelled-retry:p1";
    cacheSet("labelled-retry", withOptimistic([labelled("p1", "notSent"), labelled("p2", "unconfirmed")]));
    const remove = Storage.prototype.removeItem;
    const spy = vi.spyOn(Storage.prototype, "removeItem").mockImplementation(function (this: Storage, k: string) {
      if (k === key && spy.mock.calls.filter(([c]) => c === key).length === 1) throw new Error("storage busy");
      remove.call(this, k);
    });
    cacheSet("labelled-retry", withOptimistic([labelled("p2", "unconfirmed")]));
    expect(localStorage.getItem(key)).not.toBeNull();
    cacheSet("labelled-retry", withOptimistic([labelled("p2", "unconfirmed")]));
    spy.mockRestore();
    expect(localStorage.getItem(key)).toBeNull();
    const reloaded = await reload();
    expect(reloaded.loadPersistedState("labelled-retry")?.optimisticRows.map((r) => r.id)).toEqual(["p2"]);
  });

  it("drops a Not confirmed row and its copy on a reload once its server row is in the transcript", async () => {
    cacheSet("labelled-landed", withOptimistic([labelled("p1", "unconfirmed")]));
    writeEntry("labelled-landed", {
      ...emptyAcpState(),
      lastSeq: 9,
      activity: [server("a1"), server("p1", "user_prompt")],
    } as unknown as Record<string, unknown>);
    const reloaded = await reload();
    expect(reloaded.loadPersistedState("labelled-landed")?.optimisticRows).toEqual([]);
    expect(localStorage.getItem("aoe:acp-unsent:v1:labelled-landed:p1")).toBeNull();
  });

  it("keeps a Not sent label from before the Daemon stored failures, for its remaining retention or until a retry", async () => {
    const id = "pre-upgrade";
    const entry = `aoe:acp-unsent:v1:${id}:p1`;
    const savedAt = Date.now() - 6 * DAY_MS;
    const { dismissedLabels: _new, ...old } = emptyAcpState();
    const write = () => {
      localStorage.setItem(entry, JSON.stringify({ savedAt, row: labelled("p1", "notSent") }));
      writeEntry(id, { ...old, lastSeq: 9, activity: [server("a1"), server("p1", "user_prompt")] });
    };
    const landedAgain = (state: AcpState, promptSeq: number) =>
      reducer(state, { kind: "transcript_patch", row: { ...server("p1", "user_prompt"), promptSeq } });

    write();
    const upgraded = await reload();
    const loaded = upgraded.loadPersistedState(id)!;
    const refetched = landedAgain(loaded, 5);
    expect(refetched.optimisticRows).toMatchObject([{ id: "p1", notSent: true }]);
    upgraded.cacheSet(id, refetched);
    expect(JSON.parse(localStorage.getItem(entry)!).savedAt).toBe(savedAt);
    upgraded.cacheSet(id, landedAgain(refetched, 12));
    expect(localStorage.getItem(entry)).toBeNull();

    // Dismiss on the shown row names the browser's label, whose attempt is the cached cursor, not the replayed one.
    write();
    const reopened = await reload();
    const replayed = landedAgain(reopened.loadPersistedState(id)!, 5);
    const shown = withOptimisticRows(replayed.activity, replayed.activity, replayed.optimisticRows).find(
      (r) => r.id === "p1",
    )!;
    expect(shown).toMatchObject({ notSent: true, promptSeq: 5, browserLabel: 9 });
    const dismissed = reducer(replayed, {
      kind: "dismiss_labelled_prompt",
      id: "p1",
      attempt: shown.promptSeq,
      browserLabel: shown.browserLabel,
    });
    expect(dismissed.optimisticRows).toEqual([]);
    reopened.cacheSet(id, dismissed);
    reopened.flushPersist();
    expect(localStorage.getItem(entry)).toBeNull();
    expect((await reload()).loadPersistedState(id)?.optimisticRows).toEqual([]);
    reopened.clearAcpCache();

    write();
    vi.useFakeTimers({ now: savedAt + 7 * DAY_MS + 1 });
    try {
      expect((await reload()).loadPersistedState(id)?.optimisticRows).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
    upgraded.clearAcpCache();
  });

  it.each([
    ["learned on load", [server("a1"), server("p1", "user_prompt")]],
    ["learned when its prompt lands", [server("a1")]],
  ])(
    "keeps the attempt of an old Not sent label, %s, so a retry clears it after the transcript is evicted",
    async (_when, activity) => {
      const id = "bound-label";
      const entry = `aoe:acp-unsent:v1:${id}:p1`;
      const savedAt = Date.now() - 6 * DAY_MS;
      const landed = (state: AcpState, promptSeq: number) =>
        reducer(state, { kind: "transcript_patch", row: { ...server("p1", "user_prompt"), promptSeq } });
      localStorage.setItem(entry, JSON.stringify({ savedAt, row: labelled("p1", "notSent") }));
      writeEntry(id, { ...emptyAcpState(), lastSeq: 9, activity } as unknown as Record<string, unknown>);
      const first = await reload();
      first.cacheSet(id, landed(first.loadPersistedState(id)!, 5));
      expect(JSON.parse(localStorage.getItem(entry)!).savedAt).toBe(savedAt);
      first.flushPersist();
      localStorage.removeItem(`aoe:acp-state:v1:${id}`);

      const reopened = await reload();
      const loaded = reopened.loadPersistedState(id)!;
      expect(loaded.optimisticRows).toMatchObject([{ id: "p1", notSent: true }]);
      expect(landed(loaded, 12).optimisticRows).toEqual([]);
      first.clearAcpCache();
    },
  );

  it("doesn't store a label again for its attempt after another tab dismissed it", async () => {
    const entry = "aoe:acp-unsent:v1:bound-gone:p1";
    localStorage.setItem(entry, JSON.stringify({ savedAt: Date.now(), row: labelled("p1", "notSent") }));
    const tab = await reload();
    const loaded = tab.loadPersistedState("bound-gone")!;
    localStorage.removeItem(entry);
    const row = { ...server("p1", "user_prompt"), promptSeq: 5 };
    tab.cacheSet("bound-gone", reducer(loaded, { kind: "transcript_patch", row }));
    expect(localStorage.getItem(entry)).toBeNull();
    tab.clearAcpCache();
  });

  it("keeps the newest 20 rows of a Session", async () => {
    const rows = Array.from({ length: 21 }, (_, i) =>
      labelled(`p${i}`, "notSent", { at: `2026-12-16T10:${String(10 + i).padStart(2, "0")}:00.000Z` }),
    );
    cacheSet("labelled-cap", withOptimistic(rows));
    const reloaded = await reload();
    const kept = reloaded.loadPersistedState("labelled-cap")?.optimisticRows.map((r) => r.id);
    expect(kept).toEqual(rows.slice(1).map((r) => r.id));
  });

  it("keeps a dismissed label away across a reload after another tab saved over the state, or once it is evicted", async () => {
    const before = withOptimistic([], [server("a1"), { ...server("p1", "user_prompt"), promptSeq: 4, notSent: true }]);
    const dismissed = reducer(before, { kind: "dismiss_labelled_prompt", id: "p1", attempt: 4 });
    for (const other of [true, false]) {
      cacheSet("dismissed", before);
      cacheSet("dismissed", dismissed);
      if (other) writeEntry("dismissed", before as unknown as Record<string, unknown>);
      const reloaded = await reload();
      expect(reloaded.loadPersistedState("dismissed")?.dismissedLabels).toEqual(["p1@4"]);
      reloaded.clearAcpCache("dismissed");
      expect(reloaded.loadPersistedState("dismissed")).toBeUndefined();
      clearAcpCache("dismissed");
    }
  });

  it("keeps a failed retry's label across a reload when Dismiss was clicked on the attempt before", async () => {
    const retried = withOptimistic([], [server("a1"), { ...server("p1", "user_prompt"), promptSeq: 9, notSent: true }]);
    cacheSet("retried", retried);
    cacheSet("retried", reducer(retried, { kind: "dismiss_labelled_prompt", id: "p1", attempt: 4 }));
    const reloaded = await reload();
    expect(reloaded.loadPersistedState("retried")?.dismissedLabels ?? []).toEqual([]);
    reloaded.clearAcpCache("retried");
    clearAcpCache("retried");
  });

  it("stores a dismissal on the next sync when the first write finds storage full", async () => {
    const before = withOptimistic([], [server("a1"), { ...server("p1", "user_prompt"), promptSeq: 4, notSent: true }]);
    const dismissed = reducer(before, { kind: "dismiss_labelled_prompt", id: "p1", attempt: 4 });
    cacheSet("dismissed-full", before);
    const spy = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw quotaError();
    });
    cacheSet("dismissed-full", dismissed);
    spy.mockRestore();
    expect((await reload()).loadPersistedState("dismissed-full")?.dismissedLabels ?? []).toEqual([]);
    cacheSet("dismissed-full", { ...dismissed, lastSeq: 1 });
    expect((await reload()).loadPersistedState("dismissed-full")?.dismissedLabels).toEqual(["p1@4"]);
  });

  it("keeps a dismissal as long as the last saved transcript, also when that is evicted", async () => {
    const before = withOptimistic([], [server("a1"), { ...server("p1", "user_prompt"), promptSeq: 4, notSent: true }]);
    const dismissed = reducer(before, { kind: "dismiss_labelled_prompt", id: "p1", attempt: 4 });
    vi.useFakeTimers();
    try {
      cacheSet("dismissed-used", dismissed);
      vi.advanceTimersByTime(6 * DAY_MS);
      cacheSet("dismissed-used", { ...dismissed, lastSeq: 5 });
      flushPersist();
      expect(evictOldestPersistedAcpState("")).toBe(true);
      vi.advanceTimersByTime(2 * DAY_MS);
      const reloaded = await reload();
      reloaded.sweepExpiredStorage();
      expect(reloaded.loadPersistedState("dismissed-used")?.dismissedLabels).toEqual(["p1@4"]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps a dismissal when another tab drops its Not sent row later", async () => {
    const landed = withOptimistic([], [server("a1"), { ...server("p1", "user_prompt"), promptSeq: 4, notSent: true }]);
    cacheSet("two-tabs", withOptimistic([labelled("p1", "notSent")]));
    const otherTab = await reload();
    expect(otherTab.loadPersistedState("two-tabs")?.optimisticRows).toHaveLength(1);
    cacheSet("two-tabs", landed);
    cacheSet("two-tabs", reducer(landed, { kind: "dismiss_labelled_prompt", id: "p1", attempt: 4 }));
    otherTab.cacheSet("two-tabs", landed);
    expect((await reload()).loadPersistedState("two-tabs")?.dismissedLabels).toEqual(["p1@4"]);
    otherTab.clearAcpCache();
  });

  it("keeps a dismissal of a prompt id with a colon through the sweep, and removes it only with its own Session", async () => {
    for (const sid of ["colon", "colon:b"]) {
      const before = withOptimistic([], [{ ...server("api:p:1", "user_prompt"), promptSeq: 4, notSent: true }]);
      cacheSet(sid, reducer(before, { kind: "dismiss_labelled_prompt", id: "api:p:1", attempt: 4 }));
      flushPersist();
      localStorage.removeItem(`aoe:acp-state:v1:${sid}`);
    }
    const swept = async (listed: string[]) => {
      (await reload()).sweepOrphanAcpState(new Set(listed));
      const cache = await reload();
      return ["colon", "colon:b"].map((sid) => cache.loadPersistedState(sid)?.dismissedLabels ?? []);
    };
    expect(await swept(["colon", "colon:b"])).toEqual([["api:p:1@4"], ["api:p:1@4"]]);
    expect(await swept(["colon:b"])).toEqual([[], ["api:p:1@4"]]);
    expect(await swept([])).toEqual([[], []]);
  });

  it("sweeps a gone Session's keys of each kind, alone or together, and keeps a listed one's", async () => {
    const kinds = [
      "acp-state",
      "acp-scroll",
      "acp-pending",
      "acp-pending-done",
      "acp-unsent",

      "acp-queue-clear",
    ];
    const key = (kind: string, id: string) => `aoe:${kind}:v1:${id}${kinds.indexOf(kind) < 2 ? "" : ":r1"}`;
    const kept = kinds.map((k) => key(k, "sweep:kept"));
    // One gone Session per kind, so a sweep that finds Sessions through only some kinds leaves the others.
    const gone = [...kinds.map((k) => key(k, "sweep:all")), ...kinds.map((k) => key(k, `sweep:only-${k}`))];
    for (const k of [...kept, ...gone]) localStorage.setItem(k, "{}");
    (await reload()).sweepOrphanAcpState(new Set(["sweep:kept"]));
    expect(kept.filter((k) => localStorage.getItem(k) === null)).toEqual([]);
    expect(gone.filter((k) => localStorage.getItem(k) !== null)).toEqual([]);
  });

  it("doesn't write a row past the cap again on later saves", () => {
    const rows = Array.from({ length: 21 }, (_, i) =>
      labelled(`p${i}`, "notSent", { at: `2026-12-16T10:${String(10 + i).padStart(2, "0")}:00.000Z` }),
    );
    cacheSet("labelled-capped", withOptimistic(rows));
    const capped = "aoe:acp-unsent:v1:labelled-capped:p0";
    expect(localStorage.getItem(capped)).toBeNull();
    const set = vi.spyOn(Storage.prototype, "setItem");
    const remove = vi.spyOn(Storage.prototype, "removeItem");
    for (let i = 0; i < 5; i++) cacheSet("labelled-capped", withOptimistic(rows, [server("a1"), server(`b${i}`)]));
    const touched = [...set.mock.calls, ...remove.mock.calls].filter(([k]) => String(k).startsWith("aoe:acp-unsent:"));
    set.mockRestore();
    remove.mockRestore();
    expect(touched).toEqual([]);
  });

  it("leaves a row another tab stored", () => {
    const stored = labelled("theirs", "notSent");
    localStorage.setItem(
      "aoe:acp-unsent:v1:labelled-other:theirs",
      JSON.stringify({ savedAt: Date.now(), row: stored }),
    );
    cacheSet("labelled-other", withOptimistic([labelled("mine", "notSent")]));
    cacheSet("labelled-other", withOptimistic([]));
    expect(localStorage.getItem("aoe:acp-unsent:v1:labelled-other:theirs")).not.toBeNull();
    expect(localStorage.getItem("aoe:acp-unsent:v1:labelled-other:mine")).toBeNull();
  });
});
