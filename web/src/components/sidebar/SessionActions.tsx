import { useEffect, useState, type ReactNode, type RefObject } from "react";
import { createPortal } from "react-dom";
import type { SessionResponse, Workspace } from "../../lib/types";
import {
  createSession,
  setWorktreeName,
  smartRenameSession,
  summarizeSession,
  updateSessionGroup,
  removeSessionLink,
  saveSessionMcpAccess,
  fetchSessionSurfaces,
  type SessionMutation,
  type SessionSurfaces,
} from "../../lib/api";
import { reportFeatureUse } from "../../lib/featureUse";
import { useUnreadIndicatorEnabled } from "../../lib/unreadIndicator";
import { enterFocusWindow, openFocusWindow, requestOpenSession } from "../../lib/sessionRoute";
import { useIsCoarsePointer } from "../../hooks/useIsCoarsePointer";
import { requestSwitchAccount } from "../../lib/switchAccountTrigger";
import { requestSwitchAgent } from "../../lib/switchAgentTrigger";
import { reportError, reportInfo } from "../../lib/toastBus";
import { ContextMenu } from "../ContextMenu";
import { SessionGroupModal } from "../SessionGroupModal";
import { SessionMcpAccessModal } from "../SessionMcpAccessModal";
import { StatusGlyph } from "../StatusGlyph";
import { refocusNearbyWhenRemoved, type Section } from "./keyboardNav";
import type { RowModel } from "./rowModel";
import { BulkTriageMenuItems, SingleRowMenuItems, type SingleRowActions } from "./SessionRowMenu";
import type { SessionAction } from "./sessionActionTargets";
import { RecreateContainerDialog } from "./RecreateContainerDialog";
import { SessionMcpModal } from "./SessionMcpModal";
import { SnoozeModal } from "./SnoozeModal";
import { SwitchToolDialog } from "./SwitchToolDialog";
import type { RowBulkApi, RowContextScope } from "./types";
import { WorkdirNameModal } from "./WorkdirNameModal";
import { useSessionActions } from "./usePendingSetting";
import { useSurfacePreference } from "../../hooks/useSessionSurfaces";
import {
  hasStructuredSurface,
  resolveSurface,
  sessionRuntime,
  surfaceSwitchIsDeviceLocal,
  switchOffer,
  type Surface,
} from "../../lib/sessionSurface";

type Modal = "snooze" | "workdir" | "group" | "mcpAccess" | null;

/** What a session's actions call back into; the sidebar and a plugin page's host menu both supply them. */
export interface SessionActionHandlers {
  onSessionMutation: (mutation: SessionMutation) => void;
  /** Receives the row's sessions, which a group slice narrows to a subset of the workspace. */
  onDelete?: (sessionIds: string[]) => void;
  onStop?: (sessionId: string) => void;
  onStart?: (sessionId: string) => void;
  onRetrySandboxCleanup?: (sessionId: string, attemptId: string) => void;
  onSwitchView?: (sessionId: string, toStructured: boolean, deviceLocal?: boolean) => void;
  /** Opens the wizard prefilled from this row's project, like the group header's "+". */
  onCreateSession?: (repoPath: string) => void;
  onPinToggle: (ws: Workspace, pinned: boolean) => void;
  onArchiveToggle: (ws: Workspace, archived: boolean) => void;
  onSnooze: (ws: Workspace, minutes: number | null) => void;
  onUnreadToggle: (ws: Workspace, markUnread: boolean) => void;
  onIgnoreToggle: (sessionId: string, ignored: boolean) => void;
  onHideToggle: (session: SessionResponse) => void;
  onReclaimOwnership: (sessionId: string) => void;
  canToggleMcp?: boolean;
}

export type SessionMenuState = { x: number; y: number; scope: RowContextScope };

