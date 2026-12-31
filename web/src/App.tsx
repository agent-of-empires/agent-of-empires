import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ComponentProps,
  type ReactNode,
} from "react";
import { flushSync } from "react-dom";
import {
  AlarmClock,
  AlarmClockOff,
  Archive,
  ArchiveRestore,
  Copy,
  ExternalLink,
  FileDiff,
  FolderTree,
  Pin,
  PinOff,
  Puzzle,
  Sparkles,
  SlidersHorizontal,
  Square,
  SquareTerminal,
  Trash2,
} from "lucide-react";
import {
  confirmFileEditNavigation,
  confirmOpenFileEdits,
  confirmFileEditRemoval,
  isFileEditorOpen,
  rememberFileEditLocation,
} from "./lib/fileEditGuard";
import type { NavigateOptions, To } from "react-router-dom";
import { useLocation, useMatch, useNavigate, useNavigationType, useSearchParams } from "react-router-dom";
import { SettingsRedirect } from "./components/settings/SettingsRedirect";
import { pluginSettingsPath } from "./components/settings/settingsRoutes";
import { SETTINGS_BACK_EVENT, settingsSubPageOf, type SettingsSubPage } from "./components/settings/settingsSubPage";
import { IDLE_DECAY_WINDOW_MS } from "./lib/session";
import { linkPeerAccess, linkPeerTitle } from "./lib/aoeTools";
import { diffSelectionStale, keptSelectionListed, selectedFileRevision } from "./lib/diffSelection";
import { lazyView, withOpener } from "./lib/lazyView";
import { CloseOnEscape } from "./components/diff/comments/CloseOnEscape";
import { useSessions } from "./hooks/useSessions";
import { useNeedsYouCount, usePhoneNeedsYou } from "./hooks/useNeedsYouCount";
import { useStatusSounds } from "./hooks/useStatusSounds";
import { closeModals, shownModals } from "./hooks/useFocusTrap";
import { onSoundBlocked } from "./lib/soundPlayer";
import { useSessionStatusStream } from "./hooks/useSessionStatusStream";
import { useConnectionRetry } from "./hooks/useConnectionRetry";
import { useLiveUpdatesStatus } from "./hooks/useLiveUpdatesStatus";
import { useDashboardPresence } from "./hooks/useDashboardPresence";
import { useLatestReader, useLatestRef } from "./hooks/useLatestRef";
import { useWizardReopen } from "./hooks/app/useWizardReopen";
import { useFocusMode, useFocusSession } from "./hooks/useFocusMode";
import { createToasts, focusNavigation, focusSessionOfUrl, noticedSessions, withFocusMode } from "./lib/focusMode";
import { FocusModeNote } from "./components/FocusModeNote";
import { FocusSessionGone } from "./components/FocusSessionGone";
import { clearAcpCache } from "./hooks/useAcpSession";
import { clearSessionDraft } from "./lib/acpDrafts";
import { clearMobileOptionBaseline } from "./components/acp/mobileComposerOptions";
import { useOrphanSweep } from "./hooks/useOrphanSweep";
import { AcpPrefsProvider } from "./lib/acpPrefs";
import { SessionActionProvider } from "./components/sidebar/SessionActionProvider";
import { recreateContainer, sessionActionEligible } from "./components/sidebar/sessionActionTargets";
import { isAutomatedSession } from "./lib/onboarding";
import { useWorkspaces } from "./hooks/useWorkspaces";
import { useLastSessionRestore } from "./hooks/useLastSessionRestore";
import { useSplitPaneSession } from "./lib/splitPaneSession";
import { SCRATCH_GROUP_ID } from "./hooks/useRepoGroups";
import { useSendFailures } from "./hooks/app/useSendFailures";
import { useSidebarModel } from "./hooks/app/useSidebarModel";
import { PluginUiProvider, usePluginPages, usePluginUiEntries } from "./lib/pluginUiContext";
import { pluginLinkProps } from "./components/plugin/slotPayload";
import { recordLinkLabel, sessionRecordLinks } from "./lib/pluginUi";
import { buildPluginPageActions, buildPluginSearchGroups, pluginPagePath } from "./lib/pluginPages";
import type { SidebarGroup } from "./lib/sidebarGroups";
import { useProjects } from "./hooks/useProjects";
import { useKeyboardShortcuts } from "./hooks/useKeyboardShortcuts";
import { dispatchThemePickerChanged, useResolvedTheme } from "./hooks/useResolvedTheme";
import type { ResolvedTheme } from "./lib/theme";
import { useAppFont } from "./hooks/useAppFont";
import { useWebSettings } from "./hooks/useWebSettings";
import {
  publishSessionSurfaces,
  sessionSurfaceIdentity,
  useDeviceSurface,
  useSurfaceCapabilityReader,
} from "./hooks/useSessionSurfaces";
import { useSwitchViewSeq } from "./hooks/useSwitchViewSeq";
import {
  selectionRaisesKeyboard,
  sessionRuntime,
  structuredCandidates,
  surfaceSwitchIsDeviceLocal,
  switchOffer,
  unopenedSurface,
  type Surface,
  type SurfacePreference,
} from "./lib/sessionSurface";
import { preferenceFor, readSurfacePreference } from "./lib/surfacePreference";
import { useDiffFiles } from "./hooks/useDiffFiles";
import { useDiffComments } from "./hooks/useDiffComments";
import { usePrefetchWhen } from "./hooks/usePrefetchWhen";
import { clearStoredComments } from "./components/diff/comments/storage";
import { useCommandActions, buildConversationActions, type SessionStateAction } from "./hooks/useCommandActions";
import { usePluginCommands } from "./hooks/usePluginCommands";
import { useSettingsCommands } from "./hooks/useSettingsCommands";
import { useDrawerSwipe, type DrawerSwipeAction } from "./hooks/useDrawerSwipe";
import { useIsCoarsePointer } from "./hooks/useIsCoarsePointer";
import { useMobileViewportLock } from "./hooks/useMobileViewportLock";
import { useIsWideViewport } from "./hooks/useIsWideViewport";
import { useMediaQuery } from "./hooks/useMediaQuery";
import { SHEET_MEDIA_QUERY } from "./lib/rightDockMode";
import type { RightPanelView } from "./lib/rightPanelView";
import {
  usePaneLayout,
  dockGroups,
  dockOf,
  isDockCollapsed,
  renderedGroups,
  sessionTerminals,
  terminalPlacements,
} from "./lib/paneLayout";
import { isPluginPaneId, resolvePaneIcon, usePluginPanes, type PluginPane } from "./lib/pluginPanes";
import { PluginPaneBody } from "./components/plugin/PluginPane";
import { SuggestionsView } from "./components/SuggestionsView";
import { PluginSessionMenu, type SessionMenuRequest } from "./components/plugin/PluginSessionMenu";
import {
  deleteWorkspaceSessions,
  restoreSessions,
  trashedWorkspaceRestoreIds,
  trashSessions,
  sessionsSharingWorktree,
  workspaceCleanupDefaults,
  hasPendingTrash,
  trashRecoveryTargetIsCurrent,
  type TrashRecoveryTarget,
} from "./lib/trashActions";
import {
  loginStatus,
  logout,
  stopSession,
  startSession,
  acpEnable,
  fetchSessionSurfaces,
  type SessionSurfaces,
  fetchAbout,
  fetchSettings,
  reportTelemetrySeen,
  isDebugBuild,
  createProject,
  updateProject,
  projectTarget,
  deleteProject,
  setSessionUnread,
  killTerminal,
  setSessionPin,
  setSessionArchive,
  setSessionSnooze,
  trashSession,
  retryTrashSession,
  fetchPlugins,
  fetchSessions,
} from "./lib/api";
import type { DeleteSessionOptions, RuntimeCursor, ServerAbout, SettingsResponse } from "./lib/api";
import { reportFeatureUse, type FeatureUse } from "./lib/featureUse";
import { autoResumeSettingsHref } from "./lib/autoResumeSettingsHref";
import { agentDefaultsHref } from "./lib/agentModelDefault";
import { getClientCapabilities } from "./lib/clientCapabilities";
import { onDaemonChanged } from "./lib/connectionState";
import { createAboutRequests } from "./lib/aboutRequests";
import { ABOUT_RETRY_DELAYS_MS, fetchAboutOnce, fetchAboutRetrying } from "./lib/serverAbout";
import { normalizeProjectPathKey } from "./lib/registeredProjects";
import { usableAgentProfile } from "./lib/agentProfile";
import { IdleDecayWindowContext, parseIdleDecayWindowMs } from "./lib/idleDecay";
import { parseUnreadIndicatorEnabled, UnreadIndicatorContext, useUnreadIndicatorEnabled } from "./lib/unreadIndicator";
import { parseSessionRowTagMode, SessionRowTagContext, type SessionRowTagMode } from "./lib/sessionRowTag";
import {
  LOADING_PANELS,
  PanelDefaultsContext,
  parsePanelDefaults,
  usePanelDefaults,
  type PanelDefaults,
} from "./lib/panelDefaults";
import { MobileKeyBarContext, parseMobileKeyBar, type MobileKeyBar } from "./lib/mobileKeyBar";
import { latestSession } from "./lib/sidebarSort";
import { onSettingsChanged } from "./lib/settingsEvents";
import { parseSidebarCountsShown, SidebarCountsShownContext } from "./lib/sidebarCounts";
import { parseSystemHealthEnabled, SystemHealthEnabledContext } from "./lib/systemHealth";
import { toastBus, reportError, reportInfo } from "./lib/toastBus";
import { writeClipboard } from "./lib/clipboard";
import { startPendingCreates } from "./lib/pendingCreates";
import { usePhoneAppLinks, usePhoneAppPageState } from "./lib/phoneApp";
import { isAbsolutePath, resolveToRepoRelative, type FileRef } from "./lib/fileRef";
import {
  NAVIGATE_EVENT,
  OPEN_SESSION_EVENT,
  currentPath,
  openFocusWindow,
  reloadDocument,
  replaceDocument,
  requestNavigate,
} from "./lib/sessionRoute";
import {
  dispatchFocusTerminal,
  focusSidebarFallback,
  requestSessionInputFocus,
  setPendingTerminalFocus,
} from "./lib/terminalFocus";
import { cycleModeItem } from "./lib/cycleMode";
import { useCycleModeTap } from "./hooks/useCycleModeTap";
import {
  bindHiddenInput,
  clearMobileKeyboardProxyInput,
  deliverMobileKeyboardProxyInput,
} from "./lib/mobileKeyboardProxy";
import { hydrateWebUiStateFromServer, initWebUiSync } from "./lib/webUiSync";
import { ServerSwitcher } from "./components/ServerSwitcher";
import { WorkspaceSidebar } from "./components/WorkspaceSidebar";
import { SnoozeModal } from "./components/sidebar/SnoozeModal";
import { DeleteSessionDialog } from "./components/DeleteSessionDialog";
import { StopSessionDialog } from "./components/StopSessionDialog";
import { SwitchViewDialog } from "./components/SwitchViewDialog";
import { AppShellSkeleton, MainPaneSkeleton } from "./components/AppShellSkeleton";
import { openOnceListed, useCreatingSession } from "./lib/creatingSessions";
import { TrashReadFailed } from "./components/TrashReadFailed";
import { ContentSplit } from "./components/ContentSplit";
import { StructuredSessionStack } from "./components/StructuredSessionStack";
import { TerminalSessionStack } from "./components/TerminalSessionStack";
// Views a user may never open load on demand; the fallback covers the brief
// load while the chunk arrives.
const StructuredView = lazyView(
  () => import("./components/acp/StructuredView").then((m) => m.StructuredView),
  <LazyFallback label="Loading acp…" />,
);
const BackgroundAgentsPanel = lazyView(
  () => import("./components/acp/BackgroundAgentsPanel").then((m) => m.BackgroundAgentsPanel),
  <LazyFallback label="Loading agents…" />,
);
const DiffFileViewer = lazyView(
  () => import("./components/diff/DiffFileViewer").then((m) => m.DiffFileViewer),
  <LazyFallback label="Loading diff…" />,
);
const SessionWizard = withOpener(
  lazyView(
    () => import("./components/session-wizard/SessionWizard").then((m) => m.SessionWizard),
    (p) => (
      <DialogLoading
        id="wizard-loading"
        title="New session"
        noun="wizard"
        onClose={p.onClose}
        opener={p.opener ?? null}
      />
    ),
    (p) => (
      <DialogLoading
        failed
        id="wizard-loading"
        title="New session"
        noun="wizard"
        onClose={p.onClose}
        opener={p.opener ?? null}
      />
    ),
  ),
);
const PluginPageView = lazyView(
  () => import("./components/plugin/PluginPageView").then((m) => m.PluginPageView),
  <LazyFallback label="Loading page…" />,
);
const HelpOverlay = withOpener(
  lazyView(
    () => import("./components/HelpOverlay").then((m) => m.HelpOverlay),
    (p) => (
      <DialogLoading id="help-loading" title="Help" noun="help overlay" onClose={p.onClose} opener={p.opener ?? null} />
    ),
    (p) => (
      <DialogLoading
        failed
        id="help-loading"
        title="Help"
        noun="help overlay"
        onClose={p.onClose}
        opener={p.opener ?? null}
      />
    ),
  ),
);
const AddDeviceDialog = withOpener(
  lazyView(
    () => import("./components/AddDeviceDialog").then((m) => m.AddDeviceDialog),
    (p) => (
      <DialogLoading
        id="add-device-loading"
        title="Add a device"
        noun="add device dialog"
        onClose={p.onClose}
        opener={p.opener ?? null}
      />
    ),
    (p) => (
      <DialogLoading
        failed
        id="add-device-loading"
        title="Add a device"
        noun="add device dialog"
        onClose={p.onClose}
        opener={p.opener ?? null}
      />
    ),
  ),
);
const AboutModal = withOpener(
  lazyView(
    () => import("./components/AboutModal").then((m) => m.AboutModal),
    (p) => (
      <DialogLoading
        id="about-loading"
        title="About"
        noun="about dialog"
        onClose={p.onClose}
        opener={p.opener ?? null}
      />
    ),
    (p) => (
      <DialogLoading
        failed
        id="about-loading"
        title="About"
        noun="about dialog"
        onClose={p.onClose}
        opener={p.opener ?? null}
      />
    ),
  ),
);
const SettingsView = lazyView(
  () => import("./components/SettingsView").then((m) => m.SettingsView),
  <LazyFallback label="Loading settings…" />,
);
const loadSendCommentsDialog = () => import("./components/diff/comments/SendCommentsDialog");
const SendCommentsDialog = lazyView(
  () => loadSendCommentsDialog().then((m) => m.SendCommentsDialog),
  (p) => <CloseOnEscape onClose={p.onClose} />,
);
const loadCommandPalette = () => import("./components/command-palette/CommandPalette");
const LazyCommandPalette = lazyView(() => loadCommandPalette().then((m) => m.CommandPalette), null);
// Mounted only while open; the chunk is prefetched 2 s after mount.
function CommandPalette(props: ComponentProps<typeof LazyCommandPalette>) {
  return props.open ? <LazyCommandPalette {...props} /> : null;
}
import { type DockControls, type PaneDisplay } from "./components/Dock";
import { DockGroups, type DockGroupView } from "./components/DockGroups";
import { BottomDock } from "./components/BottomDock";
import { PaneDndController } from "./components/PaneDndController";
import { visibleToFullIndex, type DropTarget } from "./components/paneDnd";
import type { AgentFocus } from "./components/acp/BackgroundAgentsPanel";
import { hasStartedBefore } from "./components/acp/startupWait";
import { DiffPane } from "./components/DiffPane";
import { FilesPane, type FileTreeProps } from "./components/FilesPane";
import { isWithin } from "./lib/treePath";
import {
  deletedBy,
  followUp,
  movedAway,
  navigated,
  openingGate,
  movedSelection,
  reopenedSelection,
  repoFolder,
  resolvedTreePath,
  treePathOf,
  type ResolvedTreePath,
  type Shown,
} from "./components/files/treeSelection";
import { FileContentViewer } from "./components/diff/FileContentViewer";
import { MainViewTabs } from "./components/MainViewTabs";
import { OPEN_HEADER_MENU_EVENT, type OverflowItem } from "./components/OverflowMenu";
import { TopBar, type PhoneViewChoice } from "./components/TopBar";
import { appMenuItems, OPEN_ADD_DEVICE_EVENT } from "./lib/appMenu";
import { scannedDeviceCode } from "./lib/deviceCode";
import { onServersSaved, parseServers, type ServerList } from "./lib/servers";
import { PHONE_BANNER_CARD } from "./lib/surfaces";
import { MAIN_VIEW_IDS } from "./lib/mainViewIds";
import { DiffScopeContext, loadDiffScope, saveDiffScope, type DiffScope, type DiffScopeState } from "./lib/diffScope";
import { PairedShellPane, ShellModeToggle } from "./components/PairedTerminal";
import { TerminalSwitcherButton, TerminalSwitcherOverlay } from "./components/TerminalSwitcher";
import {
  effectiveShellMode,
  HOME_TERMINAL,
  liveShellIndices,
  pairedShellGroups,
  shellLabel,
  type PairedShell,
  type ShellOwner,
} from "./lib/pairedShells";
import { usePairedShellModes } from "./hooks/usePairedShellModes";
import { PAGE_PANEL_ATTR, useHomeTerminal } from "./hooks/useHomeTerminal";
import { HomeTerminalPage } from "./components/HomeTerminalPage";
import { useOpenPairedTerminal, usePairedTerminalReveal } from "./hooks/usePairedTerminalReveal";
import {
  BUILTIN_PANES,
  emptyPanelPane,
  HOME_OWNER,
  parseTerminalTabId,
  TERMINAL_DOCK,
  terminalTabId,
  type DockLocation,
  type TerminalRef,
} from "./lib/panes";
import { MobileRightPanelPicker } from "./components/MobileRightPanelPicker";
import { MobileMainPane } from "./components/MobileMainPane";
import { ProjectFormModal } from "./components/ProjectFormModal";
import { ScratchOverridesModal } from "./components/ScratchOverridesModal";
import { useFirstSessionOpen, useSetupStatus } from "./hooks/useSetupStatus";
import { shouldOpenFirstSession } from "./lib/setup";
import type { WizardPrefill } from "./components/session-wizard/SessionWizard";
import { DialogLoading } from "./components/DialogLoading";
import type { NewSessionLike } from "./components/acp/ContainerGoneCard";
import type { ProjectInfo, RepoGroup, SessionResponse, Workspace } from "./lib/types";
import { Dashboard } from "./components/Dashboard";
import { ClockStrip } from "./components/ClockStrip";
import { clearErrors } from "./lib/errorLog";
import { DeviceSignIn } from "./components/DeviceSignIn";
import { LoginPage } from "./components/LoginPage";
import { TokenEntryPage } from "./components/TokenEntryPage";
import { LOGIN_REQUIRED_EVENT, TOKEN_EXPIRED_EVENT, noteSignIn, resetTokenExpired } from "./lib/fetchInterceptor";
import { TipsModal } from "./components/TipsModal";
import { useTips, shouldAutoPopTips } from "./hooks/useTips";
import type { CommandAction } from "./components/command-palette/types";
import { useConversationSearch } from "./hooks/useConversationSearch";
import { usePluginSearch } from "./hooks/usePluginSearch";
import { BannerStack } from "./components/BannerStack";
import { useAboutWatch } from "./hooks/useAboutWatch";
import { SandboxImageProvider } from "./components/SandboxImageProvider";
import { ElevationPrompt } from "./components/ElevationPrompt";

