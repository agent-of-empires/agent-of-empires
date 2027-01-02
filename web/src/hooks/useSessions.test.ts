// @vitest-environment jsdom

import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest";

import { useSessions, type StopRequest } from "./useSessions";
import * as api from "../lib/api";
import { onDaemonChanged, setServerDown } from "../lib/connectionState";
import { restoreSessions } from "../lib/trashActions";
import type { SessionResponse } from "../lib/types";

describe("useSessions / pushed status", () => {
  afterEach(() => vi.restoreAllMocks());

  function mountWithReads() {
    const resolvers: ((value: api.SessionsEnvelope | null) => void)[] = [];
    vi.spyOn(api, "fetchSessions").mockImplementation(() => new Promise((r) => resolvers.push(r)));
    const row = (id: string, status: SessionResponse["status"], title = id) =>
      ({ id, status, title }) as SessionResponse;
    const envelope = (rows: SessionResponse[], revision: bigint, epoch = "boot"): api.SessionsEnvelope => ({
      sessions: rows,
      workspace_ordering: [],
      cursor: { epoch, revision },
    });
    return { resolvers, row, envelope, ...renderHook(() => useSessions()) };
  }

  const cursor = (revision: bigint, epoch = "boot") => ({ epoch, revision });

  it.each([
    { name: "a read from a new Daemon epoch, with no disconnect between", epoch: "boot-2", changed: 1 },
    { name: "a newer read of the same epoch", epoch: "boot", changed: 0 },
  ])("signals a Daemon change for $name", async ({ epoch, changed }) => {
    // An earlier failed read may have left the flag down, which would make the first read a reconnect.
    setServerDown(false);
    const seen = vi.fn();
    onTestFinished(onDaemonChanged(seen));
    const { result, resolvers, row, envelope } = mountWithReads();
    await act(async () => resolvers[0]!(envelope([row("a", "Running")], 1n)));
    expect(seen).not.toHaveBeenCalled();
    act(() => result.current.refresh());
    await act(async () => resolvers[1]!(envelope([row("a", "Running")], 2n, epoch)));
    expect(seen).toHaveBeenCalledTimes(changed);
  });

  it("ranks a pushed Idle move by the Daemon's stamp, through a delayed older list read", async () => {
    // Far from the browser clock, which the push must not use.
    const idleAt = "2000-01-01T12:00:00Z";
    const { result, resolvers, row, envelope } = mountWithReads();
    await act(async () => resolvers[0]!(envelope([row("a", "Running")], 1n)));
    act(() => result.current.refresh());
    act(() => result.current.applyPushedStatus("a", "Idle", cursor(2n), idleAt));
    const a = () => result.current.sessions.find((s) => s.id === "a");
    expect(a()).toMatchObject({ status: "Idle", last_idle_at: idleAt });
    await act(async () => resolvers[1]!(envelope([row("a", "Running")], 1n)));
    expect(a()).toMatchObject({ status: "Idle", last_idle_at: idleAt });
    // A read that covers the push takes over with the same stamp.
    act(() => result.current.refresh());
    await act(async () => resolvers[2]!(envelope([{ ...row("a", "Idle"), last_idle_at: idleAt }], 2n)));
    expect(a()).toMatchObject({ status: "Idle", last_idle_at: idleAt });
  });

  it("keeps a later Idle stamp a mutation installed over a delayed frame's earlier one", async () => {
    const { result, resolvers, row, envelope } = mountWithReads();
    await act(async () => resolvers[0]!(envelope([row("a", "Running")], 1n)));
    // A mutation answer keeps the row's cursor floor; the later frame below still applies.
    act(() => result.current.applySession({ ...row("a", "Idle"), last_idle_at: "2000-01-01T12:03:00Z" }));
    act(() => result.current.applyPushedStatus("a", "Running", cursor(2n), "2000-01-01T12:01:00Z"));
    expect(result.current.sessions.find((s) => s.id === "a")?.last_idle_at).toBe("2000-01-01T12:03:00Z");
  });

  it("only observes a durable Stop from a current full worker row, never optimism or superseded reads", async () => {
    const { result, resolvers, row, envelope } = mountWithReads();
    const running = { ...row("a", "Running"), acp_worker_state: "running" as const };
    const stopped = { ...row("a", "Stopped"), acp_worker_state: "absent" as const };
    await act(async () => resolvers[0]!(envelope([running], 3n)));
    expect(result.current.stoppedById.a).toBe(false);
    act(() => result.current.setSessionStatus("a", "Stopped"));
    expect(result.current.sessions[0]?.status).toBe("Stopped");
    expect(result.current.stoppedById.a).toBe(false);
    act(() => result.current.setSessionStatus("a", "Error"));
    expect(result.current.stoppedById.a).toBe(false);
    // A delayed Stop answer from before the running row cannot retire the current worker.
    act(() => result.current.applySessionMutation({ session: stopped, cursor: cursor(2n) }));
    expect(result.current.stoppedById.a).toBe(false);
    act(() => result.current.applyPushedStatus("a", "Stopped", cursor(4n)));
    expect(result.current.stoppedById.a).toBeUndefined();
    act(() => result.current.refresh());
    await act(async () => resolvers[1]!(envelope([running], 3n)));
    expect(result.current.stoppedById.a).toBeUndefined();
    act(() => result.current.refresh());
    await act(async () => resolvers[2]!(envelope([{ ...stopped, acp_worker_state: "stopping" }], 4n)));
    expect(result.current.stoppedById.a).toBeUndefined();
    act(() => result.current.refresh());
    await act(async () => resolvers[3]!(envelope([stopped], 5n)));
    expect(result.current.stoppedById.a).toBe(true);
    act(() => result.current.refresh());
    await act(async () => resolvers[4]!(envelope([running], 6n)));
    act(() => result.current.applySessionMutation({ session: stopped, cursor: cursor(5n) }));
    expect(result.current.stoppedById.a).toBe(false);
  });

  it("confirms only the matching Stop attempt whose versioned absent worker row survives admission", async () => {
    const { result, resolvers, row, envelope } = mountWithReads();
    const starting = { ...row("a", "Stopped"), acp_worker_state: "resuming" as const };
    const stopped = { ...row("a", "Stopped"), acp_worker_state: "absent" as const };
    await act(async () => resolvers[0]!(envelope([starting], 1n)));
    let first!: StopRequest;
    let second!: StopRequest;
    act(() => {
      first = result.current.beginStopAttempt("a");
      second = result.current.beginStopAttempt("a");
    });
    act(() => result.current.completeStopAttempt("a", first, { session: stopped, cursor: cursor(2n) }));
    expect(result.current.stopAttemptsById.a?.confirmed).toBe(false);
    act(() => result.current.completeStopAttempt("a", second, null));
    expect(result.current.stopAttemptsById.a?.confirmed).toBe(false);
    act(() => result.current.completeStopAttempt("a", second, { session: stopped, cursor: cursor(3n) }));
    expect(result.current.stopAttemptsById.a).toEqual({ id: second.id, runtimeEpoch: "boot", confirmed: true });
    expect(result.current.stoppedById.a).toBe(true);
    act(() => result.current.refresh());
    await act(async () => resolvers[1]!(envelope([starting], 1n, "new-boot")));
    expect(result.current.stopAttemptsById.a).toBeUndefined();
    act(() => result.current.completeStopAttempt("a", second, { session: stopped, cursor: cursor(5n) }));
    expect(result.current.stoppedById.a).toBeUndefined();
    expect(result.current.stopAttemptsById.a).toBeUndefined();
  });

  it("accepts a covering stopped row only for the same lifecycle generation", async () => {
    const { result, resolvers, row, envelope } = mountWithReads();
    const starting = {
      ...row("a", "Stopped"),
      acp_worker_state: "resuming" as const,
      lifecycle_generation: 1,
      profile: "default",
      created_at: "2026-01-01T00:00:00Z",
    };
    const stopped = { ...starting, acp_worker_state: "absent" as const, lifecycle_generation: 2 };
    await act(async () => resolvers[0]!(envelope([starting], 1n)));
    let attempt!: StopRequest;
    act(() => {
      attempt = result.current.beginStopAttempt("a");
      result.current.refresh();
    });
    await act(async () => resolvers[1]!(envelope([stopped], 4n)));
    act(() => result.current.completeStopAttempt("a", attempt, { session: stopped, cursor: cursor(3n) }));
    expect(result.current.stopAttemptsById.a?.confirmed).toBe(true);
    act(() => {
      attempt = result.current.beginStopAttempt("a");
      result.current.refresh();
    });
    await act(async () => resolvers[2]!(envelope([{ ...stopped, lifecycle_generation: 4 }], 6n)));
    act(() =>
      result.current.completeStopAttempt("a", attempt, {
        session: { ...stopped, lifecycle_generation: 3 },
        cursor: cursor(5n),
      }),
    );
    expect(result.current.stopAttemptsById.a).toMatchObject({
      id: attempt.id,
      confirmed: false,
      settled: { kind: "superseded", receipt: { generation: 3, cursor: cursor(5n) } },
    });
  });

  it.each([
    "same",
    "generation",
    "identity",
    "profile",
    "unknown",
    "running",
    "epoch",
    "newer-attempt",
    "refused",
  ] as const)("rechecks only a covered matching Stop receipt after a newer status push: %s", async (change) => {
    const { result, resolvers, row, envelope } = mountWithReads();
    const starting = {
      ...row("a", "Stopped"),
      acp_worker_state: "resuming" as const,
      lifecycle_generation: 1,
      profile: "default",
      created_at: "2026-01-01T00:00:00Z",
    };
    const stopped = { ...starting, acp_worker_state: "absent" as const, lifecycle_generation: 2 };
    await act(async () => resolvers[0]!(envelope([starting], 1n)));
    let attempt!: StopRequest;
    act(() => {
      attempt = result.current.beginStopAttempt("a");
      result.current.applyPushedStatus("a", "Stopped", cursor(4n));
    });
    act(() => result.current.completeStopAttempt("a", attempt, { session: stopped, cursor: cursor(2n) }));
    expect(result.current.stopAttemptsById.a?.confirmed).toBe(false);
    // A full row before the push cannot spend the receipt.
    act(() => result.current.refresh());
    await act(async () => resolvers[1]!(envelope([stopped], 3n)));
    expect(result.current.stopAttemptsById.a?.confirmed).toBe(false);
    if (change === "newer-attempt") {
      act(() => result.current.beginStopAttempt("a"));
    } else if (change === "refused") {
      act(() => result.current.refuseStopAttempt("a", attempt));
    }
    const covering =
      change === "generation"
        ? { ...stopped, lifecycle_generation: 3 }
        : change === "identity"
          ? { ...stopped, created_at: "2026-02-01T00:00:00Z" }
          : change === "profile"
            ? { ...stopped, profile: "other" }
            : change === "unknown"
              ? { ...stopped, acp_worker_state: "stopping" as const }
              : change === "running"
                ? { ...stopped, status: "Running" as const }
                : stopped;
    act(() => result.current.refresh());
    await act(async () => resolvers[2]!(envelope([covering], 5n, change === "epoch" ? "new-boot" : "boot")));
    if (change === "same") {
      expect(result.current.stopAttemptsById.a).toEqual({ id: attempt.id, runtimeEpoch: "boot", confirmed: true });
      act(() => result.current.completeStopAttempt("a", attempt, { session: stopped, cursor: cursor(2n) }));
      expect(result.current.stopAttemptsById.a?.confirmed).toBe(true);
    } else {
      expect(result.current.stopAttemptsById.a?.confirmed).not.toBe(true);
      if (["generation", "identity", "profile", "running"].includes(change)) {
        expect(result.current.stopAttemptsById.a).toMatchObject({
          id: attempt.id,
          confirmed: false,
          settled: { kind: "superseded", receipt: { generation: 2, cursor: cursor(2n) } },
        });
        const settled = result.current.stopAttemptsById.a;
        act(() => result.current.completeStopAttempt("a", attempt, { session: stopped, cursor: cursor(2n) }));
        act(() => result.current.refuseStopAttempt("a", attempt));
        expect(result.current.stopAttemptsById.a).toEqual(settled);
      } else if (change === "epoch") {
        expect(result.current.stopAttemptsById.a).toBeUndefined();
      } else if (change === "refused") {
        expect(result.current.stopAttemptsById.a).toEqual({
          id: attempt.id,
          runtimeEpoch: "boot",
          confirmed: false,
          settled: { kind: "refused" },
        });
      }
      if (change === "newer-attempt") expect(result.current.stopAttemptsById.a!.id).toBeGreaterThan(attempt.id);
      if (change === "running" || change === "unknown") {
        act(() => result.current.refresh());
        await act(async () => resolvers[3]!(envelope([stopped], 6n)));
        if (change === "unknown") expect(result.current.stopAttemptsById.a?.confirmed).toBe(true);
        else expect(result.current.stopAttemptsById.a?.settled?.kind).toBe("superseded");
      }
    }
  });

  it.each(["running", "unknown", "profile", "identity", "missing-identity"] as const)(
    "settles a successful Stop when a covering row beats its response: %s",
    async (change) => {
      const { result, resolvers, row, envelope } = mountWithReads();
      const stopped = {
        ...row("a", "Stopped"),
        acp_worker_state: "absent" as const,
        lifecycle_generation: 2,
        created_at: "2026-01-01T00:00:00Z",
        profile: "default",
      };
      await act(async () => resolvers[0]!(envelope([{ ...stopped, lifecycle_generation: 1 }], 1n)));
      let attempt!: StopRequest;
      act(() => {
        attempt = result.current.beginStopAttempt("a");
        result.current.refresh();
      });
      const covering =
        change === "running"
          ? { ...stopped, status: "Running" as const }
          : change === "unknown"
            ? { ...stopped, acp_worker_state: "stopping" as const }
            : change === "profile"
              ? { ...stopped, profile: "new" }
              : change === "identity"
                ? { ...stopped, created_at: "2026-02-01T00:00:00Z" }
                : { ...stopped, created_at: "" };
      await act(async () => resolvers[1]!(envelope([covering], 4n)));
      act(() => result.current.completeStopAttempt("a", attempt, { session: stopped, cursor: cursor(3n) }));
      if (change === "unknown" || change === "missing-identity") {
        expect(result.current.stopAttemptsById.a?.receipt?.generation).toBe(2);
        expect(result.current.stopAttemptsById.a?.confirmed).toBe(false);
        act(() => result.current.refresh());
        await act(async () => resolvers[2]!(envelope([stopped], 5n)));
        expect(result.current.stopAttemptsById.a?.confirmed).toBe(true);
      } else {
        expect(result.current.stopAttemptsById.a).toMatchObject({
          id: attempt.id,
          confirmed: false,
          settled: { kind: "superseded", receipt: { generation: 2, cursor: cursor(3n) } },
        });
      }
    },
  );

  it.each(["pin-before-late", "late-before-pin", "same-stop", "unknown", "newer-refusal"] as const)(
    "does not rewind the accepted row cursor or prove a Stop from a legacy metadata response: %s",
    async (order) => {
      const { result, resolvers, row, envelope } = mountWithReads();
      const stopped = {
        ...row("a", "Stopped"),
        acp_worker_state: "absent" as const,
        lifecycle_generation: 2,
        created_at: "2026-01-01T00:00:00Z",
        profile: "default",
      };
      const running = {
        ...stopped,
        status: "Running" as const,
        acp_worker_state: "running" as const,
        lifecycle_generation: 3,
      };
      const covering = order === "same-stop" ? stopped : running;
      await act(async () => resolvers[0]!(envelope([{ ...stopped, lifecycle_generation: 1 }], 1n)));
      let attempt!: StopRequest;
      act(() => {
        attempt = result.current.beginStopAttempt("a");
        result.current.refresh();
      });
      await act(async () => resolvers[1]!(envelope([covering], 4n)));
      const late = () =>
        result.current.completeStopAttempt(
          "a",
          attempt,
          order === "unknown" ? null : { session: stopped, cursor: cursor(2n) },
        );
      if (order === "late-before-pin") act(late);
      // Deliberately pass old lifecycle fields in a metadata-only response.
      act(() => result.current.applySession({ ...stopped, title: "Pinned" }));
      expect(result.current.observedById.a).toBeUndefined();
      expect(result.current.sessions[0]?.title).toBe("Pinned");
      expect(result.current.stoppedById.a).toBeUndefined();
      let newer!: StopRequest;
      if (order === "newer-refusal") {
        act(() => {
          newer = result.current.beginStopAttempt("a");
          result.current.refuseStopAttempt("a", newer);
        });
      }
      if (order !== "late-before-pin") act(late);
      expect(result.current.observedById.a).toBeUndefined();
      expect(result.current.sessions[0]?.title).toBe("Pinned");
      expect(result.current.stoppedById.a).toBeUndefined();
      expect(result.current.stopAttemptsById.a?.confirmed).toBe(false);
      if (order === "newer-refusal") {
        expect(result.current.stopAttemptsById.a).toEqual({
          id: newer.id,
          runtimeEpoch: "boot",
          confirmed: false,
          settled: { kind: "refused" },
        });
      } else if (order === "unknown") {
        expect(result.current.stopAttemptsById.a?.receipt).toBeUndefined();
        expect(result.current.stopAttemptsById.a?.settled).toBeUndefined();
      } else if (order !== "late-before-pin") {
        expect(result.current.stopAttemptsById.a?.receipt?.cursor).toEqual(cursor(2n));
        expect(result.current.stopAttemptsById.a?.settled).toBeUndefined();
      }
      // A stale full row cannot satisfy the pending receipt or undo the cursor floor.
      act(() => result.current.refresh());
      await act(async () => resolvers[2]!(envelope([stopped], 3n)));
      expect(result.current.observedById.a).toBeUndefined();
      expect(result.current.sessions[0]?.title).toBe("Pinned");
      expect(result.current.stoppedById.a).toBeUndefined();
      act(() => result.current.refresh());
      await act(async () => resolvers[3]!(envelope([covering], 4n)));
      if (order === "same-stop") expect(result.current.stopAttemptsById.a?.confirmed).toBe(true);
      else if (order === "unknown") expect(result.current.stopAttemptsById.a?.settled).toBeUndefined();
      else if (order === "newer-refusal") expect(result.current.stopAttemptsById.a?.settled?.kind).toBe("refused");
      else expect(result.current.stopAttemptsById.a?.settled?.kind).toBe("superseded");
    },
  );

  it.each([true, false])("waits for a full read after Pin even if the Stop cursor advances: same=%s", async (same) => {
    const { result, resolvers, row, envelope } = mountWithReads();
    const running = {
      ...row("a", "Running"),
      acp_worker_state: "running" as const,
      lifecycle_generation: 3,
      created_at: "2026-01-01T00:00:00Z",
      profile: "default",
    };
    const stopped = {
      ...running,
      status: "Stopped" as const,
      acp_worker_state: "absent" as const,
      lifecycle_generation: 4,
    };
    await act(async () => resolvers[0]!(envelope([running], 4n)));
    let attempt!: StopRequest;
    act(() => {
      attempt = result.current.beginStopAttempt("a");
    });
    act(() => result.current.applySession({ ...running, title: "Pinned" }));
    act(() => result.current.completeStopAttempt("a", attempt, { session: stopped, cursor: cursor(5n) }));
    expect(result.current.observedById.a).toBeUndefined();
    expect(result.current.sessions[0]?.title).toBe("Pinned");
    expect(result.current.stoppedById.a).toBeUndefined();
    expect(result.current.stopAttemptsById.a?.confirmed).toBe(false);
    expect(result.current.stopAttemptsById.a?.receipt?.cursor).toEqual(cursor(5n));
    act(() => result.current.refresh());
    await act(async () => resolvers[1]!(envelope([same ? stopped : { ...running, lifecycle_generation: 5 }], 6n)));
    expect(result.current.stopAttemptsById.a?.confirmed).toBe(same);
    if (!same) expect(result.current.stopAttemptsById.a?.settled?.kind).toBe("superseded");
  });

  it.each([false, true])(
    "does not install an earlier Stop over a Pin after a second Stop: refused=%s",
    async (refused) => {
      const { result, resolvers, row, envelope } = mountWithReads();
      const running = {
        ...row("a", "Running"),
        acp_worker_state: "running" as const,
        lifecycle_generation: 3,
        created_at: "2026-01-01T00:00:00Z",
        profile: "default",
      };
      const stopped = {
        ...running,
        status: "Stopped" as const,
        acp_worker_state: "absent" as const,
        lifecycle_generation: 4,
      };
      await act(async () => resolvers[0]!(envelope([running], 3n)));
      let first!: StopRequest;
      let second!: StopRequest;
      act(() => {
        first = result.current.beginStopAttempt("a");
        result.current.refresh();
      });
      await act(async () => resolvers[1]!(envelope([running], 4n)));
      act(() => result.current.applySession({ ...running, title: "Pinned" }));
      act(() => {
        second = result.current.beginStopAttempt("a");
        if (refused) result.current.refuseStopAttempt("a", second);
      });
      const current = result.current.stopAttemptsById.a;
      act(() => result.current.completeStopAttempt("a", first, { session: stopped, cursor: cursor(5n) }));
      expect(result.current.sessions[0]).toMatchObject({ title: "Pinned", status: "Running", lifecycle_generation: 3 });
      expect(result.current.observedById.a).toBeUndefined();
      expect(result.current.stoppedById.a).toBeUndefined();
      expect(result.current.stopAttemptsById.a).toEqual(current);
      act(() => result.current.refresh());
      await act(async () => resolvers[2]!(envelope([stopped], 4n)));
      expect(result.current.sessions[0]?.title).toBe("Pinned");
      const fresh = { ...(refused ? running : stopped), title: "Pinned" };
      if (!refused) act(() => result.current.completeStopAttempt("a", second, { session: fresh, cursor: cursor(6n) }));
      act(() => result.current.refresh());
      await act(async () => resolvers[3]!(envelope([fresh], 7n)));
      expect(result.current.stoppedById.a).toBe(!refused);
      expect(result.current.stopAttemptsById.a?.confirmed).toBe(!refused);
      if (refused) expect(result.current.stopAttemptsById.a?.settled?.kind).toBe("refused");
    },
  );

  it("keeps a newer Restore receipt over a late Retry without fencing unrelated rows", async () => {
    const { result, resolvers, row, envelope } = mountWithReads();
    const pending = { ...row("a", "Stopped"), trashed_at: "2026-01-01T00:00:00Z", lifecycle_generation: 2 };
    await act(async () => resolvers[0]!(envelope([pending, row("b", "Stopped")], 1n)));
    const retry = Promise.withResolvers<api.SessionMutation>();
    const lateRetry = retry.promise.then((mutation) => result.current.applySessionMutation(mutation));
    const restored = { ...pending, trashed_at: null, lifecycle_generation: 3 };
    vi.spyOn(globalThis, "fetch").mockResolvedValueOnce(
      new Response(JSON.stringify(restored), {
        headers: { "content-type": "application/json", "aoe-runtime-epoch": "boot", "aoe-runtime-revision": "5" },
      }),
    );
    await act(async () => {
      expect(
        await restoreSessions(["a"], { applySessionMutation: result.current.applySessionMutation, notify: null }),
      ).toBe(true);
    });
    await act(async () => {
      retry.resolve({ session: pending, cursor: cursor(2n) });
      await lateRetry;
    });
    expect(result.current.sessions.find((session) => session.id === "a")).toMatchObject({
      trashed_at: null,
      lifecycle_generation: 3,
    });
    act(() =>
      result.current.applySessionMutation({ session: row("b", "Stopped", "unrelated edit"), cursor: cursor(3n) }),
    );
    expect(result.current.sessions.find((session) => session.id === "b")!.title).toBe("unrelated edit");
  });

  it("applies a push to a row whose own observation is older, whatever another row's receipt advanced", async () => {
    const { result, resolvers, row, envelope } = mountWithReads();
    await act(async () => resolvers[0]!(envelope([row("a", "Running"), row("b", "Running")], 1n)));
    act(() => result.current.applySessionMutation({ session: row("b", "Running", "renamed"), cursor: cursor(3n) }));
    act(() => result.current.applyPushedStatus("a", "Waiting", cursor(2n)));
    expect(result.current.sessions.find((s) => s.id === "a")!.status).toBe("Waiting");
  });

  it("holds a push from a new epoch until a read of that epoch installs it", async () => {
    const { result, resolvers, row, envelope } = mountWithReads();
    await act(async () => resolvers[0]!(envelope([row("a", "Running")], 5n)));
    act(() => result.current.refresh());
    act(() => result.current.applyPushedStatus("a", "Waiting", cursor(2n, "restarted"))); // before any epoch-B read
    expect(result.current.sessions[0]!.status).toBe("Running");
    await act(async () => resolvers[1]!(envelope([row("a", "Running")], 1n, "restarted")));
    expect(result.current.sessions[0]!.status).toBe("Waiting");
  });

  it("withdraws recovery freshness on a newer partial push, unversioned response, or failed poll without dropping rows", async () => {
    const { result, resolvers, row, envelope } = mountWithReads();
    const original = row("original", "Error");
    await act(async () => resolvers[0]!(envelope([original], 1n)));
    expect(result.current.recoveryCurrentIds).toEqual(["original"]);
    act(() => result.current.applyPushedStatus("original", "Running", cursor(2n)));
    expect(result.current.recoveryCurrentIds).toEqual([]);
    expect(result.current.sessions[0]!.id).toBe("original");
    act(() => result.current.refresh());
    await act(async () => resolvers[1]!(envelope([original], 2n)));
    expect(result.current.recoveryCurrentIds).toEqual(["original"]);
    act(() => result.current.applySession(original));
    expect(result.current.recoveryCurrentIds).toEqual([]);
    act(() => result.current.refresh());
    await act(async () => resolvers[2]!(envelope([original], 3n)));
    expect(result.current.recoveryCurrentIds).toEqual(["original"]);
    act(() => result.current.refresh());
    await act(async () => resolvers[3]!(null));
    await act(async () => resolvers[4]!(null)); // The retry also fails.
    expect(result.current.recoveryCurrentIds).toEqual([]);
    expect(result.current.sessions).toEqual([original]);
    act(() => result.current.refresh());
    await act(async () => resolvers[5]!(envelope([original], 2n)));
    expect(result.current.recoveryCurrentIds).toEqual([]);
    expect(result.current.error).toBe(false);
    act(() => result.current.refresh());
    await act(async () => resolvers[6]!(envelope([original], 4n)));
    expect(result.current.recoveryCurrentIds).toEqual(["original"]);
    expect(result.current.error).toBe(false);
  });

  it("does not use a previous runtime namespace's recovery selection after a new-epoch push", async () => {
    const { result, resolvers, row, envelope } = mountWithReads();
    await act(async () => resolvers[0]!(envelope([row("original", "Error"), row("other", "Error")], 1n)));
    act(() => result.current.applyPushedStatus("original", "Running", cursor(1n, "new-boot")));
    expect(result.current.recoveryCurrentIds).toEqual([]);
    act(() => result.current.refresh());
    await act(async () => resolvers[1]!(envelope([row("original", "Running")], 1n, "new-boot")));
    expect(result.current.recoveryCurrentIds).toEqual(["original"]);
  });
});