/** A session's context menu and the pickers it opens. Stays mounted while closed so a picker outlives the menu. */
export function SessionActionsMenu({
  menu,
  menuRef,
  closeMenu,
  returnFocusTo,
  workspace,
  model,
  setNotify,
  readOnly,
  handlers,
  onRename,
  bulkApi,
  extraItems,
}: {
  menu: SessionMenuState | null;
  menuRef: RefObject<HTMLDivElement | null>;
  closeMenu: () => void;
  returnFocusTo?: RefObject<HTMLElement | null>;
  workspace: Workspace;
  model: RowModel;
  setNotify: SingleRowActions["notify"];
  readOnly?: boolean;
  handlers: SessionActionHandlers;
  onRename: () => void;
  /** Required for a menu that can open on a bulk scope. */
  bulkApi?: RowBulkApi;
  extraItems?: ReactNode;
}) {
  const [modal, setModal] = useState<Modal>(null);
  const [recreating, setRecreating] = useState<SessionResponse | null>(null);
  const [switchingTool, setSwitchingTool] = useState<SessionResponse | null>(null);
  const [mcpSession, setMcpSession] = useState<SessionResponse | null>(null);
  const owner = useSessionActions();
  const unreadEnabled = useUnreadIndicatorEnabled();
  const [surfacePreference] = useSurfacePreference();
  // A missing entry is still pending, and `null` is a failed or mismatched read, which leaves the
  // runtime-conversion offer in charge as it was before this menu read surfaces.
  const [menuSurfaceCache, setMenuSurfaceCache] = useState<{
    key: string;
    documents: ReadonlyMap<string, SessionSurfaces | null>;
  }>({ key: "", documents: new Map() });
  // A pane can feed cards from a plugin without being in the ACP registry, so this read, not
  // `acp_capable`, is what tells a local switch from a conversion.
  const menuPaneRows = menu
    ? workspace.sessions.filter(
        (session) =>
          sessionRuntime(session) === "terminal" &&
          !session.trashed_at &&
          !session.archived_at &&
          !session.structured_view_off,
      )
    : [];
  // Read the rows a cards default could mislabel, plus the panes `acp_capable` reports nothing for.
  const menuSurfaceKey = menu ? menuPaneRows.map((session) => session.id).join("\u0000") : "";
  if (menuSurfaceCache.key !== menuSurfaceKey) {
    setMenuSurfaceCache({ key: menuSurfaceKey, documents: new Map() });
  }
  useEffect(() => {
    if (menuSurfaceKey.length === 0) return;
    const controller = new AbortController();
    const timeoutSignal = AbortSignal.timeout(5_000);
    // AbortSignal.any is unavailable on Safari < 17.4; fall back to a manual combination.
    const signal =
      typeof AbortSignal.any === "function"
        ? AbortSignal.any([controller.signal, timeoutSignal])
        : (() => {
            const combined = new AbortController();
            const abort = () => combined.abort();
            if (controller.signal.aborted || timeoutSignal.aborted) combined.abort();
            controller.signal.addEventListener("abort", abort, { once: true });
            timeoutSignal.addEventListener("abort", abort, { once: true });
            return combined.signal;
          })();
    let active = true;
    for (const id of menuSurfaceKey.split("\u0000")) {
      void fetchSessionSurfaces(id, signal).then((document) => {
        if (!active) return;
        setMenuSurfaceCache((previous) => {
          const base = previous.key === menuSurfaceKey ? previous.documents : new Map();
          return {
            key: menuSurfaceKey,
            documents: new Map(base).set(id, document?.runtime === "pane" ? document : null),
          };
        });
      });
    }
    return () => {
      active = false;
      controller.abort();
    };
  }, [menuSurfaceKey]);
  /** Whether this row's document has answered, and the document when the row's runtime matches it. */
  const menuDocument = (session: SessionResponse): { known: boolean; document: SessionSurfaces | null } => {
    if (menuSurfaceCache.key !== menuSurfaceKey || !menuSurfaceCache.documents.has(session.id)) {
      return { known: false, document: null };
    }
    const runtime = sessionRuntime(session) === "structured" ? "worker" : "pane";
    const document = menuSurfaceCache.documents.get(session.id) ?? null;
    return { known: true, document: document?.runtime === runtime ? document : null };
  };
  const offerFor = (session: SessionResponse): Surface => {
    const resolved = resolveSurface(menuDocument(session).document, surfacePreference, sessionRuntime(session));
    return switchOffer(resolved);
  };
  const deviceLocalFor = (session: SessionResponse): boolean | undefined => {
    const { known, document } = menuDocument(session);
    // An unknown menu document carries no advertised expectation, so a later click-time read
    // cannot be declared stale against it.
    if (!known) return undefined;
    return surfaceSwitchIsDeviceLocal(session, document, offerFor(session));
  };
  const switchViewTargets = [
    ...model.actionTargets.switchView.filter((session) => {
      if (sessionRuntime(session) !== "terminal") return true;
      // A pending read cannot tell a pane that serves structured view from one that serves none, so the
      // item waits for it; a failed read keeps the runtime-conversion offer this menu had before.
      return menuDocument(session).known;
    }),
    // A pane whose plugin feeds its transcript serves cards without ACP, so the row gets the
    // local switch even though `acp_capable` keeps it out of `actionTargets`.
    ...menuPaneRows.filter((session) => {
      if (model.actionTargets.switchView.some((t) => t.id === session.id)) return false;
      const { document } = menuDocument(session);
      return document !== null && hasStructuredSurface(document);
    }),
  ];
  // An installed dashboard on a phone cannot open a second window.
  const canOpenWindows = !useIsCoarsePointer();
  const { label } = model;
  const modelWithSwitchTargets = { ...model, actionTargets: { ...model.actionTargets, switchView: switchViewTargets } };
  const rowActions = buildRowActions(
    workspace,
    handlers,
    modelWithSwitchTargets,
    closeMenu,
    setModal,
    setRecreating,
    setSwitchingTool,
    setMcpSession,
    () => {
      if (model.firstSession) owner.openAttach(model.firstSession);
    },
    offerFor,
    deviceLocalFor,
  );
  // These list the Session in another section, which unmounts this row.
  const moving =
    <A extends unknown[]>(fn: (...args: A) => void, to?: Section, timeoutMs?: number) =>
    (...args: A) => {
      fn(...args);
      if (returnFocusTo?.current) refocusNearbyWhenRemoved(returnFocusTo.current, to, timeoutMs);
    };
  const pinUnhides = model.firstSession?.hidden_at != null;
  const actions = {
    ...rowActions,
    hide: moving(rowActions.hide, "hidden"),
    archive: moving(rowActions.archive, "sunk"),
    unsnooze: moving(rowActions.unsnooze),
    // The row goes only once the delete dialog is answered.
    remove: moving(rowActions.remove, "trash", 300_000),
    // This menu goes with the row, so it closes first and focus is back on the row by then.
    pin: pinUnhides
      ? moving(() => {
          closeMenu();
          rowActions.pin();
        })
      : rowActions.pin,
    openOwnWindow: canOpenWindows ? rowActions.openOwnWindow : undefined,
    rename: onRename,
    notify: setNotify,
  };

  return (
    <>
      {menu && (
        <ContextMenu
          menu={menu}
          menuRef={menuRef}
          testId="sidebar-context-menu"
          minWidth="min-w-[240px]"
          sheetOnMobile
          label={menu.scope.kind === "bulk" ? `${menu.scope.count} selected sessions` : `${label} actions`}
          heading={
            menu.scope.kind === "bulk" ? (
              <span className="text-sm text-text-primary">{menu.scope.count} selected</span>
            ) : (
              <span className="flex items-center gap-2 text-sm font-mono text-text-primary">
                <span className={`shrink-0 leading-none ${model.textClass}`}>
                  <StatusGlyph
                    status={model.status}
                    createdAt={model.createdAt}
                    idleEnteredAt={model.idleEnteredAt}
                    dormant={model.dormant}
                  />
                </span>
                <span className="min-w-0">
                  <span className="block truncate">{label}</span>
                  {model.sessionCount > 0 && (
                    <span
                      data-testid="sidebar-context-menu-summary"
                      className="block font-sans text-meta text-text-secondary"
                    >
                      {model.sessionCount === 1 && model.firstSession
                        ? `${model.firstSession.status} · ${model.firstSession.view === "structured" ? "Structured view" : "Terminal view"}`
                        : `${model.sessionCount} Sessions`}
                    </span>
                  )}
                </span>
              </span>
            )
          }
          onClose={closeMenu}
          returnFocusTo={returnFocusTo}
        >
          {menu.scope.kind === "bulk" && bulkApi ? (
            <BulkTriageMenuItems buckets={menu.scope.buckets} api={bulkApi} onDone={moving(closeMenu, "sunk")} />
          ) : (
            <SingleRowMenuItems
              model={modelWithSwitchTargets}
              readOnly={readOnly}
              unreadEnabled={unreadEnabled}
              actions={actions}
              offerFor={offerFor}
              deviceLocalFor={deviceLocalFor}
              extraItems={extraItems}
              onClose={closeMenu}
              menuRef={menuRef}
            />
          )}
        </ContextMenu>
      )}
      <RowModals
        modal={modal}
        setModal={setModal}
        model={model}
        returnFocusTo={returnFocusTo}
        onSessionMutation={handlers.onSessionMutation}
        onSnooze={moving((minutes: number) => {
          closeMenu();
          setModal(null);
          handlers.onSnooze(workspace, minutes);
        }, "sunk")}
      />
      {recreating &&
        createPortal(
          <RecreateContainerDialog
            sessionId={recreating.id}
            sessionTitle={recreating.title}
            onClose={() => setRecreating(null)}
          />,
          document.body,
        )}
      {switchingTool &&
        createPortal(
          <SwitchToolDialog
            sessionId={switchingTool.id}
            sessionTitle={switchingTool.title}
            currentTool={switchingTool.tool}
            isSandboxed={switchingTool.is_sandboxed}
            hasWorktree={
              switchingTool.has_worktree ??
              (switchingTool.has_managed_worktree || !!switchingTool.has_cleanable_worktree)
            }
            profile={switchingTool.profile}
            onClose={() => setSwitchingTool(null)}
            returnFocusTo={returnFocusTo}
          />,
          document.body,
        )}
      {mcpSession &&
        createPortal(
          <SessionMcpModal
            session={workspace.sessions.find((s) => s.id === mcpSession.id) ?? mcpSession}
            onClose={() => setMcpSession(null)}
            returnFocusTo={returnFocusTo}
          />,
          document.body,
        )}
    </>
  );
}

