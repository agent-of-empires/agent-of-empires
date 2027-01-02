import { useMemo } from "react";
import { setHeaderPageSlot } from "../lib/headerSlot";
import { ChevronLeft, ExternalLink, Folder, LayoutGrid, Menu, type LucideIcon } from "lucide-react";
import { countText } from "../lib/countText";
import { pageBackRef } from "../lib/pageBackFocus";
import { getStatusTextClass } from "../lib/session";
import { headerStatusLine } from "../lib/headerStatusLine";
import { useIdleDecayWindowMs } from "../lib/idleDecay";
import type { RightPanelView } from "../lib/rightPanelView";
import type { SessionResponse, Workspace } from "../lib/types";
import { PaletteTriggerPill } from "./PaletteTriggerPill";
import { ErrorCount } from "./ErrorBar";
import { OPEN_HEADER_MENU_EVENT, OverflowMenu, type OverflowItem } from "./OverflowMenu";
import { PluginHeaderStartSegments } from "./plugin/PluginSlots";
import { SandboxPullChip } from "./SandboxPullChip";
import { TopBarPluginStrip } from "./plugin/TopBarPluginStrip";
import { PanelControl, TerminalToggle, type PanelControlProps, type TerminalToggleProps } from "./PanelControl";
import { needsYouText, type PhoneNeedsYou } from "../hooks/useNeedsYouCount";
import { useWebSettings } from "../hooks/useWebSettings";
import { useSidebarCountsShown } from "../lib/sidebarCounts";
import { StrokeIcon } from "./icons";
import { StatusGlyph } from "./StatusGlyph";
import { Tooltip } from "./Tooltip";
import { LiveSlowNotice } from "./LiveSlowNotice";
import { LiveUpdatesStatus, type LiveUpdatesStatusProps } from "./LiveUpdatesStatus";
import { usePluginUiEntries } from "../lib/pluginUiContext";
import { recordLinkLabel, sessionRecordLinks } from "../lib/pluginUi";
import { pluginLinkProps } from "./plugin/slotPayload";

export interface PhoneViewChoice {
  id: RightPanelView;
  label: string;
  icon: LucideIcon;
}

interface Props {
  activeWorkspace: Workspace | undefined;
  activeSession: SessionResponse | null;
  onToggleSidebar: () => void;
  onOpenPalette: () => void;
  /** The terminal toggle: the open Session's, or the page panel's. Omitted where none can open. */
  terminal?: TerminalToggleProps;
  /** The open Session's actions for the overflow menu (a phone's only way to them); omitted on desktop. */
  sessionItems?: {
    beforeLinks: OverflowItem[];
    afterLinks: OverflowItem[];
    /** Omitted outside a writable phone Session. */
    recordSessionId?: string;
    /** The first action after the agent's cycle-mode group. */
    separateAfter?: number;
  };
  /** Opens the Session's actions, as a long press on its row does; a phone's title calls it when tapped. */
  onOpenSessionMenu?: (x: number, y: number) => void;
  /** A phone page with the session drawer: the header heads the page in its flow, with ☰ for the drawer. */
  phoneFloating?: boolean;
  /** A wide screen's full page such as Settings: Back and its title replace the sidebar toggle, and the page fills
   *  the header's middle through `useHeaderPageSlot`. */
  page?: { title: string; onBack: () => void };
  /** Mount the page slot without Back, so a sidebar plugin page can draw its title there. */
  pageSlot?: boolean;
  /** A phone's sidebar page: its title, in the center as a heading pill, until the page fills the slot beside it
   *  with its tabs. A Session's own pill takes the spot. */
  phonePageTitle?: string;
  /** A phone's views of the open Session, chosen from the ⋯; away from the agent, the pill names the view and
   *  back returns to the agent. */
  phoneViews?: {
    choices: PhoneViewChoice[];
    current: RightPanelView;
    label: string | undefined;
    hasMore: boolean;
    moreDetail: string | undefined;
    onPick: (view: RightPanelView) => void;
    onMore: () => void;
  };
  /** The review panel toggle and its pane menu; omitted where the Session has no review panel. */
  panels?: PanelControlProps;
  /** Sessions that need you, counted as the sidebar headers count them; the sidebar toggle shows it while the
   *  sidebar is hidden. */
  needsYouCount: number;
  /** What a phone's ☰ shows instead, counting the plugin pages its drawer lists. */
  phoneNeedsYou: PhoneNeedsYou;
  /** When true, render a "DEV" badge (in the `status-warning` amber) in the right-hand status zone so debug builds
   *  (port 8081 / `aoe_dev_` tmux / `~/.agent-of-empires-dev/`) are visually distinct from release builds at a
   *  glance, including in PWA installs where the port is not visible in the window chrome. */
  isDevBuild: boolean;
  /** The app's own items, ending the ⋯ menu: Help, Docs, Tips, About, Sign out. */
  appMenu: OverflowItem[];
  onGoDashboard: () => void;
  /** Set in a focus-mode window: an "All Sessions" button replaces the sidebar toggle and the dashboard logo. */
  onExitFocusMode?: () => void;
  /** When true (desktop, sidebar open, not in a full-width settings/projects view), the header's left zone widens
   *  to match the sidebar column and the divider runs vertically through the header instead of a bottom border, so
   *  the top-left of the header reads as part of the sidebar. */
  sidebarColumnVisible: boolean;
  /** Mirror of `sidebarColumnVisible` for the right side: when the right panel
   *  column is showing (desktop, active session, not collapsed), the header's
   *  right zone widens to match it and the divider runs up through the header. */
  rightColumnVisible: boolean;
  /** Set while live updates are delayed: the status stream is down but the API answers. */
  liveUpdatesDelayed?: LiveUpdatesStatusProps;
}

