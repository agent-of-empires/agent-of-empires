// @vitest-environment jsdom
import { act, cleanup, render } from "@testing-library/react";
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
import { makeSession } from "../../__tests__/fixtures";
import { SessionActionProvider } from "../SessionActionProvider";
import { SessionRow } from "../SessionRow";

const GAP = 3000;
const COUNT = 50;
const onActivate = () => {};
const bulkApi = { prepareScope: () => ({ kind: "single" as const }), pin() {}, archive() {}, snooze() {} };

function Sidebar() {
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
    makeSession({ id: `s${i}`, title: `s${i}`, project_path: `/p/${i}`, main_repo_path: `/p/${i}` }),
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
  it("re-renders no row for an unchanged poll and only the changed row for one change", async () => {
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(poll(10n))
      .mockResolvedValueOnce(poll(11n))
      .mockResolvedValue(poll(12n, "s7"));
    render(<Sidebar />);
    await tick(0);
    expect(renders()).toBeGreaterThanOrEqual(COUNT);

    vi.mocked(rowModel.deriveRowModel).mockClear();
    await tick(GAP);
    expect(renders()).toBe(0);

    await tick(GAP);
    expect(renders()).toBe(1);
  });
});