/** Menu actions; each closes the menu first so its dismiss listener cannot race a modal mount.
 *  Pin, unread and notify are in-place toggles that keep it open; the row supplies notify. */
function buildRowActions(
  workspace: Workspace,
  props: SessionActionHandlers,
  model: RowModel,
  closeMenu: () => void,
  setModal: (m: Modal) => void,
  setRecreating: (session: SessionResponse) => void,
  setSwitchingTool: (session: SessionResponse) => void,
  setMcpSession: (session: SessionResponse) => void,
  openAttach: () => void,
  offerFor: (session: SessionResponse) => Surface,
  deviceLocalFor: (session: SessionResponse) => boolean | undefined,
): Omit<SingleRowActions, "rename" | "notify"> {
  const after = (fn: () => unknown) => () => {
    closeMenu();
    void fn();
  };
  // Re-checks the chosen session against the live row, since it can change while the menu is open.
  const afterTarget = (action: SessionAction, fn: (s: SessionResponse) => unknown) => (sessionId: string) => {
    closeMenu();
    const session = workspace.sessions.find((s) => s.id === sessionId);
    if (!session || !model.actionTargets[action].some((t) => t.id === sessionId)) {
      reportError("That session changed. Please try again.");
      return;
    }
    void fn(session);
  };
  return {
    newSession:
      props.onCreateSession && model.newSessionRepoPath
        ? after(() => props.onCreateSession!(model.newSessionRepoPath!))
        : undefined,
    editWorkdir: after(() => setModal("workdir")),
    addProject: after(openAttach),
    editGroup: after(() => setModal("group")),
    editMcpAccess: after(() => setModal("mcpAccess")),
    switchView: afterTarget("switchView", (s) => {
      void props.onSwitchView?.(s.id, offerFor(s) === "structured", deviceLocalFor(s));
    }),
    // The dialog lives in the session's Composer, so navigate first; a pending latch opens it on mount.
    switchAgent: afterTarget("switchAgent", (s) => {
      if (s.view !== "structured") return setSwitchingTool(s);
      requestOpenSession(s.id);
      requestSwitchAgent(s.id);
    }),
    switchAccount: afterTarget("switchAccount", (s) => {
      requestOpenSession(s.id);
      requestSwitchAccount(s.id);
    }),
    fork: afterTarget("fork", async (s) => {
      reportFeatureUse("fork");
      const result = await createSession({
        path: s.project_path,
        tool: s.tool,
        view: "structured",
        profile: s.profile || undefined,
        fork_from: s.acp_session_id!,
        sandbox: s.is_sandboxed || undefined,
      });
      if (result.ok && result.session) requestOpenSession(result.session.id);
      else reportError(result.error ?? "Could not fork this session. Please try again.");
    }),
    autoName: afterTarget("autoName", async (s) => {
      reportFeatureUse("auto_name");
      const result = await smartRenameSession(s.id);
      if (!result.ok) reportError(result.message ?? "Could not start auto-name. Please try again.");
    }),
    summarize: afterTarget("summarize", async (s) => {
      reportFeatureUse("summarize");
      const result = await summarizeSession(s.id);
      if (result.ok) reportInfo("Summarizing the conversation so far…");
      else reportError(result.message ?? "Could not start the summary. Please try again.");
    }),
    showOnly: afterTarget("showOnly", (s) => {
      reportFeatureUse("focus_mode");
      enterFocusWindow(s.id);
    }),
    openOwnWindow: afterTarget("openOwnWindow", (s) => {
      reportFeatureUse("focus_mode");
      openFocusWindow(s.id);
    }),
    stop: afterTarget("stop", (s) => props.onStop?.(s.id)),
    start: afterTarget("start", (s) => props.onStart?.(s.id)),
    retrySandboxCleanup:
      props.onRetrySandboxCleanup &&
      afterTarget("retrySandboxCleanup", (s) => {
        if (s.sandbox_cleanup) props.onRetrySandboxCleanup?.(s.id, s.sandbox_cleanup.attempt_id);
      }),
    recreateContainer: afterTarget("recreateContainer", setRecreating),
    mcpServers: props.canToggleMcp ? afterTarget("mcpServers", setMcpSession) : undefined,
    pin: () => props.onPinToggle(workspace, !model.effectivePinned),
    archive: after(() => props.onArchiveToggle(workspace, !model.effectiveArchived)),
    ignore: (sessionId: string) => {
      closeMenu();
      const session = workspace.sessions.find((s) => s.id === sessionId);
      if (!session) return;
      props.onIgnoreToggle(sessionId, session.ignored_at == null);
    },
    hide: afterTarget("hide", (s) => props.onHideToggle(s)),
    reclaimOwnership: afterTarget("reclaimOwnership", (s) => props.onReclaimOwnership(s.id)),
    openSnooze: after(() => setModal("snooze")),
    unsnooze: after(() => {
      setModal(null);
      props.onSnooze(workspace, null);
    }),
    unread: () => props.onUnreadToggle(workspace, !model.effectiveUnread),
    remove: after(() => props.onDelete?.(workspace.sessions.map((s) => s.id))),
  };
}