export default function App() {
  useMobileViewportLock();
  useAppFont();
  // Apply the user-selected theme as CSS custom properties on the root
  // element. Runs once on mount + on settings-driven theme changes.
  // The pre-React /theme-bootstrap.js (referenced from index.html)
  // paints the cached theme before hydration; this hook keeps it in
  // sync with the server's view.
  const resolvedTheme = useResolvedTheme();
  const [loginRequired, setLoginRequired] = useState<boolean | null>(null);
  const [loginAuthenticated, setLoginAuthenticated] = useState(true);
  const [tokenExpired, setTokenExpired] = useState(false);
  /** Signing in with a one-time code; a null `code` asks for one. */
  const [deviceSignIn, setDeviceSignIn] = useState<{ code: string | null } | null>(
    scannedDeviceCode ? { code: scannedDeviceCode } : null,
  );
  const [idleDecayWindowMs, setIdleDecayWindowMs] = useState(IDLE_DECAY_WINDOW_MS);
  const [unreadIndicatorEnabled, setUnreadIndicatorEnabled] = useState(true);
  const [sessionRowTagMode, setSessionRowTagMode] = useState<SessionRowTagMode>("branch");
  const [systemHealthEnabled, setSystemHealthEnabled] = useState(false);
  const [panelDefaults, setPanelDefaults] = useState<PanelDefaults>(LOADING_PANELS);
  const [sidebarCountsShown, setSidebarCountsShown] = useState(true);
  const [servers, setServers] = useState<ServerList>({ ownName: "", others: [] });
  const [mobileKeyBar, setMobileKeyBar] = useState<MobileKeyBar>(() => parseMobileKeyBar(null));

  const applyAppSettings = useCallback((settings: SettingsResponse | null | undefined) => {
    setIdleDecayWindowMs(parseIdleDecayWindowMs(settings));
    setUnreadIndicatorEnabled(parseUnreadIndicatorEnabled(settings));
    setSessionRowTagMode(parseSessionRowTagMode(settings));
    setSystemHealthEnabled(parseSystemHealthEnabled(settings));
    setPanelDefaults(parsePanelDefaults(settings));
    setSidebarCountsShown(parseSidebarCountsShown(settings));
    setServers(parseServers(settings));
    setMobileKeyBar(parseMobileKeyBar(settings));
  }, []);

  // A save can land while an earlier read is in flight; only the latest applies. A failed read keeps what is loaded.
  const settingsReadSeq = useRef(0);
  const refreshAppSettings = useCallback(async () => {
    const seq = ++settingsReadSeq.current;
    const settings = await fetchSettings();
    if (!settings || seq !== settingsReadSeq.current) return;
    applyAppSettings(settings);
  }, [applyAppSettings]);

  useEffect(() => onSettingsChanged(() => void refreshAppSettings()), [refreshAppSettings]);
  useEffect(() => onServersSaved((others) => setServers((now) => ({ ...now, others }))), []);

  useEffect(() => {
    const onTokenExpired = () => setTokenExpired(true);
    window.addEventListener(TOKEN_EXPIRED_EVENT, onTokenExpired);
    // Re-arm a 401 handled before this listener attached, so boot or resume cannot swallow it.
    resetTokenExpired();
    return () => window.removeEventListener(TOKEN_EXPIRED_EVENT, onTokenExpired);
  }, []);

  // Clearing tokenExpired here matters: the render order below shows
  // TokenEntryPage above LoginPage, so without the reset a token that's
  // actually fine would keep getting shown the wrong screen.
  useEffect(() => {
    const onLoginRequired = () => {
      setTokenExpired(false);
      setLoginRequired(true);
      setLoginAuthenticated(false);
    };
    window.addEventListener(LOGIN_REQUIRED_EVENT, onLoginRequired);
    return () => window.removeEventListener(LOGIN_REQUIRED_EVENT, onLoginRequired);
  }, []);

  // Settings are read once the login gate says they can be: on a
  // login-required server an early read is rejected, and nothing would fetch
  // again afterwards, so the whole session would run on defaults.
  useEffect(() => {
    loginStatus().then(({ required, authenticated }) => {
      setLoginRequired(required);
      setLoginAuthenticated(authenticated);
      if (!required || authenticated) {
        void refreshAppSettings();
      }
    });
  }, [refreshAppSettings]);

  const signedOut = tokenExpired || (loginRequired && !loginAuthenticated);
  usePhoneAppPageState(!!signedOut);
  // A browser that is signed in has no use for a scanned code, also not after it signs out. `loginRequired` is true
  // only when the Daemon said so, not after a failed request.
  if (deviceSignIn && loginRequired && !signedOut) setDeviceSignIn(null);

  // The Daemon refuses both before a sign-in.
  const readSettingsAndTheme = () => {
    void refreshAppSettings();
    dispatchThemePickerChanged();
  };

  const handleTokenSuccess = () => {
    clearErrors();
    setTokenExpired(false);
    // Re-check login status now that token auth works
    loginStatus().then(({ required, authenticated }) => {
      setLoginRequired(required);
      setLoginAuthenticated(authenticated);
      if (!required || authenticated) readSettingsAndTheme();
    });
  };

  const handleLoginSuccess = () => {
    // A request still under way at sign-out, or an expired login, can have left errors of whoever was here before.
    clearErrors();
    setLoginAuthenticated(true);
    // Before the first read of the new login, so that its own rejection counts.
    noteSignIn();
    readSettingsAndTheme();
  };

  const handleDeviceSignIn = () => {
    setDeviceSignIn(null);
    // The new login needs no token.
    setTokenExpired(false);
    setLoginRequired(true);
    handleLoginSuccess();
  };

  const handleLogout = async () => {
    await logout();
    clearAcpCache();
    clearErrors();
    setLoginAuthenticated(false);
  };

  // Only hydrate once the user is past every auth gate, so the request runs as
  // the authenticated user (and never against the login/token screens).
  // Token auth is the first factor; show token entry before anything else
  if (signedOut && deviceSignIn) {
    return (
      <DeviceSignIn code={deviceSignIn.code} onSuccess={handleDeviceSignIn} onCancel={() => setDeviceSignIn(null)} />
    );
  }

  if (tokenExpired) {
    return <TokenEntryPage onSuccess={handleTokenSuccess} onCode={(code) => setDeviceSignIn({ code })} />;
  }

  if (loginRequired && !loginAuthenticated) {
    return <LoginPage onSuccess={handleLoginSuccess} onUseCode={() => setDeviceSignIn({ code: null })} />;
  }

  if (loginRequired === null) {
    // Paint the app-shell chrome immediately instead of a blank surface while
    // loginStatus() resolves, so a PWA cold launch fills in progressively.
    return <AppShellSkeleton />;
  }

  return (
    <IdleDecayWindowContext.Provider value={idleDecayWindowMs}>
      <UnreadIndicatorContext.Provider value={unreadIndicatorEnabled}>
        <SessionRowTagContext.Provider value={sessionRowTagMode}>
          <SystemHealthEnabledContext.Provider value={systemHealthEnabled}>
            <PanelDefaultsContext.Provider value={panelDefaults}>
              <MobileKeyBarContext.Provider value={mobileKeyBar}>
                {/* PluginUiProvider must sit above AppContent: AppContent itself reads
                  the plugin UI snapshot (usePluginPanes), so the provider can't live
                  inside its own return. */}
                <PluginUiProvider>
                  <SidebarCountsShownContext.Provider value={sidebarCountsShown}>
                    <AppContent
                      loginRequired={loginRequired}
                      onLogout={handleLogout}
                      resolvedTheme={resolvedTheme}
                      servers={servers}
                    />
                  </SidebarCountsShownContext.Provider>
                </PluginUiProvider>
                <ElevationPrompt />
              </MobileKeyBarContext.Provider>
            </PanelDefaultsContext.Provider>
          </SystemHealthEnabledContext.Provider>
        </SessionRowTagContext.Provider>
      </UnreadIndicatorContext.Provider>
    </IdleDecayWindowContext.Provider>
  );
}

/** Walk from the event target up to the document root looking for any
 *  text-input surface, so global hotkeys don't fire when the user is
 *  typing in an `<input>`, `<textarea>`, or contenteditable element
 *  (or any contenteditable ancestor of a deeper rich-text widget). */
function isInsideEditable(target: EventTarget | null): boolean {
  let el: HTMLElement | null = target instanceof HTMLElement ? target : null;
  while (el) {
    const tag = el.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || el.isContentEditable) {
      return true;
    }
    el = el.parentElement;
  }
  return false;
}

const SWITCH_VIEW_SURFACES_DEADLINE_MS = 5_000;
const SWITCH_VIEW_SURFACES_RETRIES = 2;

const noop = (): void => {};

// "snooze" opens the picker, counted when a duration is picked; trash and restore are core.
const SESSION_STATE_FEATURE: Partial<Record<SessionStateAction, FeatureUse>> = {
  pin: "pin_toggle",
  unpin: "pin_toggle",
  archive: "archive_toggle",
  unarchive: "archive_toggle",
  unsnooze: "snooze_toggle",
};

/** Composes the authenticated dashboard and synchronizes its user-scoped UI state. */
/** The phone drawer pushes the Session aside on the iOS sheet curve; reduced motion skips it. */
const PUSH_MOTION =
  "max-md:transition-[translate,border-radius,box-shadow] max-md:duration-[400ms] max-md:ease-[cubic-bezier(0.32,0.72,0,1)] motion-reduce:transition-none";

