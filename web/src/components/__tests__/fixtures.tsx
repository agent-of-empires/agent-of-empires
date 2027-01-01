/* eslint-disable react-refresh/only-export-components */
import { useMemo, useState, type ReactNode } from "react";
import { fireEvent, render, renderHook, screen } from "@testing-library/react";
import { vi } from "vitest";
import { useSidebarTriage } from "../../hooks/useSidebarTriage";
import type { RuntimeCursor, SessionMutation } from "../../lib/api";
import type { SessionResponse, Workspace } from "../../lib/types";
import { sessionWorkspaces } from "../../lib/sessionWorkspace";
import { SidebarCompactContext } from "../../lib/sidebarCompact";
import { SessionRowTagContext, type SessionRowTagMode } from "../../lib/sessionRowTag";
import { UnreadIndicatorContext } from "../../lib/unreadIndicator";
import { IdleDecayWindowContext } from "../../lib/idleDecay";
import { SessionRow } from "../sidebar/SessionRow";
import type { RowActivate, RowBulkApi } from "../sidebar/types";
import { SessionActionProvider } from "../sidebar/SessionActionProvider";
import type { WorkspaceSidebar } from "../WorkspaceSidebar";
import { buildSessionGroups } from "../../lib/sidebarGroups";
import { compareWorkspacesByCustomOrder } from "../../lib/sidebarSort";
import { useKeyboardShortcuts, type ShortcutActions } from "../../hooks/useKeyboardShortcuts";

/** Mounts the app's capture-phase shortcuts; the returned spy counts Escapes that reach the app. */
export function appEscape() {
  const onEscape = vi.fn();
  const noop = () => {};
  const actions: ShortcutActions = {
    onNew: noop,
    onFocusSidebar: noop,
    onNewScratch: noop,
    onDiff: noop,
    onEscape,
    onHelp: noop,
    onSettings: noop,
    onPalette: noop,
    onToggleSidebar: noop,
    onToggleRightPanel: noop,
    onToggleTerminalFocus: noop,
    onSwitchTerminal: noop,
  };
  renderHook(() => useKeyboardShortcuts(() => actions));
  return onEscape;
}

export function makeSession(over: Partial<SessionResponse> = {}): SessionResponse {
  return {
    id: "s1",
    title: "row title",
    project_path: "/p",
    group_path: "/p",
    tool: "claude",
    status: "Idle",
    yolo_mode: false,
    lifecycle_generation: 0,
    created_at: "2025-01-01T00:00:00Z",
    last_accessed_at: null,
    idle_entered_at: null,
    last_error: null,
    branch: null,
    main_repo_path: null,
    is_sandboxed: false,
    has_managed_worktree: false,
    has_terminal: true,
    profile: "default",
    cleanup_defaults: { delete_worktree: false, delete_branch: false, delete_sandbox: false, delete_to_trash: false },
    remote_owner: null,
    notify_on_waiting: null,
    notify_on_idle: null,
    notify_on_error: null,
    workspace_repos: [],
    ...over,
  } as SessionResponse;
}

export function makeWorkspace(id: string, sessions: SessionResponse[], over: Partial<Workspace> = {}): Workspace {
  return {
    id,
    branch: null,
    projectPath: "/p",
    displayName: id,
    agents: ["claude"],
    primaryAgent: "claude",
    status: "idle",
    sessions,
    ...over,
  } as Workspace;
}

export function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", "aoe-runtime-epoch": "boot", "aoe-runtime-revision": "1" },
  });
}

/** A pane that serves no structured surface; the menu reads this on open. */
export const PANE_SURFACES = {
  runtime: "pane",
  terminal: { keys: true, live_send: "single", attachment: "many" },
  structured: { transcript: "none", prompt: "none", plan: "none", approvals: "none", keys: false },
};

