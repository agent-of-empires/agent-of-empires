import { Fragment, useCallback, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { ArrowUpRight, RotateCcw, Trash2, X } from "lucide-react";
import type { Workspace } from "../../lib/types";
import { isSessionActive } from "../../lib/session";
import { useIdleDecayWindowMs } from "../../lib/idleDecay";
import { workspaceTrashedAtMs } from "../../lib/sidebarSort";
import { hasPendingTrash, trashRecoveryTarget } from "../../lib/trashActions";
import type { TrashRecoveryTarget } from "../../lib/trashActions";
import { MENU } from "../../lib/surfaces";
import { ContextMenu, MenuItem } from "../ContextMenu";
import { CornerCount } from "../CornerCount";
import { EmptyTrashConfirm } from "../EmptyTrashConfirm";
import { useContextMenu } from "../useContextMenu";
import { useOutsideDismiss } from "../useOutsideDismiss";
import { nearest, refocusWhenRemoved } from "./keyboardNav";
import type { RowActivate } from "./types";

const ACTION =
  "inline-flex h-7 items-center rounded-md border px-2.5 text-[12px] md:text-meta font-medium cursor-pointer transition-colors";
const DANGER = `${ACTION} gap-1.5 border-status-error/30 bg-status-error/10 text-status-error/85 hover:border-status-error/50 hover:bg-status-error/15 hover:text-status-error`;

/** Footer Trash control; kept outside the filtered list so recovery stays reachable while a filter hides every row. */
export function TrashMenu({
  trashedWorkspaces,
  trashedCount,
  loaded,
  onLoad,
  readOnly,
  runtimeEpoch,
  onRetryTrash,
  onOpen,
  onRestore,
  onDelete,
  onEmptyTrash,
}: {
  trashedWorkspaces: Workspace[];
  /** Trashed sessions the daemon reports; shown until the rows load and the workspace count replaces it. */
  trashedCount: number;
  loaded: boolean;
  /** Asks for the trash rows, which the session list omits. */
  onLoad: () => void;
  readOnly?: boolean;
  runtimeEpoch: string | null;
  onRetryTrash: (target: TrashRecoveryTarget) => Promise<void>;
  onOpen: RowActivate;
  onRestore: (sessionIds: string[]) => void;
  onDelete: (sessionIds: string[]) => void;
  onEmptyTrash: (workspaces: Workspace[]) => void;
}) {
  const [open, setOpen] = useState(false);
  const [confirmEmpty, setConfirmEmpty] = useState<Workspace[] | null>(null);
  const [panelPosition, setPanelPosition] = useState<{ left: number; bottom: number; width: number } | null>(null);
  const ref = useRef<HTMLDivElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);

  const positionPanel = useCallback(() => {
    const rect = ref.current?.getBoundingClientRect();
    if (!rect) return;
    const gutter = 8;
    const width = Math.min(420, window.innerWidth - gutter * 2);
    const left = Math.min(Math.max(gutter, rect.left), Math.max(gutter, window.innerWidth - width - gutter));
    setPanelPosition({ left, bottom: Math.max(gutter, window.innerHeight - rect.top + gutter), width });
  }, []);

  const idleDecayWindowMs = useIdleDecayWindowMs();
  const { menu, menuRef, openMenu, closeMenu } = useContextMenu<{
    x: number;
    y: number;
    ws: Workspace;
    epoch: string | null;
    row: HTMLElement;
  }>();
  const menuOpenerRef = useRef<HTMLElement | null>(null);

  // The Empty Trash confirm portals outside both refs and owns dismissal while it is up; the
  // row menu also portals, so it counts as inside.
  useOutsideDismiss(open && !confirmEmpty, [ref, panelRef, menuRef], () => setOpen(false), true);

  const sessionIds = (ws: Workspace) => ws.sessions.map((s) => s.id);
  const openWorkspace = (ws: Workspace) => {
    setOpen(false);
    const target = ws.sessions.find((s) => isSessionActive(s, idleDecayWindowMs)) ?? ws.sessions[0];
    onOpen(ws.id, { metaKey: false, ctrlKey: false, shiftKey: false }, target?.id ?? null);
  };
  const restoreWorkspace = (ws: Workspace) => {
    const ids = sessionIds(ws);
    if (ids.length > 0) onRestore(ids);
  };
  /** Restore takes its row away: focus goes to the next row's Restore, else Trash, else the list. */
  const restoreFrom = (ws: Workspace, button: HTMLElement) => {
    restoreWorkspace(ws);
    const sidebar = ref.current?.closest<HTMLElement>('[role="navigation"]');
    const toggle = ref.current?.querySelector<HTMLElement>("button");
    if (!sidebar || !toggle) return;
    const restores = panelRef.current?.querySelectorAll<HTMLElement>('[data-testid="sidebar-trash-restore"]') ?? [];
    refocusWhenRemoved(button, sidebar, [...nearest([...restores], button), toggle]);
  };
  const deleteWorkspace = (ws: Workspace) => {
    setOpen(false);
    onDelete(sessionIds(ws));
  };

  useLayoutEffect(() => {
    if (!open) return;
    positionPanel();
    window.addEventListener("resize", positionPanel);
    window.addEventListener("scroll", positionPanel, true);
    return () => {
      window.removeEventListener("resize", positionPanel);
      window.removeEventListener("scroll", positionPanel, true);
    };
  }, [open, positionPanel]);

  // Sessions, the unit the daemon reports before the rows load, so the badge does not change meaning when Trash opens.
  const loadedCount = trashedWorkspaces.reduce((sum, ws) => sum + ws.sessions.length, 0);
  const count = loaded ? loadedCount : loadedCount || trashedCount;
  const label = `Trash, ${count} ${count === 1 ? "session" : "sessions"}`;
  const pendingMenu = menu?.ws.sessions.some(hasPendingTrash) ?? false;
  const menuTargets = menu
    ? menu.ws.sessions
        .map((session) => trashRecoveryTarget(session, menu.epoch))
        .filter((target): target is TrashRecoveryTarget => target !== null)
    : [];

  return (
    <div ref={ref} className="relative shrink-0">
      <button
        onClick={() => {
          if (!open) {
            positionPanel();
            onLoad();
          }
          setOpen((o) => !o);
        }}
        aria-expanded={open}
        aria-controls={open ? "sidebar-trash-panel" : undefined}
        data-testid="sidebar-trash-toggle"
        className="relative w-8 h-8 flex items-center justify-center rounded-md text-text-secondary hover:text-text-primary hover:bg-surface-800/50 cursor-pointer transition-colors"
        title={label}
        aria-label={label}
      >
        <span className="relative">
          <Trash2 className="h-4 w-4" />
          <CornerCount count={count} testId="sidebar-trash-count" />
        </span>
      </button>
      {open &&
        panelPosition &&
        createPortal(
          <div
            ref={panelRef}
            id="sidebar-trash-panel"
            role="region"
            aria-label="Trash"
            data-testid="sidebar-trash-menu"
            className={`fixed z-40 flex max-h-[min(520px,calc(100dvh-5rem))] flex-col overflow-hidden ${MENU} animate-fade-in`}
            style={panelPosition}
          >
            <div className="flex items-start justify-between gap-3 border-b border-surface-700/60 px-4 py-3">
              <div className="min-w-0">
                <div className="flex items-center gap-2">
                  <Trash2 className="h-4 w-4 shrink-0 text-text-muted" />
                  <h2 className="text-sm font-semibold text-text-primary">Trash</h2>
                  <span className="rounded-full bg-surface-900 px-2 py-0.5 text-[11px] md:text-meta font-mono tabular-nums text-text-dim leading-none">
                    {count}
                  </span>
                </div>
                <p className="mt-1 text-meta text-text-secondary">Restore sessions, or delete them permanently.</p>
              </div>
              <div className="flex shrink-0 items-center gap-1">
                {!readOnly && loaded && (
                  <button
                    type="button"
                    onClick={() => setConfirmEmpty(trashedWorkspaces)}
                    data-testid="sidebar-trash-empty"
                    title="Empty Trash"
                    aria-label="Empty Trash"
                    className={DANGER}
                  >
                    <Trash2 className="h-3.5 w-3.5 shrink-0" />
                    Empty Trash
                  </button>
                )}
                <button
                  type="button"
                  onClick={() => setOpen(false)}
                  aria-label="Close Trash"
                  className="-mr-1 rounded-md p-1 text-text-muted hover:bg-surface-700/50 hover:text-text-primary cursor-pointer transition-colors"
                >
                  <X className="h-4 w-4" />
                </button>
              </div>
            </div>

            <div className="min-h-0 flex-1 overflow-y-auto p-2">
              <div className="space-y-1">
                {[...trashedWorkspaces]
                  .sort((a, b) => workspaceTrashedAtMs(b) - workspaceTrashedAtMs(a))
                  .map((ws) => (
                    <TrashRow
                      key={ws.id}
                      ws={ws}
                      readOnly={readOnly}
                      runtimeEpoch={runtimeEpoch}
                      onRetryTrash={onRetryTrash}
                      onOpen={() => openWorkspace(ws)}
                      onRestore={(button) => restoreFrom(ws, button)}
                      onDelete={() => deleteWorkspace(ws)}
                      onContextMenu={(x, y, row) => {
                        // The row takes no focus itself: the button that had it, else the row's first.
                        const focused = row.querySelector<HTMLElement>(":focus");
                        menuOpenerRef.current = focused ?? row.querySelector("button");
                        openMenu({ x, y, ws, epoch: runtimeEpoch, row });
                      }}
                    />
                  ))}
              </div>
            </div>
          </div>,
          document.body,
        )}
      {open && menu && (
        <ContextMenu
          menu={menu}
          menuRef={menuRef}
          testId="sidebar-trash-context-menu"
          onClose={closeMenu}
          returnFocusTo={menuOpenerRef}
        >
          <MenuItem
            onClick={() => {
              closeMenu();
              openWorkspace(menu.ws);
            }}
            testId="sidebar-trash-context-menu-open"
            icon={<ArrowUpRight />}
          >
            Open
          </MenuItem>
          {!readOnly &&
            (pendingMenu ? (
              <>
                {menuTargets.map((target) => (
                  <Fragment key={target.id}>
                    <MenuItem
                      onClick={() => {
                        closeMenu();
                        void onRetryTrash(target);
                      }}
                      detail={target.title}
                      testId="sidebar-trash-context-menu-retry"
                      icon={<RotateCcw />}
                    >
                      Retry Trash
                    </MenuItem>
                  </Fragment>
                ))}
                {menuTargets.length === 0 && (
                  <p className="px-3 py-2 text-meta text-text-secondary">Recovery needs a current session identity.</p>
                )}
              </>
            ) : (
              <>
                <MenuItem
                  onClick={() => {
                    // The menu closes under the focus, so the row's own button takes it and passes it on.
                    const button = menu.row.querySelector<HTMLElement>('[data-testid="sidebar-trash-restore"]');
                    closeMenu();
                    button?.focus({ preventScroll: true });
                    if (button) restoreFrom(menu.ws, button);
                    else restoreWorkspace(menu.ws);
                  }}
                  testId="sidebar-trash-context-menu-restore"
                  icon={<RotateCcw />}
                >
                  Restore
                </MenuItem>
                <MenuItem
                  onClick={() => {
                    closeMenu();
                    deleteWorkspace(menu.ws);
                  }}
                  testId="sidebar-trash-context-menu-delete"
                  icon={<X />}
                  danger
                >
                  Delete permanently
                </MenuItem>
              </>
            ))}
        </ContextMenu>
      )}
      {confirmEmpty &&
        createPortal(
          <EmptyTrashConfirm
            sessionCount={confirmEmpty.reduce((n, ws) => n + ws.sessions.length, 0)}
            onConfirm={() => {
              setConfirmEmpty(null);
              setOpen(false);
              onEmptyTrash(confirmEmpty);
            }}
            onCancel={() => setConfirmEmpty(null)}
          />,
          document.body,
        )}
    </div>
  );
}

