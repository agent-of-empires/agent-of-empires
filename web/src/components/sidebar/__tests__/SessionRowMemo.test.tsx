// @vitest-environment jsdom
import { useLayoutEffect } from "react";
import { act, cleanup, render, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../rowModel", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../rowModel")>();
  return { ...actual, deriveRowModel: vi.fn(actual.deriveRowModel) };
});
vi.mock("../../../lib/api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/api")>()),
  fetchSessions: vi.fn(),
}));

import * as rowModel from "../rowModel";
import { fetchSessions, type SessionsEnvelope } from "../../../lib/api";
import { useSessions } from "../../../hooks/useSessions";
import { useSidebarTriage } from "../../../hooks/useSidebarTriage";
import { useWorkspaces } from "../../../hooks/useWorkspaces";
import { IdleDecayWindowContext } from "../../../lib/idleDecay";
import { makeSession } from "../../__tests__/fixtures";
import { SessionActionProvider } from "../SessionActionProvider";
import { SessionRow } from "../SessionRow";

const GAP = 3000;
const COUNT = 50;
const onActivate = () => {};
const bulkApi = { prepareScope: () => ({ kind: "single" as const }), pin() {}, archive() {}, snooze() {} };

function Sidebar({ onCommit }: { onCommit: () => void }) {
  useLayoutEffect(() => onCommit());
  const { sessions, observedById, runtimeEpoch, applySessionMutation } = useSessions();
  const workspaces = useWorkspaces(sessions);
  const triage = useSidebarTriage(workspaces);
  return (
    <SessionActionProvider
      sessions={sessions}
      runtimeEpoch={runtimeEpoch}
      observedById={observedById}
      onSessionMutation={applySessionMutation}
    >
      {workspaces.map((ws) => (
        <SessionRow
          key={ws.id}
          rowKey={ws.id}
          workspace={ws}
          runtimeEpoch={runtimeEpoch}
          onSessionMutation={applySessionMutation}
          isActive={false}
          isSelected={false}
          onActivate={onActivate}
          optimistic={triage.optimisticFor(ws)}
          onPinToggle={triage.pinToggle}
          onArchiveToggle={triage.archiveToggle}
          onSnooze={triage.snooze}
          onUnreadToggle={triage.unreadToggle}
          onIgnoreToggle={triage.ignoreToggle}
          onHideToggle={triage.hideToggle}
          onReclaimOwnership={triage.reclaimOwnership}
          bulkApi={bulkApi}
        />
      ))}
    </SessionActionProvider>
  );
}

const poll = (revision: bigint, changed?: string): SessionsEnvelope => {
  const sessions = Array.from({ length: COUNT }, (_, i) =>
    makeSession({
      id: `s${i}`,
      title: `s${i}`,
      project_path: `/p/${i}`,
      main_repo_path: `/p/${i}`,
      idle_entered_at: "2020-01-01T00:00:00Z",
    }),
  );
  return {
    sessions: sessions.map((s) => (s.id === changed ? { ...s, title: "renamed" } : s)),
    workspace_ordering: sessions.map((s) => s.id),
    cursor: { epoch: "boot", revision },
  };
};
const renders = () => vi.mocked(rowModel.deriveRowModel).mock.calls.length;
const tick = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));

beforeEach(() => {
  vi.useFakeTimers();
  vi.mocked(rowModel.deriveRowModel).mockClear();
  vi.mocked(fetchSessions).mockReset();
});
afterEach(() => {
  cleanup();
  vi.clearAllTimers();
  vi.useRealTimers();
});

describe("SessionRow memo across polls", () => {
  it("skips the shell commit for an equal-cursor poll and renders only a changed row", async () => {
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(poll(10n))
      .mockResolvedValueOnce(poll(10n))
      .mockResolvedValueOnce(poll(11n))
      .mockResolvedValue(poll(12n, "s7"));
    const commit = vi.fn();
    render(<Sidebar onCommit={commit} />);
    await tick(0);
    expect(renders()).toBeGreaterThanOrEqual(COUNT);

    commit.mockClear();
    vi.mocked(rowModel.deriveRowModel).mockClear();
    await tick(GAP);
    expect(commit).not.toHaveBeenCalled();
    expect(renders()).toBe(0);

    await tick(GAP);
    expect(renders()).toBe(0);
    await tick(GAP);
    expect(renders()).toBe(1);
  });

  it("updates only the snoozed row at its next label boundary with idle decay off", async () => {
    const data = poll(10n);
    data.sessions[0]!.snoozed_until = new Date(Date.now() + 5 * 60_000 + 4000).toISOString();
    vi.mocked(fetchSessions).mockImplementation(async () => structuredClone(data));
    const commit = vi.fn();
    const view = render(<Sidebar onCommit={commit} />);
    await tick(0);
    expect(view.getByText("5m")).toBeTruthy();
    commit.mockClear();
    vi.mocked(rowModel.deriveRowModel).mockClear();
    await tick(GAP);
    expect(commit).not.toHaveBeenCalled();
    await tick(GAP);
    expect(view.getByText("4m")).toBeTruthy();
    expect(renders()).toBe(1);
  });

  it("keeps enabled idle decay moving across equal-cursor polls", async () => {
    const data = poll(10n);
    for (const session of data.sessions) {
      session.status = "Idle";
      session.idle_entered_at = new Date().toISOString();
    }
    vi.mocked(fetchSessions).mockImplementation(async () => structuredClone(data));
    const { result } = renderHook(() => useWorkspaces(useSessions().sessions), {
      wrapper: ({ children }) => (
        <IdleDecayWindowContext.Provider value={6000}>{children}</IdleDecayWindowContext.Provider>
      ),
    });
    await tick(0);
    expect(result.current[0]?.status).toBe("active");
    const fresh = result.current;
    await tick(GAP);
    expect(result.current).toBe(fresh);
    await tick(GAP);
    expect(result.current[0]?.status).toBe("idle");
    const expired = result.current;
    await tick(GAP);
    expect(result.current).toBe(expired);
  });
});
