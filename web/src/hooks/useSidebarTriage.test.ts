// @vitest-environment jsdom

import { act, cleanup, renderHook } from "@testing-library/react";
import { useMemo } from "react";
import { beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";

import type { SessionResponse, Workspace } from "../lib/types";
import type * as ApiModule from "../lib/api";
import { useSidebarTriage } from "./useSidebarTriage";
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
    const { result } = renderHook(() => {
      const polled = useSessions();
      const workspaces = useMemo(() => [{ ...archivedSlice, sessions: polled.sessions }], [polled.sessions]);
      return { polled, workspace: workspaces[0]!, triage: useSidebarTriage(workspaces, polled.onSessionRead) };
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

  it("reconciles an unpin on an unchanged read before another client pins the row", async () => {
    vi.useFakeTimers();
    onTestFinished(() => {
      cleanup();
      vi.clearAllTimers();
      vi.useRealTimers();
    });
    const row = { id: "a", pinned_at: null } as SessionResponse;
    const read = { sessions: [row], workspace_ordering: [], cursor: { epoch: "e", revision: 1n } };
    vi.mocked(fetchSessions).mockResolvedValue(read);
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
      await result.current.triage.pinToggle(result.current.workspace, true);
    });
    await act(async () => {
      await result.current.triage.pinToggle(result.current.workspace, false);
    });
    const before = result.current.workspace;
    await poll();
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
  ])("%s", async (_name, row, pinAgain, expected) => {
    vi.mocked(setSessionPin).mockResolvedValue(accepted);
    let answerHide!: (row: SessionResponse | null) => void;
    vi.mocked(setSessionHidden).mockReturnValue(new Promise((resolve) => (answerHide = resolve)));
    const { result } = renderHook(() => useSidebarTriage(slices));

    await act(async () => result.current.pinToggle(archivedSlice, true));
    await act(async () => result.current.hideToggle(archivedSlice.sessions[0]!));
    if (pinAgain) await act(async () => result.current.pinToggle(archivedSlice, true));
    await act(async () => answerHide(row));

    expect(result.current.optimisticFor(archivedSlice).pinned).toBe(expected);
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