describe("useSessions / on-demand trash", () => {
  afterEach(() => vi.restoreAllMocks());

  const row = (id: string, trashed = false) =>
    ({ id, status: "Idle", title: id, trashed_at: trashed ? "2026-01-01T00:00:00Z" : null }) as SessionResponse;
  const envelope = (rows: SessionResponse[], revision: bigint, trashedCount = 0): api.SessionsEnvelope => ({
    sessions: rows,
    workspace_ordering: [],
    trashed_count: trashedCount,
    cursor: { epoch: "boot", revision },
  });

  it("says a list is incomplete until a complete one lands", async () => {
    vi.spyOn(api, "fetchSessions")
      .mockResolvedValueOnce({ ...envelope([row("a")], 1n), incomplete: true })
      .mockResolvedValue(envelope([row("a"), row("b")], 2n));
    const { result } = renderHook(() => useSessions());
    await waitFor(() => expect(result.current.loaded).toBe(true));
    expect(result.current.incomplete).toBe(true);
    await act(() => result.current.refresh());
    expect(result.current.incomplete).toBe(false);
  });

  it("flags a failed trash read, keeps known rows, and clears the flag when a retry lands", async () => {
    vi.spyOn(api, "fetchSessions").mockResolvedValue(envelope([row("a")], 1n, 1));
    const trashed = vi
      .spyOn(api, "fetchTrashedSessions")
      .mockResolvedValueOnce(null)
      .mockResolvedValue(envelope([row("t", true)], 1n, 1));

    const { result } = renderHook(() => useSessions());
    await waitFor(() => expect(result.current.loaded).toBe(true));
    expect(result.current.trashError).toBe(false);

    act(() => result.current.loadTrash());
    await waitFor(() => expect(result.current.trashError).toBe(true));
    expect(result.current.trashLoaded).toBe(false);
    expect(result.current.sessions.map((s) => s.id)).toEqual(["a"]);

    act(() => result.current.loadTrash());
    await waitFor(() => expect(result.current.trashLoaded).toBe(true));
    expect(result.current.trashError).toBe(false);
    expect(result.current.sessions.map((s) => s.id)).toEqual(["a", "t"]);
    expect(trashed).toHaveBeenCalledTimes(2);
  });

  it("lets a slow trash read land although newer live revisions arrived meanwhile", async () => {
    let revision = 1n;
    const live = vi.spyOn(api, "fetchSessions").mockImplementation(async () => envelope([row("a")], revision, 1));
    const resolvers: ((value: api.SessionsEnvelope | null) => void)[] = [];
    const trashed = vi
      .spyOn(api, "fetchTrashedSessions")
      .mockImplementation(() => new Promise((resolve) => resolvers.push(resolve)));

    const { result } = renderHook(() => useSessions());
    await waitFor(() => expect(result.current.loaded).toBe(true));
    act(() => result.current.loadTrash());
    // Polls keep installing newer revisions while the one trash read is still on the wire.
    for (const next of [2n, 3n, 4n]) {
      revision = next;
      act(() => result.current.refresh());
      await waitFor(() => expect(live).toHaveBeenCalledTimes(Number(next)));
    }
    expect(trashed).toHaveBeenCalledTimes(1);
    expect(result.current.trashLoaded).toBe(false);

    await act(async () => resolvers[0]!(envelope([row("t", true)], 1n, 1)));
    expect(result.current.trashLoaded).toBe(true);
    expect(result.current.sessions.map((s) => s.id)).toEqual(["a", "t"]);
  });

  it("does not roll a row back to a delayed list read older than its trash observation", async () => {
    const live = vi.spyOn(api, "fetchSessions").mockResolvedValue(envelope([row("a")], 1n, 0));
    vi.spyOn(api, "fetchTrashedSessions").mockResolvedValue(envelope([row("x", true)], 3n, 1));

    const { result } = renderHook(() => useSessions());
    await waitFor(() => expect(result.current.loaded).toBe(true));
    act(() => result.current.loadTrash());
    await waitFor(() => expect(result.current.trashLoaded).toBe(true));
    expect(result.current.sessions.find((s) => s.id === "x")!.trashed_at).not.toBeNull();

    // Restored at 2, trashed again at 3: the live read of revision 2 is delayed past the trash read of 3.
    let release: (value: api.SessionsEnvelope | null) => void = () => {};
    live.mockImplementationOnce(() => new Promise((resolve) => (release = resolve)));
    act(() => result.current.refresh());
    await waitFor(() => expect(live).toHaveBeenCalledTimes(2));
    await act(async () => release(envelope([row("a"), row("x")], 2n, 0)));

    expect(result.current.sessions.find((s) => s.id === "x")!.trashed_at).not.toBeNull();
    expect(result.current.sessions.map((s) => s.id)).toEqual(["a", "x"]);
  });

  it("does not bring back a row a newer trash read omitted when an older list read still carries it", async () => {
    const live = vi.spyOn(api, "fetchSessions").mockResolvedValue(envelope([row("a")], 1n, 1));
    const trashed = vi.spyOn(api, "fetchTrashedSessions").mockResolvedValue(envelope([row("x", true)], 3n, 1));

    const { result } = renderHook(() => useSessions());
    await waitFor(() => expect(result.current.loaded).toBe(true));
    act(() => result.current.loadTrash());
    await waitFor(() => expect(result.current.trashLoaded).toBe(true));
    expect(result.current.sessions.map((s) => s.id)).toEqual(["a", "x"]);

    // x leaves the trash at 4 (purged); a list read of revision 2 that predates it is still on the wire.
    let release: (value: api.SessionsEnvelope | null) => void = () => {};
    live.mockImplementationOnce(() => new Promise((resolve) => (release = resolve)));
    trashed.mockResolvedValue(envelope([], 4n, 0));
    act(() => result.current.refresh());
    await waitFor(() => expect(live).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(trashed).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(result.current.sessions.map((s) => s.id)).toEqual(["a"]));

    await act(async () => release(envelope([row("a"), row("x")], 2n, 0)));
    expect(result.current.sessions.map((s) => s.id)).toEqual(["a"]);

    // A list read at or past the omission is authoritative again.
    live.mockResolvedValue(envelope([row("a")], 4n, 0));
    act(() => result.current.refresh());
    await waitFor(() => expect(live).toHaveBeenCalledTimes(3));
    expect(result.current.sessions.map((s) => s.id)).toEqual(["a"]);
  });

  it("does not reinstall a purged row from a trash read older than the live reads that showed and then omitted it", async () => {
    const live = vi.spyOn(api, "fetchSessions").mockResolvedValue(envelope([row("a")], 1n, 1));
    const resolvers: ((value: api.SessionsEnvelope | null) => void)[] = [];
    const trashed = vi
      .spyOn(api, "fetchTrashedSessions")
      .mockImplementation(() => new Promise((resolve) => resolvers.push(resolve)));

    const { result } = renderHook(() => useSessions());
    await waitFor(() => expect(result.current.loaded).toBe(true));
    act(() => result.current.loadTrash()); // trash read 1 stays on the wire

    live.mockResolvedValue(envelope([row("a"), row("x")], 2n, 0)); // x restored
    act(() => result.current.refresh());
    await waitFor(() => expect(result.current.sessions.map((s) => s.id)).toEqual(["a", "x"]));
    live.mockResolvedValue(envelope([row("a")], 4n, 0)); // x gone again
    act(() => result.current.refresh());
    await waitFor(() => expect(result.current.sessions.map((s) => s.id)).toEqual(["a"]));

    await act(async () => resolvers[0]!(envelope([row("x", true)], 1n, 1)));
    expect(result.current.trashLoaded).toBe(true);
    expect(result.current.sessions.map((s) => s.id)).toEqual(["a"]);

    // A trash read newer than everything seen of x still lists it.
    trashed.mockResolvedValue(envelope([row("x", true)], 5n, 1));
    act(() => result.current.refresh());
    await waitFor(() => expect(result.current.sessions.map((s) => s.id)).toEqual(["a", "x"]));
  });
});