/** The last segment of a project path, as a sidebar group names it. */
const projectName = (path: string) => path.replace(/\/+$/, "").split("/").pop() || path;

export function TopBar({
  activeWorkspace,
  activeSession,
  onToggleSidebar,
  onOpenPalette,
  terminal,
  panels,
  sessionItems,
  onOpenSessionMenu,
  phoneFloating = false,
  page,
  pageSlot = false,
  phonePageTitle,
  phoneViews,
  appMenu,
  needsYouCount,
  phoneNeedsYou,
  isDevBuild,
  onGoDashboard,
  onExitFocusMode,
  sidebarColumnVisible,
  rightColumnVisible,
  liveUpdatesDelayed,
}: Props) {
  const pluginEntries = usePluginUiEntries();
  // Its folder, left out where it repeats the title, as a worktree named after its Session does.
  const project = activeSession ? projectName(activeSession.project_path) : "";
  // A phone's menu: the Session's views, then its actions, then the app's items.
  const menuItems = useMemo<OverflowItem[]>(() => {
    const views: OverflowItem[] = (phoneViews?.choices ?? []).map(({ id, label, icon }) => ({
      label,
      icon,
      checked: phoneViews?.current === id,
      onClick: () => phoneViews?.onPick(id),
    }));
    if (phoneViews?.hasMore) {
      views.push({
        label: "More panes…",
        icon: LayoutGrid,
        detail: phoneViews.moreDetail,
        checked: phoneViews.moreDetail !== undefined,
        onClick: phoneViews.onMore,
      });
    }
    const links: OverflowItem[] = sessionItems?.recordSessionId
      ? sessionRecordLinks(pluginEntries, sessionItems.recordSessionId).map((link) => ({
          id: link.key,
          label: recordLinkLabel(link),
          icon: ExternalLink,
          ...pluginLinkProps(link.url),
        }))
      : [];
    const actions = [...(sessionItems?.beforeLinks ?? []), ...links, ...(sessionItems?.afterLinks ?? [])];
    const separated = sessionItems?.separateAfter;
    if (separated !== undefined && actions[separated]) actions[separated] = { ...actions[separated], separated: true };
    const groups = [views, actions, appMenu].filter((g) => g.length > 0);
    return groups.flatMap((group, g) =>
      group.map((item, i) => (g > 0 && i === 0 ? { ...item, separated: true } : item)),
    );
  }, [phoneViews, sessionItems, appMenu, pluginEntries]);
  const phoneFloat = phoneFloating && !onExitFocusMode;
  const idleDecayWindowMs = useIdleDecayWindowMs();

  // The left zone borrows the sidebar's width while that column is visible, and a compact rail's leaves no room beside
  // the logo.
  const { settings: webSettings } = useWebSettings();
  const besideRail = sidebarColumnVisible && webSettings.sidebarCompact;
  const toggleLabel = onExitFocusMode ? "All Sessions" : "Toggle sidebar";
  const countsShown = useSidebarCountsShown();
  const menuBadge = countsShown ? phoneNeedsYou.count : 0;
  const pageWaits = countsShown && phoneNeedsYou.pageWaits;
  // The headers show the count while the sidebar is open.
  const badge = countsShown && !sidebarColumnVisible ? needsYouCount : 0;
  const toggleText = needsYouText(needsYouCount);

  return (
    <header
      // On a phone over the session drawer the bar sits in the card's flow above the Session, on the card's own
      // colour, so nothing scrolls under it; elsewhere it stays a sticky, solid box so iOS 26 tints the status bar from
      // it rather than blurring.
      className={`group/header h-12 md:bg-transparent flex items-stretch shrink-0 ${
        phoneFloat
          ? `max-md:h-(--phone-bar) max-md:bg-transparent ${activeSession ? "max-md:border-b max-md:border-surface-700" : ""}`
          : "max-md:h-(--phone-bar) bg-surface-900 max-md:sticky max-md:top-0 max-md:z-30"
      }`}
    >
      {/* Left zone: widens to the sidebar column when it's visible, so the header lines up with the sidebar on the
         canvas. It narrows below that when the center needs its minimum, but never below its own controls. */}
      <div className={`flex items-center gap-2 px-3 ${sidebarColumnVisible ? "md:w-[var(--aoe-sidebar-width)]" : ""}`}>
        {phoneFloat && (
          // A phone opens the session list as a drawer from here, as Muse and Claude's app do, carrying its counts.
          <button
            onClick={onToggleSidebar}
            aria-label={menuBadge > 0 ? `Show sessions, ${phoneNeedsYou.text}` : "Show sessions"}
            data-testid="topbar-menu"
            data-sidebar-toggle=""
            className={`md:hidden relative w-11 h-11 flex items-center justify-center shrink-0 rounded-full float-control cursor-pointer active:scale-95 transition-transform ${
              pageWaits ? "text-status-waiting-control-text" : "text-text-secondary"
            }`}
          >
            <Menu className="size-5" strokeWidth={1.75} aria-hidden />
            {menuBadge > 0 && (
              <span
                aria-hidden="true"
                className={`absolute -top-0.5 -right-0.5 min-w-[1.1rem] rounded-full bg-surface-900 px-1 text-[10px] md:text-meta font-semibold leading-[1.1rem] tabular-nums text-center ring-1 ${
                  pageWaits
                    ? "text-status-waiting-badge-text ring-status-waiting/60"
                    : "text-status-unread-badge-text ring-status-unread/60"
                }`}
              >
                {countText(menuBadge)}
              </span>
            )}
          </button>
        )}
        <button
          hidden={!!page}
          onClick={onExitFocusMode ?? onToggleSidebar}
          className={`h-8 flex items-center shrink-0 cursor-pointer rounded-md transition-colors text-text-dim hover:text-text-secondary hover:bg-surface-700/50 ${
            onExitFocusMode ? "pr-2.5" : "max-md:hidden"
          }`}
          title={toggleLabel}
          data-testid={onExitFocusMode ? "topbar-exit-focus" : undefined}
          data-sidebar-toggle={onExitFocusMode ? undefined : ""}
          aria-label={badge > 0 ? `${toggleLabel}, ${toggleText}` : toggleLabel}
        >
          {/* The badge is pinned to this icon box, not the button, so a labelled button keeps it on the icon. */}
          <span className="relative w-8 h-8 flex items-center justify-center shrink-0">
            <StrokeIcon size={16} strokeWidth="1.5">
              <rect x="3" y="3" width="18" height="18" rx="2" />
              <line x1="9" y1="3" x2="9" y2="21" />
            </StrokeIcon>
            {badge > 0 && (
              // On this wrapper, not inside Tooltip, whose in-flow trigger would inflate the button's box. The
              // button's label and the live region below carry the count.
              <span className="absolute -top-1 -right-1" aria-hidden="true">
                <Tooltip text={toggleText}>
                  <span
                    className="block min-w-[1.1rem] rounded-full bg-surface-900 px-1 text-[10px] md:text-meta font-semibold leading-[1.1rem] tabular-nums text-center text-status-unread-badge-text ring-1 ring-status-unread/60"
                    data-testid="topbar-needs-you-badge"
                  >
                    {badge}
                  </span>
                </Tooltip>
              </span>
            )}
          </span>
          {onExitFocusMode && (
            <span className="text-xs md:text-meta leading-none whitespace-nowrap" aria-hidden="true">
              All Sessions
            </span>
          )}
        </button>
        {/* Persistent and carrying the count even at zero, so clearing the last one is a text change screen readers
           announce, not a removal they may skip. */}
        <span className="sr-only" aria-live="polite" aria-atomic="true" data-testid="topbar-attention-live-region">
          {countsShown && (phoneFloat ? phoneNeedsYou.text : toggleText)}
        </span>

        {!onExitFocusMode && (
          <button
            onClick={onGoDashboard}
            className={`flex items-center gap-1.5 shrink-0 text-text-muted hover:text-text-secondary transition-colors cursor-pointer ${
              phoneFloat ? "max-md:hidden" : ""
            }`}
            aria-label="Go to dashboard"
          >
            <img src="/icon-192.png" alt="" width="18" height="18" className="rounded-sm shrink-0" />
            <span className="md:hidden font-mono text-xs leading-none truncate">aoe</span>
          </button>
        )}
        {page && (
          <button
            ref={pageBackRef}
            type="button"
            onClick={page.onBack}
            className="h-8 pl-1.5 pr-2.5 flex items-center gap-0.5 rounded-md text-[13px] md:text-body text-text-secondary hover:text-text-primary hover:bg-surface-800/60 cursor-pointer transition-colors"
          >
            <ChevronLeft className="size-4" strokeWidth={1.75} aria-hidden />
            Back
          </button>
        )}
        {/* The title and the chips share what the header's controls leave, a short one keeping its width. Grid, not
           flex: `minmax(0, …)` columns add nothing to this zone's minimum, so it stops shrinking at its controls. */}
        <div className="hidden md:grid grid-flow-col auto-cols-[minmax(0,max-content)] items-center gap-2">
          {page && (
            // A plugin names its own page, at any length.
            <span
              className="max-w-80 text-[13px] md:text-body font-medium text-text-primary truncate group-has-[[data-page-tabs]]/header:hidden"
              title={page.title}
            >
              {page.title}
            </span>
          )}
          <div
            data-testid="topbar-header-start"
            className={`hidden ${besideRail ? "md:hidden" : "md:flex"} items-center gap-1.5 min-w-0 max-w-48 overflow-hidden`}
          >
            <PluginHeaderStartSegments />
          </div>
        </div>
      </div>

      {/* Center zone: on desktop the open session's `project / title`, as Claude Code desktop heads its pane;
          otherwise the palette trigger, while no sidebar offers Search. The plugin strip follows, giving way to the
          title's minimum width. Beside a page's title, or with the strip, the zone keeps room for that minimum and
          "+N", so "+N" never spills onto the controls on its right. */}
      <div
        className={`flex-1 flex items-center px-3 max-md:px-1 min-w-0 ${page ? "md:min-w-80" : "md:has-[[data-plugin-strip]]:min-w-80"}`}
      >
        <div
          className={`group/center flex-1 flex justify-center items-center gap-1 px-2 max-md:px-1 min-w-[min(16rem,100%)] max-md:min-w-[min(8rem,100%)] ${activeSession ? "md:justify-start" : ""}`}
        >
          {activeSession && (
            <div
              data-testid="session-breadcrumb"
              className="hidden md:flex items-center gap-1.5 min-w-0 flex-1 text-[13px] md:text-body"
              title={activeSession.project_path}
            >
              <Folder className="size-3.5 shrink-0 text-text-dim" strokeWidth={1.5} aria-hidden />
              {project !== activeSession.title && (
                <>
                  <span className="text-text-secondary truncate shrink">{project}</span>
                  <span className="text-text-dim" aria-hidden>
                    /
                  </span>
                </>
              )}
              <span className="text-text-primary font-medium truncate">{activeSession.title}</span>
            </div>
          )}
          {phoneFloat && phonePageTitle && !activeSession && (
            // Same pill as a Session, but a heading: a page has no actions menu. Hidden while the slow-updates
            // notice needs the center.
            <>
              <h1 className="md:hidden min-w-0 max-w-full h-10 px-4 flex items-center justify-center rounded-full float-control group-has-[[data-live-slow-notice]]/center:hidden group-has-[[data-page-tabs]]/header:hidden">
                <span className="max-w-full truncate text-[13px] md:text-body font-semibold text-text-primary">
                  {phonePageTitle}
                </span>
              </h1>
              <div ref={setHeaderPageSlot} className="contents" />
            </>
          )}
          {activeSession && (
            // A phone heads the Session with its title over what it is doing and where; it gives the slower-updates
            // notice the room when that shows.
            <button
              type="button"
              data-testid="session-title-pill"
              title={activeSession.project_path}
              aria-label={`${activeSession.title} actions`}
              aria-haspopup="menu"
              disabled={!onOpenSessionMenu}
              onClick={(e) => {
                const r = e.currentTarget.getBoundingClientRect();
                onOpenSessionMenu?.(r.left + r.width / 2, r.bottom);
              }}
              className="md:hidden min-w-0 max-w-full h-11 px-2 flex flex-col items-center justify-center rounded-lg leading-tight cursor-pointer active:scale-[0.97] transition-transform disabled:cursor-default group-has-[[data-live-slow-notice]]/center:hidden focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
            >
              <span className="max-w-full truncate text-[13px] md:text-body font-semibold text-text-primary">
                {activeSession.title}
              </span>
              {/* What the Session is doing, live, as clawbolt's header says what its assistant is doing; a view
                  other than the agent names itself instead. */}
              <span
                data-testid="session-title-status"
                className="max-w-full flex items-center gap-1.5 text-meta text-text-secondary"
              >
                {!phoneViews?.label && (
                  <span
                    aria-hidden
                    className={`shrink-0 font-mono leading-none ${getStatusTextClass(activeSession, idleDecayWindowMs)}`}
                  >
                    <StatusGlyph
                      status={activeSession.status}
                      createdAt={activeSession.created_at}
                      idleEnteredAt={activeSession.idle_entered_at}
                      dormant={activeSession.dormant}
                    />
                  </span>
                )}
                <span
                  className={`truncate ${activeSession.status === "Waiting" && !phoneViews?.label ? "text-status-waiting-text" : ""}`}
                >
                  {headerStatusLine({
                    status: activeSession.status,
                    viewLabel: phoneViews?.label,
                    branch: activeSession.branch,
                    project,
                    title: activeSession.title,
                  })}
                </span>
              </span>
            </button>
          )}
          {page || pageSlot ? (
            <div ref={setHeaderPageSlot} className="flex-1 min-w-0 flex items-center justify-end gap-3" />
          ) : (
            !activeSession && (
              // Hidden rather than gone beside the sidebar, so its focus can go to the sidebar's toggle.
              <div hidden={sidebarColumnVisible} className="hidden md:contents">
                <PaletteTriggerPill onClick={onOpenPalette} />
              </div>
            )
          )}
          <LiveSlowNotice sessionId={activeSession?.id ?? null} />
        </div>
        <TopBarPluginStrip floating={phoneFloat} sidebarVisible={sidebarColumnVisible} />
      </div>

      {/* Right zone: widens to the right-panel column when it's visible, so its controls sit over the panel. Like
         the left zone it gives up that width, never its controls, when a wide panel leaves the center short. */}
      <div
        data-topbar-controls=""
        className={`flex items-center justify-end gap-1.5 px-3 ${
          rightColumnVisible ? "md:w-[var(--aoe-right-panel-width)]" : ""
        }`}
      >
        <SandboxPullChip />
        {isDevBuild && (
          <span
            className={`font-mono text-[11px] md:text-meta px-1.5 py-0.5 rounded-full bg-status-warning/15 text-status-warning-text ring-1 ring-status-warning/30 ${
              phoneFloat ? "max-md:hidden" : ""
            }`}
            title="Debug build (cfg!(debug_assertions)); distinguishes the dev instance from a concurrent release build. See issue #1055."
            aria-label="Debug build"
          >
            DEV
          </span>
        )}
        {liveUpdatesDelayed && <LiveUpdatesStatus {...liveUpdatesDelayed} fullPage={!!page} />}

        {/* Desktop: the terminal on every page, then a Session's review panel with its pane menu. */}
        {terminal && <TerminalToggle {...terminal} />}
        {activeWorkspace && activeSession && panels && <PanelControl {...panels} />}

        <ErrorCount />
        <OverflowMenu items={menuItems} phoneFloating openOn={phoneFloat ? OPEN_HEADER_MENU_EVENT : undefined} />
      </div>
    </header>
  );
}