/** Stubs `fetch` with a spy answering `{ id: "s1" }`; call from `beforeEach` and unstub globals after.
 *  An on-open surfaces read answers directly and is kept out of the spy, which tracks writes. */
export function stubFetch() {
  const spy = vi.fn<typeof fetch>(async (url, init) => {
    const session = makeSession(init?.body ? JSON.parse(init.body as string) : {});
    const typedEdit = /\/api\/sessions\/[^/]+(?:\/worktree-name)?$/.test(String(url));
    return jsonResponse(typedEdit ? { ...session, outcome: { warnings: [] } } : session);
  });
  vi.stubGlobal("fetch", (input: RequestInfo | URL, init?: RequestInit) =>
    /\/api\/sessions\/[^/]+\/surfaces$/.test(String(input))
      ? Promise.resolve(jsonResponse(PANE_SURFACES))
      : spy(input, init),
  );
  return spy;
}

/** The JSON body of the spy's first call, plus its url and method. */
export function firstRequest(spy: ReturnType<typeof stubFetch>) {
  const [url, init] = spy.mock.calls[0]!;
  return { url, method: init?.method, body: JSON.parse(init!.body as string) };
}

const SINGLE_BULK_API: RowBulkApi = {
  prepareScope: () => ({ kind: "single" }),
  pin: () => {},
  archive: () => {},
  snooze: () => {},
};

interface RowOptions {
  readOnly?: boolean;
  isActive?: boolean;
  onCreateSession?: (repoPath: string) => void;
  compact?: boolean;
  rowTagMode?: SessionRowTagMode;
  unread?: boolean;
  /** Idle decay's window; a fresh Idle Session counts as live within it. */
  idleDecayWindowMs?: number;
  onStop?: (sessionId: string) => void;
  onStart?: (sessionId: string) => void;
  onRetrySandboxCleanup?: (sessionId: string, attemptId: string) => void;
  onSwitchView?: (sessionId: string, toStructured: boolean, deviceLocal?: boolean) => void;
  onActivate?: RowActivate;
  activeSessionId?: string | null;
  bulkApi?: RowBulkApi;
  canToggleMcp?: boolean;
}

/** A single unselected SessionRow wired to the real triage hook, as the sidebar wires it. */
function Row({
  ws,
  readOnly,
  isActive = false,
  onCreateSession,
  onStop,
  onStart,
  onRetrySandboxCleanup,
  onSwitchView,
  onActivate = () => {},
  activeSessionId = null,
  bulkApi = SINGLE_BULK_API,
  canToggleMcp = true,
}: RowOptions & { ws: Workspace }) {
  const triage = useSidebarTriage(useMemo(() => [ws, ...sessionWorkspaces([ws])], [ws]));
  const [canonical, setCanonical] = useState({
    source: ws,
    workspace: ws,
    observedById: {} as Record<string, RuntimeCursor>,
  });
  if (canonical.source !== ws) setCanonical({ source: ws, workspace: ws, observedById: {} });
  const onSessionMutation = ({ session, cursor }: SessionMutation) =>
    setCanonical((current) => ({
      ...current,
      workspace: {
        ...current.workspace,
        sessions: current.workspace.sessions.map((row) => (row.id === session.id ? session : row)),
      },
      observedById: { ...current.observedById, [session.id]: cursor },
    }));
  return (
    <SessionActionProvider
      sessions={canonical.workspace.sessions}
      runtimeEpoch="boot"
      observedById={canonical.observedById}
      onSessionMutation={onSessionMutation}
      readOnly={readOnly}
    >
      <SessionRow
        rowKey={ws.id}
        workspace={canonical.workspace}
        runtimeEpoch="boot"
        onSessionMutation={onSessionMutation}
        isActive={isActive}
        isSelected={false}
        onActivate={onActivate}
        activeSessionId={activeSessionId}
        optimisticFor={ws.sessions.length > 1 ? triage.optimisticFor : undefined}
        onCreateSession={onCreateSession}
        onStop={onStop}
        onStart={onStart}
        onRetrySandboxCleanup={onRetrySandboxCleanup}
        onSwitchView={onSwitchView}
        readOnly={readOnly}
        optimistic={triage.optimisticFor(ws)}
        onPinToggle={triage.pinToggle}
        onArchiveToggle={triage.archiveToggle}
        onSnooze={triage.snooze}
        onUnreadToggle={triage.unreadToggle}
        onIgnoreToggle={triage.ignoreToggle}
        onHideToggle={triage.hideToggle}
        onReclaimOwnership={triage.reclaimOwnership}
        bulkApi={bulkApi}
        canToggleMcp={canToggleMcp}
      />
    </SessionActionProvider>
  );
}