function TrashRow({
  ws,
  readOnly,
  runtimeEpoch,
  onRetryTrash,
  onOpen,
  onRestore,
  onDelete,
  onContextMenu,
}: {
  ws: Workspace;
  readOnly?: boolean;
  runtimeEpoch: string | null;
  onRetryTrash: (target: TrashRecoveryTarget) => Promise<void>;
  onOpen: () => void;
  onRestore: (button: HTMLElement) => void;
  onDelete: () => void;
  onContextMenu: (x: number, y: number, row: HTMLElement) => void;
}) {
  const sessionCount = ws.sessions.length;
  const pendingSessions = ws.sessions.filter(hasPendingTrash);
  return (
    <div
      data-testid="sidebar-trash-row"
      onContextMenu={(e) => {
        e.preventDefault();
        // Every row shares one menu, whose document listener would close the menu just opened.
        e.stopPropagation();
        onContextMenu(e.clientX, e.clientY, e.currentTarget);
      }}
      className="rounded-md border border-surface-700/30 bg-surface-900/20 px-3 py-2.5 text-[13px] md:text-body text-text-secondary"
    >
      <div className="min-w-0">
        <div className="truncate font-medium text-text-primary" title={ws.displayName}>
          {ws.displayName}
        </div>
        <div className="mt-0.5 flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 text-meta text-text-secondary">
          <span className="max-w-full truncate font-mono" title={ws.projectPath}>
            {ws.projectPath}
          </span>
          {ws.branch && (
            <span className="max-w-full truncate font-mono text-accent-500" title={ws.branch}>
              {ws.branch}
            </span>
          )}
          <span>{sessionCount === 1 ? "1 session" : `${sessionCount} sessions`}</span>
        </div>
      </div>
      <div className="mt-2 flex flex-wrap items-center gap-2">
        <button
          type="button"
          onClick={onOpen}
          data-testid="sidebar-trash-open"
          className={`${ACTION} border-surface-700/50 text-text-secondary hover:border-surface-600 hover:bg-surface-700/40 hover:text-text-primary`}
        >
          Open
        </button>
        {!readOnly && pendingSessions.length === 0 && (
          <>
            <button
              type="button"
              onClick={(e) => onRestore(e.currentTarget)}
              data-testid="sidebar-trash-restore"
              title="Restore"
              aria-label="Restore"
              className={`${ACTION} gap-1.5 border-accent-500/30 bg-accent-500/10 text-accent-500 hover:border-accent-500/50 hover:bg-accent-500/15 hover:text-accent-600`}
            >
              <RotateCcw className="h-3.5 w-3.5 shrink-0" />
              Restore
            </button>
            <button
              type="button"
              onClick={onDelete}
              data-testid="sidebar-trash-purge"
              title="Delete permanently"
              aria-label="Delete permanently"
              className={DANGER}
            >
              <X className="h-3.5 w-3.5 shrink-0" />
              Delete
            </button>
          </>
        )}
      </div>
      {!readOnly &&
        pendingSessions.map((session) => {
          const target = trashRecoveryTarget(session, runtimeEpoch);
          return target ? (
            <TrashRecoveryRow
              key={`${session.id}:${target.epoch}:${target.expected_generation}`}
              target={target}
              onRetry={onRetryTrash}
            />
          ) : (
            <p key={session.id} className="mt-2 text-meta text-text-secondary">
              Recovery of {session.title} needs a current session identity.
            </p>
          );
        })}
    </div>
  );
}