function AppContent({
  loginRequired,
  onLogout,
  resolvedTheme,
  servers,
}: {
  loginRequired: boolean;
  onLogout: () => void;
  resolvedTheme: ResolvedTheme | null;
  servers: ServerList;
}) {
  // Wire the localStorage write chokepoint and pull the server-side UI-state
  // blob into localStorage. AppContent only mounts past auth, so this runs as
  // the authenticated user. Background (does NOT gate render): blocking first
  // paint on this fetch raced immediate interactions and could flash a blank
  // screen if the endpoint were slow. A brand-new browser paints local defaults
  // for the first session; hydration writes the synced values for the next
  // mount/reload. Same-device loads (populated cache) are unaffected.
  useEffect(() => {
    initWebUiSync();
    void hydrateWebUiStateFromServer();
  }, []);

  const location = useLocation();
  const navigationType = useNavigationType();
  const rawNavigate = useNavigate();
  const navigate = useCallback(
    (to: To | number, options?: NavigateOptions) => {
      if (!confirmFileEditNavigation()) return;
      return typeof to === "number" ? rawNavigate(to) : rawNavigate(to, options);
    },
    [rawNavigate],
  );
  useEffect(rememberFileEditLocation, [location]);
  const [searchParams, setSearchParams] = useSearchParams();
  const { settings: webSettings } = useWebSettings();
  const panelDefaults = usePanelDefaults();
  const sessionMatch = useMatch("/session/:sessionId");
  const settingsRootMatch = useMatch("/settings");
  const settingsTabMatch = useMatch("/settings/:tab");
  const settingsPluginMatch = useMatch("/settings/plugins/:pluginId");
  const profilesMatch = useMatch("/profiles");
  const pluginPageMatch = useMatch("/plugins/:pluginId/:pageId");
  // A focus-mode window shows one session only: no sidebar, no switching, and notifications for that session alone.
  const { focusSessionId, enterFocusMode, exitFocusMode } = useFocusMode(sessionMatch?.params.sessionId ?? null);
  const focusMode = focusSessionId !== null;
  useDashboardPresence(focusSessionId);
  const suggestionsMatch = useMatch("/suggestions");
  const terminalMatch = useMatch("/terminal");
  // A plugin page's split pane shows its session, docks and all, as the routed one; `?session=` alone does not.
  const splitPaneSessionId = useSplitPaneSession();
  const activeSessionId = sessionMatch?.params.sessionId ?? (pluginPageMatch ? splitPaneSessionId : null);
  // Subscribed, so a create that ends before the list has its row re-renders the main pane.
  const activeCreating = useCreatingSession(activeSessionId ?? "");
  const selectPluginPageSession = useCallback(
    (id: string | null) => {
      if (!confirmFileEditNavigation()) return;
      setSearchParams(
        (prev) => {
          const next = new URLSearchParams(prev);
          if (id) next.set("session", id);
          else next.delete("session");
          return next;
        },
        { replace: true },
      );
    },
    [setSearchParams],
  );
  // Off a removed session: back to the dashboard, or on a plugin page just out of its split pane. A focus window
  // stays and reports that its session is gone.
  const onPluginPage = pluginPageMatch !== null;
  const leaveActiveSession = useCallback(() => {
    if (focusMode) return;
    if (onPluginPage) selectPluginPageSession(null);
    else navigate("/");
  }, [focusMode, onPluginPage, selectPluginPageSession, navigate]);
  const showSettings = settingsRootMatch !== null || settingsTabMatch !== null || settingsPluginMatch !== null;
  const settingsPlugin = settingsPluginMatch?.params.pluginId ?? null;
  const settingsTab = settingsPlugin !== null ? "plugins" : (settingsTabMatch?.params.tab ?? null);

  const {
    sessions,
    workspaceOrdering,
    repositoryOrder,
    sidebarView,
    polledSidebarView,
    groupOrder,
    hiddenGroups,
    moveGroup,
    changeOrdering,
    orderingSaving,
    changeSidebarView,
    onSharedRead,
    error,
    loaded: sessionsLoaded,
    trashedCount,
    incomplete: sessionsIncomplete,
    trashLoaded,
    trashError,
    loadTrash,
    injectSession,
    setSessionStatus,
    clearDeletingStatus,
    applySession,
    applySessionMutation,
    observedById,
    runtimeEpoch,
    refresh: refreshSessions,
    retry: retrySessions,
    applyPushedStatus,
  } = useSessions();
  const aboutWatch = useAboutWatch();
  const workspaces = useWorkspaces(sessions);
  // Creates whose outcome the wizard never learned keep reconciling here, past its unmount. A focus window cannot
  // create sessions, so any it reconciles were started elsewhere and stay quiet there.
  useEffect(() => {
    startPendingCreates({
      onCreated: (session) => {
        if (!session) return;
        injectSession(session);
        createToasts(focusMode)?.info(`"${session.title}" is ready`);
      },
      onFailed: (message) => createToasts(focusMode)?.error(`Session was not created: ${message}`),
      onUnknown: (message) => createToasts(focusMode)?.error(message),
      onUnsaved: () =>
        createToasts(focusMode)?.error(
          "This browser could not save a session that is still being created; keep this tab open until it finishes.",
        ),
    });
  }, [injectSession, focusMode]);
  // A mixed workspace exposes only its trashed sessions in recovery controls.
  const trashedWorkspaces = useMemo(
    () =>
      workspaces
        .map((workspace) => ({
          ...workspace,
          sessions: workspace.sessions.filter((session) => session.trashed_at != null),
        }))
        .filter((workspace) => workspace.sessions.length > 0),
    [workspaces],
  );
  // The list omits the trash, so a link to a trashed session finds no row until the trash is loaded.
  const openedSessionId = focusSessionId ?? activeSessionId;
  useEffect(() => {
    if (sessionsLoaded && !trashLoaded && openedSessionId && !sessions.some((s) => s.id === openedSessionId)) {
      loadTrash();
    }
  }, [sessionsLoaded, trashLoaded, openedSessionId, sessions, loadTrash]);
  // An opened session missing from the list is neither gone nor trashed until the trash read has landed.
  const openedSessionSettled =
    sessionsLoaded && (trashLoaded || error || !openedSessionId || sessions.some((s) => s.id === openedSessionId));
  // A failed Trash read leaves the opened session unread: not settled, and not gone either.
  const openedSessionUnread = !openedSessionSettled && trashError;

  useSendFailures(sessions, activeSessionId);

  // What this window notices: a focus-mode window ignores every other session's attention and sounds.
  const windowSessions = useMemo(() => noticedSessions(sessions, focusSessionId), [sessions, focusSessionId]);
  const needsYouCount = useNeedsYouCount(windowSessions, focusSessionId !== null);
  const phoneNeedsYou = usePhoneNeedsYou(windowSessions);
  const { onSoundDue, cancelCue } = useStatusSounds(windowSessions, activeSessionId);
  const onPushedStatus = useCallback(
    (id: string, status: SessionResponse["status"], cursor: RuntimeCursor, lastIdleAt?: string) => {
      cancelCue(id);
      applyPushedStatus(id, status, cursor, lastIdleAt);
    },
    [cancelCue, applyPushedStatus],
  );
  const statusStream = useSessionStatusStream({ onStatus: onPushedStatus, onSoundDue, onResync: refreshSessions });
  const liveUpdates = useLiveUpdatesStatus(statusStream.outage);
  const retryConnection = useConnectionRetry(statusStream.reconnect, retrySessions);
  // Shown in focus mode too: the focused session's sounds are blocked like any other.
  useEffect(() => onSoundBlocked(() => toastBus.handler?.info("Click anywhere on this page to turn on sounds.")), []);

  const pluginPages = usePluginPages();
  // Remember the open session or plugin page and restore it on a PWA relaunch (#2103). A focus window is not the main
  // window.
  useLastSessionRestore({
    activeSessionId: focusMode ? null : activeSessionId,
    activePluginPagePath:
      pluginPageMatch && !focusMode
        ? pluginPagePath({
            plugin_id: pluginPageMatch.params.pluginId ?? "",
            id: pluginPageMatch.params.pageId ?? "",
          })
        : null,
    sessions,
    sessionsLoaded,
    trashedCount,
    trashLoaded,
    loadTrash,
    pluginPages,
  });

  useOrphanSweep(sessions, sessionsLoaded, error, sessionsIncomplete, trashedCount);

  const pluginUiEntries = usePluginUiEntries();
  const readSurfaceCapability = useSurfaceCapabilityReader();
  const openPluginPage = pluginPageMatch
    ? pluginPages?.find(
        (p) => p.plugin_id === pluginPageMatch.params.pluginId && p.id === pluginPageMatch.params.pageId,
      )
    : undefined;
  // Until the first ui-state snapshot, a plugin route keeps a neutral header on a wide screen and a phone.
  // A failed or stalled poll leaves pages null, so there is still no Back, no raw id, and no sidebar.
  const pluginPagesPending = pluginPageMatch !== null && pluginPages == null;
  // Absent placement is a header page once the list has loaded.
  const sidebarPluginPage = openPluginPage?.placement === "sidebar";
  // Settings, suggestions, and header plugin pages take the full width. A sidebar page keeps the session shell.
  const fullPageView =
    showSettings ||
    (pluginPageMatch !== null && !sidebarPluginPage) ||
    suggestionsMatch !== null ||
    terminalMatch !== null;
  const pluginPageActions = useMemo(() => buildPluginPageActions(pluginPages), [pluginPages]);
  const suggestionsAction = useMemo<CommandAction>(
    () => ({
      id: "page:suggestions",
      title: "Suggested sessions",
      group: "Pages",
      keywords: ["page", "suggestions", "suggested", "start"],
      icon: <Sparkles className="h-4 w-4" />,
      perform: () => requestNavigate("/suggestions"),
    }),
    [],
  );

  const { projects, profile: projectProfile, ready: projectsReady, refresh: refreshProjects } = useProjects();
  const requireProjectProfile = useCallback(() => {
    if (projectsReady && projectProfile) return projectProfile;
    toastBus.handler?.error("Projects are not ready. Refresh before changing the registry.");
    return undefined;
  }, [projectProfile, projectsReady]);
  const [serverAbout, setServerAbout] = useState<ServerAbout | null>(null);
  // CityHall client mode collapses the dashboard to a locked-down end-user
  // client; the capability flags gate the terminal/diff panes, project
  // management, the wizard, and settings from one place. See #7.
  const caps = useMemo(() => getClientCapabilities(serverAbout), [serverAbout]);

  const sidebar = useSidebarModel({
    workspaces,
    projects,
    view: sidebarView,
    polledView: polledSidebarView,
    viewWritable: !caps.readOnly && !caps.cityhall,
    workspaceOrdering,
    repositoryOrder,
    groupOrder,
    moveGroup,
    changeOrdering,
    orderingSaving,
    changeSidebarView,
    onSharedRead,
    refresh: refreshSessions,
  });

  // Selected diff-file identity. `repoName` is undefined for single-repo
  // sessions and the workspace member name for multi-repo workspaces.
  // Kept as one state so the path + repo always update together; with
  // two parallel states we'd briefly fetch the wrong repo when only
  // one side changed (workspace path collisions across repos make this
  // a real bug, not theoretical). See #1047.
  const [selectedFile, setSelectedFile] = useState<{
    path: string;
    repoName?: string;
    /** 1-based source line to scroll into view, when the file was opened from a
     *  transcript `path:line` link. Undefined for plain file-list clicks. */
    line?: number;
    /** Opened from a transcript file-ref rather than the diff list. Such a
     *  file may have no diff against the base (full-file fallback, #1810), so
     *  it must not be auto-cleared for being absent from the diff list. */
    cited?: boolean;
    /** Moved through the Files tree: kept open though the diff list has not caught up. */
    kept?: boolean;
    /** Read via the provenance-confined `/file` endpoint and rendered by
     *  FileContentViewer instead of the git-diff viewer: a Files tree path, or
     *  an absolute path outside the repo roots the agent touched (#3088). */
    external?: boolean;
    /** Opened from the Files tree; a phone shows it over Files, not Diff. */
    fromTree?: boolean;
  } | null>(null);
  const selectedFilePath = selectedFile?.path ?? null;
  // The open file the user stepped back from to the Agent tab; picking another file shows that one.
  const [agentTabFor, setAgentTabFor] = useState<typeof selectedFile>(null);
  // The tree row of the file Back closed: it takes focus once the tree shows it, a reopened sheet included.
  const [treeFocusPath, setTreeFocusPath] = useState<string | null>(null);
  const fileShown = selectedFile !== null && agentTabFor !== selectedFile;
  const selectedFileExternal = selectedFile?.external ?? false;
  const selectedRepoName = selectedFile?.repoName;
  const selectedFileLine = selectedFile?.line;
  // Dock panes render as tabbed groups (#2437): each dock holds an ordered set
  // of tabs (diff, one-or-more terminals, plugin panes) with one active body.
  // A Session shows the Daemon's panel defaults until the user changes its tabs,
  // which this browser then keeps; dock sizes are per browser (Dock/BottomDock).
  // Null until the active Session's row loads, so Diff is never seeded from a guess.
  const activeRow = sessions.find((s) => s.id === activeSessionId);
  const missingCreating = !activeRow && !!activeSessionId && !!activeCreating;
  const readMissingCreating = useLatestReader(missingCreating);
  const activeOutsideRepository = activeRow ? Boolean(activeRow.outside_repository) : null;
  const pluginPanes = usePluginPanes(activeSessionId);
  const pluginPaneById = useMemo(() => {
    const m = new Map<string, PluginPane>();
    for (const p of pluginPanes) m.set(p.id, p);
    return m;
  }, [pluginPanes]);
  // With plugin auto-open on, loaded plugin panes show as tabs unless the user closed them.
  const autoPlugins = useMemo(
    () => (panelDefaults.plugins ? pluginPanes.map((p) => ({ id: p.id, defaultDock: p.defaultDock })) : []),
    [panelDefaults.plugins, pluginPanes],
  );
  // Host or Container per shell, so choosing one never switches another shell.
  const { modeFor: shellModeFor, setMode: setShellMode } = usePairedShellModes();
  const sessionById = useMemo(() => new Map(sessions.map((s) => [s.id, s])), [sessions]);
  const homeTerminalOffered = caps.canUseTerminal && !caps.readOnly;
  const shellOwner = (id: string | undefined): ShellOwner | null =>
    id === HOME_OWNER ? HOME_TERMINAL : (sessionById.get(id ?? "") ?? null);
  // A persisted tab is visible only if its backing pane currently exists: diff
  // always does; a terminal while its Session is listed; a plugin tab while its plugin is loaded.
  const tabAvailable = useCallback(
    (id: string) => {
      if (id.startsWith("plugin:")) return pluginPaneById.has(id);
      const shell = parseTerminalTabId(id);
      if (shell?.sessionId === HOME_OWNER) return homeTerminalOffered;
      return !shell || sessionById.has(shell.sessionId);
    },
    [pluginPaneById, sessionById, homeTerminalOffered],
  );
  const {
    layout: paneLayout,
    openTab,
    addTerminal,
    closeTab,
    activateTab,
    moveTab,
    placeTab,
    toggleKind,
    togglePlugin,
    setDockCollapsed,
  } = usePaneLayout(
    // With no row there is no dock to render or mutate. Its saved layout resumes once listed.
    missingCreating ? null : activeSessionId,
    activeOutsideRepository,
    panelDefaults,
    autoPlugins,
    tabAvailable,
  );

  // One-shot lookup from plugin id to its manifest identity (icon name +
  // icon_asset URL), so a pane gets a real identity glyph, up to the plugin's
  // actual logo, even when it doesn't set its own per-pane icon. Fetched once
  // on mount rather than polled: the installed-plugin list itself has no live
  // sync anywhere else in the app today (Settings > Plugins only reloads on
  // mount and after its own mutations), so this matches existing staleness
  // tolerance rather than introducing a new one.
  const [pluginIdentityById, setPluginIdentityById] = useState<
    Record<string, { icon?: string; iconAssetUrl?: string }>
  >({});
  useEffect(() => {
    void fetchPlugins().then((res) => {
      if (!res) return;
      setPluginIdentityById(
        Object.fromEntries(
          res.plugins.map((p) => [p.id, { icon: p.icon ?? undefined, iconAssetUrl: p.icon_asset_url ?? undefined }]),
        ),
      );
    });
  }, []);

  const paneDescriptor = useCallback(
    (id: string): PaneDisplay => {
      const plugin = pluginPaneById.get(id);
      if (plugin) {
        const identity = pluginIdentityById[plugin.entry.plugin_id];
        const icon = resolvePaneIcon(plugin.icon, identity?.icon) ?? Puzzle;
        // A plugin's real logo outranks any lucide glyph, including a
        // per-pane runtime icon a worker chose before icon_asset existed.
        return { title: plugin.title, icon, iconAssetUrl: identity?.iconAssetUrl };
      }
      const shell = parseTerminalTabId(id);
      if (shell?.sessionId === HOME_OWNER) {
        const titleSuffix = shell.index === 0 ? "" : ` · ${shell.index + 1}`;
        return { title: `${HOME_TERMINAL.title}${titleSuffix}`, titleSuffix, icon: SquareTerminal };
      }
      if (shell) {
        const term = BUILTIN_PANES.find((p) => p.id === "terminal")!;
        const session = sessionById.get(shell.sessionId);
        const titleSuffix = ` · ${shell.index + 1}`;
        return {
          title: `${session?.title ?? term.title}${titleSuffix}`,
          titleSuffix,
          icon: term.icon,
          badge: session?.is_sandboxed
            ? shellModeFor(shell.sessionId, shell.index) === "container"
              ? "ctr"
              : "host"
            : undefined,
        };
      }
      const d = BUILTIN_PANES.find((p) => p.id === id)!;
      return { title: d.title, icon: d.icon };
    },
    [pluginPaneById, pluginIdentityById, sessionById, shellModeFor],
  );

  const renderGroups = useCallback(
    (dock: DockLocation): DockGroupView[] => renderedGroups(paneLayout, dock, tabAvailable),
    [paneLayout, tabAvailable],
  );

  const availableRightGroups = useMemo(() => renderGroups("right"), [renderGroups]);
  const rightDockExplicitlyCollapsed = isDockCollapsed(paneLayout, "right");
  const rightDockCollapsed = rightDockExplicitlyCollapsed || availableRightGroups.length === 0;
  const rightGroups = useMemo(
    () => (rightDockExplicitlyCollapsed ? [] : availableRightGroups),
    [rightDockExplicitlyCollapsed, availableRightGroups],
  );
  const bottomGroups = useMemo(() => renderGroups("bottom"), [renderGroups]);
  const groupsByDock = useMemo(
    () => ({
      right: rightGroups.map((g) => ({ group: g.group, tabs: g.tabs })),
      bottom: bottomGroups.map((g) => ({ group: g.group, tabs: g.tabs })),
    }),
    [rightGroups, bottomGroups],
  );
  const terminalOpen =
    !!activeSessionId &&
    sessionTerminals(paneLayout, activeSessionId).some(({ dock }) => !isDockCollapsed(paneLayout, dock));

  // Header toggles act on pane KINDS (diff, terminal, each plugin), not individual tabs; the strip's +/x
  // manage terminal instances.
  const togglePaneAny = useCallback(
    (kind: string) => {
      if (kind === "files") reportFeatureUse("files_pane");
      if (kind === "agents") reportFeatureUse("agents_pane");
      const defaultDock: DockLocation =
        pluginPaneById.get(kind)?.defaultDock ?? BUILTIN_PANES.find((p) => p.id === kind)?.defaultDock ?? "right";
      if (isPluginPaneId(kind)) togglePlugin(kind, defaultDock);
      else toggleKind(kind as "diff" | "terminal" | "agents" | "files", defaultDock);
    },
    [toggleKind, togglePlugin, pluginPaneById],
  );
  // Open (or focus) the Background pane. Used by an inline async
  // sub-agent card to jump to its panel entry.
  const [agentFocus, setAgentFocus] = useState<AgentFocus | null>(null);
  const focusAgent = useCallback((agentId?: string) => {
    if (agentId) setAgentFocus((f) => ({ agentId, nonce: (f?.nonce ?? 0) + 1 }));
  }, []);
  const openAgentsPane = useCallback(
    (agentId?: string) => {
      focusAgent(agentId);
      const dock = dockOf(paneLayout, "agents");
      if (dock) activateTab(dock, "agents");
      else toggleKind("agents", "right");
    },
    [paneLayout, activateTab, toggleKind, focusAgent],
  );
  // Layout topology is width-driven so it stays aligned with the `md:`
  // Tailwind classes the rest of the layout uses. At md and up the
  // side-by-side ContentSplit renders; below md a single full-viewport
  // pane shows one of agent / diff / paired, chosen via the picker (#1452).
  const isMdUp = useIsWideViewport();
  const singlePane = !isMdUp;
  const homeTerminal = useHomeTerminal({
    enabled: homeTerminalOffered,
    onPage: isMdUp && !activeSessionId && terminalMatch === null,
    listed: sessionsLoaded && !error && !sessionsIncomplete,
    sessions: sessionById,
    observedById,
  });
  const closePaneAny = useCallback(
    (id: string) => {
      // Closing an extra terminal tab kills its tmux shell so it does not leak;
      // terminal 0 (shared with the native TUI) only hides. Diff/plugin tabs
      // have no backend shell to reap.
      const shell = parseTerminalTabId(id);
      if (shell && shell.index >= 1) {
        // Remove the tab only once the shell is actually killed; if the
        // DELETE fails, keep the tab so the user can retry instead of
        // silently leaking the shell with no way to close it.
        closeTab(id, () => killTerminal(shell.sessionId, shell.index));
        return;
      }
      closeTab(id);
    },
    [closeTab],
  );
  const movePaneAny = useCallback((id: string, dock: DockLocation) => moveTab(id, dock), [moveTab]);
  // The dnd controller works in visible-tab space; map a drop index back to the
  // target group's full persisted tab list, since a hidden (unloaded) plugin tab
  // still holds a slot the visible index does not count. A split target carries
  // no index (the new group starts with just the dragged tab).
  const placeVisibleTab = useCallback(
    (id: string, target: DropTarget) => {
      if (target.newGroup) {
        placeTab(id, { dock: target.dock, group: target.group, newGroup: true });
        return;
      }
      const fullBase = (dockGroups(paneLayout, target.dock)[target.group]?.tabs ?? []).filter((tab) => tab !== id);
      const index = visibleToFullIndex(fullBase, target.index ?? fullBase.length, tabAvailable);
      placeTab(id, { dock: target.dock, group: target.group, index });
    },
    [paneLayout, placeTab, tabAvailable],
  );
  // Between md and the inline threshold the right dock overlays the main area as a sheet, and in a wider window
  // where a sidebar or a plugin page's split leaves the main area too narrow for both.
  const [mainCramped, setMainCramped] = useState(false);
  const rightDockSheet = useMediaQuery(SHEET_MEDIA_QUERY, true) || (isMdUp && mainCramped);
  const rightSheetOpen = rightDockSheet && !rightDockCollapsed;
  // Not persisted: a reload shows the agent again.
  const [rightMaximized, setRightMaximized] = useState(false);
  const [rightPanelView, setRightPanelView] = useState<RightPanelView>("agent");
  const [pickerOpen, setPickerOpen] = useState(false);
  // The paired shell mounts lazily on first activation, then stays mounted
  // (kept alive but hidden) so its PTY, scrollback, and focus survive view
  // switches. Mounting it eagerly would spawn a shell for every mobile
  // session the user never opens the shell on.
  const [pairedMounted, setPairedMounted] = useState(false);
  // The shell the mobile paired view shows; null is the active Session's primary shell.
  const [mobileShell, setMobileShell] = useState<TerminalRef | null>(null);
  const [terminalSwitcherOpen, setTerminalSwitcherOpen] = useState(false);
  const [showSessionWizard, setShowSessionWizard] = useState(false);
  const [showHelp, setShowHelp] = useState(false);
  const tipsAutoPoppedRef = useRef(false);
  // Pending `requestAnimationFrame` id for the tips auto-pop, cancelled only on
  // unmount so a dep-change re-render cannot orphan a committed open.
  const tipsAutoPopFrameRef = useRef<number | null>(null);
  // All tips orchestration (open state, mark-seen, the show toggle, the auto-pop
  // decision) lives in the hook / lib so it stays out of this component and is
  // unit-tested directly.
  const tips = useTips();
  const { close: closeTips } = tips;
  const [showPalette, setShowPalette] = useState(false);
  // Warm the palette chunk 2 s after mount so the first shortcut press opens it at once.
  useEffect(() => {
    const id = window.setTimeout(() => void loadCommandPalette().catch(() => {}), 2000);
    return () => window.clearTimeout(id);
  }, []);
  // Palette content-search query (#2515); declared here so the keyboard
  // handlers below can clear it on close/toggle. Consumed lower down by
  // useConversationSearch.
  const [paletteQuery, setPaletteQuery] = useState("");
  // Session id awaiting a snooze duration from the palette's "Snooze…" action;
  // drives the shared SnoozeModal. Null when no snooze is in flight.
  const [snoozeTargetId, setSnoozeTargetId] = useState<string | null>(null);
  const [showAbout, setShowAbout] = useState(false);
  const [showAddDevice, setShowAddDevice] = useState(false);
  const [sidebarOpen, setSidebarOpen] = useState(isMdUp);
  // Turned upright, a phone starts with its drawer closed; turned back, the sidebar is as it was left when wide.
  const [sidebarLayout, setSidebarLayout] = useState<{ isMdUp: boolean; wideOpen?: boolean }>({ isMdUp });
  if (sidebarLayout.isMdUp !== isMdUp) {
    setSidebarLayout({ isMdUp, wideOpen: isMdUp ? sidebarLayout.wideOpen : sidebarOpen });
    setSidebarOpen(isMdUp ? (sidebarLayout.wideOpen ?? sidebarOpen) : false);
  }
  const lastSidebarFocus = useRef<HTMLElement | null>(null);
  useEffect(() => {
    const remember = (event: FocusEvent) => {
      const target = event.target;
      lastSidebarFocus.current =
        target instanceof HTMLElement &&
        target.closest('[role="navigation"][aria-label="Sessions sidebar"], [data-testid="sidebar-resize-handle"]')
          ? target
          : null;
    };
    const forgetVisible = (event: FocusEvent) => {
      const target = lastSidebarFocus.current;
      // Hiding a focused control can blur it without a replacement. Keep that
      // record, but forget an ordinary blur while it was still visible.
      if (
        target !== null &&
        target === event.target &&
        !event.relatedTarget &&
        target.getClientRects().length > 0 &&
        getComputedStyle(target).visibility !== "hidden"
      )
        lastSidebarFocus.current = null;
    };
    document.addEventListener("focusin", remember);
    document.addEventListener("focusout", forgetVisible);
    return () => {
      document.removeEventListener("focusin", remember);
      document.removeEventListener("focusout", forgetVisible);
    };
  }, []);
  useLayoutEffect(() => {
    const target = lastSidebarFocus.current;
    if (!target || (sidebarOpen && target.getClientRects().length && getComputedStyle(target).visibility !== "hidden"))
      return;
    if (document.activeElement !== target && document.activeElement !== document.body) return;
    // A Plugin page's own handoff or a newly opened dialog wins.
    const toggle = [...document.querySelectorAll<HTMLButtonElement>("[data-sidebar-toggle]")].find(
      (button) => !button.hidden && button.getClientRects().length > 0,
    );
    if (toggle) focusSidebarFallback(toggle);
  }, [sidebarOpen, isMdUp]);

  const keyboardProxyRef = useRef<HTMLTextAreaElement>(null);
  const [keyboardProxy, setKeyboardProxy] = useState<HTMLTextAreaElement | null>(null);
  const setKeyboardProxyRef = useCallback((element: HTMLTextAreaElement | null) => {
    keyboardProxyRef.current = element;
    setKeyboardProxy(element);
  }, []);

  const activeWorkspace = useMemo(() => {
    if (!activeSessionId) return undefined;
    return workspaces.find((w) => w.sessions.some((s) => s.id === activeSessionId));
  }, [workspaces, activeSessionId]);
  const activeSession = activeWorkspace?.sessions.find((s) => s.id === activeSessionId);
  // Read when a create that outlived the wizard finishes.
  const activeSessionIdRef = useLatestRef(activeSessionId);
  const readSessions = useLatestReader(sessions);
  const focusSession = useFocusSession(focusSessionId, activeSession, openedSessionSettled);
  const view = activeSession?.view;
  // What this browser draws for the Session, which is not the runtime: a pane runtime serves a
  // terminal and, where its plugin feeds one, a structured surface.
  const deviceSurface = useDeviceSurface(activeSession ?? null);
  const setSurfacePreference = deviceSurface.setPreference;
  // Until a create has a list row, keep the surface the device is already drawing.
  const [lastSurface, setLastSurface] = useState<Surface>(deviceSurface.surface);
  if (!missingCreating && lastSurface !== deviceSurface.surface) setLastSurface(deviceSurface.surface);
  const surface = missingCreating ? lastSurface : deviceSurface.surface;
  const { canChoose: canChooseSurface, choose: chooseSurface } = deviceSurface;
  const { begin: beginSwitchView, supersede: supersedeSwitchView, isCurrent: isCurrentSwitchView } = useSwitchViewSeq();
  // The views the panel keeps mounted: every worker's, plus the pane Sessions this device has
  // drawn as cards, so another Session becoming active does not unmount their feeds.
  const structuredSessions = useMemo(
    () => structuredCandidates(sessions, deviceSurface.cardSessions),
    [sessions, deviceSurface.cardSessions],
  );
  // Offered only where the runtime serves both, so the choice has something to change.
  const surfaceChoice = useMemo(
    () =>
      canChooseSurface
        ? {
            surface,
            choose: (next: Surface) => {
              supersedeSwitchView();
              chooseSurface(next);
            },
          }
        : null,
    [canChooseSurface, chooseSurface, surface, supersedeSwitchView],
  );
  // The surface this device draws for a Session: the resolved one for the open Session, whose
  // document this dashboard reads, and for one it has not opened the surface it will actually
  // draw. The preference cannot stand in for the document here: a pane draws cards only where
  // its plugin feeds them, so a tap that predicted cards for one has already spent the gesture
  // that raises a phone's keyboard on a terminal it then draws.
  const drawnSurface = useCallback(
    (session: SessionResponse | undefined): Surface =>
      session && session.id === activeSessionId
        ? surface
        : session
          ? unopenedSurface(session, deviceSurface.predictedCards)
          : "terminal",
    [activeSessionId, surface, deviceSurface.predictedCards],
  );
  // Whether this device draws that Session as cards, which its own runtime does not decide.
  const drawsCards = useCallback(
    (session: SessionResponse | undefined) => !!session && drawnSurface(session) === "structured",
    [drawnSurface],
  );
  // The panes beside the agent: the right dock's review panes in its tab order, then plugin panes. The mobile
  // picker lists the same ones, so its views can't drift from desktop's capability and session gating.
  const dockPaneIds = useMemo(
    () =>
      missingCreating
        ? []
        : [
            // CityHall client mode hides the code-inspection panes (diff, files), the terminal and plugin panes, so
            // only the composer and structured view remain. See #7.
            ...(caps.canUseDiff ? ["diff", "files"] : []),
            // Only structured-view (ACP) sessions launch sub-agents.
            ...(view === "structured" ? ["agents"] : []),
            ...(caps.cityhall ? [] : pluginPanes.map((p) => p.id)),
          ],
    [missingCreating, caps.canUseDiff, caps.cityhall, view, pluginPanes],
  );
  // On desktop the header toggles the terminal and the review panel; the panel's menu opens each of its panes,
  // so plugin panes add a menu entry rather than header width.
  const paneMenu = useMemo(
    () => ({
      paneIds: dockPaneIds,
      descriptorFor: paneDescriptor,
      openIds: dockPaneIds.filter((id) => {
        const dock = dockOf(paneLayout, id);
        return dock !== null && !isDockCollapsed(paneLayout, dock);
      }),
      onTogglePane: togglePaneAny,
    }),
    [dockPaneIds, paneDescriptor, paneLayout, togglePaneAny],
  );

  // Fetch the diff when the panel is actually showing: on desktop when the
  // split is expanded, on mobile when the diff view is the active pane.
  const diffPanelActive =
    !missingCreating && (isMdUp ? dockOf(paneLayout, "diff") !== null : rightPanelView === "diff");
  // The comparison picked for each Session in this browser.
  const [pickedDiffScopes, setPickedDiffScopes] = useState<Record<string, DiffScope>>({});
  const requestedDiffScope: DiffScope = activeSessionId
    ? (pickedDiffScopes[activeSessionId] ?? loadDiffScope(activeSessionId))
    : "branch";
  const pickDiffScope = useCallback(
    (scope: DiffScope) => {
      if (!activeSessionId) return;
      saveDiffScope(activeSessionId, scope);
      setPickedDiffScopes((m) => ({ ...m, [activeSessionId]: scope }));
    },
    [activeSessionId],
  );
  const {
    files: diffFiles,
    perRepoBases,
    warning,
    loading: diffFilesLoading,
    revision,
    refresh: refreshDiffFiles,
    scope: diffScope,
  } = useDiffFiles(missingCreating ? null : activeSessionId, diffPanelActive, requestedDiffScope);
  const openFileRevision = useMemo(
    () => selectedFileRevision(revision, selectedFile, diffFiles, perRepoBases[0]?.repo_name),
    [revision, selectedFile, diffFiles, perRepoBases],
  );
  const diffScopeState = useMemo<DiffScopeState>(
    () => ({ scope: diffScope, onChange: pickDiffScope }),
    [diffScope, pickDiffScope],
  );
  // Dock tabs name a count beside the label, as Conductor's `Changes 74` does.
  const dockDescriptor = useCallback(
    (id: string): PaneDisplay => {
      const desc = paneDescriptor(id);
      return id === "diff" && diffFiles.length > 0 ? { ...desc, badge: String(diffFiles.length) } : desc;
    },
    [paneDescriptor, diffFiles.length],
  );

  // Diff-viewer comments (#928). Session-scoped. The
  // banner lives in the diff pane while the inline UI lives inside
  // DiffFileViewer, so the store is lifted here and threaded to both.
  const diffComments = useDiffComments(activeSessionId);
  // Load the dialog chunk before it can be opened, so Escape works the moment it appears.
  usePrefetchWhen(diffComments.count > 0, loadSendCommentsDialog);
  const commentsEnabled = !!activeSession;
  // A dormant structured worker wakes on send; archived and trashed sessions cannot start.
  const commentSendEnabled =
    commentsEnabled &&
    !activeSession?.trashed_at &&
    !activeSession?.archived_at &&
    (activeSession?.view === "structured" || !caps.readOnly);
  const commentSendDisabledReason = !activeSession
    ? "Select a session to send comments to the agent."
    : activeSession?.trashed_at
      ? "This session is in the trash. Restore it to send comments to the agent."
      : activeSession?.archived_at
        ? "This session is archived. Unarchive it to send comments to the agent."
        : "Terminal input is blocked in read-only mode.";
  const commentsIsMultiRepo = (activeSession?.workspace_repos.length ?? 0) > 0;
  const [sendDialogOpen, setSendDialogOpen] = useState(false);

  useEffect(() => {
    if (!commentSendEnabled) return;
    const onKey = (e: KeyboardEvent) => {
      if (!((e.metaKey || e.ctrlKey) && e.shiftKey && e.key.toLowerCase() === "s")) {
        return;
      }
      if (isInsideEditable(e.target)) return;
      if (diffComments.count === 0) return;
      e.preventDefault();
      setSendDialogOpen(true);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [commentSendEnabled, diffComments.count]);

  // Clear-on-view: opening a session (or having it open when its turn
  // finishes) reads it, clearing the unread marker. Mirrors the TUI, where
  // engaging with a session (open / live-send / dwell) clears it. The sidebar
  // separately hides the chip for the active row, so there's no flash in the
  // ~poll window before this lands.
  const unreadIndicatorEnabled = useUnreadIndicatorEnabled();
  useEffect(() => {
    if (unreadIndicatorEnabled && activeSessionId && activeSession?.unread) {
      void setSessionUnread(activeSessionId, false);
    }
  }, [unreadIndicatorEnabled, activeSessionId, activeSession?.unread]);

  // Derive selectedFile/rightPanelView/pickerOpen/pairedMounted resets
  // during render to satisfy
  // react-you-might-not-need-an-effect/no-adjust-state-on-prop-change
  // and react-hooks/set-state-in-effect.
  const prevActiveSessionIdRef = useRef(activeSessionId);
  if (activeSessionId !== prevActiveSessionIdRef.current) {
    prevActiveSessionIdRef.current = activeSessionId;
    setRightPanelView("agent");
    setPickerOpen(false);
    setPairedMounted(false);
    setMobileShell(null);
    setRightMaximized(false);
    setSelectedFile(null);
    setTreeFocusPath(null);
  }

  // Inline derivation for diffFiles validation: clear a stale diff-list
  // selection. The staleness rule (cited and kept exemptions, path+repo match) lives in
  // diffSelectionStale so it can be unit-tested. See #1810.
  if (activeSessionId && diffSelectionStale(selectedFile, diffFilesLoading, diffFiles)) {
    setSelectedFile(null);
  } else if (selectedFile && keptSelectionListed(selectedFile, diffFilesLoading, diffFiles)) {
    // The same copy for the Agent tab keeps its identity check with the selection.
    const plain = followUp({ ...selectedFile, kept: false });
    setSelectedFile(plain);
    if (agentTabFor === selectedFile) setAgentTabFor(plain);
  }

  // Mount the paired shell on first activation and keep it mounted after.
  if (rightPanelView === "paired" && !pairedMounted) {
    setPairedMounted(true);
  }

  // A gated mobile view (a builtin pane like diff/files/agents, or a plugin
  // pane) can vanish out from under the current selection: plugin unloaded,
  // capability change, or the session's structured-view state changed. Fall
  // back to the agent view so the user is never stranded on a blank pane.
  // Mirrors the paired guard above; render-phase derivation per the block at
  // the top.
  const isGatedBuiltinView = rightPanelView === "diff" || rightPanelView === "files" || rightPanelView === "agents";
  if ((isGatedBuiltinView || isPluginPaneId(rightPanelView)) && !dockPaneIds.includes(rightPanelView)) {
    setRightPanelView("agent");
  }

  // Refit the newly active terminal after a single-pane view switch: the
  // layers keep their geometry while hidden (visibility, not display:none),
  // but a resize nudge re-runs the xterm fit so the grid matches exactly.
  useEffect(() => {
    if (!singlePane) return;
    const id = requestAnimationFrame(() => window.dispatchEvent(new Event("resize")));
    return () => cancelAnimationFrame(id);
  }, [singlePane, rightPanelView]);

  const focusKeyboardProxy = useCallback(() => {
    if (window.innerWidth < 768 && navigator.maxTouchPoints > 0) {
      keyboardProxyRef.current?.focus();
    }
  }, []);
  const closeKeyboardProxy = useCallback(() => {
    if (window.innerWidth < 768 && navigator.maxTouchPoints > 0) {
      keyboardProxyRef.current?.blur();
      if (document.activeElement instanceof HTMLTextAreaElement) document.activeElement.blur();
    }
  }, []);

  // Preserve the gesture-authorized proxy, but never carry its edits across
  // sessions or mobile surfaces. The drawn surface is part of the target: keys buffered for
  // a terminal must not drain into the agent once this device shows the same Session's cards.
  // Only the agent panel draws that surface, so a panel that hides it leaves the target alone:
  // the paired shell's receiver is registered once and is not re-registered by this clear.
  // Reselecting the same target keeps its receiver.
  const keyboardProxySessionIdRef = useRef(activeSessionId);
  const keyboardProxyViewRef = useRef<RightPanelView>(singlePane ? rightPanelView : "agent");
  const keyboardProxySurfaceRef = useRef<Surface>(surface);
  const transitionKeyboardProxy = useCallback(
    (nextSessionId: string | null, nextView: RightPanelView, nextSurface: Surface) => {
      const drawsAgentSurface = nextView === "agent";
      if (
        keyboardProxySessionIdRef.current === nextSessionId &&
        keyboardProxyViewRef.current === nextView &&
        (!drawsAgentSurface || keyboardProxySurfaceRef.current === nextSurface)
      )
        return;
      keyboardProxySessionIdRef.current = nextSessionId;
      keyboardProxyViewRef.current = nextView;
      keyboardProxySurfaceRef.current = nextSurface;
      clearMobileKeyboardProxyInput();
    },
    [],
  );

  const agentView = singlePane ? rightPanelView : "agent";
  const feedOnlyCards =
    deviceSurface.read === "ready" &&
    surface === "structured" &&
    activeSession !== undefined &&
    activeSession.view !== "structured";
  // Cover history and programmatic switches before the next input event.
  useLayoutEffect(() => {
    transitionKeyboardProxy(activeSessionId, agentView, surface);
  }, [activeSessionId, agentView, surface, transitionKeyboardProxy]);
  // A feed-only pane panel has no input, so blur only after a ready document confirms cards;
  // a pending read keeps the gesture-authorized proxy focused in case the terminal answers.
  useLayoutEffect(() => {
    if (feedOnlyCards && agentView === "agent") closeKeyboardProxy();
  }, [feedOnlyCards, agentView, closeKeyboardProxy]);

  useEffect(() => {
    const proxy = keyboardProxy;
    if (!proxy) return;
    return bindHiddenInput(proxy, deliverMobileKeyboardProxyInput, "proxy");
  }, [keyboardProxy]);

  // Selecting a session in the sidebar should land focus on its canonical
  // "type here" target so the user can start typing without a second click:
  // the acp composer in acp mode, the xterm textarea otherwise. See
  // requestSessionInputFocus for the dispatch/latch and coarse-pointer rules.
  const isCoarse = useIsCoarsePointer();
  const focusAgentInput = useCallback(
    (session: SessionResponse | undefined) => requestSessionInputFocus(session, isCoarse),
    [isCoarse],
  );

  const handleSelectSession = useCallback(
    (sessionId: string, path?: string) => {
      // A focus window never switches; another session opens in a regular window instead. A path into the focused
      // session (e.g. a deep link) keeps the window in focus mode, and without one there is nowhere to go.
      const target = focusNavigation(focusSessionId, sessionId);
      if (target === "new-window") {
        window.open(path ?? `/session/${encodeURIComponent(sessionId)}`, "_blank");
        return;
      }
      const route =
        target === "focused" ? path && withFocusMode(path) : (path ?? `/session/${encodeURIComponent(sessionId)}`);
      const ws = workspaces.find((w) => w.sessions.some((s) => s.id === sessionId));
      if (ws) {
        const picked = ws.sessions.find((s) => s.id === sessionId);
        transitionKeyboardProxy(
          sessionId,
          sessionId === activeSessionId && singlePane ? rightPanelView : "agent",
          drawsCards(picked) ? "structured" : "terminal",
        );
        if (route) navigate(route);
        // iOS does not permit a session's asynchronously mounted terminal
        // input to inherit this sidebar tap's keyboard authorization. The
        // persistent keyboard input keeps the gesture-authorized focus while
        // a terminal is starting; the terminal consumes its input directly
        // rather than attempting a second, unreliable focus transfer.
        if (isCoarse) {
          // Claude's alternate-screen startup still loses the first keyboard
          // input on iOS (#3285). Start it as a monitoring view until that
          // separate transport race is fixed; other terminal agents remain
          // safe to auto-open.
          if (picked && usableAgentProfile(picked.agent_profile).mobile_monitor_only && !drawsCards(picked)) {
            closeKeyboardProxy();
          } else if (
            webSettings.autoOpenKeyboard &&
            (!picked || selectionRaisesKeyboard(picked, drawnSurface(picked)))
          ) {
            focusKeyboardProxy();
            if (picked?.view === "structured") setPendingTerminalFocus("composer");
          }
        } else {
          focusKeyboardProxy();
          focusAgentInput(picked);
        }
        if (window.innerWidth < 768) setSidebarOpen(false);
      } else if (path && route) {
        // Not yet in the locally known workspace list (e.g. a session a
        // plugin just created); the route itself resolves the session
        // independently of this list, so a bare navigation still works.
        navigate(route);
        if (window.innerWidth < 768) setSidebarOpen(false);
      }
    },
    [
      navigate,
      workspaces,
      focusAgentInput,
      isCoarse,
      transitionKeyboardProxy,
      webSettings.autoOpenKeyboard,
      activeSessionId,
      singlePane,
      rightPanelView,
      focusSessionId,
      drawsCards,
      drawnSurface,
      closeKeyboardProxy,
      focusKeyboardProxy,
    ],
  );

  const handleSelectWorkspace = (workspaceId: string, sessionId: string | null) => {
    const ws = workspaces.find((w) => w.id === workspaceId);
    if (ws) {
      const picked = ws.sessions.find((s) => s.id === sessionId);
      if (picked) {
        transitionKeyboardProxy(
          picked.id,
          picked.id === activeSessionId && singlePane ? rightPanelView : "agent",
          drawsCards(picked) ? "structured" : "terminal",
        );
        navigate(`/session/${encodeURIComponent(picked.id)}`);
        // See handleSelectSession: keep focus on the persistent keyboard input
        // until the selected surface can receive it.
        if (isCoarse) {
          if (usableAgentProfile(picked.agent_profile).mobile_monitor_only && !drawsCards(picked)) {
            closeKeyboardProxy();
          } else if (webSettings.autoOpenKeyboard && selectionRaisesKeyboard(picked, drawnSurface(picked))) {
            focusKeyboardProxy();
            if (picked.view === "structured") setPendingTerminalFocus("composer");
          }
        } else {
          focusKeyboardProxy();
          focusAgentInput(picked);
        }
      } else {
        transitionKeyboardProxy(null, "agent", "terminal");
        navigate("/");
      }
    }
    if (window.innerWidth < 768) {
      setSidebarOpen(false);
    }
  };

  // In-app toast forwarded from the service worker sets this event when
  // the user taps it; navigate to the session that triggered the push.
  useEffect(() => {
    const onOpen = (e: Event) => {
      const detail = (e as CustomEvent).detail as { sessionId?: string; path?: string } | undefined;
      if (detail?.sessionId) {
        handleSelectSession(detail.sessionId, detail.path);
      }
    };
    window.addEventListener(OPEN_SESSION_EVENT, onOpen);
    return () => window.removeEventListener(OPEN_SESSION_EVENT, onOpen);
  }, [handleSelectSession]);

  // A plugin-supplied link that resolves to aoe's own origin navigates via
  // the router instead of opening a new tab.
  useEffect(() => {
    const onNavigate = (e: Event) => {
      const detail = (e as CustomEvent).detail as { path?: string } | undefined;
      if (!detail?.path) return;
      if (focusNavigation(focusSessionId) === "new-window") {
        window.open(detail.path, "_blank");
        return;
      }
      if (detail.path !== currentPath()) navigate(detail.path);
      // See handleSelectSession: a mobile sidebar left open would cover the destination.
      if (window.innerWidth < 768) setSidebarOpen(false);
    };
    window.addEventListener(NAVIGATE_EVENT, onNavigate);
    return () => window.removeEventListener(NAVIGATE_EVENT, onNavigate);
  }, [navigate, focusSessionId]);

  const [wizardPrefill, setWizardPrefill] = useState<WizardPrefill | undefined>(undefined);
  const { wizardRestore, reopenFailure, clearRestore } = useWizardReopen(showSessionWizard, setShowSessionWizard);
  const [deletingSessions, setDeletingSessions] = useState<SessionResponse[]>([]);
  const [stoppingSessionId, setStoppingSessionId] = useState<string | null>(null);
  const [switchViewTarget, setSwitchViewTarget] = useState<{
    sessionId: string;
    toStructured: boolean;
    preferenceAtOpen: SurfacePreference;
  } | null>(null);
  // `serverAbout === null` conflates "not fetched yet" with "fetch failed", so
  // the tips auto-pop gates on an explicit loaded flag instead.
  const [serverAboutLoaded, setServerAboutLoaded] = useState(false);
  const [servedProfileReady, setServedProfileReady] = useState(false);
  // After a Daemon change the kept served Profile is unconfirmed until /api/about answers.
  const [servedProfileCheck, setServedProfileCheck] = useState<"checking" | "failed" | null>(null);
  const [aboutRequests] = useState(() =>
    createAboutRequests(() => fetchAboutOnce(fetchAbout), {
      start: () => setServedProfileReady(false),
      answer: (about) => {
        setServerAbout(about);
        setServedProfileReady(true);
        setServedProfileCheck(null);
      },
      settled: () => {
        setServerAboutLoaded(true);
        setServedProfileCheck((check) => (check === "checking" ? "failed" : check));
      },
    }),
  );
  const refreshServerAbout = aboutRequests.refresh;
  // First run applies to writable, non-CityHall dashboards; unknown until /api/about settles.
  const setup = useSetupStatus(serverAboutLoaded ? !caps.readOnly && !caps.cityhall : null);
  const opensFirstSession = shouldOpenFirstSession({
    status: setup.status ?? null,
    readOnly: caps.readOnly,
    cityhall: caps.cityhall,
    automated: isAutomatedSession(),
    pathname: location.pathname,
  });
  const firstRunPath = setup.status?.project_path;
  const openFirstSession = useCallback(() => {
    setWizardPrefill(firstRunPath ? { path: firstRunPath } : undefined);
    setShowSessionWizard(true);
  }, [firstRunPath]);
  const firstSessionPending = useFirstSessionOpen(opensFirstSession, openFirstSession, setup.refresh);
  const recoverServerAbout = aboutRequests.recover;

  // Read /api/about on mount, and again whenever the Daemon changes: a restarted one may serve another Profile,
  // which an implicit New Session would use. A change during the first read starts its tries over; a later one keeps
  // the last answer meanwhile, so an open form keeps its place when the Profile is the same.
  useEffect(() => {
    let active = true;
    let started = false;
    const start = () => {
      const generation = aboutRequests.begin();
      const stopped = () => !active || !aboutRequests.isCurrent(generation);
      void fetchAboutRetrying(fetchAbout, ABOUT_RETRY_DELAYS_MS, stopped)
        .then((about) => {
          if (!about || stopped()) return;
          setServerAbout(about);
          setServedProfileReady(true);
          // Read-only servers can't persist an opt-in choice, so skip the ping.
          if (!about.read_only) reportTelemetrySeen("web");
        })
        // The shell waits for this, so it also flips once the tries run out: it then renders read-only with a
        // Retry notice.
        .finally(() => {
          if (stopped()) return;
          started = true;
          setServerAboutLoaded(true);
        });
    };
    start();
    const offDaemonChanged = onDaemonChanged(() => {
      if (!started) return start();
      setServedProfileCheck("checking");
      void aboutRequests.revalidate();
    });
    return () => {
      active = false;
      offDaemonChanged();
    };
  }, [aboutRequests]);

  // Telemetry: report that the acp web UI was opened, folded into the
  // daemon's next opt-in snapshot under the `usage_seen` map's `acp` key.
  // `activeSession` drives both the desktop and mobile acp mounts, so this
  // single effect covers both layouts. Same guard as the `"web"` ping above:
  // skip until `serverAbout` loads, skip read-only servers (which can't
  // persist). The backend folds repeated pings into a monotonic open-count
  // (decremented by exactly what each snapshot reported), so re-fires on
  // session switch are harmless. See #1882.
  useEffect(() => {
    if (!serverAboutLoaded || caps.readOnly) return;
    if (activeSession?.view !== "structured") return;
    reportTelemetrySeen("structured_view");
  }, [serverAboutLoaded, caps.readOnly, activeSession?.view]);

  const liveDeletingSessions = deletingSessions.filter((session) => !session.trashed_at);
  const deletingSession = deletingSessions[0] ?? null;
  const deletingDefaultToTrash = liveDeletingSessions.some((session) => session.cleanup_defaults.delete_to_trash);
  const deletingCleanupDefaults = deletingSession
    ? {
        delete_to_trash: deletingDefaultToTrash,
        ...workspaceCleanupDefaults(deletingSessions),
      }
    : null;
  const deletingWorktreeSharedWith = useMemo(
    () => sessionsSharingWorktree(deletingSessions, sessions).map((session) => session.title),
    [deletingSessions, sessions],
  );
  const deletingBranchName =
    deletingSessions.find((session) => session.branch)?.branch ?? deletingSession?.branch ?? null;

  const handleDeleteSession = useCallback(
    (sessionIds: string[]) => {
      setDeletingSessions(
        sessionIds.flatMap((id) => {
          const session = sessions.find((session) => session.id === id);
          return session ? [session] : [];
        }),
      );
    },
    [sessions],
  );

  const confirmRemovingSessions = useCallback(
    (candidates: readonly SessionResponse[]) => confirmFileEditRemoval(candidates.map((session) => session.id)),
    [],
  );

  const handleConfirmDelete = async (options: DeleteSessionOptions) => {
    if (deletingSessions.length === 0) return;
    setDeletingSessions([]);
    if (!confirmRemovingSessions(deletingSessions)) return;
    await deleteWorkspaceSessions(deletingSessions, options, activeSessionId, {
      setStatus: setSessionStatus,
      clearDeleting: clearDeletingStatus,
      // Clear local state only after the daemon confirms deletion.
      purgeLocal: (id) => {
        clearAcpCache(id);
        clearSessionDraft(id);
        clearStoredComments(id);
        clearMobileOptionBaseline(id);
      },
      navigateHome: leaveActiveSession,
      notify: toastBus.handler,
    });
  };

  // Keep shared-repository cleanup sequential.
  const emptyingTrashRef = useRef(false);
  const handleEmptyTrash = useCallback(
    async (confirmed: Workspace[]) => {
      if (confirmed.length === 0 || emptyingTrashRef.current) return;
      if (!confirmRemovingSessions(confirmed.flatMap((workspace) => workspace.sessions))) return;
      emptyingTrashRef.current = true;
      let anyFailed = false;
      let anyBusy = false;
      let anyKept = false;
      try {
        for (const ws of confirmed) {
          const result = await deleteWorkspaceSessions(
            ws.sessions,
            {
              ...workspaceCleanupDefaults(ws.sessions),
              force_delete: true,
              expected_trash: true,
            },
            activeSessionId,
            {
              setStatus: setSessionStatus,
              clearDeleting: clearDeletingStatus,
              purgeLocal: (id) => {
                clearAcpCache(id);
                clearSessionDraft(id);
                clearStoredComments(id);
                clearMobileOptionBaseline(id);
              },
              navigateHome: leaveActiveSession,
              notify: null,
            },
          );
          const busy = (result.busy?.length ?? 0) > 0;
          anyBusy ||= busy;
          anyFailed ||= (!result.ok && !busy) || (result.failed?.length ?? 0) > 0;
          anyKept ||= (result.kept?.length ?? 0) > 0;
        }
      } finally {
        emptyingTrashRef.current = false;
      }
      toastBus.handler?.[anyFailed || anyBusy ? "error" : "info"](
        anyFailed
          ? anyBusy
            ? "Some trashed sessions could not be deleted, and some are busy with another operation; retry the busy ones when it finishes"
            : "Some trashed sessions could not be deleted"
          : anyBusy
            ? "Some trashed sessions are busy with another operation; retry when it finishes"
            : anyKept
              ? "Some selected sessions changed and were not deleted"
              : "Emptied trash",
      );
    },
    [activeSessionId, setSessionStatus, clearDeletingStatus, leaveActiveSession, confirmRemovingSessions],
  );

  // Move-to-trash path (#2489): the safe default. Unlike permanent delete it
  // deliberately KEEPS the per-session acp cache, draft, and stored comments
  // so a restore is faithful; only purge clears them. Trashes every session
  // in the row together.
  const handleConfirmTrash = async () => {
    const ids = deletingSessions.map((s) => s.id);
    if (ids.length === 0) return;
    const wasActive = activeSessionId != null && ids.includes(activeSessionId);

    setDeletingSessions([]);
    if (!confirmRemovingSessions(deletingSessions)) return;
    for (const id of ids) setSessionStatus(id, "Stopped");
    if (wasActive) {
      leaveActiveSession();
    }

    // The returned snapshot re-buckets each row into Trash immediately
    // instead of on the next poll. See trashSessions.
    await trashSessions(ids, {
      applySession,
      onError: (id) => setSessionStatus(id, "Error"),
      notify: toastBus.handler,
    });
  };

  // Restore only the trashed sessions supplied by the recovery surface.
  const handleRestoreSession = useCallback(
    (sessionIds: string[]) => restoreSessions(sessionIds, { applySessionMutation, notify: toastBus.handler }),
    [applySessionMutation],
  );

  const handleRetryTrash = useCallback(
    async (target: TrashRecoveryTarget) => {
      if (
        caps.readOnly ||
        !trashRecoveryTargetIsCurrent(
          sessions.find((session) => session.id === target.id),
          target,
          runtimeEpoch,
        )
      ) {
        toastBus.handler?.error("The Trash session changed. Reopen its recovery actions.");
        return;
      }
      const result = await retryTrashSession(target.id, target, target.epoch);
      if (result.outcome !== "committed") {
        toastBus.handler?.error(result.message ?? "Trash retry was not confirmed. Refresh before retrying.");
        refreshSessions();
        return;
      }
      applySessionMutation(result.mutation);
      if (hasPendingTrash(result.mutation.session)) {
        toastBus.handler?.error(
          result.message ?? "Trash remains unfinished. Its files and cleanup ownership are preserved.",
        );
      } else if (result.message) {
        toastBus.handler?.info(result.message);
      }
    },
    [caps.readOnly, sessions, runtimeEpoch, applySessionMutation, refreshSessions],
  );

  const stoppingSession = stoppingSessionId ? (sessions.find((s) => s.id === stoppingSessionId) ?? null) : null;

  const handleStopSession = useCallback((sessionId: string) => {
    setStoppingSessionId(sessionId);
  }, []);

  const handleConfirmStop = useCallback(async () => {
    if (!stoppingSession) return;
    const sessionId = stoppingSession.id;

    // Close the dialog and show "Stopped" immediately; the 2s status poller
    // reconciles the true state and corrects this if the request fails.
    setStoppingSessionId(null);
    setSessionStatus(sessionId, "Stopped");

    const result = await stopSession(sessionId);
    if (!result) {
      setSessionStatus(sessionId, "Error");
      toastBus.handler?.error("Failed to stop session");
      return;
    }
    toastBus.handler?.info("Session stopped");
  }, [stoppingSession, setSessionStatus]);

  const switchViewSession = switchViewTarget
    ? (workspaces.flatMap((w) => w.sessions).find((s) => s.id === switchViewTarget.sessionId) ?? null)
    : null;

  const handleSwitchView = useCallback(
    async (sessionId: string, toStructured: boolean, expectedDeviceLocal?: boolean) => {
      const target: Surface = toStructured ? "structured" : "terminal";
      const seq = beginSwitchView(sessionId);
      let session = readSessions().find((s) => s.id === sessionId);
      if (!session) return;
      const preferenceAtStart = readSurfacePreference();
      // A Worker never serves a terminal, so switching a known Worker to the terminal is always a
      // conversion. Skip the read and let the switch dialog run its terminal precheck.
      if (target === "terminal" && sessionRuntime(session) === "structured") {
        // The displayed action must have been a conversion for this to be safe to run.
        if (expectedDeviceLocal === true) {
          toastBus.handler?.error("That session changed. Please try again.");
          return;
        }
        setSwitchViewTarget({ sessionId, toStructured: false, preferenceAtOpen: readSurfacePreference() });
        return;
      }
      let capability = readSurfaceCapability();
      let identity = sessionSurfaceIdentity(session);
      let surfaces: SessionSurfaces | null = null;
      let settled = false;
      for (let attempt = 0; attempt <= SWITCH_VIEW_SURFACES_RETRIES; attempt++) {
        surfaces = await fetchSessionSurfaces(sessionId, AbortSignal.timeout(SWITCH_VIEW_SURFACES_DEADLINE_MS));
        if (!isCurrentSwitchView(seq)) return;
        const latest = readSessions().find((s) => s.id === sessionId);
        if (!latest) return;
        const latestIdentity = sessionSurfaceIdentity(latest);
        const latestCapability = readSurfaceCapability();
        session = latest;
        if (latestIdentity !== identity || latestCapability !== capability) {
          identity = latestIdentity;
          capability = latestCapability;
          // The row moved while this read was in flight; give React a tick to commit it before re-reading.
          // This is not a poll wait: a row that has not updated by the last attempt is a stale read.
          await new Promise((resolve) => setTimeout(resolve, 25));
          continue;
        }
        // A surfaces document whose runtime disagrees with this row is a stale row (for example after
        // a conversion from another device); retry a few times, then report a recoverable error.
        const expectedRuntime = sessionRuntime(session) === "structured" ? "worker" : "pane";
        if (surfaces && surfaces.runtime !== expectedRuntime) {
          await new Promise((resolve) => setTimeout(resolve, 25));
          continue;
        }
        if (surfaces) {
          settled = true;
          break;
        }
        // A failed or timed-out read: wait briefly too, so three of them do not fire back to back.
        await new Promise((resolve) => setTimeout(resolve, 25));
      }
      if (!settled) {
        toastBus.handler?.error("Couldn't read this Session's view options. Please try again.");
        return;
      }
      const actualDeviceLocal = surfaces ? surfaceSwitchIsDeviceLocal(session, surfaces, target) : false;
      // The surfaces read at click time must agree with the action the menu advertised; a provider
      // change in between leaves the displayed choice stale, so ask for a new selection instead.
      if (expectedDeviceLocal !== undefined && expectedDeviceLocal !== actualDeviceLocal) {
        toastBus.handler?.error("That session changed. Please try again.");
        return;
      }
      if (surfaces && actualDeviceLocal) {
        // Another tab changed the shared preference while this read was in flight: keep that
        // newer choice instead of overwriting it with this older action.
        if (readSurfacePreference() !== preferenceAtStart) return;
        publishSessionSurfaces(session, surfaces, capability);
        const runtimeView = surfaces.runtime === "worker" ? "structured" : "terminal";
        setSurfacePreference(preferenceFor(target, runtimeView));
        toastBus.handler?.info(
          target === "structured" ? "Showing structured view on this device" : "Showing terminal on this device",
        );
        return;
      }
      setSwitchViewTarget({ sessionId, toStructured, preferenceAtOpen: readSurfacePreference() });
    },
    [setSurfacePreference, beginSwitchView, isCurrentSwitchView, readSurfaceCapability, readSessions],
  );
  // The startup error banner's way out, where the server allows the switch. Each
  // mounted Structured view switches its own Session.
  const canSwitchToTerminal = !caps.readOnly && caps.canUseTerminal;
  // The server refuses a restart on a read-only or CityHall server.
  const canRestartAgent = !caps.readOnly && !caps.cityhall;

  const handleConfirmSwitchView = useCallback(async () => {
    if (!switchViewTarget) return;
    supersedeSwitchView();
    // Keep the dialog mounted through the request so its "Switching..." spinner
    // shows; close it once the switch resolves.
    const enabled = await acpEnable(switchViewTarget.sessionId);
    setSwitchViewTarget(null);
    if (!enabled) {
      toastBus.handler?.error("Failed to switch to structured view");
      return;
    }
    toastBus.handler?.info("Switched to structured view");
  }, [switchViewTarget, supersedeSwitchView]);

  // The dialog runs the switch to terminal itself and stays open on a refusal.
  // A stale dialog's late success must not close a dialog retargeted to another session.
  const handleSwitchedToTerminal = useCallback(
    (sessionId: string, preferenceAtOpen: SurfacePreference) => {
      supersedeSwitchView(sessionId);
      if (readSurfacePreference() === preferenceAtOpen) {
        setSurfacePreference(preferenceFor("terminal", "terminal"));
      }
      setSwitchViewTarget((t) => (t?.sessionId === sessionId ? null : t));
      toastBus.handler?.info("Switched to terminal");
    },
    [setSurfacePreference, supersedeSwitchView],
  );

  const handleStartSession = useCallback(
    async (sessionId: string) => {
      // Optimistic Starting; the status poller reconciles to the real state.
      setSessionStatus(sessionId, "Starting");
      const result = await startSession(sessionId);
      if (!result.ok) {
        // A refused start (archived or trashed) left the session as it was.
        setSessionStatus(sessionId, result.refused ? "Stopped" : "Error");
        toastBus.handler?.error(result.message ?? "Failed to start session");
        return;
      }
      toastBus.handler?.info(result.session.message ?? "Session started");
    },
    [setSessionStatus],
  );

  const handleCreateSession = useCallback(
    (repoPath: string) => {
      const latest = latestSession(sessions.filter((s) => (s.main_repo_path || s.project_path) === repoPath));
      const profile = latest?.profile || requireProjectProfile();
      if (!profile) return;
      const key = normalizeProjectPathKey(repoPath);
      const registered = projects.find((project) => normalizeProjectPathKey(project.path) === key);

      setWizardPrefill({
        path: repoPath,
        tool: latest?.tool,
        yoloMode: latest?.yolo_mode,
        sandboxEnabled: latest?.is_sandboxed,
        profile,
        worktreeEnabled: registered?.overrides?.worktree_enabled,
      });
      setShowSessionWizard(true);
    },
    [sessions, projects, requireProjectProfile],
  );

  // A Session like `session` in its Project: same Agent in Structured view, other fields from the defaults.
  const newSessionLike = useCallback(
    (session: SessionResponse): NewSessionLike | undefined => {
      if (caps.readOnly) return undefined;
      const repoPath = session.main_repo_path || session.project_path;
      // Named as its sidebar header is: the folder name.
      const groupId = (session.main_repo_path ?? session.project_path).replace(/\/+$/, "");
      return {
        project: groupId.split("/").pop() || groupId,
        open: () => {
          const profile = session.profile || requireProjectProfile();
          if (!profile) return;
          const key = normalizeProjectPathKey(repoPath);
          const registered = projects.find((project) => normalizeProjectPathKey(project.path) === key);
          setWizardPrefill({
            path: repoPath,
            tool: session.tool,
            profile,
            worktreeEnabled: registered?.overrides?.worktree_enabled,
            useStructuredView: true,
          });
          setShowSessionWizard(true);
        },
      };
    },
    [caps.readOnly, projects, requireProjectProfile],
  );

  const handlePinProject = useCallback(
    async (repoPath: string) => {
      const profile = requireProjectProfile();
      if (!profile) return;
      const key = normalizeProjectPathKey(repoPath);
      const existing = projects.filter((p) => normalizeProjectPathKey(p.path) === key);
      let failed: { error?: string } | undefined;
      if (existing.length > 0) {
        const results = await Promise.all(
          existing.map((p) => updateProject(p.path, projectTarget(p.scope, profile), { pinned: true })),
        );
        failed = results.find((r) => !r.ok);
      } else {
        const res = await createProject({ path: repoPath, scope: "global", profile, pinned: true });
        if (!res.ok) failed = res;
      }
      if (failed) {
        toastBus.handler?.error(failed.error ?? "Failed to pin project");
        return;
      }
      await refreshProjects();
    },
    [projects, refreshProjects, requireProjectProfile],
  );

  // Unpin every returned registration without deleting saved projects.
  const handleUnpinProject = useCallback(
    async (group: SidebarGroup) => {
      const profile = requireProjectProfile();
      if (!profile || !group.registeredProjects.every((project) => projects.includes(project))) return;
      const pinned = group.registeredProjects.filter((p) => p.pinned);
      const results = await Promise.all(
        pinned.map((p) => updateProject(p.path, projectTarget(p.scope, profile), { pinned: false })),
      );
      const failed = results.find((r) => !r.ok);
      if (failed) {
        toastBus.handler?.error(failed.error ?? "Failed to unpin project");
      }
      await refreshProjects();
    },
    [projects, refreshProjects, requireProjectProfile],
  );

  const [projectForm, setProjectForm] = useState<{ editProject: ProjectInfo | null; profile: string } | null>(null);
  const handleAddProject = useCallback(() => {
    const profile = requireProjectProfile();
    if (profile) setProjectForm({ editProject: null, profile });
  }, [requireProjectProfile]);
  const handleEditProject = useCallback(
    (project: ProjectInfo) => {
      const profile = requireProjectProfile();
      if (profile && projects.includes(project)) setProjectForm({ editProject: project, profile });
    },
    [projects, requireProjectProfile],
  );

  // The synthetic Scratch group has no repo path to register a project entry under, so it gets
  // a dedicated settings modal instead of ProjectFormModal.
  const [scratchSettingsOpen, setScratchSettingsOpen] = useState(false);

  // A group with live sessions may be unregistered; register it globally before editing.
  const handleEditProjectSettings = useCallback(
    async (group: SidebarGroup) => {
      if (group.id === SCRATCH_GROUP_ID) {
        setScratchSettingsOpen(true);
        return;
      }
      const profile = requireProjectProfile();
      if (!profile) return;
      const registered = group.registeredProjects.find((project) => projects.includes(project));
      if (registered) {
        setProjectForm({ editProject: registered, profile });
        return;
      }
      if (!group.repoPath) return;
      const result = await createProject({ path: group.repoPath, scope: "global", profile });
      if (!result.ok || !result.project) {
        toastBus.handler?.error(result.error ?? "Failed to register project");
        return;
      }
      const created = result.project;
      await refreshProjects();
      setProjectForm((current) => current ?? { editProject: created, profile });
    },
    [projects, refreshProjects, requireProjectProfile],
  );

  // Remove only the registrations captured by this sidebar row.
  const handleRemoveProject = useCallback(
    async (group: RepoGroup) => {
      const profile = requireProjectProfile();
      if (!profile || !group.registeredProjects.every((project) => projects.includes(project))) return;
      if (!confirm(`Remove project '${group.displayName}' from the sidebar?`)) return;
      const results = await Promise.all(
        group.registeredProjects.map((p) => deleteProject(p.path, projectTarget(p.scope, profile))),
      );
      const failed = results.find((r) => !r.ok);
      if (failed) {
        toastBus.handler?.error(failed.error ?? "Failed to remove project");
      }
      await refreshProjects();
    },
    [projects, refreshProjects, requireProjectProfile],
  );

  // The right-panel control toggles the desktop split, but on mobile there
  // is no split to collapse: it opens the view picker instead (#1452).

  // Collapse or restore the whole right dock (the "toggle right panel"
  // shortcut). Collapse hides the dock without removing its tabs so expanding
  // restores the active session's previous pane set.
  const toggleRightDock = useCallback(() => {
    if (readMissingCreating()) return;
    if (!isMdUp) {
      setPickerOpen((o) => !o);
      return;
    }
    if (rightDockCollapsed) {
      setDockCollapsed("right", false);
      const first = emptyPanelPane(dockPaneIds);
      if (availableRightGroups.length === 0 && first) openTab(first, "right");
    } else {
      setDockCollapsed("right", true);
    }
  }, [
    readMissingCreating,
    isMdUp,
    rightDockCollapsed,
    setDockCollapsed,
    availableRightGroups.length,
    openTab,
    dockPaneIds,
  ]);

  const handlePickView = useCallback(
    (view: RightPanelView) => {
      if (readMissingCreating()) return;
      if (view !== rightPanelView && !confirmOpenFileEdits()) return;
      if (view === "files") reportFeatureUse("files_pane");
      if (view === "agents") reportFeatureUse("agents_pane");
      transitionKeyboardProxy(activeSessionId, view, surface);
      // The picker's Paired terminal entry is the active Session's primary shell.
      if (view === "paired") setMobileShell(null);
      setRightPanelView(view);
      setPickerOpen(false);
    },
    [readMissingCreating, activeSessionId, rightPanelView, transitionKeyboardProxy, surface],
  );

  // On a phone the Diff tab toggles with the Agent.
  const toggleDiff = useCallback(() => {
    if (readMissingCreating()) return;
    if (isMdUp) toggleKind("diff", "right");
    else handlePickView(rightPanelView === "diff" ? "agent" : "diff");
  }, [readMissingCreating, isMdUp, toggleKind, handlePickView, rightPanelView]);

  // The file shows in the main area: a sheet over it closes and a maximized dock makes room.
  const revealMain = useCallback(() => {
    setRightMaximized(false);
    if (rightDockSheet) setDockCollapsed("right", true);
  }, [rightDockSheet, setDockCollapsed]);

  const openInMain = useCallback(
    (file: NonNullable<typeof selectedFile>) => {
      if (!confirmOpenFileEdits()) return false;
      setSelectedFile(file);
      setTreeFocusPath(null);
      revealMain();
      return true;
    },
    [revealMain],
  );

  const handleSelectFile = useCallback(
    (path: string, repoName?: string, line?: number) => void openInMain({ path, repoName, line }),
    [openInMain],
  );

  // A tree request that settles after a Session switch must not touch the new Session's file.
  const treeSessionId = activeSessionId;
  const treeSessionActive = useCallback(
    () => activeSessionIdRef.current === treeSessionId,
    [activeSessionIdRef, treeSessionId],
  );

  const treeFolderOf = useCallback((repoName: string) => repoFolder(activeSession, repoName), [activeSession]);
  const selectedTreePath = selectedFile && treePathOf(selectedFile, treeFolderOf);

  // The tree file whose opening closed the Files sheet, so Back on it reopens the sheet.
  const sheetClosedFor = useRef<string | null>(null);
  const clearTreeFocus = useCallback(() => setTreeFocusPath(null), []);

  // Each change of the open file, of the main tab shown or of a phone's view, and the open file's own row showing it
  // again, counts as an opening; the tree following a move or closing a deleted file does not.
  const [openings] = useState(openingGate);
  const closedByTree = useRef(false);
  const shown = useRef<Shown>({ file: selectedFile, agentTab: agentTabFor, view: agentView });
  useEffect(() => {
    const now = { file: selectedFile, agentTab: agentTabFor, view: agentView };
    if (navigated(shown.current, now, closedByTree.current)) openings.opened();
    shown.current = now;
    closedByTree.current = false;
  }, [openings, selectedFile, agentTabFor, agentView]);

  // The `/file` viewer resolves tree paths against the session root.
  const handleOpenProjectFile = useCallback(
    (path: string) => {
      if (!treeSessionActive()) return;
      const closesSheet = rightDockSheet && !rightDockCollapsed && dockOf(paneLayout, "files") === "right";
      // The open file's own row returns to its tab and keeps its edits.
      const reopened = reopenedSelection(selectedFile, path, treeFolderOf);
      if (reopened) {
        if (reopened === "tree") {
          // A transcript reference to the same file becomes the tree's, so a phone shows it over Files.
          setSelectedFile((file) => (file && !file.fromTree ? { ...file, fromTree: true } : file));
        } else if (!isMdUp) {
          // A Diff pick stays in Diff, which a phone shows in its own view.
          setRightPanelView("diff");
        }
        setAgentTabFor(null);
        setTreeFocusPath(null);
        revealMain();
        openings.opened();
      } else if (!openInMain({ path, cited: true, external: true, fromTree: true })) return;
      sheetClosedFor.current = closesSheet ? path : null;
    },
    [
      openInMain,
      revealMain,
      selectedFile,
      treeFolderOf,
      treeSessionActive,
      rightDockSheet,
      rightDockCollapsed,
      paneLayout,
      isMdUp,
      openings,
    ],
  );

  const openProjectFile = useLatestRef(handleOpenProjectFile);
  const deferOpenFile = useCallback(() => {
    // Not in another Session either, whose file is not this one.
    const session = activeSessionIdRef.current;
    return openings.defer(
      () => activeSessionIdRef.current === session,
      (path) => openProjectFile.current(path),
    );
  }, [openings, openProjectFile, activeSessionIdRef]);

  // The tree path the open file's viewer resolved it to: a path through a symlink lands elsewhere in the tree.
  const openTreePath = useRef<ResolvedTreePath | null>(null);
  const handleFileTreePath = useCallback((tree: string | null, opening: object) => {
    openTreePath.current = { opening, tree };
  }, []);
  // Completed tree moves and deletes: a viewer read that overlaps one reads again.
  const treeEdits = useRef(0);
  const countTreeEdits = useCallback(() => treeEdits.current, []);

  const handleTreeEntryMoved = useCallback(
    (from: string, to: string) => {
      if (!treeSessionActive()) return;
      treeEdits.current += 1;
      // One moved copy per file keeps the Agent tab's identity check with the selection.
      const moved = new Map<object, typeof selectedFile>();
      const follow = (file: typeof selectedFile) => {
        if (!file) return file;
        // Opened through a link whose target moved, its path no longer names the file.
        const gone = movedAway(file, from, treeFolderOf, resolvedTreePath(file, openTreePath.current));
        if (gone) closedByTree.current = true;
        if (!moved.has(file)) moved.set(file, gone ? null : movedSelection(file, from, to, treeFolderOf));
        return moved.get(file)!;
      };
      setSelectedFile(follow);
      setAgentTabFor(follow);
      // Back still reopens the sheet the file was opened from.
      const origin = sheetClosedFor.current;
      if (origin !== null && isWithin(from, origin)) sheetClosedFor.current = to + origin.slice(from.length);
    },
    [treeSessionActive, treeFolderOf],
  );

  const handleTreeEntryDeleted = useCallback(
    (path: string) => {
      if (!treeSessionActive()) return;
      treeEdits.current += 1;
      setSelectedFile((file) => {
        const resolved = file && resolvedTreePath(file, openTreePath.current);
        if (!file || !deletedBy(file, path, treeFolderOf, resolved)) return file;
        closedByTree.current = true;
        return null;
      });
    },
    [treeSessionActive, treeFolderOf],
  );

  const filesReadOnly = caps.readOnly || !!activeSession?.trashed_at || !!activeSession?.archived_at;
  const viewerReadOnly = caps.readOnly
    ? "The dashboard is read-only"
    : filesReadOnly
      ? "Archived and trashed Sessions are read-only"
      : undefined;
  const fileTreeProps: FileTreeProps = {
    readOnly: filesReadOnly,
    selectedPath: selectedTreePath,
    deferOpen: deferOpenFile,
    focusPath: treeFocusPath,
    onFocused: clearTreeFocus,
    onOpenFile: handleOpenProjectFile,
    onEntryMoved: handleTreeEntryMoved,
    onEntryDeleted: handleTreeEntryDeleted,
  };

  // Opens a local file cited in a transcript at its line, on the same Session. A phone shows an open file only in its
  // Diff view, so the link switches to that. See #1718, #1809.
  const handleOpenFileRef = useCallback(
    (ref: FileRef) => {
      if (!activeSession) return;
      const resolved = resolveToRepoRelative(ref.path, activeSession);
      // A git session with an in-repo path uses the diff viewer (#1718). A
      // scratch (non-git) session has no diff endpoint, so it always uses the
      // provenance-confined /file viewer, as does any out-of-repo absolute path
      // the agent touched this session (a plan in /tmp, ~/.claude, etc.). #3088.
      if (resolved && !activeSession.scratch) {
        if (!confirmOpenFileEdits()) return;
        setSelectedFile({
          path: resolved.relativePath,
          repoName: resolved.repoName,
          line: ref.line,
          cited: true,
        });
        if (singlePane) setRightPanelView("diff");
        return;
      }
      if (resolved || isAbsolutePath(ref.path)) {
        if (!confirmOpenFileEdits()) return;
        setSelectedFile({
          path: resolved?.relativePath ?? ref.path,
          line: ref.line,
          cited: true,
          external: true,
        });
        if (singlePane) setRightPanelView("diff");
        return;
      }
      toastBus.handler?.error(`Could not open ${ref.path}: not inside this session's repo`);
    },
    [activeSession, singlePane],
  );

  // After a tapped notification the person sees what it is about, whatever was open.
  usePhoneAppLinks((href) => {
    const focused = focusMode && focusSessionOfUrl(withFocusMode(href)) === focusSessionId;
    // A focus window never switches Session, and a second window may be blocked here.
    if (focusMode && !focused) return replaceDocument(href);
    const path = focused ? withFocusMode(href) : href;
    const here = path === currentPath();
    if (!here && !confirmFileEditNavigation()) return;
    if (here && singlePane && rightPanelView !== "agent" && !confirmOpenFileEdits()) return;
    // No dock pane hosts an editor, so closing the sheet loses nothing.
    if (here && !singlePane && rightSheetOpen) setDockCollapsed("right", true);
    // The sheet with a Session's own questions is what its notification is about.
    if (!closeModals(here ? "[data-needs-you]" : undefined)) return here ? reloadDocument() : replaceDocument(path);
    // Also when it is open already: a plugin's page listens, as it may have moved on from the card of its address.
    if (!focused) requestNavigate(path);
    else if (!here) navigate(path);
    setRightPanelView("agent");
    setAgentTabFor(selectedFile);
    setRightMaximized(false);
    if (singlePane) setSidebarOpen(false);
  });

  const readSelectedFile = useLatestReader(selectedFile);
  // On a phone, a file opened from the conversation closes back to it, one from the Diff list to that list.
  const closeFile = useCallback(() => {
    if (readSelectedFile()?.cited) setRightPanelView((view) => (view === "diff" ? "agent" : view));
    setSelectedFile(null);
  }, [readSelectedFile]);

  const handleCloseFile = useCallback(() => {
    if (!confirmOpenFileEdits()) return;
    sheetClosedFor.current = null;
    setTreeFocusPath(null);
    closeFile();
  }, [closeFile]);

  // Back, unlike closing its tab, returns to the Files sheet the file was opened from, on its Files tab, whose row
  // then takes focus.
  const handleBackFromFile = useCallback(() => {
    if (!confirmOpenFileEdits()) return;
    if (selectedFile?.fromTree && sheetClosedFor.current === selectedTreePath) activateTab("right", "files");
    sheetClosedFor.current = null;
    setTreeFocusPath(selectedFile?.fromTree ? selectedTreePath : null);
    closeFile();
  }, [selectedFile, selectedTreePath, activateTab, closeFile]);

  const handleGoDashboard = useCallback(() => {
    navigate("/");
  }, [navigate]);

  const handleOpenSettings = useCallback(() => {
    // A focus window stays on its session, so settings open beside it.
    if (focusNavigation(focusSessionId) === "new-window") {
      window.open("/settings", "_blank");
      return;
    }
    navigate("/settings");
    if (window.innerWidth < 768) setSidebarOpen(false);
  }, [navigate, focusSessionId]);

  // Profiles moved into Settings as a tab; redirect the retired standalone
  // route so old bookmarks and links still land somewhere valid.
  useEffect(() => {
    if (profilesMatch) navigate(`/settings/profiles${window.location.search}`, { replace: true });
  }, [profilesMatch, navigate]);

  const handleCloseSettings = useCallback(() => {
    if (activeSessionId) {
      navigate(`/session/${encodeURIComponent(activeSessionId)}`);
    } else {
      navigate("/");
    }
  }, [navigate, activeSessionId]);

  const handleClosePluginPage = useCallback(() => {
    // A deep link or a restored page has no in-app history to pop. The key does not tell: a replace changes it.
    if (((window.history.state as { idx?: number } | null)?.idx ?? 0) > 0) navigate(-1);
    else navigate("/");
  }, [navigate]);

  const handleOpenHelp = useCallback(() => {
    setShowHelp(true);
  }, []);

  const handleOpenAbout = useCallback(() => {
    setShowAbout(true);
  }, []);

  const handleAddDevice = useCallback(() => setShowAddDevice(true), []);
  const closeAddDevice = useCallback(() => setShowAddDevice(false), []);
  useEffect(() => {
    window.addEventListener(OPEN_ADD_DEVICE_EVENT, handleAddDevice);
    return () => window.removeEventListener(OPEN_ADD_DEVICE_EVENT, handleAddDevice);
  }, [handleAddDevice]);

  const handleToggleSidebar = useCallback(() => {
    setSidebarOpen((o) => !o);
    setPickerOpen(false);
  }, []);

  const closePicker = useCallback(() => setPickerOpen(false), []);
  const handleDrawerSwipe = useCallback(
    (action: DrawerSwipeAction) => {
      // On a phone page a right swipe opens the session drawer and a left swipe the header's ⋯.
      const phonePage = !focusMode && !fullPageView;
      if (action === "settings-back") {
        window.dispatchEvent(new Event(SETTINGS_BACK_EVENT));
        return;
      }
      if (action === "open-sidebar" || action === "close-sidebar") {
        if (phonePage) setSidebarOpen(action === "open-sidebar");
      } else if (action === "open-panels") {
        if (phonePage) window.dispatchEvent(new Event(OPEN_HEADER_MENU_EVENT));
      } else setPickerOpen(false);
    },
    [focusMode, fullPageView],
  );
  // The Session card a phone's drawer pushes aside, and the dim over it.
  const cardRef = useRef<HTMLDivElement>(null);
  const scrimRef = useRef<HTMLButtonElement>(null);
  // Follows a drawer swipe with the finger: inline styles, so a frame costs no render. `null` hands back to the
  // classes, which then animate from wherever the finger let go.
  const trackDrawerDrag = useCallback((dx: number | null, open: boolean) => {
    const card = cardRef.current;
    const scrim = scrimRef.current;
    const drawer = document.querySelector<HTMLElement>('[role="navigation"][aria-label="Sessions sidebar"]');
    if (!card) return;
    const styled = [card.style, scrim?.style, drawer?.style];
    if (dx === null) {
      for (const st of styled) st?.removeProperty("transition");
      card.style.removeProperty("translate");
      card.style.removeProperty("border-radius");
      card.style.removeProperty("box-shadow");
      scrim?.style.removeProperty("opacity");
      scrim?.style.removeProperty("visibility");
      drawer?.style.removeProperty("visibility");
      return;
    }
    const width = drawer?.getBoundingClientRect().width || window.innerWidth * 0.85;
    const offset = Math.min(width, Math.max(0, (open ? width : 0) + dx));
    for (const st of styled) st?.setProperty("transition", "none");
    card.style.translate = `${offset}px 0`;
    card.style.borderRadius = "28px";
    card.style.boxShadow = "var(--drawer-card-shadow)";
    drawer?.style.setProperty("visibility", "visible");
    if (scrim) {
      scrim.style.visibility = "visible";
      scrim.style.opacity = String(offset / width);
    }
  }, []);
  // iOS pans the page when the keyboard opens, carrying fixed chrome off the top; the phone header and the strip
  // under the clock follow the visible viewport instead.
  useEffect(() => {
    const vv = window.visualViewport;
    if (!vv) return;
    const root = document.documentElement;
    const sync = () => root.style.setProperty("--vv-offset-top", `${Math.max(0, vv.offsetTop)}px`);
    sync();
    vv.addEventListener("resize", sync);
    vv.addEventListener("scroll", sync);
    return () => {
      vv.removeEventListener("resize", sync);
      vv.removeEventListener("scroll", sync);
      root.style.removeProperty("--vv-offset-top");
    };
  }, []);

  const phoneDrawerTracking = singlePane && !fullPageView && !focusMode;
  useDrawerSwipe(
    {
      sidebarOpen,
      panelsOpen: pickerOpen,
      // A left swipe opens the header's ⋯, which holds More panes and the rest.
      panelsAvailable: phoneDrawerTracking,
      settingsOpen: showSettings,
    },
    handleDrawerSwipe,
    // Only a phone's session drawer, which the page card covers, follows the finger.
    phoneDrawerTracking ? trackDrawerDrag : undefined,
  );

  // Read-only mode hides mutation UI. Guard creation at the handler so every
  // caller (keyboard shortcut, command palette) is a no-op rather than opening
  // a wizard that 403s on submit. Caught by the live read-only-mode spec.
  const handleNewSession = useCallback(() => {
    if (caps.readOnly) return;
    setWizardPrefill(undefined);
    setShowSessionWizard(true);
  }, [caps.readOnly]);

  const handleNewScratch = useCallback(() => {
    if (caps.readOnly) return;
    setWizardPrefill({ scratch: true });
    setShowSessionWizard(true);
  }, [caps.readOnly]);

  const showMobileShell = useCallback((shell: TerminalRef) => {
    setMobileShell(shell);
    setRightPanelView("paired");
  }, []);
  const { revealActive: showPairedTerminal, revealShell } = usePairedTerminalReveal({
    enabled: !missingCreating,
    singlePane,
    activeSessionId,
    layout: paneLayout,
    openTab,
    activateTab,
    showMobileShell,
  });

  // PairedTerminal shows Host whatever the stored mode while the Session isn't sandboxed.
  const shownShellMode = useCallback(
    (sessionId: string, terminalIndex: number) =>
      effectiveShellMode(sessionById.get(sessionId), shellModeFor(sessionId, terminalIndex)),
    [sessionById, shellModeFor],
  );
  const mobileShellShown = useMemo<TerminalRef | null>(
    () => mobileShell ?? (activeSessionId ? { sessionId: activeSessionId, index: 0 } : null),
    [mobileShell, activeSessionId],
  );
  const shownShells = useMemo(() => {
    if (singlePane) return rightPanelView === "paired" && mobileShellShown ? [mobileShellShown] : [];
    return terminalPlacements(paneLayout).flatMap((t) => {
      const shell = parseTerminalTabId(t.id);
      return shell && tabAvailable(t.id) ? [shell] : [];
    });
  }, [singlePane, rightPanelView, mobileShellShown, paneLayout, tabAvailable]);
  const pageShells = homeTerminal.shown ? homeTerminal.tabs.map((id) => parseTerminalTabId(id)!) : [];
  const shellGroups = pairedShellGroups(
    // A phone reaches the home terminal from the ⋯ itself.
    homeTerminalOffered && !singlePane ? [HOME_TERMINAL, ...sessions] : sessions,
    activeSessionId ? shownShells : pageShells,
    (session, index) => effectiveShellMode(session, shellModeFor(session.id, index)),
    activeSessionId,
    homeTerminal.running,
  );
  const pickShell = (shell: PairedShell) => {
    const setMode = () => {
      const remounts = shownShellMode(shell.sessionId, shell.index) !== shell.mode;
      setShellMode(shell.sessionId, shell.index, shell.mode);
      return remounts;
    };
    if (activeSessionId) revealShell(shell, setMode);
    else homeTerminal.open(terminalTabId(shell.sessionId, shell.index), setMode());
  };
  // A new shell skips the indices the Daemon sees alive, which another browser may have opened.
  const newTerminal = useCallback(
    (dock?: DockLocation) =>
      addTerminal(
        dock ?? terminalPlacements(paneLayout)[0]?.dock ?? TERMINAL_DOCK,
        Math.max(0, ...liveShellIndices(activeSession)) + 1,
      ),
    [addTerminal, paneLayout, activeSession],
  );
  const pageTerminals = homeTerminalOffered && isMdUp && !activeSessionId && terminalMatch === null;
  const canOpenTerminals = (caps.canUseTerminal && !!activeSession) || pageTerminals;
  const newTerminalFor = pageTerminals ? HOME_TERMINAL.title : caps.readOnly ? undefined : activeSession?.title;
  const newShell = (dock?: DockLocation) => (pageTerminals ? void homeTerminal.openNew() : newTerminal(dock));
  const toggleTerminalSwitcher = useCallback(() => {
    if (!readMissingCreating() && canOpenTerminals) setTerminalSwitcherOpen((o) => !o);
  }, [readMissingCreating, canOpenTerminals]);
  const handleOpenPairedTerminal = useOpenPairedTerminal(
    activeSessionId,
    showPairedTerminal,
    shownShellMode,
    setShellMode,
  );

  const pageTerminalShortcut = useLatestRef(() => {
    if (terminalMatch) handleClosePluginPage();
    else if (!homeTerminalOffered) return;
    else if (singlePane) requestNavigate("/terminal");
    else homeTerminal.toggleFocus();
  });
  const handleToggleTerminalFocus = useCallback(() => {
    // The create progress is the only available pane until the Session row arrives.
    if (readMissingCreating()) return;
    if (!activeSessionId) {
      pageTerminalShortcut.current();
      return;
    }
    // Probe by data-term attribute rather than a component ref: it is
    // robust against panel reorderings and against the paired terminal
    // living in either the desktop split or the mobile single pane.
    //
    // Semantic: VSCode-like "Cmd+` opens/focuses the terminal." So if the
    // user is NOT in the paired terminal, send them there; only flip back
    // to agent when they're already in paired.
    const active = document.activeElement;
    const pairedPanels = document.querySelectorAll<HTMLElement>('[data-term="paired"]');
    let inPaired = false;
    if (active) {
      for (const p of pairedPanels) {
        if (p.contains(active)) {
          inPaired = true;
          break;
        }
      }
    }
    const target = inPaired ? "agent" : "paired";

    if (target === "paired") {
      showPairedTerminal();
      return;
    }
    if (singlePane) {
      if (!confirmOpenFileEdits()) return;
      setRightPanelView("agent");
      requestAnimationFrame(() => dispatchFocusTerminal("agent"));
      return;
    }
    if (target === "agent" && fileShown) {
      // The agent is hidden behind the file tab; switch to the Agent tab, keeping the file open,
      // then dispatch on the next frame because focus() on a display:none element is a no-op.
      setAgentTabFor(selectedFile);
      requestAnimationFrame(() => dispatchFocusTerminal("agent"));
      return;
    }
    dispatchFocusTerminal(target);
  }, [
    readMissingCreating,
    activeSessionId,
    singlePane,
    fileShown,
    selectedFile,
    showPairedTerminal,
    pageTerminalShortcut,
  ]);

  const handleFocusSidebar = useCallback(() => {
    // Commit the drawer's visible state before moving focus.
    flushSync(() => setSidebarOpen(true));
    const sidebar = document.querySelector<HTMLElement>('[role="navigation"][aria-label="Sessions sidebar"]');
    const activeRow = sidebar?.querySelector<HTMLElement>("[data-active-session-row]");
    const target = activeRow && activeRow.getClientRects().length > 0 ? activeRow : sidebar;
    target?.focus();
  }, []);

  useKeyboardShortcuts(
    useCallback(
      () => ({
        // A focus window has no sidebar and never switches session.
        onNew: focusMode ? noop : handleNewSession,
        onFocusSidebar: focusMode ? noop : handleFocusSidebar,
        onNewScratch: focusMode ? noop : handleNewScratch,
        onDiff: () => toggleDiff(),
        // Escape closes local UI surfaces only (dialogs, palette,
        // wizard, settings, help, file viewer). Never wire this to
        // acp.cancelPrompt; Claude Code CLI does that and stray
        // Escape presses kill in-flight turns the user didn't mean to
        // abort. Cancel/stop must stay behind an explicit gesture
        // (the assistant-ui Stop button in the composer).
        onEscape: () => {
          if (deletingSessions.length > 0) {
            setDeletingSessions([]);
            return;
          }
          if (stoppingSessionId) {
            setStoppingSessionId(null);
            return;
          }
          if (showPalette) {
            setShowPalette(false);
            setPaletteQuery("");
            return;
          }
          // The dialog takes Escape as its answer and still needs the wizard behind it.
          if (document.querySelector("[data-answers-escape]")) return;
          // Only the top dialog closes. The wizard has the highest layer; the others are drawn in the order rendered.
          if (showSessionWizard) {
            setShowSessionWizard(false);
            return;
          }
          if (showAbout || tips.isOpen || showHelp) {
            // A dialog drawn over these three, such as the snooze picker, takes Escape itself.
            const top = shownModals().at(-1);
            if (top && !/^(about|tips|help)-/.test(top.getAttribute("data-testid") ?? "")) return;
          }
          if (showAbout) {
            setShowAbout(false);
            return;
          }
          if (tips.isOpen) {
            closeTips();
            return;
          }
          if (showHelp) {
            setShowHelp(false);
            return;
          }
          if (rightSheetOpen && !showSettings) {
            setDockCollapsed("right", true);
            return;
          }
          // Settings dialogs handle Escape after this capture-phase shortcut.
          if (showSettings && shownModals().length === 0) handleCloseSettings();
          if (!isFileEditorOpen()) closeFile();
        },
        onHelp: () => setShowHelp((h) => !h),
        onSettings: () => (showSettings ? handleCloseSettings() : handleOpenSettings()),
        onPalette: () => {
          setPaletteQuery("");
          setShowPalette((p) => !p);
        },
        onToggleSidebar: focusMode ? noop : () => setSidebarOpen((o) => !o),
        onToggleRightPanel: () => toggleRightDock(),
        onToggleTerminalFocus: handleToggleTerminalFocus,
        onSwitchTerminal: toggleTerminalSwitcher,
      }),
      [
        toggleDiff,
        toggleRightDock,
        showPalette,
        rightSheetOpen,
        showHelp,
        showSessionWizard,
        showAbout,
        tips.isOpen,
        closeTips,
        setDockCollapsed,
        deletingSessions,
        stoppingSessionId,
        showSettings,
        closeFile,
        handleCloseSettings,
        handleOpenSettings,
        handleToggleTerminalFocus,
        toggleTerminalSwitcher,
        handleNewSession,
        handleNewScratch,
        handleFocusSidebar,
        focusMode,
      ],
    ),
    // New session and scratch wait for the read-only answer, so a key before it would be dropped.
    serverAboutLoaded,
  );

  const handleSessionStateAction = useCallback(
    async (id: string, action: SessionStateAction) => {
      if (action === "snooze") {
        setSnoozeTargetId(id);
        return;
      }
      if (action === "trash" && !confirmFileEditRemoval([id])) return;
      if (action === "untrash") {
        await handleRestoreSession([id]);
        return;
      }
      const run: Record<Exclude<SessionStateAction, "snooze" | "untrash">, () => Promise<SessionResponse | null>> = {
        pin: () => setSessionPin(id, true),
        unpin: () => setSessionPin(id, false),
        archive: () => setSessionArchive(id, true),
        unarchive: () => setSessionArchive(id, false),
        unsnooze: () => setSessionSnooze(id, null),
        trash: () => trashSession(id),
      };
      const feature = SESSION_STATE_FEATURE[action];
      if (feature) reportFeatureUse(feature);
      const result = await run[action]();
      if (result) applySession(result);
      else reportError(`Failed to ${action} session`);
    },
    [applySession, handleRestoreSession],
  );

  // A phone keeps the Session's other views in the header's ⋯, as Claude's app does: the agent fills the screen,
  // and the views it is reviewed with are a tap away. TopBar builds the items, since a pick switches views.
  const phoneViews = useMemo(() => {
    if (!singlePane || !activeSession) return undefined;
    const choices: PhoneViewChoice[] = [{ id: "agent", label: "Agent", icon: Sparkles }];
    if (caps.canUseTerminal) choices.push({ id: "paired", label: "Terminal", icon: SquareTerminal });
    if (dockPaneIds.includes("diff")) choices.push({ id: "diff", label: "Diff", icon: FileDiff });
    if (dockPaneIds.includes("files")) choices.push({ id: "files", label: "Files", icon: FolderTree });
    const hasMore =
      dockPaneIds.some((id) => id !== "diff" && id !== "files") || (caps.canUseTerminal && shellGroups.length > 0);
    const current = choices.find((c) => c.id === rightPanelView);
    return {
      choices,
      current: rightPanelView,
      // The pill names any view but the agent; More's entry names one picked from it.
      label: rightPanelView === "agent" ? undefined : (current?.label ?? paneDescriptor(rightPanelView).title),
      moreDetail: hasMore && !current ? paneDescriptor(rightPanelView).title : undefined,
      hasMore,
    };
  }, [singlePane, activeSession, caps.canUseTerminal, dockPaneIds, shellGroups.length, rightPanelView, paneDescriptor]);
  // The open Session's actions, a phone's only way to them; desktop keeps the sidebar row's menu.
  // The open Session's full menu, the one a long press on its row opens, from a phone's title. Kept mounted after
  // it closes so a picker it opened, such as Rename, can finish.
  const [titleMenu, setTitleMenu] = useState<SessionMenuRequest | null>(null);
  const renderSessionMenu = (request: SessionMenuRequest) => (
    <PluginSessionMenu
      request={request}
      workspaces={workspaces}
      readOnly={caps.readOnly}
      observedById={observedById}
      runtimeEpoch={runtimeEpoch}
      handlers={{
        onSessionMutation: applySessionMutation,
        onDelete: handleDeleteSession,
        onStop: handleStopSession,
        onStart: handleStartSession,
        onSwitchView: handleSwitchView,
        onCreateSession: handleCreateSession,
        canToggleMcp: !caps.cityhall,
      }}
    />
  );
  const cycleTap = useCycleModeTap(refreshSessions, activeSession?.id, activeSession?.agent_mode);
  const phoneSessionItems = useMemo<OverflowItem[] | undefined>(() => {
    if (!singlePane || !activeSession) return undefined;
    const s = activeSession;
    const items: OverflowItem[] = [];
    if (caps.readOnly) return undefined;
    // Its keys reach the agent through the terminal the agent view shows.
    const cycle =
      rightPanelView === "agent"
        ? cycleModeItem(s, {
            pending: cycleTap.pending,
            onSent: () => cycleTap.onSent(s.id, s.agent_mode),
          })
        : undefined;
    if (cycle) items.push(cycle);
    if (s.branch) {
      const branch = s.branch;
      items.push({
        label: "Copy branch",
        detail: branch,
        icon: Copy,
        onClick: () =>
          void writeClipboard(branch).then((ok) => (ok ? reportInfo("Branch copied") : reportError("Couldn't copy"))),
      });
    }
    // The links the row menu lists for this Session, which a phone would otherwise reach only from its title.
    for (const link of sessionRecordLinks(pluginUiEntries, s.id)) {
      items.push({ id: link.key, label: recordLinkLabel(link), icon: ExternalLink, ...pluginLinkProps(link.url) });
    }
    if (sessionActionEligible("switchView", s) || (deviceSurface.canChoose && !s.structured_view_off)) {
      // A pane (terminal runtime) waits for the surfaces read before offering, so a pending read
      // does not label a device-local switch as a runtime conversion.
      if (!(sessionRuntime(s) === "terminal" && deviceSurface.read === "pending")) {
        const offer = switchOffer(surface);
        const deviceLocal = surfaceSwitchIsDeviceLocal(s, deviceSurface.document, offer);
        // Archived rows keep the no-launch Worker-to-Terminal conversion; trashed rows and
        // archived Pane-to-Worker conversions stay blocked, since the Daemon refuses them.
        const archivedConversion = !deviceLocal && (s.trashed_at || (s.archived_at && offer !== "terminal"));
        // A Terminal conversion needs the terminal capability; a writable CityHall client has none.
        if (!archivedConversion && !(offer === "terminal" && !deviceLocal && !caps.canUseTerminal)) {
          items.push({
            id: `switch-view:${s.id}`,
            label: deviceLocal
              ? offer === "structured"
                ? "Show structured view on this device"
                : "Show terminal on this device"
              : offer === "structured"
                ? "Switch to structured view…"
                : "Switch to terminal…",
            icon: offer === "structured" ? Sparkles : SquareTerminal,
            onClick: () => void handleSwitchView(s.id, offer === "structured", deviceLocal),
          });
        }
      }
    }
    items.push(
      s.pinned_at != null
        ? { label: "Unpin", icon: PinOff, onClick: () => void handleSessionStateAction(s.id, "unpin") }
        : { label: "Pin", icon: Pin, onClick: () => void handleSessionStateAction(s.id, "pin") },
      s.snoozed_until != null
        ? { label: "Unsnooze", icon: AlarmClockOff, onClick: () => void handleSessionStateAction(s.id, "unsnooze") }
        : { label: "Snooze…", icon: AlarmClock, onClick: () => void handleSessionStateAction(s.id, "snooze") },
      s.archived_at != null
        ? { label: "Unarchive", icon: ArchiveRestore, onClick: () => void handleSessionStateAction(s.id, "unarchive") }
        : { label: "Archive", icon: Archive, onClick: () => void handleSessionStateAction(s.id, "archive") },
    );
    if (sessionActionEligible("stop", s)) {
      items.push({ label: "Stop", icon: Square, onClick: () => handleStopSession(s.id) });
    }
    if (!s.trashed_at) {
      items.push({ label: "Move to Trash", icon: Trash2, onClick: () => void handleSessionStateAction(s.id, "trash") });
    }
    // Cycle mode is the agent's, a group of its own above the Session's actions.
    if (cycle && items[1]) items[1] = { ...items[1], separated: true };
    return items;
  }, [
    singlePane,
    activeSession,
    caps.readOnly,
    caps.canUseTerminal,
    rightPanelView,
    cycleTap,
    handleSessionStateAction,
    handleStopSession,
    deviceSurface.canChoose,
    deviceSurface.document,
    deviceSurface.read,
    surface,
    handleSwitchView,
    pluginUiEntries,
  ]);

  const commandActions = useCommandActions({
    sessions,
    activeSessionId,
    activeSession: activeSession ?? null,
    loginRequired,
    hasActiveSession: !!activeSession,
    readOnly: caps.readOnly,
    onNewSession: handleNewSession,
    onNewScratch: handleNewScratch,
    onSelectSession: handleSelectSession,
    onSessionStateAction: handleSessionStateAction,
    onToggleDiff: toggleDiff,
    onOpenSettings: handleOpenSettings,
    onOpenHelp: handleOpenHelp,
    onOpenAbout: handleOpenAbout,
    onGoDashboard: handleGoDashboard,
    onToggleSidebar: handleToggleSidebar,
    onLogout,
    focusMode,
    onEnterFocusMode: enterFocusMode,
    // An installed dashboard on a phone cannot open a second window.
    onOpenFocusWindow: isCoarse ? undefined : openFocusWindow,
    onExitFocusMode: exitFocusMode,
    deviceSurface: surfaceChoice,
  });

  const openSettings = useCallback(
    (href: string) => (focusNavigation(focusSessionId) === "new-window" ? window.open(href, "_blank") : navigate(href)),
    [navigate, focusSessionId],
  );
  const openSettingsTab = useCallback(
    (tab: string, field?: string) =>
      openSettings(`/settings/${tab}${field ? `?field=${encodeURIComponent(field)}` : ""}`),
    [openSettings],
  );
  const settingsCommands = useSettingsCommands({
    open: showPalette,
    readOnly: caps.readOnly,
    daemonPlatform: serverAbout?.platform,
    onOpenSettingsTab: openSettingsTab,
  });
  const { actions: pluginCommandActions, overlay: pluginLinkPicker } = usePluginCommands(
    pluginUiEntries,
    activeSessionId,
  );

  // Conversation-content search for the palette (#2515). paletteQuery is
  // declared above (near showPalette) so the keyboard handlers can clear it
  // on close/toggle; consumed here.
  const { results: conversationHits, loading: conversationSearching } = useConversationSearch(paletteQuery);
  const { answers: pluginAnswers, loading: pluginsSearching } = usePluginSearch(
    paletteQuery,
    focusMode ? null : pluginPages,
  );
  const pluginSearchGroups = useMemo(() => buildPluginSearchGroups(pluginAnswers), [pluginAnswers]);
  const conversationActions = useMemo(
    () =>
      focusMode
        ? []
        : buildConversationActions(conversationHits, sessions, activeSessionId).map(({ sessionId, ...rest }) => ({
            ...rest,
            perform: () => handleSelectSession(sessionId),
          })),
    [conversationHits, sessions, activeSessionId, handleSelectSession, focusMode],
  );

  // A sandboxed Session's shell switches Host or Container from its dock's strip.
  const shellModeActions = (id: string): ReactNode => {
    const shell = parseTerminalTabId(id);
    const session = shell && sessionById.get(shell.sessionId);
    if (!shell || !session?.is_sandboxed) return null;
    return (
      <ShellModeToggle
        mode={shellModeFor(shell.sessionId, shell.index)}
        onModeChange={(mode) => setShellMode(shell.sessionId, shell.index, mode)}
        label={`${session.title} ${shellLabel(shell.index).toLowerCase()}`}
      />
    );
  };
  const renderShell = (id: string): ReactNode => {
    const shell = parseTerminalTabId(id);
    return (
      <PairedShellPane
        readOnly={caps.readOnly}
        session={shellOwner(shell?.sessionId)}
        terminalIndex={shell?.index ?? 0}
        mode={shell ? shellModeFor(shell.sessionId, shell.index) : "host"}
        onRestoreTrashed={(id) => handleRestoreSession(trashedWorkspaceRestoreIds(workspaces, id))}
      />
    );
  };
  // Another browser may have started or ended a shell.
  const refreshHomeTerminals = () => {
    if (homeTerminalOffered) void homeTerminal.refresh();
  };
  const terminalControls = (dock: DockLocation): DockControls => ({
    onNewTerminal: newTerminalFor === undefined ? undefined : () => newShell(dock),
    newTerminalLabel: newTerminalFor === undefined ? undefined : `New terminal for ${newTerminalFor}`,
    tabActions: shellModeActions,
    terminalSwitcher: canOpenTerminals ? (
      <TerminalSwitcherButton
        groups={shellGroups}
        newTerminalFor={newTerminalFor}
        onShown={refreshHomeTerminals}
        onPick={pickShell}
        onNew={() => newShell(dock)}
      />
    ) : undefined,
  });

  /** The routed session with its docks: the session route, or a plugin page's split pane. */
  const renderSessionLayout = () => {
    // Render a pane body by id. Passed to the docks as a callback (rather than
    // building an array of {icon, body} objects here) so the per-session JSX is
    // constructed inside the dock, not threaded through a prop object.
    const renderPaneBody = (id: string): ReactNode => {
      const plugin = pluginPaneById.get(id);
      if (plugin) return <PluginPaneBody entry={plugin.entry} />;
      if (id === "agents") {
        return (
          <BackgroundAgentsPanel
            sessionId={activeSessionId}
            readOnly={caps.readOnly || !!activeSession?.trashed_at || !!activeSession?.archived_at}
            focus={agentFocus}
            agentProfile={activeSession?.agent_profile}
          />
        );
      }
      if (id === "files") {
        // Remount on session switch so the tree resets instead of showing the old session's folders.
        return <FilesPane key={activeSessionId ?? "none"} sessionId={activeSessionId} {...fileTreeProps} />;
      }
      if (id === "diff") {
        return (
          <DiffPane
            session={activeSession ?? null}
            sessionId={activeSessionId}
            files={diffFiles}
            perRepoBases={perRepoBases}
            warning={warning}
            filesLoading={diffFilesLoading}
            selectedFilePath={selectedFilePath}
            selectedRepoName={selectedRepoName}
            onSelectFile={handleSelectFile}
            onDiffRefresh={refreshDiffFiles}
            commentsEnabled={commentsEnabled}
            commentsCount={diffComments.count}
            commentsSendEnabled={commentSendEnabled}
            commentsSendDisabledReason={commentSendDisabledReason}
            onOpenSendDialog={() => setSendDialogOpen(true)}
            onDiscardAllComments={diffComments.clearComments}
          />
        );
      }
      return renderShell(id);
    };
    // A maximized or sheeted dock covers the conversation, so a structured view
    // there is not on screen.
    const conversationShown = !rightSheetOpen && !(rightMaximized && !rightDockCollapsed);
    return (
      <div className="flex-1 flex flex-col min-h-0">
        <PaneDndController groupsByDock={groupsByDock} descriptorFor={dockDescriptor} onPlaceTab={placeVisibleTab}>
          <ContentSplit
            collapsed={rightDockCollapsed}
            onToggleCollapse={toggleRightDock}
            sheet={rightDockSheet}
            maximized={rightMaximized}
            onCramped={setMainCramped}
            left={
              <div className="flex-1 flex flex-col min-h-0 overflow-hidden relative">
                {selectedFilePath && (
                  <MainViewTabs
                    filePath={selectedFilePath}
                    fileShown={fileShown}
                    onShowAgent={() => setAgentTabFor(selectedFile)}
                    onShowFile={() => setAgentTabFor(null)}
                    onCloseFile={handleCloseFile}
                  />
                )}
                <div
                  className={fileShown ? "hidden" : "flex-1 flex flex-col min-h-0 overflow-hidden"}
                  {...(selectedFilePath
                    ? { id: MAIN_VIEW_IDS.agentPanel, role: "tabpanel", "aria-labelledby": MAIN_VIEW_IDS.agentTab }
                    : {})}
                >
                  {surface === "structured" ? (
                    <StructuredSessionStack
                      onDeleteCreating={caps.readOnly ? undefined : handleDeleteSession}
                      active={!fileShown && conversationShown}
                      activeSessionId={activeSessionId!}
                      missingCreating={missingCreating}
                      sessions={structuredSessions}
                      persistent={webSettings.persistentStructuredViews}
                      maxPersistentViews={webSettings.maxPersistentStructuredViews}
                      renderSession={(session, active, selected) => (
                        <StructuredView
                          active={active}
                          selected={selected}
                          feedOnly={session.view !== "structured"}
                          paneApprovals={session.pending_approvals}
                          sessionId={session.id}
                          acpWorkerState={session.acp_worker_state ?? "absent"}
                          rateLimitAutoResume={session.rate_limit_auto_resume}
                          rateLimitFailoverTo={session.rate_limit_failover_to}
                          hidden={session.hidden}
                          rateLimitPoolExhausted={session.rate_limit_pool_exhausted}
                          accessRequest={session.access_request}
                          accessPeerTitle={linkPeerTitle(sessions, session.access_request)}
                          accessPeerLevel={linkPeerAccess(sessions, session.access_request)}
                          pluginPrompts={session.plugin_prompts}
                          sessionTitle={(id) => sessions.find((s) => s.id === id)?.title}
                          onSessionMutation={applySessionMutation}
                          settingsHref={autoResumeSettingsHref(session.profile, serverAbout)}
                          agentDefaultsHref={agentDefaultsHref(session.profile, serverAbout)}
                          onOpenSettings={openSettings}
                          tool={session.tool}
                          acpAgent={session.acp_agent ?? null}
                          startedBefore={hasStartedBefore(session)}
                          sessionStopped={session.status === "Stopped"}
                          acpProvider={session.acp_provider ?? null}
                          agentProfile={session.agent_profile}
                          onStartSession={() => void handleStartSession(session.id)}
                          archivedAt={session.archived_at ?? null}
                          snoozedUntil={session.snoozed_until ?? null}
                          queuedCount={session.queued_count}
                          trashedAt={session.trashed_at ?? null}
                          onRestore={
                            session.trashed_at
                              ? () => handleRestoreSession(trashedWorkspaceRestoreIds(workspaces, session.id))
                              : undefined
                          }
                          onOpenFileRef={handleOpenFileRef}
                          fileRefSession={session}
                          onOpenAgentsPane={openAgentsPane}
                          serverReadOnly={caps.readOnly}
                          isSandboxed={session.is_sandboxed}
                          recreateContainer={recreateContainer(session)}
                          onSwitchToTerminal={
                            canSwitchToTerminal ? () => handleSwitchView(session.id, false) : undefined
                          }
                          onOpenTerminal={
                            canSwitchToTerminal ? (mode) => handleOpenPairedTerminal(session.id, mode) : undefined
                          }
                          canRestartAgent={canRestartAgent}
                          newSessionLike={newSessionLike(session)}
                          initialPromptError={session.initial_prompt_error}
                          initialPromptErrorCode={session.initial_prompt_error_code}
                        />
                      )}
                    />
                  ) : (
                    <TerminalSessionStack
                      readOnly={caps.readOnly}
                      onDeleteCreating={caps.readOnly ? undefined : handleDeleteSession}
                      activeSessionId={activeSessionId!}
                      missingCreating={missingCreating}
                      sessions={sessions.filter((session) => session.view !== "structured")}
                      persistent={webSettings.persistentTerminals}
                      maxPersistentTerminals={webSettings.maxPersistentTerminals}
                      onRestoreTrashed={(id) => handleRestoreSession(trashedWorkspaceRestoreIds(workspaces, id))}
                    />
                  )}
                </div>

                {selectedFilePath && activeSessionId && (
                  // Kept mounted behind the Agent tab, so the file keeps its scroll, comments and draft.
                  <div
                    id={MAIN_VIEW_IDS.filePanel}
                    role="tabpanel"
                    aria-labelledby={MAIN_VIEW_IDS.fileTab}
                    className={fileShown ? "flex-1 flex flex-col min-h-0 overflow-hidden" : "hidden"}
                  >
                    {selectedFileExternal ? (
                      <FileContentViewer
                        structured={activeSession?.view === "structured"}
                        sessionId={activeSessionId}
                        filePath={selectedFilePath}
                        readOnly={viewerReadOnly}
                        opening={selectedFile ?? undefined}
                        onTreePath={handleFileTreePath}
                        treeEdits={countTreeEdits}
                        onBack={handleBackFromFile}
                      />
                    ) : (
                      <DiffFileViewer
                        sessionId={activeSessionId}
                        filePath={selectedFilePath}
                        repoName={selectedRepoName}
                        targetLine={selectedFileLine}
                        revision={openFileRevision}
                        onClose={handleCloseFile}
                        commentsEnabled={commentsEnabled}
                        commentsStore={diffComments}
                      />
                    )}
                  </div>
                )}
              </div>
            }
            right={
              <div className="flex min-h-0 min-w-0 flex-1">
                <DockGroups
                  location="right"
                  groups={rightGroups}
                  descriptorFor={dockDescriptor}
                  renderBody={renderPaneBody}
                  onActivate={(id) => activateTab("right", id)}
                  onMove={movePaneAny}
                  onClose={closePaneAny}
                  {...terminalControls("right")}
                  maximize={
                    rightDockSheet
                      ? undefined
                      : { maximized: rightMaximized, onToggle: () => setRightMaximized((m) => !m) }
                  }
                />
              </div>
            }
          />
          {bottomGroups.length > 0 && (
            <BottomDock
              groups={bottomGroups}
              descriptorFor={dockDescriptor}
              renderBody={renderPaneBody}
              onActivate={(id) => activateTab("bottom", id)}
              onMove={movePaneAny}
              onClose={closePaneAny}
              {...terminalControls("bottom")}
            />
          )}
        </PaneDndController>
        {sendDialogOpen && commentsEnabled && activeSessionId && (
          <SendCommentsDialog
            sessionId={activeSessionId}
            delivery={activeSession?.view === "structured" ? "structured" : "terminal"}
            comments={diffComments.comments}
            isMultiRepo={commentsIsMultiRepo}
            sendEnabled={commentSendEnabled}
            sendDisabledReason={commentSendDisabledReason}
            introDraft={diffComments.introDraft}
            outroDraft={diffComments.outroDraft}
            clearAfterSend={diffComments.clearAfterSend}
            onChangeIntro={diffComments.setIntroDraft}
            onChangeOutro={diffComments.setOutroDraft}
            onChangeClearAfterSend={diffComments.setClearAfterSend}
            onClose={() => setSendDialogOpen(false)}
            onSent={() => {
              if (diffComments.clearAfterSend) {
                diffComments.clearComments();
                diffComments.setIntroDraft("");
                diffComments.setOutroDraft("");
              }
              setSendDialogOpen(false);
              // Close the diff viewer to show the agent transcript or terminal
              // after dispatching feedback. The file remains in the diff list.
              closeFile();
              toastBus.handler?.info("Comments sent to agent");
            }}
          />
        )}
      </div>
    );
  };

  const renderContent = () => {
    if (pluginPageMatch) {
      return (
        <PluginPageView
          key={pluginPageMatch.pathname}
          pluginId={pluginPageMatch.params.pluginId ?? ""}
          pageId={pluginPageMatch.params.pageId ?? ""}
          onBack={handleClosePluginPage}
          readOnly={caps.readOnly}
          cityhall={caps.cityhall}
          theme={resolvedTheme}
          link={searchParams.get("link")}
          selectedSessionId={searchParams.get("session")}
          onSelectSession={selectPluginPageSession}
          renderSession={() => {
            if (!sessionsLoaded) return { title: "", view: <MainPaneSkeleton /> };
            if (openedSessionUnread) return { title: "", view: <TrashReadFailed onRetry={loadTrash} /> };
            return activeSession ? { title: activeSession.title, view: renderSessionLayout() } : null;
          }}
          renderSessionMenu={renderSessionMenu}
          banner={singlePane && !sidebarPluginPage ? bannerStack : undefined}
        />
      );
    }
    if (terminalMatch) {
      return <HomeTerminalPage available={homeTerminalOffered} ownHeader={singlePane} onBack={handleClosePluginPage} />;
    }
    if (suggestionsMatch) {
      return (
        <div className="flex-1 min-h-0 flex flex-col">
          <div className="px-4 pt-3 md:px-8">
            <button onClick={handleClosePluginPage} className="text-brand-500 cursor-pointer text-sm">
              &larr; Back
            </button>
          </div>
          <SuggestionsView
            readOnly={caps.readOnly || !caps.canManageSuggestions}
            cityhall={caps.cityhall}
            onOpenMarketplace={
              caps.canManageProjects ? () => requestNavigate("/settings/plugins?marketplace=suggestions") : undefined
            }
            initialDismissed={searchParams.get("dismissed") === "1"}
            onPrepare={(prefill) => {
              setWizardPrefill(prefill);
              setShowSessionWizard(true);
            }}
            onOpenSession={(id) => requestNavigate(`/session/${encodeURIComponent(id)}`)}
            onOpenSettings={caps.canManageSuggestions ? () => requestNavigate("/settings/suggestions") : undefined}
            sessions={sessions}
            canLink={!caps.nameOnlyWizard}
            onEditPreset={(providerId, criterion) =>
              requestNavigate(
                `/settings/suggestions?${new URLSearchParams({ preset_provider: providerId, preset_criterion: criterion, from: "suggestions" })}`,
              )
            }
          />
        </div>
      );
    }
    if (showSettings) {
      const profileParam = searchParams.get("profile");
      const settingsProfileQuery = profileParam ? `?profile=${encodeURIComponent(profileParam)}` : "";
      return (
        <SettingsRedirect tab={settingsTab} plugin={settingsPlugin} cityhall={caps.cityhall}>
          <SettingsView
            banner={singlePane ? bannerStack : undefined}
            tab={settingsTab}
            plugin={settingsPlugin}
            onOpenPlugin={(id, name) =>
              navigate(`${pluginSettingsPath(id)}${settingsProfileQuery}`, {
                state: { settingsSubPage: { label: name, back: "Plugins" } satisfies SettingsSubPage },
              })
            }
            onClosePlugin={() => {
              if (settingsSubPageOf(location.state)) navigate(-1);
              else navigate(`/settings/plugins${settingsProfileQuery}`, { replace: true });
            }}
            onClose={handleCloseSettings}
            onSelectTab={(t, plugin) => {
              // Marks a tab opened from the mobile section list, so its Back pops to it.
              navigate(`${plugin ? pluginSettingsPath(plugin) : `/settings/${t}`}${settingsProfileQuery}`, {
                state: { fromSettingsList: settingsTab === null },
              });
            }}
            onShowList={() => {
              // A sub-page (a Profile opened from the Profiles list) is its own entry: back pops to the page below.
              if (settingsSubPageOf(location.state)) {
                navigate(-1);
                return;
              }
              if ((location.state as { fromSettingsList?: boolean } | null)?.fromSettingsList) {
                navigate(-1);
                return;
              }
              navigate(`/settings${settingsProfileQuery}`, { replace: true });
            }}
            onServerAboutRefresh={async () => {
              await refreshServerAbout();
              await refreshProjects();
            }}
            profile={searchParams.get("profile")}
            historyKey={location.key}
            navigationType={navigationType}
            subPage={settingsSubPageOf(location.state)}
            onOpenSuggestions={(dismissed) => navigate(dismissed ? "/suggestions?dismissed=1" : "/suggestions")}
            presetFocus={
              searchParams.get("preset_provider") && searchParams.get("preset_criterion")
                ? {
                    providerId: searchParams.get("preset_provider")!,
                    criterion: searchParams.get("preset_criterion")!,
                    returnToSuggestions: searchParams.get("from") === "suggestions",
                  }
                : undefined
            }
            field={searchParams.get("field")}
            onSelectProfile={(p) => {
              const next = new URLSearchParams(searchParams);
              next.set("profile", p);
              setSearchParams(next, { replace: true });
            }}
            readOnly={caps.readOnly}
            cityhall={caps.cityhall}
            daemonPlatform={serverAbout?.platform}
          />
        </SettingsRedirect>
      );
    }

    // Refresh on `/session/<id>` paints once with `sessions === []` before
    // the first poll resolves. Without this guard the lookup misses, the
    // dashboard fallback renders, and the acp/terminal view only
    // reappears once the fetch lands. Hold the minimal pre-auth shell
    // until the first fetch settles, then let the real fallback decide.
    // See #1351.
    if (activeSessionId && !missingCreating && openedSessionUnread) {
      return <TrashReadFailed onRetry={loadTrash} />;
    }
    if (activeSessionId && !missingCreating && !openedSessionSettled) {
      // The shell (TopBar + sidebar) already renders around this; fill the main
      // pane with a skeleton rather than blanking it until the first fetch lands.
      return <MainPaneSkeleton />;
    }

    if (focusSession.gone) {
      // The session's own route would only show it gone again, so this leads to the dashboard.
      return (
        <FocusSessionGone
          title={focusSession.title}
          trashed={focusSession.gone === "trashed"}
          onExit={() => replaceDocument("/")}
        />
      );
    }

    if (!missingCreating && (!activeWorkspace || !activeSession)) {
      return (
        <Dashboard
          sessions={sessions}
          onSelectSession={handleSelectSession}
          onNewSession={handleNewSession}
          sessionsLoaded={sessionsLoaded}
          readOnly={caps.readOnly}
          canManageProjects={caps.canManageProjects}
          canLinkSuggestions={!caps.nameOnlyWizard}
          canManageSuggestions={caps.canManageSuggestions}
          onEditSuggestionPreset={
            caps.canManageSuggestions
              ? (providerId, criterion) =>
                  requestNavigate(
                    `/settings/suggestions?${new URLSearchParams({ preset_provider: providerId, preset_criterion: criterion, from: "suggestions" })}`,
                  )
              : undefined
          }
          onPrepareSuggestion={(prefill) => {
            setWizardPrefill(prefill);
            setShowSessionWizard(true);
          }}
          onViewAllSuggestions={() => requestNavigate("/suggestions")}
          onOpenSuggestionsMarketplace={() => requestNavigate("/settings/plugins?marketplace=suggestions")}
        />
      );
    }

    // Below the md breakpoint there is no room for the side-by-side split.
    // Render one full-viewport pane and let the picker choose which view
    // occupies it (#1452). The agent terminal (and the paired shell, once
    // first opened) stay mounted but hidden so their PTY, scrollback, and
    // focus survive view switches; the diff view has no xterm so it mounts
    // on demand. Inactive layers use visibility, never display:none, which
    // would collapse xterm's measured geometry to zero. The desktop branch
    // below is left exactly as it was; only this mobile branch is new.
    if (singlePane) {
      return (
        <MobileMainPane
          onStartSession={(id) => void handleStartSession(id)}
          onDeleteSession={caps.readOnly ? undefined : handleDeleteSession}
          onRestoreTrashed={(id) => handleRestoreSession(trashedWorkspaceRestoreIds(workspaces, id))}
          onSessionMutation={applySessionMutation}
          readOnly={caps.readOnly}
          view={rightPanelView}
          pluginPanes={pluginPanes}
          onBackToAgent={() => handlePickView("agent")}
          agentFocus={agentFocus}
          onOpenAgentsPane={(agentId) => {
            focusAgent(agentId);
            handlePickView("agents");
          }}
          onSwitchToTerminal={canSwitchToTerminal ? (id) => handleSwitchView(id, false) : undefined}
          onOpenTerminal={canSwitchToTerminal ? handleOpenPairedTerminal : undefined}
          canRestartAgent={canRestartAgent}
          newSessionLike={newSessionLike}
          pairedShell={{
            session: shellOwner(mobileShellShown?.sessionId),
            index: mobileShellShown?.index ?? 0,
          }}
          shellMode={mobileShellShown ? shellModeFor(mobileShellShown.sessionId, mobileShellShown.index) : "host"}
          onShellModeChange={(mode) =>
            mobileShellShown && setShellMode(mobileShellShown.sessionId, mobileShellShown.index, mode)
          }
          pairedMounted={pairedMounted}
          surface={surface}
          cardSessions={deviceSurface.cardSessions}
          activeSession={activeSession ?? null}
          activeSessionId={activeSessionId}
          missingCreating={missingCreating}
          sessions={sessions}
          webSettings={webSettings}
          selectedFilePath={selectedFilePath}
          selectedFileExternal={selectedFileExternal}
          selectedFileFromTree={selectedFile?.fromTree ?? false}
          viewerReadOnly={viewerReadOnly}
          fileOpening={selectedFile ?? undefined}
          onFileTreePath={handleFileTreePath}
          fileTreeEdits={countTreeEdits}
          selectedRepoName={selectedRepoName}
          selectedFileLine={selectedFileLine}
          revision={openFileRevision}
          diffFiles={diffFiles}
          perRepoBases={perRepoBases}
          warning={warning}
          diffFilesLoading={diffFilesLoading}
          onSelectFile={handleSelectFile}
          onOpenFileRef={handleOpenFileRef}
          onCloseFile={handleBackFromFile}
          fileTree={fileTreeProps}
          onDiffRefresh={refreshDiffFiles}
          commentsEnabled={commentsEnabled}
          commentSendEnabled={commentSendEnabled}
          commentSendDisabledReason={commentSendDisabledReason}
          diffComments={diffComments}
          commentsIsMultiRepo={commentsIsMultiRepo}
          sendDialogOpen={sendDialogOpen}
          onOpenSendDialog={() => setSendDialogOpen(true)}
          onCloseSendDialog={() => setSendDialogOpen(false)}
          onClearSelectedFile={handleCloseFile}
          serverAbout={serverAbout}
          onOpenSettings={openSettings}
        />
      );
    }

    return renderSessionLayout();
  };

  // No root-height pin remains: every mobile terminal surface (agent,
  // paired host, paired container) is the capture-snapshot live view
  // now, with no PTY to protect from keyboard-driven layout shrink. The
  // natural `100dvh` shrink keeps bottom-anchored UI above the keyboard
  // everywhere (#1177, #1452 are fully superseded).

  const acpPrefs = useMemo(
    () => ({
      showToolDurations: serverAbout?.acp_show_tool_durations ?? true,
      wrapToolOutput: serverAbout?.acp_wrap_tool_output ?? false,
      replayEvents: serverAbout?.acp_replay_events ?? 0,
      compactionReminder: serverAbout?.acp_compaction_reminder ?? false,
      compactionReminderPercent: serverAbout?.acp_compaction_reminder_percent ?? 75,
      noticeDisplay: serverAbout?.acp_notice_display ?? "persistent",
      noticeTimeoutSecs: serverAbout?.acp_notice_timeout_secs ?? 10,
      showMessageTimes: serverAbout?.acp_show_message_times ?? false,
    }),
    [
      serverAbout?.acp_show_tool_durations,
      serverAbout?.acp_wrap_tool_output,
      serverAbout?.acp_replay_events,
      serverAbout?.acp_compaction_reminder,
      serverAbout?.acp_compaction_reminder_percent,
      serverAbout?.acp_notice_display,
      serverAbout?.acp_notice_timeout_secs,
      serverAbout?.acp_show_message_times,
    ],
  );

  // Tips auto-pop only on a settled, unobstructed dashboard.
  const dashboardSettled =
    serverAboutLoaded &&
    // The shell stays behind a placeholder until setup status answers, and first run opens the form first.
    setup.status !== undefined &&
    !firstSessionPending &&
    sessionsLoaded &&
    !activeSessionId &&
    !fullPageView &&
    !pluginPageMatch &&
    !showSessionWizard &&
    !showHelp &&
    !showAbout &&
    !showAddDevice &&
    !showPalette &&
    !projectForm &&
    !scratchSettingsOpen &&
    deletingSessions.length === 0 &&
    !stoppingSessionId &&
    !snoozeTargetId;
  const openPageSettings = openPluginPage && openPluginPage.plugin_id;
  const openPhoneTerminal = useCallback(() => {
    if (readMissingCreating()) return;
    if (activeSessionId) revealShell({ sessionId: HOME_OWNER, index: 0 });
    else requestNavigate("/terminal");
  }, [readMissingCreating, activeSessionId, revealShell]);
  // On a plugin's page the header's ⋯ leads to that plugin's settings.
  const headerMenuItems = useMemo<OverflowItem[]>(() => {
    const items = [...(phoneSessionItems ?? [])];
    // A Session's own Terminal is among its views, so this one names the computer there.
    if (singlePane && homeTerminalOffered && !missingCreating)
      items.unshift({
        label: activeSessionId ? HOME_TERMINAL.title : "Terminal",
        icon: SquareTerminal,
        onClick: openPhoneTerminal,
      });
    if (openPageSettings)
      items.push({
        label: "Plugin settings",
        icon: SlidersHorizontal,
        onClick: () => requestNavigate(pluginSettingsPath(openPageSettings)),
      });
    return items;
  }, [
    phoneSessionItems,
    openPageSettings,
    singlePane,
    homeTerminalOffered,
    missingCreating,
    activeSessionId,
    openPhoneTerminal,
  ]);
  const appMenu = useMemo(
    () =>
      appMenuItems({
        onOpenHelp: handleOpenHelp,
        onOpenTips: tips.open,
        onOpenAbout: handleOpenAbout,
        onAddDevice: caps.cityhall || caps.readOnly ? undefined : handleAddDevice,
        onLogout,
        loginRequired,
      }),
    [handleOpenHelp, tips.open, handleOpenAbout, caps, handleAddDevice, onLogout, loginRequired],
  );

  // Auto-pop the tip-of-the-day once per load, like GIMP/DBeaver: only on a
  // settled dashboard, only when a tip is unseen and tips are enabled, never in
  // an automated browser session (so the modal can't intercept the Playwright
  // suite), and only once the user has created a few Sessions. Reopen any time
  // from the menu.
  useEffect(() => {
    if (tipsAutoPoppedRef.current) return;
    const gate = shouldAutoPopTips({
      loaded: tips.loaded,
      hasUnseen: tips.hasUnseen,
      sessionsCreated: tips.sessionsCreated,
      dashboardSettled,
      automated: isAutomatedSession(),
    });
    if (!gate) return;
    tipsAutoPoppedRef.current = true;
    // Defer one frame so the open happens off the effect body, keeping the
    // state change out of the effect. The frame is deliberately NOT cancelled
    // when this effect re-runs: `useTips()` returns a
    // fresh object each render, so `tips` changes identity on every render and
    // this effect re-runs constantly. Cancelling on re-run meant any render in
    // the ~16ms before the frame fired (an in-flight fetch resolving, the 3s
    // session poll) killed the pending open, and the ref guard above then
    // stopped it from ever being rescheduled: the tip modal silently never
    // appeared for that load. The ref already makes the pop one-shot, so the
    // only cleanup needed is on unmount (below).
    tipsAutoPopFrameRef.current = requestAnimationFrame(() => tips.open());
  }, [tips, dashboardSettled]);

  // Drop a still-pending auto-pop frame on unmount only, so a committed open is
  // never cancelled by an unrelated re-render (see the effect above).
  useEffect(
    () => () => {
      if (tipsAutoPopFrameRef.current !== null) {
        cancelAnimationFrame(tipsAutoPopFrameRef.current);
      }
    },
    [],
  );

  // Hold the shell behind a placeholder until /api/about resolves, so
  // CityHall-gated affordances (the advanced sidebar) never flash in
  // before caps.cityhall settles. Early return (matching the other loading
  // gates) rather than a wrapper so the shell markup stays unindented. See #7.
  // On /, also hold it until setup status answers, so first run's form opens over a settled dashboard. Deep links
  // render without it, so a stalled /api/setup can't blank them.
  if (!serverAboutLoaded || (setup.status === undefined && location.pathname === "/")) {
    return <AppShellSkeleton />;
  }

  // A phone shows one page at a time, the landing page or a Session, with the session list in a drawer that pushes
  // the page aside as a card, as Muse and Claude's app do.
  const phoneDrawer = singlePane && !fullPageView && !focusMode;
  const phoneHome = phoneDrawer && !activeSession && !missingCreating;
  const drawerPushed = phoneDrawer && sidebarOpen;
  const phonePagesHostBanners = phoneDrawer || (singlePane && (showSettings || pluginPageMatch !== null));

  const bannerStack = (
    <BannerStack
      about={aboutWatch}
      onRetryServerSettings={serverAbout ? undefined : () => void recoverServerAbout()}
      onRetryConnection={retryConnection}
      askUsageCounts={!caps.readOnly && !caps.cityhall && !isAutomatedSession()}
      covered={drawerPushed}
    />
  );
  const pluginPageTitle = pluginPageMatch ? (openPluginPage?.title ?? pluginPageMatch.params.pageId ?? "") : null;
  let headerPage: { title: string; onBack: () => void } | undefined;
  if (isMdUp && showSettings) headerPage = { title: "Settings", onBack: handleCloseSettings };
  else if (isMdUp && !pluginPagesPending && pluginPageTitle !== null && !sidebarPluginPage)
    headerPage = { title: pluginPageTitle, onBack: handleClosePluginPage };
  else if (isMdUp && terminalMatch) headerPage = { title: HOME_TERMINAL.title, onBack: handleClosePluginPage };
  const topBar = (
    <TopBar
      activeWorkspace={activeWorkspace}
      activeSession={activeSession ?? null}
      onToggleSidebar={handleToggleSidebar}
      onOpenPalette={() => setShowPalette(true)}
      terminal={
        pageTerminals
          ? { open: homeTerminal.shown, onToggle: () => homeTerminal.toggle(), buttonRef: homeTerminal.toggleRef }
          : caps.canUseTerminal && activeWorkspace && activeSession
            ? { open: terminalOpen, onToggle: () => togglePaneAny("terminal") }
            : undefined
      }
      phoneFloating={singlePane && !fullPageView && !focusMode}
      page={headerPage}
      pageSlot={isMdUp && sidebarPluginPage}
      phonePageTitle={sidebarPluginPage ? openPluginPage?.title : undefined}
      sessionItems={headerMenuItems}
      onOpenSessionMenu={
        singlePane && activeSession
          ? (x, y) =>
              setTitleMenu({
                key: Date.now(),
                sessionId: activeSession.id,
                x,
                y,
                items: [],
                source: "",
                onClose: () => {},
              })
          : undefined
      }
      appMenu={appMenu}
      phoneViews={phoneViews && { ...phoneViews, onPick: handlePickView, onMore: () => setPickerOpen(true) }}
      panels={
        dockPaneIds.length > 0
          ? {
              ...paneMenu,
              open: !rightDockCollapsed,
              onToggle: toggleRightDock,
              badge: caps.canUseDiff ? diffFiles.length : 0,
            }
          : undefined
      }
      needsYouCount={needsYouCount}
      phoneNeedsYou={phoneNeedsYou}
      isDevBuild={isDebugBuild(serverAbout)}
      onGoDashboard={handleGoDashboard}
      onExitFocusMode={focusMode ? exitFocusMode : undefined}
      sidebarColumnVisible={!focusMode && !fullPageView && sidebarOpen}
      rightColumnVisible={
        isMdUp &&
        !rightDockSheet &&
        !rightMaximized &&
        !fullPageView &&
        !pluginPageMatch &&
        !!activeWorkspace &&
        !!activeSession &&
        !rightDockCollapsed
      }
      liveUpdatesDelayed={
        liveUpdates.delayed ? { onReconnect: statusStream.reconnect, onDismiss: liveUpdates.dismiss } : undefined
      }
    />
  );

  return (
    <AcpPrefsProvider value={acpPrefs}>
      <DiffScopeContext.Provider value={diffScopeState}>
        <SessionActionProvider
          sessions={sessions}
          runtimeEpoch={runtimeEpoch}
          observedById={observedById}
          onSessionMutation={applySessionMutation}
          readOnly={caps.readOnly}
          available={!error}
        >
          <SandboxImageProvider>
            <div
              // The session drawer's colour on a phone: its home, and behind a Session card the drawer pushes aside, so
              // nothing lighter shows past the card's rounded edge.
              className={`h-(--app-height) flex flex-col ${phoneDrawer ? "bg-surface-950" : "bg-surface-900"} md:bg-surface-950 md:chrome-canvas text-text-primary overflow-hidden safe-area-inset`}
            >
              {phoneDrawer && (
                <ClockStrip surface={drawerPushed || (phoneHome && !sidebarPluginPage) ? "950" : "900"} />
              )}
              {!phoneDrawer && (
                // A phone's Settings and header plugin pages head themselves. A sidebar page uses the session header.
                // Hidden here, not by a media query, which would drop a focused Back's focus before it can be handed on.
                <div
                  className={
                    singlePane &&
                    (showSettings || terminalMatch || (pluginPageMatch && !sidebarPluginPage && !pluginPagesPending))
                      ? "hidden"
                      : undefined
                  }
                >
                  {topBar}
                </div>
              )}
              {/* A phone's pages host the banners under their own top controls. */}
              {!phonePagesHostBanners && bannerStack}
              {focusMode && focusSession.title !== null && !focusSession.gone && (
                <FocusModeNote title={focusSession.title} />
              )}

              <div className="flex flex-1 min-h-0">
                {!fullPageView && !focusMode && (
                  <WorkspaceSidebar
                    drawer={phoneDrawer}
                    onHome={
                      phoneDrawer
                        ? () => {
                            setSidebarOpen(false);
                            handleGoDashboard();
                          }
                        : undefined
                    }
                    menuItems={appMenu}
                    runtimeEpoch={runtimeEpoch}
                    onSessionMutation={applySessionMutation}
                    groupBy={sidebar.groupBy}
                    sort={sidebar.sort}
                    onGroupByChange={sidebar.selectGroupBy}
                    onSortChange={sidebar.selectSort}
                    groups={sidebar.groups}
                    nestedGroups={sidebar.nestedGroups}
                    hiddenGroups={hiddenGroups}
                    trashedWorkspaces={trashedWorkspaces}
                    trashedCount={trashedCount}
                    trashLoaded={trashLoaded}
                    onLoadTrash={loadTrash}
                    onToggleSubgroup={sidebar.toggleSubgroupCollapsed}
                    onMoveWorkspace={sidebar.moveWorkspace}
                    onMoveRepository={sidebar.moveRepository}
                    onMoveGroup={sidebar.moveGroupHeader}
                    activeId={activeWorkspace?.id ?? null}
                    activeSessionId={activeSessionId}
                    open={sidebarOpen}
                    onOpenChange={setSidebarOpen}
                    onSelect={handleSelectWorkspace}
                    onToggleRepo={sidebar.toggleRepoCollapsed}
                    onToggleGroup={sidebar.toggleGroupCollapsed}
                    onNew={(prefill) => {
                      setWizardPrefill(
                        prefill?.scratch ? { scratch: true } : prefill?.group ? { group: prefill.group } : undefined,
                      );
                      setShowSessionWizard(true);
                    }}
                    onRefresh={refreshSessions}
                    onCreateSession={handleCreateSession}
                    onOpenPalette={() => setShowPalette(true)}
                    onPinProject={projectsReady ? handlePinProject : undefined}
                    onUnpinProject={projectsReady ? handleUnpinProject : undefined}
                    onEditProjectSettings={handleEditProjectSettings}
                    savedProjects={sidebar.savedProjects}
                    projects={projects}
                    listsLoaded={
                      sessionsLoaded &&
                      !error &&
                      !sessionsIncomplete &&
                      projectsReady &&
                      // CityHall gets no plugin entries.
                      (caps.cityhall || pluginPages !== null)
                    }
                    onAddProject={handleAddProject}
                    onEditProject={handleEditProject}
                    onRemoveProject={handleRemoveProject}
                    onSettings={handleOpenSettings}
                    serverSwitcher={
                      !caps.cityhall && (
                        <ServerSwitcher
                          servers={servers}
                          onManage={caps.readOnly ? undefined : () => openSettingsTab("security", "web.servers")}
                        />
                      )
                    }
                    onDeleteSession={handleDeleteSession}
                    onRestoreSession={handleRestoreSession}
                    onEmptyTrash={handleEmptyTrash}
                    onRetryTrash={handleRetryTrash}
                    onStopSession={handleStopSession}
                    onStartSession={handleStartSession}
                    onSwitchView={handleSwitchView}
                    readOnly={caps.readOnly}
                    canArrangeView={!caps.cityhall}
                    canManageProjects={caps.canManageProjects}
                    canToggleMcp={!caps.cityhall}
                    pluginSortRef={sidebar.pluginSortRef}
                    onPluginSortChange={sidebar.selectPluginSort}
                    suggestions={{
                      readOnly: caps.readOnly || !caps.canManageSuggestions,
                      cityhall: caps.cityhall,
                      onEditPreset: caps.canManageSuggestions
                        ? (providerId, criterion) =>
                            requestNavigate(
                              `/settings/suggestions?${new URLSearchParams({ preset_provider: providerId, preset_criterion: criterion })}`,
                            )
                        : undefined,
                      onPrepare: (prefill) => {
                        setWizardPrefill(prefill);
                        setShowSessionWizard(true);
                      },
                      onOpenSession: (id) => requestNavigate(`/session/${encodeURIComponent(id)}`),
                      onViewAll: () => requestNavigate("/suggestions"),
                    }}
                  />
                )}

                <div
                  ref={cardRef}
                  // With a Session open on a phone this is a card over the session drawer: the drawer pushes it aside
                  // whole, header and all, as clawbolt's and Claude's apps do.
                  className={`flex-1 flex flex-col min-h-0 min-w-0 ${PUSH_MOTION} ${
                    phoneDrawer
                      ? `max-md:relative max-md:z-10 ${phoneHome && !sidebarPluginPage ? "max-md:bg-surface-950" : "max-md:bg-surface-900"}`
                      : ""
                  } ${
                    drawerPushed
                      ? "max-md:translate-x-[var(--aoe-drawer-w)] max-md:rounded-[28px] max-md:overflow-hidden max-md:drawer-card-shadow"
                      : ""
                  }`}
                >
                  {phoneDrawer && (
                    // Heads the card in its flow, so the Session starts under it. Placed by `top`, not a transform, which
                    // would bound the ⋯ backdrop's `fixed` box to this strip.
                    <div className="md:hidden relative top-[var(--vv-offset-top,0px)] z-30 shrink-0">{topBar}</div>
                  )}
                  {phoneDrawer && (
                    // In the card's flow under the header, whose menus open over it and which it follows when iOS pans.
                    <div
                      data-phone-banner
                      className={`md:hidden relative top-[var(--vv-offset-top,0px)] z-20 shrink-0 mx-3 my-2 empty:my-0 ${PHONE_BANNER_CARD}`}
                    >
                      {bannerStack}
                    </div>
                  )}
                  {renderContent()}
                  {homeTerminal.shown && (
                    <div {...{ [PAGE_PANEL_ATTR]: "" }} className="contents">
                      <BottomDock
                        groups={[{ group: 0, tabs: homeTerminal.tabs, active: homeTerminal.active }]}
                        descriptorFor={dockDescriptor}
                        renderBody={renderShell}
                        onActivate={homeTerminal.activate}
                        onClose={(id) => void homeTerminal.close(id)}
                        {...terminalControls("bottom")}
                      />
                    </div>
                  )}
                  {phoneDrawer && (
                    // Dims the pushed-aside Session; a tap on it closes the drawer.
                    <button
                      ref={scrimRef}
                      type="button"
                      tabIndex={-1}
                      aria-label="Close sessions"
                      data-testid="sidebar-drawer-scrim"
                      onClick={() => setSidebarOpen(false)}
                      className={`md:hidden absolute inset-0 z-40 bg-black/15 cursor-pointer transition-[opacity,visibility] duration-[400ms] motion-reduce:transition-none ${
                        drawerPushed ? "opacity-100" : "opacity-0 invisible"
                      }`}
                    />
                  )}
                </div>
              </div>

              {titleMenu && renderSessionMenu(titleMenu)}

              {showSessionWizard && (
                <SessionWizard
                  restore={wizardRestore ?? undefined}
                  onReopenFailure={reopenFailure}
                  servedProfile={servedProfileReady ? serverAbout?.profile : undefined}
                  servedProfileCheck={servedProfileCheck ?? undefined}
                  onRetryServedProfile={refreshServerAbout}
                  onClose={() => {
                    setShowSessionWizard(false);
                    setWizardPrefill(undefined);
                    clearRestore();
                  }}
                  onOpenSettingsTab={openSettingsTab}
                  onCreated={(session?: SessionResponse) => {
                    if (session) {
                      injectSession(session);
                      navigate(`/session/${encodeURIComponent(session.id)}`);
                      if (window.innerWidth < 768) setSidebarOpen(false);
                    }
                    setShowSessionWizard(false);
                    setWizardPrefill(undefined);
                    clearRestore();
                  }}
                  onOpenCreating={(id) => {
                    setShowSessionWizard(false);
                    setWizardPrefill(undefined);
                    clearRestore();
                    if (window.innerWidth < 768) setSidebarOpen(false);
                    refreshSessions();
                    const from = activeSessionIdRef.current;
                    void openOnceListed(id, {
                      readList: (signal) => fetchSessions(signal),
                      inject: injectSession,
                      // Another Session opened meanwhile keeps the screen.
                      open: () => {
                        if (activeSessionIdRef.current === from) navigate(`/session/${encodeURIComponent(id)}`);
                      },
                    });
                  }}
                  onCreatedInBackground={(session?: SessionResponse) => {
                    if (!session) return;
                    injectSession(session);
                    // The open Session shows its own start.
                    if (session.id !== activeSessionIdRef.current)
                      toastBus.handler?.info(`"${session.title}" is ready`);
                  }}
                  prefill={wizardPrefill}
                  nameOnly={caps.nameOnlyWizard}
                  canFixStructuredView={!caps.readOnly && !caps.cityhall}
                  onEditPreset={
                    caps.canManageSuggestions
                      ? ({ providerId, criterion }) => {
                          setShowSessionWizard(false);
                          setWizardPrefill(undefined);
                          const q = new URLSearchParams({
                            preset_provider: providerId,
                            preset_criterion: criterion,
                            from: "suggestions",
                          });
                          navigate(`/settings/suggestions?${q}`);
                        }
                      : undefined
                  }
                />
              )}

              {projectForm && (
                <ProjectFormModal
                  initial={projectForm.editProject}
                  profile={projectForm.profile}
                  onClose={() => setProjectForm(null)}
                  onSaved={() => refreshProjects()}
                />
              )}

              {scratchSettingsOpen && (
                <ScratchOverridesModal
                  profile={serverAbout?.profile ?? ""}
                  onClose={() => setScratchSettingsOpen(false)}
                />
              )}

              {showHelp && <HelpOverlay onClose={() => setShowHelp(false)} />}
              {terminalSwitcherOpen && canOpenTerminals && (
                <TerminalSwitcherOverlay
                  groups={shellGroups}
                  newTerminalFor={isMdUp ? newTerminalFor : undefined}
                  onShown={refreshHomeTerminals}
                  onPick={pickShell}
                  onNew={() => newShell()}
                  onClose={() => setTerminalSwitcherOpen(false)}
                />
              )}

              {tips.isOpen && (
                <TipsModal
                  tips={tips.tips}
                  startIndex={tips.startIndex}
                  enabled={tips.enabled}
                  onMarkSeen={tips.markSeen}
                  onSetEnabled={tips.setEnabled}
                  onClose={tips.close}
                />
              )}

              {showAbout && <AboutModal onClose={() => setShowAbout(false)} sessionId={activeSessionId} />}
              {showAddDevice && <AddDeviceDialog onClose={closeAddDevice} />}

              {deletingSession && deletingCleanupDefaults && (
                <DeleteSessionDialog
                  sessionTitle={deletingSession.title}
                  branchName={deletingBranchName}
                  hasManagedWorktree={deletingSessions.some((session) => session.has_cleanable_worktree ?? false)}
                  isSandboxed={deletingSessions.some((session) => session.is_sandboxed)}
                  isScratch={deletingSessions.some((session) => session.scratch)}
                  cleanupDefaults={deletingCleanupDefaults}
                  defaultToTrash={deletingDefaultToTrash}
                  affectedSessions={deletingSessions.map((session) => ({
                    id: session.id,
                    title: session.title,
                    isSandboxed: session.is_sandboxed,
                  }))}
                  worktreeSharedWith={deletingWorktreeSharedWith}
                  onConfirm={handleConfirmDelete}
                  onTrash={handleConfirmTrash}
                  onCancel={() => setDeletingSessions([])}
                />
              )}

              {stoppingSession && (
                <StopSessionDialog
                  sessionTitle={stoppingSession.title}
                  onConfirm={handleConfirmStop}
                  onCancel={() => setStoppingSessionId(null)}
                />
              )}

              {switchViewTarget && switchViewSession && (
                <SwitchViewDialog
                  key={switchViewTarget.sessionId}
                  {...(switchViewTarget.toStructured
                    ? {
                        toStructured: true as const,
                        keepsContext: switchViewSession.keeps_context ?? false,
                        onConfirm: handleConfirmSwitchView,
                      }
                    : {
                        toStructured: false as const,
                        sessionId: switchViewTarget.sessionId,
                        // Earlier switch clicks, on any Session, are now stale.
                        onConfirm: () => supersedeSwitchView(),
                        onSwitched: () =>
                          handleSwitchedToTerminal(switchViewTarget.sessionId, switchViewTarget.preferenceAtOpen),
                      })}
                  sessionTitle={switchViewSession.title}
                  onCancel={() => setSwitchViewTarget(null)}
                />
              )}

              <CommandPalette
                open={showPalette}
                onClose={() => {
                  setShowPalette(false);
                  setPaletteQuery("");
                }}
                actions={[
                  ...commandActions,
                  ...conversationActions,
                  ...pluginPageActions,
                  suggestionsAction,
                  ...settingsCommands,
                  ...pluginCommandActions,
                ]}
                onSearchChange={setPaletteQuery}
                searching={conversationSearching}
                plugins={pluginSearchGroups}
                pluginsSearching={pluginsSearching}
              />

              {pluginLinkPicker}

              {snoozeTargetId && (
                <SnoozeModal
                  title="Snooze session"
                  onCancel={() => setSnoozeTargetId(null)}
                  onPick={(minutes) => {
                    reportFeatureUse("snooze_toggle");
                    const id = snoozeTargetId;
                    setSnoozeTargetId(null);
                    void setSessionSnooze(id, minutes).then((result) => {
                      if (result) applySession(result);
                      else reportError("Failed to snooze session");
                    });
                  }}
                />
              )}

              {singlePane && activeWorkspace && activeSession && (
                <MobileRightPanelPicker
                  open={pickerOpen}
                  active={rightPanelView}
                  sessionTitle={activeSession.title}
                  availablePanes={dockPaneIds}
                  describePane={paneDescriptor}
                  shellGroups={caps.canUseTerminal ? shellGroups : []}
                  onPickShell={(shell) => {
                    setPickerOpen(false);
                    pickShell(shell);
                  }}
                  shownShell={
                    rightPanelView === "paired" && mobileShellShown
                      ? {
                          ...mobileShellShown,
                          mode: shownShellMode(mobileShellShown.sessionId, mobileShellShown.index),
                        }
                      : null
                  }
                  onSelect={handlePickView}
                  onClose={closePicker}
                />
              )}

              <textarea
                ref={setKeyboardProxyRef}
                data-keyboard-proxy
                data-session-input={
                  activeSession &&
                  !fullPageView &&
                  !pluginPageMatch &&
                  (!singlePane || rightPanelView === "agent" || rightPanelView === "paired")
                    ? ""
                    : undefined
                }
                aria-hidden="true"
                tabIndex={-1}
                // Keep the element in the visual viewport. Focusing a zero-size
                // textarea thousands of pixels above an iOS PWA can leave WebKit's
                // focus scroll in a broken state until the keyboard is toggled.
                // This matches the live terminal's hidden input geometry.
                className="fixed bottom-0 left-0 w-px h-px opacity-0 pointer-events-none"
                style={{ caretColor: "transparent", color: "transparent" }}
                // Typed text stays in this textarea as IME context (see
                // bindHiddenInput), so keep the OS from rewriting it the way the
                // live terminal's own hidden input already does.
                autoCapitalize="off"
                autoCorrect="off"
                autoComplete="off"
                spellCheck={false}
              />
            </div>
          </SandboxImageProvider>
        </SessionActionProvider>
      </DiffScopeContext.Provider>
    </AcpPrefsProvider>
  );
}

function LazyFallback({ label }: { label: string }) {
  return (
    <div className="flex h-full items-center justify-center bg-surface-900 text-text-secondary">
      <div className="text-meta uppercase tracking-wide">{label}</div>
    </div>
  );
}