function Providers({
  children,
  rowTagMode = "branch",
  compact = false,
  unread,
  idleDecayWindowMs,
}: RowOptions & { children: ReactNode }) {
  let inner = (
    <SidebarCompactContext.Provider value={compact}>
      <SessionRowTagContext.Provider value={rowTagMode}>{children}</SessionRowTagContext.Provider>
    </SidebarCompactContext.Provider>
  );
  if (idleDecayWindowMs !== undefined)
    inner = <IdleDecayWindowContext.Provider value={idleDecayWindowMs}>{inner}</IdleDecayWindowContext.Provider>;
  return unread === undefined ? (
    inner
  ) : (
    <UnreadIndicatorContext.Provider value={unread}>{inner}</UnreadIndicatorContext.Provider>
  );
}

export function renderRow(ws: Workspace, options: RowOptions = {}) {
  const ui = (w: Workspace, o: RowOptions) => (
    <Providers {...o}>
      <Row ws={w} {...o} />
    </Providers>
  );
  const utils = render(ui(ws, options));
  return { ...utils, rerenderRow: (w: Workspace, o: RowOptions = options) => utils.rerender(ui(w, o)) };
}

/** Renders a row and opens its context menu; returns the menu element. */
export function openRowMenu(ws: Workspace, options: RowOptions & { expandMore?: boolean } = {}) {
  renderRow(ws, options);
  fireEvent.contextMenu(screen.getByTestId("sidebar-session-row"));
  const more = screen.queryByTestId("sidebar-context-menu-more");
  if (more && options.expandMore !== false) fireEvent.click(more);
  return screen.getByTestId("sidebar-context-menu");
}

type SidebarProps = React.ComponentProps<typeof WorkspaceSidebar>;

/** Every WorkspaceSidebar prop with a no-op default, grouped by Groups over `workspaces`. */
export function sidebarProps(workspaces: Workspace[], over: Partial<SidebarProps> = {}): SidebarProps {
  const noop = () => {};
  return {
    runtimeEpoch: "boot",
    onSessionMutation: noop,
    groupBy: "group",
    sort: "custom",
    onGroupByChange: noop,
    onSortChange: noop,
    groups: buildSessionGroups(workspaces, {
      idleDecayWindowMs: 60_000,
      compareWorkspace: compareWorkspacesByCustomOrder(workspaces.map((w) => w.id)),
      isCollapsed: () => false,
    }),
    nestedGroups: [],
    hiddenGroups: {},
    onToggleRepo: noop,
    onToggleSubgroup: noop,
    onMoveWorkspace: noop,
    onMoveRepository: noop,
    onMoveGroup: noop,
    activeId: null,
    activeSessionId: null,
    open: true,
    onOpenChange: noop,
    onSelect: vi.fn(),
    onToggleGroup: noop,
    onNew: noop,
    onCreateSession: noop,
    savedProjects: [],
    onAddProject: noop,
    onEditProject: noop,
    onRemoveProject: noop,
    onSettings: noop,
    onRetryTrash: vi.fn(async () => {}),
    pluginSortRef: null,
    onPluginSortChange: noop,
    ...over,
  };
}