function TrashRecoveryRow({
  target,
  onRetry,
}: {
  target: TrashRecoveryTarget;
  onRetry: (target: TrashRecoveryTarget) => Promise<void>;
}) {
  const [busy, setBusy] = useState(false);
  const pointerTarget = useRef<TrashRecoveryTarget | null>(null);
  const retry = async (event: React.MouseEvent<HTMLButtonElement>) => {
    const captured = event.detail === 0 ? target : pointerTarget.current;
    pointerTarget.current = null;
    if (!captured || captured.epoch !== target.epoch || captured.expected_generation !== target.expected_generation)
      return;
    setBusy(true);
    try {
      await onRetry(captured);
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="mt-2">
      <p className="truncate text-meta text-text-secondary">{target.title}: Trash unfinished</p>
      <div className="mt-1 flex flex-wrap gap-2">
        <button
          type="button"
          onPointerDown={() => {
            pointerTarget.current = target;
          }}
          onPointerCancel={() => {
            pointerTarget.current = null;
          }}
          onClick={retry}
          disabled={busy}
          className={`${ACTION} border-surface-700/50 text-text-secondary hover:bg-surface-700/40 disabled:opacity-50`}
          data-testid="sidebar-trash-retry"
        >
          Retry Trash
        </button>
      </div>
    </div>
  );
}
