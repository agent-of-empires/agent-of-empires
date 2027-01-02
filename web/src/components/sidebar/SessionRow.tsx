import {
  memo,
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
  type MouseEvent,
} from "react";
import { MoreHorizontal, Pin } from "lucide-react";
import type { Workspace } from "../../lib/types";
import { renameSession, type SessionMutation } from "../../lib/api";
import { isFreshIdle, isSessionActive, STATUS_WORD, statusWordClass } from "../../lib/session";
import { useIdleDecayWindowMs } from "../../lib/idleDecay";
import { sessionRowChromeClass } from "../../lib/sessionRowChrome";
import { useSidebarCompact } from "../../lib/sidebarCompact";
import { EMPTY_OPTIMISTIC, type OptimisticTriage, type RowOptimistic } from "../../lib/sidebarOptimistic";
import { sessionWorkspace } from "../../lib/sessionWorkspace";
import { reportError, reportInfo } from "../../lib/toastBus";
import { MARK_MEANING, meaningText } from "../../lib/sidebarMarks";
import { glyphTooltip } from "../../lib/statusLegend";
import { StatusGlyph } from "../StatusGlyph";
import { Tooltip } from "../Tooltip";
import { useContextMenu } from "../useContextMenu";
import { GroupExpandToggle, RowSubRows, RowTrailingBadges } from "./RowBadges";
import { subagentSummaryId } from "./format";
import { NAV_ITEM, onSidebarArrowKey } from "./keyboardNav";
import { SessionActionsMenu, type SessionActionHandlers, type SessionMenuState } from "./SessionActions";
import { useSessionRowModel } from "./useSessionRowModel";
import type { SubagentGroup } from "./rowModel";
import type { ClickModifiers, RowActivate, RowBulkApi, RowContextScope } from "./types";
import { useLongPress } from "./useLongPress";
import { isImeComposing } from "../../lib/ime";
import { useIsWideViewport } from "../../hooks/useIsWideViewport";

// A sibling row always navigates and never consults the group's selection.
const NAVIGATE_ONLY: ClickModifiers = { metaKey: false, ctrlKey: false, shiftKey: false };
const SINGLE_SCOPE: RowContextScope = { kind: "single" };
const NO_SUBAGENT_GROUPS: SubagentGroup[] = [];

export interface SessionRowProps extends SessionActionHandlers {
  /** Identity of this rendered row; a workspace split across buckets has one per bucket. */
  rowKey: string;
  workspace: Workspace;
  runtimeEpoch: string | null;
  onSessionMutation: (mutation: SessionMutation) => void;
  isActive: boolean;
  isSelected: boolean;
  onActivate: RowActivate;
  readOnly?: boolean;
  indented?: boolean;
  optimistic: OptimisticTriage;
  bulkApi: RowBulkApi;
  /** Only passed to rows that can expand, so a navigation does not re-render every other row. */
  activeSessionId?: string | null;
  /** Looks up an expanded sibling's own optimistic triage; only passed to rows that can expand. */
  optimisticFor?: (workspace: Workspace) => RowOptimistic;
}