function RowModals({
  modal,
  setModal,
  model,
  returnFocusTo,
  onSnooze,
  onSessionMutation,
}: {
  modal: Modal;
  setModal: (m: Modal) => void;
  model: RowModel;
  returnFocusTo?: RefObject<HTMLElement | null>;
  onSnooze: (minutes: number) => void;
  onSessionMutation: SessionActionHandlers["onSessionMutation"];
}) {
  const { label, sessionId } = model;
  const close = () => setModal(null);
  if (modal === "snooze") {
    return createPortal(
      <SnoozeModal title={label} returnFocusTo={returnFocusTo} onCancel={close} onPick={onSnooze} />,
      document.body,
    );
  }
  if (modal === "group") {
    return createPortal(
      <SessionGroupModal
        sessionTitle={model.sessionTitle || label}
        currentGroup={model.firstSession?.group_path ?? ""}
        profile={model.firstSession?.profile}
        onSave={async (group) => {
          if (!sessionId) return false;
          const mutation = await updateSessionGroup(sessionId, group);
          if (!mutation) return false;
          onSessionMutation(mutation);
          return true;
        }}
        onClose={close}
      />,
      document.body,
    );
  }
  if (modal === "mcpAccess") {
    return createPortal(
      <SessionMcpAccessModal
        key={sessionId}
        returnFocusTo={returnFocusTo}
        sessionTitle={model.sessionTitle || label}
        current={model.firstSession?.mcp_access ?? "inherit"}
        links={model.firstSession?.mcp_links}
        onRemoveLink={async (peer) => {
          if (!sessionId) return false;
          const removed = await removeSessionLink(sessionId, peer);
          if (!removed) return false;
          onSessionMutation(removed);
          return true;
        }}
        onSave={async (level) => {
          if (!sessionId) return false;
          const saved = await saveSessionMcpAccess(sessionId, level);
          if (!saved) return false;
          onSessionMutation(saved.mutation);
          return true;
        }}
        onClose={close}
      />,
      document.body,
    );
  }
  if (!sessionId) return null;
  if (modal === "workdir") {
    return createPortal(
      <WorkdirNameModal
        title={label}
        currentBranch={model.branchLabel}
        onCancel={close}
        onSubmit={async (name, renameBranch) => {
          const res = await setWorktreeName(sessionId, name, renameBranch);
          if (res.ok) {
            onSessionMutation(res);
            res.warnings?.forEach((warning) => reportInfo(warning));
            close();
          }
          return res;
        }}
      />,
      document.body,
    );
  }
  return null;
}
