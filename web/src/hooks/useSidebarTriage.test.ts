// @vitest-environment jsdom

import { act, cleanup, renderHook } from "@testing-library/react";
import { useEffect, useMemo } from "react";
import { beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";

import type { SessionResponse, Workspace } from "../lib/types";
import type * as ApiModule from "../lib/api";
import { createSessionPinActions, useSidebarTriage } from "./useSidebarTriage";
import {
  fetchSessions,
  fetchTrashedSessions,
  setSessionArchive,
  setSessionHidden,
  setSessionPin,
  setSessionUnread,
} from "../lib/api";
import { effectivePinnedOf } from "../lib/sidebarOptimistic";
import { useSessions } from "./useSessions";
import { reportFeatureUse } from "../lib/featureUse";

vi.mock("../lib/api", async (importOriginal) => ({
  ...(await importOriginal<typeof ApiModule>()),
  fetchSessions: vi.fn(),
  fetchTrashedSessions: vi.fn(),
  setSessionArchive: vi.fn(),
  setSessionHidden: vi.fn(),
  setSessionPin: vi.fn(),
  setSessionSnooze: vi.fn(),
  setSessionUnread: vi.fn(),
}));

const slice = (session: Partial<SessionResponse>): Workspace => ({
  id: "shared",
  branch: null,
  projectPath: "/p",
  displayName: "shared",
  agents: ["claude"],
  primaryAgent: "claude",
  status: "idle",
  sessions: [session] as SessionResponse[],
});

// One workspace rendered as two status slices, so each row's actions target its own session.
const archivedSlice = slice({ id: "a", status: "Stopped", archived_at: null });
const unreadSlice = slice({ id: "b", status: "Running" });
// A stable array: the hook reconciles whenever its `workspaces` identity changes.
const slices = [archivedSlice, unreadSlice];

const accepted = { id: "a" } as SessionResponse;

beforeEach(() => {
  vi.mocked(reportFeatureUse).mockClear();
  vi.mocked(setSessionArchive).mockReset().mockResolvedValue(accepted);
  vi.mocked(setSessionUnread).mockReset().mockResolvedValue(accepted);
});

describe("useSidebarTriage pending actions", () => {
  it("does not acknowledge an unpin from a trash row rejected as still live", async () => {
    vi.useFakeTimers();
    onTestFinished(() => {
      cleanup();
      vi.clearAllTimers();
      vi.useRealTimers();
    });
    const stamp = "2026-12-31T12:00:00Z";
    const row = { id: "a", pinned_at: stamp, trashed_at: null } as SessionResponse;
    const read = { sessions: [row], workspace_ordering: [], cursor: { epoch: "e", revision: 1n } };
    vi.mocked(fetchSessions).mockResolvedValue(read);
    vi.mocked(fetchTrashedSessions).mockResolvedValue({
      ...read,
      sessions: [{ ...row, pinned_at: null, trashed_at: stamp }],
      cursor: { epoch: "e", revision: 2n },
    });
    vi.mocked(setSessionPin).mockResolvedValue(accepted);
    const pins = createSessionPinActions();
    const { result } = renderHook(() => {
      const polled = useSessions();
      const { onTrashRead, onSessionRead } = polled;
      useEffect(() => onTrashRead(pins.confirmRead), [onTrashRead]);
      useEffect(() => onSessionRead(pins.confirmRead), [onSessionRead]);
      const workspaces = useMemo(() => [{ ...archivedSlice, sessions: polled.sessions }], [polled.sessions]);
      return { polled, workspace: workspaces[0]!, triage: useSidebarTriage(workspaces, polled.onSessionRead, pins) };
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    await act(async () => {
      await result.current.triage.pinToggle(result.current.workspace, false);
    });
    await act(async () => {
      await result.current.polled.loadTrash();
    });
    expect(result.current.workspace.sessions[0]).toBe(row);
    expect(
      effectivePinnedOf(
        result.current.triage.optimisticFor(result.current.workspace),
        result.current.workspace.sessions[0]!.pinned_at != null,
      ),
    ).toBe(false);
    vi.mocked(fetchSessions).mockResolvedValue({
      ...read,
      sessions: [{ ...row, pinned_at: null }],
      cursor: { epoch: "e", revision: 3n },
    });
    await act(async () => {
      await result.current.polled.refresh();
    });
    vi.mocked(fetchSessions).mockResolvedValue({ ...read, cursor: { epoch: "e", revision: 4n } });
    await act(async () => {
      await result.current.polled.refresh();
    });
    expect(
      effectivePinnedOf(
        result.current.triage.optimisticFor(result.current.workspace),
        result.current.workspace.sessions[0]!.pinned_at != null,
      ),
    ).toBe(true);
  });

  it.each([false, true])(
    "reconciles a completed Pin only on a post-receipt Trash GET (settle early: %s)",
    async (settleEarly) => {
      const row = { id: "a", pinned_at: null, trashed_at: "2026-01-01T00:00:00Z" } as SessionResponse;
      const pinned = { ...row, pinned_at: "2026-02-01T00:00:00Z" };
      const live = { sessions: [], workspace_ordering: [], cursor: { epoch: "e", revision: 10n } };
      const held = Promise.withResolvers<ApiModule.SessionsEnvelope>();
      const patch = Promise.withResolvers<SessionResponse>();
      vi.mocked(fetchSessions).mockReset().mockResolvedValue(live);
      vi.mocked(fetchTrashedSessions)
        .mockReset()
        .mockResolvedValueOnce({ ...live, sessions: [row] })
        .mockReturnValueOnce(held.promise);
      vi.mocked(setSessionPin).mockReturnValueOnce(patch.promise);
      const pins = createSessionPinActions();
      const { result } = renderHook(() => useSessions());
      const unsubscribe = result.current.onTrashRead?.(pins.confirmRead);
      onTestFinished(() => unsubscribe?.());
      await act(async () => {});
      await act(async () => result.current.loadTrash());
      expect(result.current.sessions[0]).toBe(row);
      await act(async () => {
        void pins.pin(row.id, true);
      });
      await act(async () => result.current.refresh());
      expect(fetchTrashedSessions).toHaveBeenCalledTimes(2);
      if (settleEarly) await act(async () => patch.resolve(pinned));
      const externalUnpin = { ...row, title: "Changed in another Client" };
      await act(async () =>
        held.resolve({ ...live, sessions: [externalUnpin], cursor: { epoch: "e", revision: 11n } }),
      );
      expect(result.current.sessions[0]).toBe(externalUnpin);
      expect(pins.getSnapshot().get(row.id)?.pinned).toBe(true);
      if (!settleEarly) await act(async () => patch.resolve(pinned));
      const before = result.current.sessions;
      const intent = pins.getSnapshot();
      for (const cursor of [
        { epoch: "old", revision: 99n },
        { epoch: "e", revision: 10n },
        { epoch: "e", revision: 11n },
      ]) {
        vi.mocked(fetchTrashedSessions).mockResolvedValueOnce({ ...live, sessions: [pinned], cursor });
        await act(async () => result.current.refresh());
        expect(result.current.sessions).toBe(before);
        expect(pins.getSnapshot()).toBe(intent);
      }
      // Supersede an admitted Trash row before React commits it.
      const superseded = Promise.withResolvers<ApiModule.SessionsEnvelope>();
      vi.mocked(fetchTrashedSessions).mockReturnValueOnce(superseded.promise);
      await act(async () => result.current.refresh());
      await act(async () => {
        superseded.resolve({ ...live, sessions: [row], cursor: { epoch: "e", revision: 12n } });
        await superseded.promise;
        result.current.applySessionMutation({ session: pinned, cursor: { epoch: "e", revision: 13n } });
      });
      expect(result.current.sessions[0]?.pinned_at).toBe(pinned.pinned_at);
      expect(pins.getSnapshot()).toBe(intent);
      // A floor-only receipt does not attest the row. A Trash read at that exact revision must still land.
      act(() => result.current.applySession(pinned));
      expect(result.current.observedById[row.id]).toBeUndefined();
      vi.mocked(fetchSessions).mockResolvedValue({ ...live, cursor: { epoch: "e", revision: 100n } });
      vi.mocked(fetchTrashedSessions).mockResolvedValueOnce({
        ...live,
        sessions: [row],
        cursor: { epoch: "e", revision: 13n },
      });
      await act(async () => result.current.refresh());
      expect(result.current.sessions[0]).toBe(row);
      expect(pins.getSnapshot().get(row.id), "admitted post-receipt Trash read retires Pin").toBeUndefined();
      expect(result.current.observedById[row.id]?.revision).toBe(13n);
    },
  );

  it.each([false, true])("reconciles an unpin on an unchanged read (transport retry: %s)", async (retry) => {
    vi.useFakeTimers();
    onTestFinished(() => {
      cleanup();
      vi.clearAllTimers();
      vi.useRealTimers();
    });
    const row = { id: "a", pinned_at: null } as SessionResponse;
    const read = { sessions: [row], workspace_ordering: [], cursor: { epoch: "e", revision: 1n } };
    const failed = Promise.withResolvers<null>();
    const replacement = Promise.withResolvers<typeof read>();
    vi.mocked(fetchSessions).mockReset().mockResolvedValue(read);
    if (retry) {
      vi.mocked(fetchSessions)
        .mockResolvedValueOnce(read)
        .mockReturnValueOnce(failed.promise)
        .mockReturnValueOnce(replacement.promise);
    }
    vi.mocked(setSessionPin).mockResolvedValue(accepted);
    const { result } = renderHook(() => {
      const polled = useSessions();
      const workspaces = useMemo(() => [{ ...archivedSlice, sessions: polled.sessions }], [polled.sessions]);
      return { workspace: workspaces[0]!, triage: useSidebarTriage(workspaces, polled.onSessionRead) };
    });
    const poll = async () =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(3000);
      });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    await act(async () => {
      result.current.triage.pinToggle(result.current.workspace, true);
    });
    if (retry) {
      await poll();
      expect(fetchSessions).toHaveBeenCalledTimes(2);
    }
    await act(async () => {
      result.current.triage.pinToggle(result.current.workspace, false);
    });
    const before = result.current.workspace;
    expect(result.current.triage.optimisticFor(before).pinned).toBe(false);
    if (retry) {
      await act(async () => failed.resolve(null));
      expect(fetchSessions).toHaveBeenCalledTimes(3);
      await act(async () => replacement.resolve(read));
    } else await poll();
    expect(result.current.workspace).toBe(before);
    vi.mocked(fetchSessions).mockResolvedValue({
      ...read,
      sessions: [{ ...row, pinned_at: "2026-12-31T12:00:00Z" }],
      cursor: { epoch: "e", revision: 2n },
    });
    await poll();
    const { workspace, triage } = result.current;
    expect(effectivePinnedOf(triage.optimisticFor(workspace), workspace.sessions[0]!.pinned_at != null)).toBe(true);
  });

  it.each([false, true])("keeps an unpin when an older GET lands after PATCH settles: %s", async (afterPatch) => {
    const row = { id: "a", pinned_at: null } as SessionResponse;
    const pinned = { ...row, pinned_at: "2026-12-31T12:00:00Z" };
    const read = { sessions: [row], workspace_ordering: [], cursor: { epoch: "e", revision: 1n } };
    const stale = Promise.withResolvers<typeof read>();
    const unpin = Promise.withResolvers<SessionResponse>();
    vi.mocked(fetchSessions).mockReset().mockResolvedValueOnce(read).mockReturnValueOnce(stale.promise);
    vi.mocked(setSessionPin).mockReset().mockResolvedValueOnce(pinned).mockReturnValueOnce(unpin.promise);
    const { result } = renderHook(() => {
      const polled = useSessions();
      const workspaces = useMemo(() => [{ ...archivedSlice, sessions: polled.sessions }], [polled.sessions]);
      return { polled, workspace: workspaces[0]!, triage: useSidebarTriage(workspaces, polled.onSessionRead) };
    });
    await act(async () => {});
    const override = () => result.current.triage.optimisticFor(result.current.workspace).pinned;
    const toggle = async (value: boolean) =>
      act(async () => result.current.triage.pinToggle(result.current.workspace, value));
    const observe = async (revision: bigint, session: SessionResponse) => {
      vi.mocked(fetchSessions).mockResolvedValueOnce({
        ...read,
        cursor: { epoch: "e", revision },
        sessions: [session],
      });
      await act(async () => result.current.polled.refresh());
    };
    await act(async () => result.current.polled.refresh());
    expect(fetchSessions).toHaveBeenCalledTimes(2);
    await toggle(true);
    await toggle(false);
    expect(setSessionPin).toHaveBeenNthCalledWith(2, "a", false);
    if (afterPatch) await act(async () => unpin.resolve(row));
    await act(async () => stale.resolve(read));
    if (!afterPatch) {
      await observe(2n, pinned);
      expect(result.current.workspace.sessions[0]?.pinned_at).toBe(pinned.pinned_at);
      expect(effectivePinnedOf(result.current.triage.optimisticFor(result.current.workspace), true)).toBe(false);
      await act(async () => unpin.resolve(row));
    }
    expect(override()).toBe(false);
    await observe(3n, row);
    expect(override()).toBeNull();
    await observe(4n, pinned);
    expect(effectivePinnedOf(result.current.triage.optimisticFor(result.current.workspace), true)).toBe(true);
  });

  it("orders pin writes and does not roll back a newer unpin when the older pin fails", async () => {
    const pin = Promise.withResolvers<SessionResponse | null>();
    const unpin = Promise.withResolvers<SessionResponse>();
    vi.mocked(setSessionPin).mockReset().mockReturnValueOnce(pin.promise).mockReturnValueOnce(unpin.promise);
    const { result } = renderHook(() => useSidebarTriage(slices));
    await act(async () => result.current.pinToggle(archivedSlice, true));
    await act(async () => result.current.pinToggle(archivedSlice, false));
    expect(result.current.optimisticFor(archivedSlice).pinned).toBe(false);
    expect(setSessionPin).toHaveBeenCalledTimes(1);
    await act(async () => pin.resolve(null));
    expect(setSessionPin).toHaveBeenNthCalledWith(2, "a", false);
    expect(result.current.optimisticFor(archivedSlice).pinned).toBe(false);
    await act(async () => unpin.resolve(accepted));
  });

  it("keeps a session hidden after an older queued pin drains", async () => {
    const stamp = "2026-12-31T12:00:00Z";
    const initial: SessionResponse = { ...archivedSlice.sessions[0]!, pinned_at: stamp, hidden_at: null };
    let server = initial;
    let revision = 0n;
    const unpin = Promise.withResolvers<void>();
    vi.mocked(fetchSessions)
      .mockReset()
      .mockImplementation(async () => ({
        sessions: [server],
        workspace_ordering: [],
        cursor: { epoch: "e", revision: ++revision },
      }));
    vi.mocked(setSessionPin)
      .mockReset()
      .mockImplementation(async (_id, pinned) => {
        server = { ...server, pinned_at: pinned ? stamp : null, hidden_at: pinned ? null : server.hidden_at };
        const response = server;
        if (!pinned) await unpin.promise;
        return response;
      });
    vi.mocked(setSessionHidden)
      .mockReset()
      .mockImplementation(async () => {
        server = { ...server, pinned_at: null, hidden_at: stamp };
        return server;
      });
    const { result } = renderHook(() => {
      const polled = useSessions();
      const workspaces = useMemo(() => [{ ...archivedSlice, sessions: polled.sessions }], [polled.sessions]);
      return { polled, workspace: workspaces[0]!, triage: useSidebarTriage(workspaces, polled.onSessionRead) };
    });
    await act(async () => {});
    await act(async () => result.current.triage.pinToggle(result.current.workspace, false));
    expect(setSessionPin).toHaveBeenCalledWith(initial.id, false);
    await act(async () => result.current.triage.pinToggle(result.current.workspace, true));
    await act(async () => result.current.triage.hideToggle(result.current.workspace.sessions[0]!));
    await act(async () => unpin.resolve());
    expect(setSessionPin).toHaveBeenNthCalledWith(2, initial.id, true);
    expect(setSessionHidden).toHaveBeenCalledWith(initial.id, true);
    await act(async () => result.current.polled.refresh());
    const { triage, workspace } = result.current;
    expect(workspace.sessions[0]).toMatchObject({ hidden_at: stamp, pinned_at: null });
    expect(server).toMatchObject({ hidden_at: stamp, pinned_at: null });
    expect(effectivePinnedOf(triage.optimisticFor(workspace), false)).toBe(false);
  });

  it("reverts a failed action without clearing the other session's pending action", async () => {
    vi.mocked(setSessionArchive).mockResolvedValue(null);
    const { result } = renderHook(() => useSidebarTriage(slices));

    await act(async () => {
      result.current.archiveToggle(archivedSlice, true);
      result.current.unreadToggle(unreadSlice, true);
    });

    expect(result.current.optimisticFor(archivedSlice).archived).toBeNull();
    expect(result.current.optimisticFor(unreadSlice).unread).toBe(true);
    expect(result.current.optimisticFor(unreadSlice).archived).toBeNull();
  });

  it.each([
    ["drops a pending pin once Hide, which unpins, succeeds", accepted, false, null],
    ["keeps a pending pin when Hide fails", null, false, true],
    ["keeps a pin made while Hide was in flight", accepted, true, true],
  ])("%s across menu unmount", async (_name, row, pinAgain, expected) => {
    vi.mocked(setSessionPin).mockResolvedValue(accepted);
    const hide = Promise.withResolvers<SessionResponse | null>();
    vi.mocked(setSessionHidden).mockReturnValue(hide.promise);
    const pins = createSessionPinActions();
    const sidebar = renderHook(() => useSidebarTriage(slices, undefined, pins));
    const menu = renderHook(() => useSidebarTriage(slices, undefined, pins));

    await act(async () => sidebar.result.current.pinToggle(archivedSlice, true));
    await act(async () => menu.result.current.hideToggle(archivedSlice.sessions[0]!));
    expect(setSessionHidden).toHaveBeenCalledWith("a", true);
    menu.unmount();
    if (pinAgain) await act(async () => sidebar.result.current.pinToggle(archivedSlice, true));
    await act(async () => hide.resolve(row));

    expect(sidebar.result.current.optimisticFor(archivedSlice).pinned).toBe(expected);
  });

  it.each([
    ["first", [null, accepted]],
    ["second", [accepted, null]],
  ])("drops a pending pin when the %s of two overlapping Hides fails", async (_name, rows) => {
    vi.mocked(setSessionPin).mockResolvedValue(accepted);
    const answers: ((row: SessionResponse | null) => void)[] = [];
    vi.mocked(setSessionHidden).mockImplementation(() => new Promise((resolve) => answers.push(resolve)));
    const { result } = renderHook(() => useSidebarTriage(slices));

    await act(async () => result.current.pinToggle(archivedSlice, true));
    await act(async () => {
      for (const _ of rows) result.current.hideToggle(archivedSlice.sessions[0]!);
    });
    for (const [i, row] of rows.entries()) await act(async () => answers[i]!(row));

    expect(result.current.optimisticFor(archivedSlice).pinned).toBeNull();
  });
});
