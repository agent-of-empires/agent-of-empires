import { memo, useEffect, useId, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { Folder } from "lucide-react";
import { archivableSessions, type SidebarGroup, type SidebarWorkspaceView } from "../../lib/sidebarGroups";
import { SCRATCH_GROUP_ID } from "../../hooks/useRepoGroups";
import { STATUS_DOT_CLASS } from "../../lib/session";
import { usePluginAttention } from "../../lib/pluginUiContext";
import { useUnreadIndicatorEnabled } from "../../lib/unreadIndicator";
import {
  errorCountText,
  needsYouCountText,
  workspaceAttentionCount,
  workspaceErrorCount,
  workspaceWaitingCount,
} from "../../lib/sidebarSort";
import { useSidebarCountsShown } from "../../lib/sidebarCounts";
import { useSidebarCompact } from "../../lib/sidebarCompact";
import { OFFLINE_TITLE } from "../../lib/connectionState";
import { ContextMenu, MenuItem, MenuSeparator } from "../ContextMenu";
import { OwnerAvatar } from "../OwnerAvatar";
import { Tooltip } from "../Tooltip";
import { StatusGlyph } from "../StatusGlyph";
import { GROUP_DOT_STATE, MARK_MEANING, meaningText } from "../../lib/sidebarMarks";
import { useContextMenu } from "../useContextMenu";
import { useLongPress } from "./useLongPress";
import { GroupRenameField } from "./GroupRenameField";
import { renameHandoff } from "./renameHandoff";
import { FoldChevron, PlusIcon } from "../icons";
import { COMPACT_COUNT_PILL, DISABLED_ICON_BUTTON } from "./styles";
import { rowSessionCount, type SessionTest } from "./filterGroups";
import { NAV_ITEM, onSidebarArrowKey, refocusNearbyWhenRemoved } from "./keyboardNav";
import type { DragHandleProps } from "./types";

interface Props {
  group: SidebarGroup;
  /** The rows the list shows under this header, which its counts and pills follow; defaults to every row. */
  rows?: SidebarWorkspaceView[];
  /** Which Sessions the count includes; every Session when unset. */
  countSession?: SessionTest;
  hasActiveChild: boolean;
  onClick: () => void;
  onNewSession: () => void;
  /** Omitted (read-only or offline) hides "Archive all"; the parent confirms. */
  onArchiveAll?: () => void;
  /** Registers the repo so it persists with zero sessions; omitted hides it. */
  onPin?: (repoPath: string) => void;
  onUnpin?: (group: SidebarGroup) => void;
  /** Opens project settings, registering the repo first if needed; omitted hides it. */
  onEditProject?: (group: SidebarGroup) => void;
  /** Hides the Group, or unhides it when `hidden`; omitted hides the item. */
  onToggleHidden?: () => void;
  hidden?: boolean;
  /** Renames the Group to the path given; resolves to the refusal to show, or null. Omitted hides Rename. */
  onRename?: (path: string) => Promise<string | null>;
  offline: boolean;
  dragHandle?: DragHandleProps;
  /** Id of the element wrapping this Group's rows, for `aria-controls`. */
  rowsId: string;
  /** The Repository a nested Group header sits under; empty in Groups. */
  scope?: string;
}

export const SidebarGroupHeader = memo(function SidebarGroupHeader(props: Props) {
  const { group, hasActiveChild, onClick, onNewSession, offline, dragHandle, rowsId } = props;
  const pluginAttention = usePluginAttention();
  const unreadCounts = useUnreadIndicatorEnabled();
  const archivableCount = props.onArchiveAll ? archivableSessions(group).length : 0;
  const canPin = !!props.onPin && group.capabilities.create === "repo" && !!group.repoPath && !group.pinned;
  const canUnpin = !!props.onUnpin && group.kind === "repo" && group.pinned;
  const canEditProject =
    !!props.onEditProject &&
    (group.id === SCRATCH_GROUP_ID || (group.capabilities.create === "repo" && !!group.repoPath));
  const hasMenu =
    archivableCount > 0 || canPin || canUnpin || canEditProject || !!props.onToggleHidden || !!props.onRename;
  const rowRef = useRef<HTMLDivElement | null>(null);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const openedAtRef = useRef(0);
  // While renaming, the field stands in for the header button.
  const [renaming, setRenaming] = useState(false);
  // Offline or read-only takes Rename away; the header comes back rather than the field.
  if (renaming && !props.onRename) setRenaming(false);
  // On each render of the group, so a header already at the new path can take focus as well as one the refresh mounts.
  const scope = props.scope ?? "";
  useEffect(() => {
    const handoff = renameHandoff.current;
    if (!handoff || handoff.from.isConnected || handoff.path !== group.groupPath || handoff.scope !== scope) return;
    renameHandoff.current = null;
    if (!document.activeElement || document.activeElement === document.body) buttonRef.current?.focus();
  }, [group, scope]);
  const { menu, menuRef, openMenu, closeMenu } = useContextMenu<{ x: number; y: number }>(openedAtRef);
  // iOS Safari fires no contextmenu on a hold, so a hold opens the menu, as on a Session row.
  const longPress = useLongPress(hasMenu, (x, y) => {
    openedAtRef.current = Date.now();
    openMenu({ x, y });
  });
  const compact = useSidebarCompact();
  const countsShown = useSidebarCountsShown();
  const countPill = compact
    ? COMPACT_COUNT_PILL
    : "shrink-0 inline-flex items-center gap-1 h-[18px] rounded-full px-1.5 text-[11px] md:text-meta font-medium tabular-nums";

  const dotClass = STATUS_DOT_CLASS[group.status === "active" ? "Running" : "Idle"] ?? "bg-status-idle";
  // A straight edge: the header's rounding would curve the bar into a bracket.
  const rowClass = `hover:bg-surface-800/50 ${hasActiveChild ? "border-l-2 border-session-active rounded-l-none" : ""}`;
  // Like a Session row's glyph: the header button takes focus and is described by the dot.
  const [dotTip, setDotTip] = useState<"hover" | "focus" | null>(null);
  const dotTipId = useId();
  const dot = (
    <Tooltip
      text={group.status === "active" ? GROUP_DOT_STATE.active : GROUP_DOT_STATE.inactive}
      id={dotTipId}
      open={dotTip !== null}
    >
      <span
        data-testid="sidebar-group-dot"
        className={`w-2 h-2 rounded-full shrink-0 ${dotClass}`}
        onPointerEnter={(e) => e.pointerType === "mouse" && setDotTip((tip) => tip ?? "hover")}
        onPointerLeave={() => setDotTip((tip) => (tip === "hover" ? null : tip))}
      />
    </Tooltip>
  );

  const shown = props.rows ?? group.workspaces;
  const sessionCount = rowSessionCount(shown, props.countSession);
  const attentionCount = shown.reduce(
    (n, v) => n + workspaceAttentionCount(v.workspace, pluginAttention, unreadCounts),
    0,
  );
  const errorCount = shown.reduce((n, v) => n + workspaceErrorCount(v.workspace), 0);
  const waitingCount = shown.reduce((n, v) => n + workspaceWaitingCount(v.workspace), 0);
  // One count for the rest, in the waiting colour while a Session waits and in unread otherwise.
  const needsYou = attentionCount - errorCount;
  const needsYouText = needsYouCountText(needsYou, waitingCount);

  return (
    <>
      <div
        data-testid="sidebar-group-header"
        data-group-id={group.id}
        data-draggable={dragHandle ? "true" : undefined}
        onContextMenu={
          hasMenu
            ? (e) => {
                e.preventDefault();
                openMenu({ x: e.clientX, y: e.clientY });
              }
            : undefined
        }
        className={`group flex items-center ${compact ? "px-[4px]" : "gap-2 px-2.5"} py-1.5 mt-1 rounded-md transition-colors duration-75 text-text-secondary ${rowClass}`}
        // The whole row activates the drag; `attributes` would add a role and a second tab stop.
        ref={(el) => {
          rowRef.current = el;
          dragHandle?.setActivatorNodeRef(el);
        }}
        // The name field's presses are its own: dnd-kit starts on mousedown and touchstart, which it doesn't stop.
        {...(renaming ? undefined : dragHandle?.listeners)}
      >
        {!compact && dot}
        <button
          ref={buttonRef}
          hidden={renaming}
          onClick={() => !longPress.fired.current && onClick()}
          {...longPress.handlers}
          onKeyDown={(e) => {
            if (hasMenu && (e.key === "ContextMenu" || (e.shiftKey && e.key === "F10"))) {
              e.preventDefault();
              const rect = (rowRef.current ?? e.currentTarget).getBoundingClientRect();
              openMenu({ x: rect.left + 12, y: rect.bottom + 4 });
              // The desktop menu isn't modal, so it takes focus only when the keyboard opened it.
              requestAnimationFrame(() =>
                menuRef.current?.querySelector<HTMLElement>("button:not([disabled])")?.focus({ preventScroll: true }),
              );
              return;
            }
            onSidebarArrowKey(e);
          }}
          {...{ [NAV_ITEM]: "" }}
          aria-expanded={!group.collapsed}
          aria-controls={rowsId}
          aria-keyshortcuts={hasMenu ? "Shift+F10" : undefined}
          aria-describedby={dotTip ? dotTipId : undefined}
          onFocus={(e) => e.currentTarget.matches(":focus-visible") && setDotTip("focus")}
          onBlur={() => setDotTip(null)}
          className={`flex items-center ${compact ? "flex-wrap gap-x-1 gap-y-0.5" : "gap-2"} flex-1 min-w-0 text-left cursor-pointer rounded select-none [-webkit-touch-callout:none] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500`}
        >
          {compact && dot}
          <span className="relative h-4 w-4 shrink-0">
            <span
              data-testid="sidebar-group-icon"
              className="absolute inset-0 flex items-center justify-center transition-opacity duration-75 group-hover:opacity-0 group-focus-within:opacity-0"
            >
              <OwnerAvatar
                ownerKey={group.remoteOwnerKey}
                size={16}
                fallback={<Folder className="h-3.5 w-3.5 text-text-dim" />}
              />
            </span>
            <span
              data-testid="sidebar-group-fold-chevron"
              className="absolute inset-0 flex items-center justify-center opacity-0 transition-opacity duration-75 group-hover:opacity-100 group-focus-within:opacity-100"
            >
              <FoldChevron
                aria-hidden="true"
                className={`text-text-dim transition-transform duration-75 ${group.collapsed ? "-rotate-90" : ""}`}
              />
            </span>
          </span>
          {group.pinned ? (
            <Tooltip text={meaningText(MARK_MEANING.pinnedProject)}>
              <span
                role="img"
                className="shrink-0 text-[10px] md:text-meta leading-none text-text-dim"
                data-testid="sidebar-group-pinned-marker"
                aria-label="Pinned project"
              >
                ◆
              </span>
            </Tooltip>
          ) : (
            group.registeredProjects.length > 0 && (
              <Tooltip text={meaningText(MARK_MEANING.project)}>
                <span
                  role="img"
                  className="shrink-0 text-[10px] md:text-meta leading-none text-text-dim"
                  data-testid="sidebar-group-project-marker"
                  aria-label="Project"
                >
                  ◇
                </span>
              </Tooltip>
            )
          )}
          <span
            className="md:text-body max-md:text-[15px] font-medium truncate flex-1"
            title={group.groupPath ?? group.repoPath}
          >
            {group.displayName}
          </span>
          {/* On the rail the counts stack, drop their dots but not the Waiting glyph, and can wrap below the icon and marker as text grows. */}
          {/* A hidden Group needs you only through its rows' own markers. */}
          {countsShown && !props.hidden && (errorCount > 0 || needsYou > 0) && (
            <span className={compact ? "shrink-0 flex flex-col items-end gap-0.5" : "contents"}>
              {errorCount > 0 && (
                <Tooltip text={errorCountText(errorCount)}>
                  <span
                    className={`${countPill} bg-status-error-count text-status-error-count-text`}
                    data-testid="sidebar-group-error-badge"
                    aria-label={errorCountText(errorCount)}
                  >
                    {!compact && <span aria-hidden="true" className="size-1.5 rounded-full bg-status-error" />}
                    {errorCount}
                  </span>
                </Tooltip>
              )}
              {needsYou > 0 && (
                <Tooltip text={needsYouText}>
                  <span
                    className={`${countPill} ${
                      waitingCount > 0
                        ? "bg-status-waiting-count text-status-waiting-count-text"
                        : "bg-status-unread-count text-status-unread-count-text"
                    }`}
                    data-testid="sidebar-group-needs-you-badge"
                  >
                    {waitingCount > 0 ? (
                      // The Waiting status glyph rows show, so a waiting count differs by more than colour. On the
                      // rail it keeps its size as text grows, so three digits still fit beside it.
                      <span
                        aria-hidden="true"
                        className={`font-mono leading-none ${compact ? "text-[11px]" : ""}`}
                        data-testid="sidebar-group-waiting-mark"
                      >
                        <StatusGlyph status="Waiting" createdAt={null} />
                      </span>
                    ) : (
                      !compact && <span aria-hidden="true" className="size-1.5 rounded-full bg-status-unread" />
                    )}
                    <span aria-hidden="true" data-count>
                      {needsYou}
                    </span>
                    <span className="sr-only">{needsYouText}</span>
                  </span>
                </Tooltip>
              )}
            </span>
          )}
          {!compact && group.collapsed && (
            <span
              className="shrink-0 md:text-meta max-md:text-[14px] tabular-nums text-text-dim"
              data-testid="sidebar-group-session-count"
            >
              ({sessionCount})
            </span>
          )}
        </button>
        {renaming && props.onRename && group.groupPath && (
          <GroupRenameField
            path={group.groupPath}
            onRename={props.onRename}
            onSaving={(to) => {
              if (buttonRef.current) renameHandoff.current = { path: to, scope, from: buttonRef.current };
            }}
            onClose={(renamedTo) => {
              // Focus comes back only from the field, not from wherever the user went while it saved.
              const active = document.activeElement;
              const ours = !active || active === document.body || !!rowRef.current?.contains(active);
              // The slot is shared: another header's pending rename may hold it.
              const mine = renameHandoff.current?.from === buttonRef.current;
              if (mine && (!ours || !renamedTo)) renameHandoff.current = null;
              // Shows the button again before handing it focus back.
              flushSync(() => setRenaming(false));
              if (ours) buttonRef.current?.focus();
            }}
            onLeave={() => {
              if (renameHandoff.current?.from === buttonRef.current) renameHandoff.current = null;
              setRenaming(false);
            }}
          />
        )}
        {!compact && !renaming && (
          <Tooltip text={offline ? OFFLINE_TITLE : "New session"}>
            <button
              onClick={onNewSession}
              disabled={offline}
              // Shown on hover or focus, as Claude Code desktop and Conductor show row actions; always on touch.
              className={`w-8 h-8 flex items-center justify-center shrink-0 rounded-md transition-[color,opacity] text-text-muted hover:text-text-secondary hover:bg-surface-700/50 cursor-pointer opacity-0 group-hover:opacity-100 focus-visible:opacity-100 pointer-coarse:opacity-100 ${DISABLED_ICON_BUTTON}`}
              aria-label={`New session in ${group.displayName}`}
            >
              <PlusIcon size={14} strokeWidth="2.5" round={false} />
            </button>
          </Tooltip>
        )}
      </div>
      {hasMenu && menu && (
        <ContextMenu
          menu={menu}
          menuRef={menuRef}
          testId="sidebar-group-context-menu"
          onClose={closeMenu}
          returnFocusTo={buttonRef}
        >
          <GroupMenuItems
            {...props}
            // Archive all can empty the Group and unmount this header; focus then moves to a neighbour.
            onArchiveAll={
              props.onArchiveAll &&
              (() => {
                const header = buttonRef.current;
                props.onArchiveAll?.();
                if (header) refocusNearbyWhenRemoved(header, "sunk");
              })
            }
            // Hide and Unhide move the header between the list and the Hidden section.
            onToggleHidden={
              props.onToggleHidden &&
              (() => {
                const header = buttonRef.current;
                props.onToggleHidden?.();
                if (header) refocusNearbyWhenRemoved(header, "hidden");
              })
            }
            archivableCount={archivableCount}
            canPin={canPin}
            canUnpin={canUnpin}
            canEditProject={canEditProject}
            onStartRename={() => setRenaming(true)}
            close={closeMenu}
            closeToHeader={() => {
              closeMenu();
              buttonRef.current?.focus();
            }}
          />
        </ContextMenu>
      )}
    </>
  );
});

function GroupMenuItems({
  group,
  onArchiveAll,
  onPin,
  onUnpin,
  onEditProject,
  onToggleHidden,
  hidden,
  archivableCount,
  canPin,
  canUnpin,
  canEditProject,
  onRename,
  onStartRename,
  close,
  closeToHeader,
}: Props & {
  archivableCount: number;
  canPin: boolean;
  canUnpin: boolean;
  canEditProject: boolean;
  onStartRename: () => void;
  close: () => void;
  /** Close and return focus to the header button, for actions that leave the header in place. */
  closeToHeader: () => void;
}) {
  // Project settings focuses its dialog; every other action keeps the header, so focus goes
  // back to it rather than to the menu item that just unmounted.
  const act =
    (fn: () => void, toHeader = true) =>
    () => {
      (toHeader ? closeToHeader : close)();
      fn();
    };
  return (
    <>
      {onRename && (
        <MenuItem onClick={act(onStartRename, false)} testId="sidebar-group-context-menu-rename">
          Rename group
        </MenuItem>
      )}
      {canPin && (
        <MenuItem
          onClick={act(() => group.repoPath && onPin?.(group.repoPath))}
          testId="sidebar-group-context-menu-pin"
        >
          Pin project
        </MenuItem>
      )}
      {canUnpin && (
        <MenuItem onClick={act(() => onUnpin?.(group))} testId="sidebar-group-context-menu-unpin">
          Unpin project
        </MenuItem>
      )}
      {canEditProject && (
        <MenuItem onClick={act(() => onEditProject?.(group), false)} testId="sidebar-group-context-menu-settings">
          Project settings
        </MenuItem>
      )}
      {(canPin || canUnpin || canEditProject) && archivableCount > 0 && <MenuSeparator />}
      {archivableCount > 0 && (
        <MenuItem onClick={act(() => onArchiveAll?.())} testId="sidebar-group-context-menu-archive-all">
          {`Archive all (${archivableCount})`}
        </MenuItem>
      )}
      {onToggleHidden && (
        <MenuItem onClick={act(onToggleHidden)} testId="sidebar-group-context-menu-hide">
          {hidden ? "Unhide group" : "Hide group"}
        </MenuItem>
      )}
    </>
  );
}