export const SessionRow = memo(function SessionRow(props: SessionRowProps) {
  const { rowKey, workspace, isActive, isSelected, onActivate, readOnly, indented, bulkApi } = props;
  const idleDecayWindowMs = useIdleDecayWindowMs();
  const compact = useSidebarCompact();
  const wideViewport = useIsWideViewport();
  const { model, setNotify } = useSessionRowModel(workspace, props.optimistic, isActive, props);
  const { label, sessionId, isDeleting, navigationSession } = model;
  const [expanded, setExpanded] = useState(false);
  // A row down to one session has no toggle, so an `expanded` left from two sessions must not hide anything.
  const shownExpanded = expanded && workspace.sessions.length > 1;
  // Expanded, each session's own row lists its subagents.
  const subagentGroups = shownExpanded ? NO_SUBAGENT_GROUPS : model.subagentGroups;
  const siblingBulkApi = useMemo<RowBulkApi>(() => ({ ...bulkApi, prepareScope: () => SINGLE_SCOPE }), [bulkApi]);
  const activateSibling = useCallback<RowActivate>(
    (_siblingId, _e, siblingSessionId) => onActivate(workspace.id, NAVIGATE_ONLY, siblingSessionId),
    [onActivate, workspace.id],
  );

  const [renaming, setRenaming] = useState(false);
  const [renameValue, setRenameValue] = useState(label);
  const renameRef = useRef<HTMLInputElement>(null);
  const rowRef = useRef<HTMLAnchorElement>(null);
  // The glyph's tooltip: on hovering the glyph, or on keyboard focus of the row, which stays the
  // focus target and is described by it.
  const [glyphTip, setGlyphTip] = useState<"hover" | "focus" | null>(null);
  const glyphTipId = useId();
  const errorLineId = useId();

  const openedAtRef = useRef(0);
  const { menu, menuRef, openMenu, closeMenu } = useContextMenu<SessionMenuState>(openedAtRef);
  const openMenuAt = (x: number, y: number) => openMenu({ x, y, scope: bulkApi.prepareScope(rowKey) });
  // The desktop menu isn't modal and returns no focus, so a menu opened from the keyboard puts it back on its
  // opener when closing left it nowhere, or on the row if the opener is gone or hidden (the ⋯ at phone width,
  // where crossing the breakpoint closes the menu). A mouse open restores nothing: focus on the ⋯ would let
  // the next Enter reopen it.
  const menuOpenerRef = useRef<HTMLElement | null>(null);
  useEffect(() => {
    if (menu) return;
    const opener = menuOpenerRef.current;
    menuOpenerRef.current = null;
    const active = document.activeElement;
    if (!opener || (active && active !== document.body)) return;
    const shown = opener.isConnected && (opener.checkVisibility?.() ?? true);
    (shown ? opener : rowRef.current)?.focus({ preventScroll: true });
  }, [menu]);
  const openMenuFrom = (opener: HTMLElement, x: number, y: number, viaKeyboard: boolean) => {
    menuOpenerRef.current = viaKeyboard ? opener : null;
    openMenuAt(x, y);
    if (viaKeyboard) {
      // The header's close button is phone-only, hidden on desktop, so focus the first action instead.
      requestAnimationFrame(() =>
        menuRef.current
          ?.querySelector<HTMLElement>('button:not([disabled]):not([data-testid="sidebar-context-menu-close"])')
          ?.focus({ preventScroll: true }),
      );
    }
  };
  // Shift+F10 or the Menu key on the row or its ⋯; handled on keydown so no contextmenu event follows.
  const openOnMenuKey = (e: KeyboardEvent<HTMLElement>) => {
    if (!sessionId || isDeleting || !(e.key === "ContextMenu" || (e.shiftKey && e.key === "F10"))) return false;
    e.preventDefault();
    const rect = e.currentTarget.getBoundingClientRect();
    openMenuFrom(e.currentTarget, rect.left + 12, rect.bottom + 4, true);
    return true;
  };
  const onRowKeyDown = (e: KeyboardEvent<HTMLAnchorElement>) => {
    if (openOnMenuKey(e)) return;
    onSidebarArrowKey(e);
  };
  // The ⋯ sits beside the row link, not in it, so it takes the row's right-click too.
  const onRowContextMenu = (e: MouseEvent) => {
    if (isDeleting) return;
    e.preventDefault();
    openMenuAt(e.clientX, e.clientY);
  };
  const longPress = useLongPress(!!sessionId && !isDeleting, (x, y) => {
    openedAtRef.current = Date.now();
    openMenuAt(x, y);
  });

  const commitRename = async () => {
    setRenaming(false);
    const trimmed = renameValue.trim();
    // Compared with the title, not the label, so accepting a branch-prefilled value still sets a title.
    if (!trimmed || trimmed === model.sessionTitle || !sessionId) return;
    const result = await renameSession(sessionId, trimmed);
    if (result.ok) {
      props.onSessionMutation(result);
      // The title persisted; a tmux rekey warning is informational.
      result.warnings?.forEach((warning) => reportInfo(warning));
    } else {
      reportError(result.message ?? "Could not rename this session. Please try again.");
    }
  };

  const startRename = () => {
    closeMenu();
    if (renaming) return;
    setRenameValue(model.sessionTitle || label);
    setRenaming(true);
    requestAnimationFrame(() => renameRef.current?.select());
  };

  if (renaming) {
    return (
      <div className={`py-1 ${indented ? "pl-6 pr-3" : "px-3"}`}>
        <input
          ref={renameRef}
          type="text"
          value={renameValue}
          onChange={(e) => setRenameValue(e.target.value)}
          onBlur={commitRename}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !isImeComposing(e)) commitRename();
            if (e.key === "Escape") setRenaming(false);
          }}
          data-testid="sidebar-rename-input"
          className="w-full bg-surface-900 border border-brand-600 rounded px-2 py-1 text-[17px] md:text-body font-mono text-text-primary focus:outline-none"
        />
      </div>
    );
  }

  const attention = model.needsAttention;
  // Not gated on `attention`: an unread fresh-Idle Session shown first must not hide a Waiting one behind it.
  const waiting = model.hasWaiting;
  // The phone's second line says the status in words, so the desktop glyph leaves it out there.
  const statusWaiting = waiting && attention && model.status === "Waiting";
  const labelTone = model.isUnread
    ? "text-text-primary font-semibold"
    : waiting
      ? "text-status-waiting-text"
      : isSessionActive({ status: model.status, idle_entered_at: model.idleEnteredAt }, idleDecayWindowMs)
        ? model.textClass
        : isActive
          ? "text-text-primary"
          : "text-text-secondary";
  const tooltip = glyphTooltip(model.status, {
    dormant: model.dormant,
    fresh: isFreshIdle({ status: model.status, idle_entered_at: model.idleEnteredAt }, idleDecayWindowMs),
    lastError: model.lastError,
    structured: model.structuredError,
  });
  const unreadMeaning = meaningText(MARK_MEANING.unread);
  // Only a recorded error's first line is a detail; the glyph's aria-label doesn't carry it.
  const errorLine = tooltip.detail;
  // The attention hint lost its `title`; the tooltip is where a mouse user reads it. Waiting
  // and Error already say it in the glyph's meaning, so only other attention adds a line.
  const glyphDetail =
    [
      errorLine,
      model.isUnread ? unreadMeaning : null,
      model.needsAttention && model.status !== "Waiting" && model.status !== "Error"
        ? model.attentionHint.charAt(0).toUpperCase() + model.attentionHint.slice(1)
        : null,
      glyphTip === "focus" ? "Press Enter to open" : null,
    ]
      .filter(Boolean)
      .join(" \u00b7 ") || undefined;
  const statusWord = STATUS_WORD[model.status] ?? model.status;
  // Waiting and Error already say why they need you; other attention gets a word of its own on a phone.
  const phoneAttention =
    attention && model.status !== "Waiting" && model.status !== "Error"
      ? model.attentionHint.charAt(0).toUpperCase() + model.attentionHint.slice(1)
      : null;
  const statusRest = [model.unusedDays != null ? `unused for ${model.unusedDays} days` : null, model.branchLabel]
    .filter(Boolean)
    .join(" · ");
  const navigationSessionId = navigationSession?.id ?? null;
  const sessionPath = navigationSessionId ? `/session/${encodeURIComponent(navigationSessionId)}` : "/";

  const showActions = !compact && !!sessionId && !isDeleting;

  return (
    <>
      <div className="relative group/row">
        <a
          ref={rowRef}
          href={sessionPath}
          tabIndex={isDeleting ? -1 : undefined}
          aria-disabled={isDeleting || undefined}
          aria-current={isActive && sessionPath === window.location.pathname ? "page" : undefined}
          data-active-session-row={isActive || undefined}
          data-testid="sidebar-session-row"
          aria-describedby={
            [
              glyphTip ? glyphTipId : null,
              !compact && subagentGroups.length > 0 && model.firstSession
                ? subagentSummaryId(model.firstSession.id)
                : null,
            ]
              .filter(Boolean)
              .join(" ") || undefined
          }
          draggable={false}
          {...{ [NAV_ITEM]: "" }}
          onKeyDown={onRowKeyDown}
          aria-keyshortcuts={sessionId ? "Shift+F10" : undefined}
          onFocus={(e) => {
            if (e.target === e.currentTarget && e.currentTarget.matches(":focus-visible")) setGlyphTip("focus");
          }}
          onBlur={() => setGlyphTip(null)}
          onClick={(e) => {
            // Middle-click and Alt+click keep the browser's href behavior.
            if (e.button !== 0 || e.altKey) return;
            e.preventDefault();
            if (isDeleting || longPress.fired.current) return;
            onActivate(rowKey, e, navigationSessionId);
          }}
          onContextMenu={onRowContextMenu}
          {...longPress.handlers}
          data-selected={isSelected || undefined}
          className={`block w-full max-md:w-auto max-md:mx-2 text-left py-1.5 max-md:py-2.5 rounded-md max-md:rounded-2xl cursor-pointer select-none [-webkit-touch-callout:none] transition-colors duration-75 ${
            compact ? (indented ? "pl-3 pr-1" : "px-2") : indented ? "pl-5 pr-2 md:pr-8" : "px-2.5 md:pr-8"
          } ${sessionRowChromeClass(isActive, isSelected, waiting)} ${isDeleting ? "opacity-50 pointer-events-none" : ""} focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500`}
        >
          {isSelected && <span className="sr-only">Selected</span>}
          <div className="flex items-start gap-2">
            {model.isUnread && (
              <span className="flex shrink-0 items-center self-start text-[17px] md:text-body before:content-['\200b']">
                {/* The focused row's tooltip already describes Unread; hide this one so the two never overlap. */}
                <Tooltip text={unreadMeaning} multiline open={glyphTip === null ? undefined : false}>
                  <span
                    role="img"
                    aria-label="Unread"
                    data-testid="sidebar-unread-dot"
                    className="text-sm leading-none font-mono text-status-unread"
                  >
                    ●
                  </span>
                </Tooltip>
              </span>
            )}
            {errorLine && (
              <span id={errorLineId} hidden>
                {errorLine}
              </span>
            )}
            <div className="min-w-0 flex-1">
              <span
                className={`flex items-center gap-1.5 text-[17px] md:text-body ${labelTone} ${model.effectivePinned || waiting ? "font-semibold" : ""} ${model.effectiveArchived || model.effectiveSnoozed ? "italic" : ""}`}
              >
                {/* One title line high (the zero-width ::before takes the title's font), so the glyph stays beside the
                    title however many lines the row grows below it. */}
                <span className="max-md:hidden flex shrink-0 items-center text-[17px] md:text-body before:content-['\200b']">
                  <Tooltip
                    text={tooltip.text}
                    detail={glyphDetail}
                    id={glyphTipId}
                    open={glyphTip !== null && wideViewport}
                    multiline={glyphDetail !== undefined}
                    bubbleClassName={errorLine !== null ? "break-words" : ""}
                  >
                    <span
                      className={`text-sm shrink-0 leading-none font-mono ${model.textClass} ${
                        attention ? "motion-safe:animate-pulse font-semibold" : ""
                      }`}
                      data-attention={attention ? "true" : undefined}
                      data-testid="sidebar-status-glyph"
                      aria-label={attention && !statusWaiting ? `${model.status} · ${model.attentionHint}` : undefined}
                      aria-hidden={statusWaiting || undefined}
                      aria-describedby={errorLine ? errorLineId : undefined}
                      // Only a mouse hover opens it; a tap fires emulated mouse events and must not.
                      onPointerEnter={(e) => e.pointerType === "mouse" && setGlyphTip((tip) => tip ?? "hover")}
                      onPointerLeave={() => setGlyphTip((tip) => (tip === "hover" ? null : tip))}
                    >
                      <StatusGlyph
                        status={model.status}
                        createdAt={model.createdAt}
                        idleEnteredAt={model.idleEnteredAt}
                        dormant={model.dormant}
                        animate={wideViewport}
                      />
                    </span>
                  </Tooltip>
                </span>
                {!compact && model.effectivePinned && (
                  <Tooltip text={meaningText(MARK_MEANING.pinned)}>
                    <span
                      aria-label="Pinned"
                      data-testid="sidebar-pinned-mark"
                      className="shrink-0 inline-flex text-brand-400"
                    >
                      <Pin className="h-3 w-3 -rotate-45" />
                    </span>
                  </Tooltip>
                )}
                <span
                  className="min-w-0 md:flex-1 md:truncate max-md:break-words"
                  title={label}
                  data-testid="sidebar-row-name"
                >
                  {label}
                </span>
                {/* A phone's second line says it too, unless another of its Sessions is the one waiting. */}
                {waiting && (
                  <span className={`sr-only ${statusWaiting ? "max-md:hidden" : ""}`}>, waiting for you</span>
                )}
                {!compact && <RowTrailingBadges workspace={workspace} model={model} />}
                {!compact && (
                  <GroupExpandToggle
                    count={workspace.sessions.length}
                    expanded={expanded}
                    onToggle={() => setExpanded((e) => !e)}
                  />
                )}
              </span>
              {!compact && (
                <span
                  data-testid="sidebar-row-status-line"
                  className="md:hidden mt-0.5 flex items-baseline gap-1 min-w-0 text-[15px] text-text-secondary"
                >
                  <Tooltip
                    text={tooltip.text}
                    detail={glyphDetail}
                    id={glyphTipId}
                    open={glyphTip !== null && !wideViewport}
                    multiline={glyphDetail !== undefined}
                    bubbleClassName={errorLine !== null ? "break-words" : ""}
                  >
                    <span
                      aria-hidden="true"
                      data-testid="sidebar-status-glyph-phone"
                      className={`text-sm leading-none font-mono shrink-0 ${model.textClass}`}
                      // Only a mouse hover opens it; a tap fires emulated mouse events and must not.
                      onPointerEnter={(e) => e.pointerType === "mouse" && setGlyphTip((tip) => tip ?? "hover")}
                      onPointerLeave={() => setGlyphTip((tip) => (tip === "hover" ? null : tip))}
                    >
                      <StatusGlyph
                        status={model.status}
                        createdAt={model.createdAt}
                        idleEnteredAt={model.idleEnteredAt}
                        dormant={model.dormant}
                        animate={!wideViewport}
                      />
                    </span>
                  </Tooltip>
                  <span className={`shrink-0 ${statusWordClass(model.status)}`}>{statusWord}</span>
                  {phoneAttention && <span className="shrink-0 text-text-secondary">{phoneAttention}</span>}
                  {statusRest && <span className="truncate text-text-secondary">{` · ${statusRest}`}</span>}
                </span>
              )}
              {!compact && model.activity && (
                <span
                  data-testid="sidebar-row-activity"
                  title={model.activity}
                  className="mt-0.5 block truncate text-meta text-text-secondary"
                >
                  {model.activity}
                </span>
              )}
              {!compact && <RowSubRows first={model.firstSession} subagentGroups={subagentGroups} />}
            </div>
          </div>
        </a>
        {showActions && (
          <button
            type="button"
            data-testid="sidebar-row-actions"
            aria-label={`Actions for ${label}`}
            aria-expanded={!!menu}
            data-owns-escape
            aria-keyshortcuts="Shift+F10"
            onKeyDown={openOnMenuKey}
            onContextMenu={onRowContextMenu}
            onClick={(e) => {
              const rect = e.currentTarget.getBoundingClientRect();
              // A keyboard press clicks with detail 0.
              openMenuFrom(e.currentTarget, rect.left, rect.bottom + 4, e.detail === 0);
            }}
            className={`max-md:hidden absolute right-1 top-1 size-6 inline-flex items-center justify-center rounded text-text-dim hover:text-text-primary hover:bg-surface-700/60 cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500 ${
              isActive || menu
                ? "opacity-100"
                : "opacity-0 group-hover/row:opacity-100 group-focus-within/row:opacity-100 pointer-coarse:opacity-100"
            }`}
          >
            <MoreHorizontal aria-hidden="true" className="h-4 w-4" />
          </button>
        )}
      </div>
      <SessionActionsMenu
        menu={menu}
        menuRef={menuRef}
        closeMenu={closeMenu}
        returnFocusTo={rowRef}
        workspace={workspace}
        model={model}
        setNotify={setNotify}
        readOnly={readOnly}
        handlers={props}
        onRename={startRename}
        bulkApi={bulkApi}
      />
      {shownExpanded && !compact && (
        // The guide line is what reads as "these rows belong to the header above"; indentation
        // alone is too subtle a shift to carry that on its own.
        <div className="ml-4 border-l border-surface-700/50" data-testid="sidebar-expanded-sessions">
          {workspace.sessions.map((session) => {
            const sibling = sessionWorkspace(workspace, session);
            return (
              <SessionRow
                key={session.id}
                {...props}
                workspace={sibling}
                indented
                isActive={session.id === (props.activeSessionId ?? null)}
                isSelected={false}
                onActivate={activateSibling}
                bulkApi={siblingBulkApi}
                optimistic={props.optimisticFor?.(sibling) ?? EMPTY_OPTIMISTIC}
              />
            );
          })}
        </div>
      )}
    </>
  );
});
