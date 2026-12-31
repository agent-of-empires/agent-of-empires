// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import type { SessionResponse, Workspace } from "../lib/types";
import { useSidebarTriage } from "./useSidebarTriage";
import { setSessionArchive, setSessionHidden, setSessionPin, setSessionUnread } from "../lib/api";
import { reportFeatureUse } from "../lib/featureUse";

vi.mock("../lib/api", () => ({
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
