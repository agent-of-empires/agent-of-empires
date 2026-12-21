/* eslint-disable react-refresh/only-export-components */
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { NavigationType } from "react-router-dom";
import { ChevronRight, Users } from "lucide-react";
import { CARD, PHONE_BANNER_CARD } from "../lib/surfaces";
import { ProfilePageContext, restartForAll, sharedForAll, visibleFields } from "../lib/settingRow";

import { useServerDown } from "../lib/connectionState";
import { useIsWideViewport } from "../hooks/useIsWideViewport";
import { SandboxLoginStatusRow } from "./SandboxLoginDialog";
import { ConnectedDevices } from "./ConnectedDevices";
import { PasskeySettings } from "./PasskeySettings";
import { McpServers } from "./McpServers";
import { SpeechSetup } from "./SpeechSetup";
import { SkillsManager } from "./SkillsManager";
import { NotificationSettings } from "./NotificationSettings";
import { SecuritySettings } from "./SecuritySettings";
import { TerminalSettings } from "./TerminalSettings";
import { FontSettings } from "./settings/FontSettings";
import {
  fetchDevices,
  fetchProfiles,
  fetchThemes,
  getSettingsSchema,
  refreshSettingsSchema,
  setDefaultProfile,
  updateProfileSettings,
  updateSettings,
  updateTheme,
  type SaveOutcome,
  type SettingsResponse,
} from "../lib/api";
import { claimThemeWrite, confirmThemeWrite, isLatestThemeWrite } from "../lib/themeWrites";
import { dispatchThemePickerChanged } from "../hooks/useResolvedTheme";
import { loadSettings, saveField, useProfileSettings } from "../lib/settingsStore";
import type { ProfileInfo, SettingsFieldDescriptor } from "../lib/types";
import { refreshAgents } from "../lib/agentDisplayName";
import { SchemaSection } from "./settings/SchemaSection";
import { SettingsGroup } from "./settings/SettingsGroup";
import { SelectField } from "./settings/FormFields";
import { DiffSettings } from "./settings/DiffSettings";
import { PanelsSettings } from "./settings/PanelsSettings";
import { TelemetrySettings } from "./settings/TelemetrySettings";
import { CityHallSettings } from "./settings/CityHallSettings";
import { PluginsSettings } from "./settings/PluginsSettings";
import { SettingsIntro, SettingsIntroReopen } from "./settings/SettingsIntro";
import { isWebUiStateHydrated, onWebUiStateHydrated } from "../lib/webUiHydration";
import {
  SETTINGS_INTRO_IDS,
  foldSettingsIntro,
  isSettingsIntroFolded,
  isSettingsIntroId,
  type SettingsIntroId,
} from "../lib/settingsIntros";
import { PluginSettingsSection } from "./settings/PluginSettingsSections";
import { LogsSettings } from "./settings/LogsSettings";
import { LiveDebugSetting } from "./settings/LiveDebugSetting";
import { SuggestionsSettings } from "./settings/SuggestionsSettings";
import type { PresetFocus } from "./settings/SuggestionPresetEditor";
import { useSuggestionsSnapshot } from "./settings/useSuggestionsSnapshot";
import { SettingsHeader } from "./settings/SettingsHeader";
import { StructuredViewDisplaySettings } from "./settings/StructuredViewDisplaySettings";
import { ProfilesSection } from "./profiles/ProfilesSection";
import { ProfileSelector } from "./settings/ProfileSelector";
import { safeGetItem, safeSetItem } from "../lib/safeStorage";
import type { SettingsSearchHit } from "./settings/settingsSearchIndex";
import { groupSidebar, type SidebarItem, type SidebarTab } from "./settings/settingsSidebar";
import { revealSettingsAnchor } from "./settings/settingsSearchRows";
import { WorktreePathPreview } from "./settings/WorktreePathPreview";
import {
  CITYHALL_TAB_IDS,
  SETTINGS_GROUPS,
  SLEEP_FIELDS,
  TRASH_FIELDS,
  fieldShownOn,
  fieldsOnTab,
  pageForTabId,
  sectionShownOn,
  sectionsOnTab,
  settingsPage,
  profileScopedPages,
  showsEveryProfile,
  tabOf,
  type TabId,
  describePluginField,
  pluginIdOf,
} from "./settings/settingsRoutes";
import { RuntimeHintText, RuntimeStatusBadge } from "./settings/RuntimeStatus";
import { runtimeStatusView, useRuntimeStatus } from "./settings/sandboxRuntimeStatus";
import { usePluginList } from "./settings/pluginFlows";

function page(id: TabId, icon?: ReactNode): SidebarTab {
  const { label, blurb, keywords } = settingsPage(id);
  return { kind: "tab", id, label, icon, blurb, keywords };
}

// ID-card / badge glyph for the Profiles tab, the only tab with an icon.
const PROFILES_ICON = (
  <svg
    width="14"
    height="14"
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    strokeWidth="1.5"
    strokeLinecap="round"
    strokeLinejoin="round"
    aria-hidden="true"
    className="shrink-0"
  >
    <rect x="3" y="4" width="18" height="16" rx="2" />
    <circle cx="9" cy="10" r="2" />
    <path d="M6 16a3 3 0 0 1 6 0" />
    <path d="M15 9h3" />
    <path d="M15 13h3" />
  </svg>
);

// Exported to test the order without the duplicated list and sidebar in the DOM.
export function buildSidebar(suggestions = false): SidebarItem[] {
  return SETTINGS_GROUPS.flatMap((group) => {
    const pages = group.pages.filter(
      (p) => !("unavailable" in p && p.unavailable) && (p.id !== "suggestions" || suggestions),
    );
    return pages.length === 0
      ? []
      : [
          { kind: "divider" as const, label: group.label },
          ...pages.map((p) => page(p.id, p.id === "profiles" ? PROFILES_ICON : undefined)),
        ];
  });
}

// CityHall client mode (#7): a curated, end-user-safe subset of Settings.
// Theme (trimmed of color-mode / idle-decay below), Trash, plus the
// display-only / consent pages (MCP servers, Usage data, Plugins). No
// Profiles, no advanced config.
const CITYHALL_SIDEBAR: SidebarItem[] = CITYHALL_TAB_IDS.map((id) => page(id));
// The `theme` fields CityHall's Theme drops; shared with `curateCityhallSchema`
// below so the search index and the rendered pages cannot drift apart.
const CITYHALL_THEME_HIDDEN = ["color_mode", "idle_decay_minutes"];
const WORKTREE_NOTES = { path_template: (typed: string) => <WorktreePathPreview template={typed} /> };

// Fields the CityHall settings search may surface: only sections whose tab is in
// the curated sidebar, and within those only the fields the curated tabs
// actually render. Without this, search lists every advanced field (type "yolo"
// and the field appears with a badge naming a tab that is not in the sidebar),
// and jumping to a hit lands on Theme because `activeTab` silently clamps. #7.
export function curateCityhallSchema(schema: SettingsFieldDescriptor[]): SettingsFieldDescriptor[] {
  return schema.filter((d) => {
    const tab = tabOf(d);
    if (!tab || !CITYHALL_TAB_IDS.includes(tab)) return false;
    // CityHall mounts no PluginSettingsSection or MCP schema section, so those fields have no control to land on.
    if (d.section === "mcp" || d.section.startsWith("plugin:")) return false;
    return d.section !== "theme" || !CITYHALL_THEME_HIDDEN.includes(d.field);
  });
}

interface Props {
  /** The app's banners on a phone, under the page's header. */
  banner?: ReactNode;
  onClose: () => void;
  tab: string | null;
  onSelectTab: (tab: TabId | string, plugin?: string) => void;
  /** The plugin whose page is open under Plugins. */
  plugin?: string | null;
  /** Opens a plugin's page from the list, so that leaving it returns there. */
  onOpenPlugin?: (id: string, name: string) => void;
  /** Leaves a plugin's page for the list. */
  onClosePlugin?: () => void;
  /** Leaves a tab for the mobile section list (`/settings`). */
  onShowList?: () => void;
  onServerAboutRefresh: () => Promise<void> | void;
  /** Profile to preselect, sourced from the `?profile=` query so the
   *  Profiles page can deep-link into a specific profile's section. */
  profile?: string | null;
  /** Notifies the host when the profile changes via the header dropdown,
   *  so it can keep `?profile=` in sync for shareable/refreshable URLs. */
  onSelectProfile?: (profile: string) => void;
  /** `<section>.<key>` from the `?field=` query: scroll to and highlight that
   *  row once the schema loads, as a settings-search jump does. */
  field?: string | null;
  /** Read-only server: the Profiles tab hides its create/edit controls. */
  readOnly?: boolean;
  /** CityHall client mode: curate Settings to the end-user-safe pages (Theme,
   *  Trash, MCP servers, Usage data, Plugins), drop the
   *  profile switcher, and hide the color-mode / idle-decay theme knobs. The
   *  advanced settings PATCH is closed server-side in this mode; theme and the
   *  surfaced fields write through their own endpoints. See #7. */
  cityhall?: boolean;
  /** The Daemon's OS from `/api/about`; Linux-only sections show only for `"linux"`. */
  daemonPlatform?: string;
  /** Opens the full Suggested sessions view, optionally on its Dismissed filter. */
  onOpenSuggestions?: (dismissed: boolean) => void;
  /** Opens Settings > Suggestions on one kind's preset editor. */
  presetFocus?: PresetFocus;
  /** The history entry shown (the router location's key). A row hit's reveal belongs to the entry its jump opened. */
  historyKey?: string;
  /** How the router reached that entry: a replace keeps a page held on the fallback. */
  navigationType?: NavigationType;
  /** A sub-page a section opened on a phone: the header titles it, and its back returns to the section. */
  subPage?: { label: string; back: string } | null;
}

const LAST_TAB_KEY = "aoe-settings-last-tab";

// Tabs whose body is rendered (wholly or partly) by the schema-driven
// SchemaSection. They share one loading/error guard so a slow or failed
// `GET /api/settings/schema` shows a single spinner/retry instead of each
// section rendering empty. Pages absent here are fully hand-written (layout,
// usage data) or have no config body (web terminal, security, devices).
const SCHEMA_BACKED_TABS = new Set<TabId>([
  "defaults",
  "sandbox",
  "worktrees",
  "theme",
  "tmux",
  "idle-and-sleep",
  "updates",
  "logs",
  "notifications",
  "trash",
]);

/// Resolves the value `selectedProfile` should take when the mount-time
/// `fetchProfiles()` returns. Preserve a user-set selection if it's still a
/// valid profile (closes the race where the user picks one in the gap before
/// the mount fetch resolves); otherwise fall back to the server's
/// default-flagged profile, then to the literal "default" string. Exported
/// for unit testing because the live race is hard to drive deterministically
/// without mounting all of SettingsView.
export function resolveSelectedProfile(current: string, profiles: ProfileInfo[]): string {
  if (profiles.some((p) => p.name === current)) return current;
  return profiles.find((p) => p.is_default)?.name ?? "default";
}

/** A plugin page's heading on a wide screen, where Plugins leads back to the list. It takes focus and the scroll
 *  position on entry; a phone's header does the same with its title. */
function PluginHeading({ name, onClose }: { name: string; onClose?: () => void }) {
  const ref = useRef<HTMLHeadingElement>(null);
  useEffect(() => {
    ref.current?.focus();
    ref.current?.scrollIntoView?.({ block: "end" });
  }, []);
  return (
    <div className="max-md:hidden flex min-w-0 items-center gap-1.5 text-lg font-semibold">
      <button
        type="button"
        onClick={onClose}
        className="cursor-pointer text-text-secondary transition-colors hover:text-text-primary"
      >
        Plugins
      </button>
      <ChevronRight className="size-4 shrink-0 text-text-dim" strokeWidth={1.75} aria-hidden />
      <h2 ref={ref} tabIndex={-1} className="truncate text-text-primary focus:outline-none">
        {name}
      </h2>
    </div>
  );
}

const storedIntroFolds = () => new Set(SETTINGS_INTRO_IDS.filter(isSettingsIntroFolded));

/** Session fields that decide which agent, and so which providers, a custom agent runs. */
const AGENT_ROUTING_FIELDS = new Set(["custom_agents", "agent_detect_as", "agent_execution_as", "agent_acp_cmd"]);

export function SettingsView({
  banner,
  onClose,
  tab,
  onSelectTab: selectTabRoute,
  plugin: routePlugin = null,
  onOpenPlugin,
  onClosePlugin,
  onShowList,
  onServerAboutRefresh,
  profile,
  onSelectProfile,
  field,
  readOnly,
  cityhall = false,
  daemonPlatform,
  onOpenSuggestions,
  presetFocus,
  historyKey,
  navigationType,
  subPage,
}: Props) {
  const offline = useServerDown();
  const suggestions = useSuggestionsSnapshot();
  const storedTab = safeGetItem(LAST_TAB_KEY);
  const lastTab = storedTab === null ? undefined : pageForTabId(storedTab, cityhall);
  // A failed load keeps the tab, so its error and Retry stay reachable; the page about to open stays while it loads.
  const hasSuggestionProviders =
    (suggestions.snapshot?.providers.length ?? 0) > 0 ||
    suggestions.failed ||
    (suggestions.snapshot === null && (tab === "suggestions" || (!tab && lastTab === "suggestions")));
  // Seed empty rather than "default" so the initial
  // useEffect-gated loadSettings doesn't fire a wasted
  // fetchSettings("default") against a profile that may not exist.
  // Once fetchProfiles resolves the seed flips to the real default
  // profile (e.g. "main") and a single loadSettings fires. The
  // previous "default" seed caused two fetchSettings calls (one for
  // the placeholder and one for the resolved name), and the second
  // setSettings could race ahead of an optimistic user edit and
  // clobber it. See #1383 (profile-settings-isolation / settings-
  // tmux-* flakes).
  // Seed from the `?profile=` query (deep-link from the Profiles page) when
  // present, else empty (see the note above on why not "default").
  const [selectedProfile, setSelectedProfile] = useState(profile ?? "");
  const { settings: storedSettings, saving, error: saveError } = useProfileSettings(selectedProfile);
  const settings = storedSettings as SettingsResponse | null;
  // Bumped only on a user-initiated profile switch (the header picker), never
  // on the mount-time fetchProfiles resolution that flips selectedProfile from
  // its "" seed to the default. The content fieldset keys its remount on this
  // epoch (plus activeTab), so resolving the initial profile no longer remounts
  // mid-interaction and collapses a just-expanded "Advanced" fold. Genuine
  // profile switches still remount (reset folds, clear half-typed drafts, break
  // sibling-tab reconciliation), which is what user story #4 wants.
  const [profileEpoch, setProfileEpoch] = useState(0);
  const handleSelectProfile = useCallback(
    (next: string) => {
      setSelectedProfile(next);
      setProfileEpoch((e) => e + 1);
      // Keep ?profile= in sync so the URL stays shareable/refreshable.
      onSelectProfile?.(next);
    },
    [onSelectProfile],
  );
  const sidebar = useMemo(
    () => (cityhall ? CITYHALL_SIDEBAR : buildSidebar(hasSuggestionProviders)),
    [cityhall, hasSuggestionProviders],
  );
  const tabs = sidebar.filter((s): s is SidebarTab => s.kind === "tab");
  const allowedTab = (t: unknown): t is TabId => tabs.some((s) => s.id === t);
  // A hand-written row hit, revealed once its tab shows the row. Any later navigation drops it, so a row that renders
  // after its fetch can't be revealed over a newer choice.
  const [anchorRequest, setAnchorRequest] = useState<{ id: string; tab: TabId } | null>(null);
  // Whether the jump's own history entry has opened; any entry after it, Back to the same tab included, drops it.
  const [anchorEntryOpened, setAnchorEntryOpened] = useState(false);
  const [seenHistoryKey, setSeenHistoryKey] = useState(historyKey);
  const enteredAgain = seenHistoryKey !== historyKey && navigationType !== NavigationType.Replace;
  if (seenHistoryKey !== historyKey) {
    setSeenHistoryKey(historyKey);
    if (anchorRequest && !anchorEntryOpened) setAnchorEntryOpened(true);
    else if (anchorRequest) setAnchorRequest(null);
  }
  // No usable tab in the URL: mobile shows the section list, desktop reopens the last visited page, which a browser
  // may still hold under an earlier tab's id. That page is held until a navigation, so another window's pick doesn't
  // swap the page in use. Replaces (a Profile switch, the redirects) aren't navigations.
  const [held, setHeld] = useState<{ tab: string | null; page: TabId } | null>(null);
  const holding = held !== null && held.tab === tab && !enteredAgain;
  const usable = allowedTab(tab);
  const fallback: TabId = holding && allowedTab(held.page) ? held.page : allowedTab(lastTab) ? lastTab : "theme";
  if (usable && held) setHeld(null);
  else if (!usable && (held?.tab !== tab || held?.page !== fallback)) setHeld({ tab, page: fallback });
  const activeTab: TabId = usable ? tab : fallback;
  const showList = !usable;
  const onSelectTab = useCallback(
    (next: TabId, nextPlugin?: string) => {
      setAnchorRequest(null);
      safeSetItem(LAST_TAB_KEY, next);
      if (nextPlugin === undefined) selectTabRoute(next);
      else selectTabRoute(next, nextPlugin);
    },
    [selectTabRoute],
  );
  // A change of what's shown that bypasses onSelectTab (browser Back, a phone's back to the section list) drops a
  // request for another page. The list is its own view: under it the last tab still renders, hidden.
  const shownView = showList ? null : activeTab;
  const [revealView, setRevealView] = useState(shownView);
  if (revealView !== shownView) {
    setRevealView(shownView);
    if (anchorRequest && anchorRequest.tab !== shownView) setAnchorRequest(null);
  }
  const wideViewport = useIsWideViewport();
  // Under the phone's section list a wide screen still shows the last page.
  const pluginList = usePluginList(activeTab === "plugins" && (!showList || wideViewport));
  const plugins = pluginList.data?.plugins;
  const pluginId = activeTab === "plugins" ? routePlugin : null;
  const openPlugin = pluginId === null ? undefined : plugins?.find((p) => p.id === pluginId);
  // Empty until the list loads, unless the list this page was opened from named it.
  const pluginName = openPlugin?.name ?? subPage?.label ?? (plugins ? pluginId : "");
  const [profiles, setProfiles] = useState<ProfileInfo[]>([]);
  // The phone's section list shows a short value on some rows; each loads only while that list is on screen.
  const phoneList = showList && !wideViewport;
  const lastFocused = useRef<Element | null>(null);
  const sidebarRef = useRef<HTMLElement>(null);
  const sectionListRef = useRef<HTMLElement>(null);
  const hadSuggestionsTab = useRef(hasSuggestionProviders);
  // Withdrawing Suggestions removes its button or page; focus left there would fall to the body.
  useLayoutEffect(() => {
    const withdrawn = hadSuggestionsTab.current && !hasSuggestionProviders;
    hadSuggestionsTab.current = hasSuggestionProviders;
    if (!withdrawn || lastFocused.current?.isConnected !== false) return;
    if (document.activeElement && document.activeElement !== document.body) return;
    const nav = phoneList ? sectionListRef.current : sidebarRef.current;
    nav?.querySelector<HTMLElement>(`[data-settings-tab="${activeTab}"]`)?.focus();
  }, [hasSuggestionProviders, phoneList, activeTab]);
  const [deviceCount, setDeviceCount] = useState<number | null>(null);
  const [themeLabels, setThemeLabels] = useState<ReadonlyMap<string, string> | null>(null);
  useEffect(() => {
    if (!phoneList) return;
    let live = true;
    void fetchDevices().then((devices) => live && devices && setDeviceCount(devices.length));
    fetchThemes()
      .then((themes) => live && setThemeLabels(new Map(themes.map((t) => [t.name, t.label]))))
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [phoneList]);
  // Settings schema (single source of truth, #1692). The generic SchemaSection
  // renderer builds sandbox/worktree from this; empty until the one-shot fetch
  // resolves, at which point those tabs populate.
  const [schema, setSchema] = useState<SettingsFieldDescriptor[]>([]);
  const [schemaLoading, setSchemaLoading] = useState(true);
  const [schemaError, setSchemaError] = useState<string | null>(null);
  // Search indexes the curated schema in CityHall mode, so it cannot offer a
  // field whose tab is hidden (the jump would clamp back to Theme).
  // It also leaves out fields in a section the Daemon's platform hides, as their page does.
  const searchSchema = useMemo(
    () => (cityhall ? curateCityhallSchema(schema) : schema).filter((d) => fieldShownOn(d, daemonPlatform)),
    [cityhall, schema, daemonPlatform],
  );
  const profileScopedTabs = useMemo(() => profileScopedPages(schema), [schema]);
  // Set when a settings-search hit is chosen: switch to the hit's tab and ask
  // the matching SchemaSection to scroll the field into view and highlight it.
  // The nonce bumps on every jump so re-selecting the same field (or jumping to
  // an advanced field on the current tab) re-triggers the scroll and reopens
  // the Advanced fold via the content-subtree remount key.
  const [focusRequest, setFocusRequest] = useState<{ section: string; field: string; nonce: number } | null>(null);
  const handleSearchJump = useCallback(
    (hit: SettingsSearchHit) => {
      onSelectTab(hit.tab, hit.plugin);
      if (hit.kind === "setting") {
        setFocusRequest((prev) => ({ section: hit.section, field: hit.field, nonce: (prev?.nonce ?? 0) + 1 }));
      } else if (hit.kind === "row") {
        setAnchorRequest({ id: hit.anchor, tab: hit.tab });
        setAnchorEntryOpened(false);
      }
    },
    [onSelectTab],
  );
  // Only on the displayed page: a phone's section list can sit over the tab while its anchor is already mounted.
  useEffect(
    () => (anchorRequest && anchorRequest.tab === shownView ? revealSettingsAnchor(anchorRequest.id) : undefined),
    [anchorRequest, shownView],
  );

  // Deep link: once the schema loads, focus the `?field=` row if it is on the open tab.
  const [deepLinked, setDeepLinked] = useState<string | null>(null);
  if (!field && deepLinked) setDeepLinked(null);
  // Recorded only once found here: a redirect that keeps this page mounted brings the field's page later.
  if (field && field !== deepLinked && !schemaLoading && !schemaError) {
    const d = searchSchema.find(
      (x) =>
        `${x.section}.${x.field}` === field &&
        x.web_write.policy !== "local_only" &&
        tabOf(x) === activeTab &&
        (pluginIdOf(x.section) ?? null) === pluginId,
    );
    if (d) {
      setDeepLinked(field);
      setFocusRequest((prev) => ({ section: d.section, field: d.field, nonce: (prev?.nonce ?? 0) + 1 }));
    }
  }

  useEffect(() => {
    fetchProfiles().then((p) => {
      setProfiles(p);
      setSelectedProfile((current) => resolveSelectedProfile(current, p));
    });
  }, []);

  const loadSchema = useCallback(async () => {
    setSchemaLoading(true);
    setSchemaError(null);
    try {
      const s = await getSettingsSchema();
      if (!s) {
        setSchemaError("Failed to load settings schema.");
        return;
      }
      setSchema(s.map(describePluginField));
    } catch {
      setSchemaError("Failed to load settings schema.");
    } finally {
      setSchemaLoading(false);
    }
  }, []);

  // Quiet, so the page keeps what it shows until the new settings are in.
  const refreshSchema = useCallback(() => {
    void refreshSettingsSchema().then((s) => {
      if (!s) return;
      setSchema(s.map(describePluginField));
      setSchemaError(null);
    });
  }, []);

  useEffect(() => {
    const timer = setTimeout(() => {
      void loadSchema();
    }, 0);
    return () => clearTimeout(timer);
  }, [loadSchema]);

  // Follow `?profile=` when it changes after mount (e.g. a second deep-link
  // from the Profiles page while Settings stays mounted).
  if (profile && profile !== selectedProfile) {
    setSelectedProfile(profile);
  }

  const defaultProfile = profiles.find((p) => p.is_default)?.name ?? "default";

  // Reopening with "About" is local to this visit; "Got it" folds it again.
  const [foldedIntros, setFoldedIntros] = useState<ReadonlySet<SettingsIntroId>>(storedIntroFolds);
  // Until hydration settles, a new Device would show an intro the Daemon has folded.
  const [introsKnown, setIntrosKnown] = useState(isWebUiStateHydrated);
  // Intros the user acted on this visit; the Daemon's folds arriving late must not undo that.
  const touchedIntros = useRef(new Set<SettingsIntroId>());
  const foldIntro = (id: SettingsIntroId) => {
    touchedIntros.current.add(id);
    foldSettingsIntro(id, readOnly);
    setFoldedIntros((prev) => new Set(prev).add(id));
  };
  const reopenIntro = (id: SettingsIntroId) => {
    touchedIntros.current.add(id);
    setFoldedIntros((prev) => new Set([...prev].filter((f) => f !== id)));
  };
  // A Device landing straight on Settings can mount before the Daemon's folds arrive.
  useEffect(
    () =>
      onWebUiStateHydrated(() => {
        setIntrosKnown(true);
        setFoldedIntros((current) => {
          const next = storedIntroFolds();
          for (const id of touchedIntros.current) {
            if (current.has(id)) next.add(id);
            else next.delete(id);
          }
          return next;
        });
      }),
    [],
  );

  const handleSetDefault = async (name: string) => {
    const ok = await setDefaultProfile(name);
    if (ok) fetchProfiles().then(setProfiles);
  };

  const reloadSettings = useCallback(() => loadSettings(selectedProfile), [selectedProfile]);

  useEffect(() => {
    reloadSettings();
  }, [reloadSettings]);

  const [credentialSaves, setCredentialSaves] = useState(0);
  const [runtimeSaves, setRuntimeSaves] = useState(0);
  const runtime = runtimeStatusView(useRuntimeStatus(activeTab === "sandbox", runtimeSaves));
  const sendSave = useCallback(
    (section: string, field: string, value: unknown): Promise<boolean> => {
      if (!selectedProfile) return Promise.resolve(false);
      // CityHall denies the general save at its boundary; its curated trash
      // toggles are profile overrides with their own narrow endpoint.
      const send = (toSave: unknown) => {
        const patch = { [section]: { [field]: toSave } };
        return cityhall ? updateProfileSettings(selectedProfile, patch) : updateSettings(patch, selectedProfile);
      };
      // The login row, the runtime badge and the agents' providers re-read once the change is on the server: when the
      // save commits, or when a fetch confirms an uncertain one.
      const reread =
        section === "session" && AGENT_ROUTING_FIELDS.has(field)
          ? refreshAgents
          : section !== "sandbox"
            ? undefined
            : field === "shared_credential"
              ? () => setCredentialSaves((n) => n + 1)
              : field === "container_runtime"
                ? () => setRuntimeSaves((n) => n + 1)
                : undefined;
      return saveField(selectedProfile, section, field, value, send, 0, reread).then((ok) => {
        if (ok) reread?.();
        return ok;
      });
    },
    [selectedProfile, cityhall],
  );

  const session = settings?.session ?? {};
  const sectionValues = (section: string) =>
    ((settings as Record<string, unknown> | null)?.[section] ?? {}) as Record<string, unknown>;
  const sandbox = settings?.sandbox ?? {};
  const worktree = settings?.worktree ?? {};
  const web = settings?.web ?? {};

  // The theme name and color mode are global preferences, not
  // profile-overridable: write them through the dedicated non-elevated
  // /api/theme endpoint instead of the profile settings PATCH. Writing the
  // theme into a profile let a stale override shadow the global pick on every
  // Settings open/close (the empire->rose-pine flip). Profile-overridable rows
  // in the same tab (e.g. idle decay) still write to the selected profile.
  const saveThemeField = useCallback(
    (section: string, field: string, value: unknown): Promise<boolean> => {
      const overridable = schema.some((d) => d.section === section && d.field === field && d.profile_overridable);
      if (overridable) return sendSave(section, field, value);
      // The picker repaints on true, so an unconfirmed write counts only once a fetch shows it, and
      // a pick that a newer one has superseded neither saves nor repaints. The store resends a
      // write that stays unconfirmed; a resend that commits, or a later GET showing it saved,
      // repaints from here instead.
      const claim = claimThemeWrite(field);
      let outcome: SaveOutcome | undefined;
      let sends = 0;
      let repainted = false;
      const repaint = () => {
        if ((field !== "name" && field !== "web_name") || repainted || !isLatestThemeWrite(field, claim)) return;
        repainted = true;
        dispatchThemePickerChanged();
      };
      const send = async (): Promise<SaveOutcome> => {
        if (!isLatestThemeWrite(field, claim)) return "committed";
        const resend = sends++ > 0;
        outcome = await updateTheme({ [field]: value });
        if (resend && outcome === "committed") repaint();
        return outcome;
      };
      return saveField(selectedProfile, section, field, value, send, 0, repaint).then(async (ok) => {
        const saved =
          ok && (outcome === "committed" || (outcome === "uncertain" && (await confirmThemeWrite(field, value))));
        if (!saved || repainted || !isLatestThemeWrite(field, claim)) return false;
        repainted = true;
        return true;
      });
    },
    [schema, selectedProfile, sendSave],
  );

  const renderTabContent = () => {
    // Pages that render before settings load: hand-written ones, and mixed ones that guard their schema slot.
    const settingsFree = new Set<TabId>([
      "profiles",
      "notifications",
      "web-terminal",
      "security",
      "devices",
      "mcp-servers",
      "skills",
      "suggestions",
      "speech",
      "plugins",
      "usage-data",
      "cityhall",
      "logs",
      "layout",
    ]);
    if (!settings && !settingsFree.has(activeTab)) {
      return <div className="text-sm text-text-secondary">Loading settings...</div>;
    }

    // A schema section under its own heading. The heading carries "Needs restart" when most open rows need it.
    const titled = ({
      title,
      description,
      section,
      values,
      onlyFields,
      hideFields,
      advancedSubtitle,
      testId,
      loaded = true,
      guard = null,
    }: {
      title: string;
      description?: string;
      section: string;
      values: Record<string, unknown>;
      onlyFields?: readonly string[];
      hideFields?: readonly string[];
      advancedSubtitle?: string;
      testId?: string;
      /** False while the settings load: the heading shows, the rows wait. */
      loaded?: boolean;
      /** The schema's loading or error notice, shown in place of the rows. */
      guard?: ReactNode;
    }) => {
      const fields = visibleFields(schema, section, onlyFields, hideFields);
      const slug = `${section}-${title.replace(/\W+/g, "-")}`;
      const restartId = !guard && restartForAll(fields) ? `settings-restart-${slug}` : undefined;
      const sharedId = !guard && showProfilePicker && sharedForAll(fields) ? `settings-shared-${slug}` : undefined;
      return (
        <SettingsGroup
          title={title}
          description={description}
          restartId={restartId}
          sharedId={sharedId}
          testId={testId}
        >
          {guard ??
            (loaded && (
              <SchemaSection
                section={section}
                schema={schema}
                focusRequest={focusRequest}
                values={values}
                onSaveField={sendSave}
                onlyFields={onlyFields}
                hideFields={hideFields}
                advancedSubtitle={advancedSubtitle}
                restartAbove={restartId}
                sharedAbove={sharedId}
              />
            ))}
        </SettingsGroup>
      );
    };

    // The spinner/retry shown in place of a SchemaSection while the schema
    // loads or after it fails. Returns null once the schema is ready.
    const schemaGuard = () => {
      if (schemaLoading) {
        return <div className="text-sm text-text-secondary">Loading settings schema...</div>;
      }
      if (schemaError) {
        return (
          <div className="space-y-3">
            <div className="text-sm text-status-error">{schemaError}</div>
            <button
              type="button"
              onClick={() => void loadSchema()}
              className="rounded px-3 py-1 text-xs md:text-meta font-medium bg-surface-700 text-text-secondary hover:bg-surface-600 cursor-pointer"
            >
              Retry
            </button>
          </div>
        );
      }
      return null;
    };

    // Pure schema pages short-circuit on the guard. Mixed pages render their
    // non-schema rows regardless and guard only the schema slot, so a slow or
    // failed schema fetch never hides the default-profile selector, the push
    // block or the log viewer.
    const mixed = activeTab === "defaults" || activeTab === "notifications" || activeTab === "logs";
    if (SCHEMA_BACKED_TABS.has(activeTab) && !mixed) {
      const guard = schemaGuard();
      if (guard) return guard;
    }

    switch (activeTab) {
      case "profiles":
        return (
          <ProfilesSection
            readOnly={readOnly}
            onRenamed={onServerAboutRefresh}
            editTabs={profileScopedTabs}
            editTabsError={schemaError ? { message: schemaError, retry: () => void loadSchema() } : null}
          />
        );

      case "defaults": {
        const acp = settings?.acp ?? {};
        return (
          <div className="space-y-4">
            {/* Non-schema row: choosing the default profile is a profile-
                management action, not a config field. */}
            <div className={`${CARD} py-3`}>
              <SelectField
                label="Default profile"
                description="Profile used for new sessions"
                value={defaultProfile}
                onChange={(v) => handleSetDefault(v)}
                options={profiles.map((p) => ({ value: p.name, label: p.name }))}
              />
            </div>
            {schemaGuard() ?? (
              <>
                <SchemaSection
                  section="session"
                  schema={schema}
                  focusRequest={focusRequest}
                  values={session}
                  onSaveField={sendSave}
                  onlyFields={fieldsOnTab(schema, "session", "defaults")}
                  advancedSubtitle="Session-id polling and other session tuning."
                />
                <SettingsGroup
                  title="Structured view"
                  description="Defaults for Structured view sessions: which agent starts, how many workers run at once, how much history is replayed on reconnect, and the per-agent model, mode, and thinking defaults below. These apply when a session renders in the structured view instead of a raw terminal."
                >
                  <StructuredViewDisplaySettings />
                  <SchemaSection
                    section="acp"
                    schema={schema}
                    focusRequest={focusRequest}
                    values={acp}
                    onSaveField={sendSave}
                    onlyFields={fieldsOnTab(schema, "acp", "defaults")}
                    // The acp section mirrors three fields into serverAbout, which
                    // ToolCards and the composer read live; refresh it after any acp
                    // save so those surfaces pick up the change without a reload.
                    onAfterSave={() => onServerAboutRefresh()}
                    advancedSubtitle="Replay retention caps and daemon watchdog tuning. Touch only when triaging a specific failure mode."
                  />
                </SettingsGroup>
              </>
            )}
          </div>
        );
      }

      case "trash":
        return (
          <SchemaSection
            section="session"
            schema={schema}
            focusRequest={focusRequest}
            values={session}
            onSaveField={sendSave}
            onlyFields={TRASH_FIELDS}
          />
        );

      case "sandbox":
        return (
          <>
            <SandboxLoginStatusRow
              profile={selectedProfile || undefined}
              reloadKey={credentialSaves}
              readOnly={readOnly || cityhall}
            />
            <SchemaSection
              section="sandbox"
              schema={schema}
              focusRequest={focusRequest}
              values={sandbox}
              onSaveField={sendSave}
              advancedSubtitle="Resource limits, custom instructions, environment, volumes, and ports."
              beside={{
                container_runtime: runtime ? <RuntimeStatusBadge state={runtime.state} label={runtime.label} /> : null,
              }}
              notes={runtime?.hint ? { container_runtime: () => <RuntimeHintText hint={runtime.hint!} /> } : undefined}
            />
          </>
        );

      case "worktrees": {
        // Everyday worktree rows, then the two `session` rows the page shows, then the worktree Advanced fold.
        const worktreeFields = schema.filter((d) => d.section === "worktree");
        return (
          <div className="space-y-4">
            <SchemaSection
              section="worktree"
              schema={schema}
              focusRequest={focusRequest}
              values={worktree}
              onSaveField={sendSave}
              onlyFields={worktreeFields.filter((d) => !d.advanced).map((d) => d.field)}
              notes={WORKTREE_NOTES}
            />
            <SchemaSection
              section="session"
              schema={schema}
              focusRequest={focusRequest}
              values={session}
              onSaveField={sendSave}
              onlyFields={fieldsOnTab(schema, "session", "worktrees")}
            />
            <SchemaSection
              section="worktree"
              schema={schema}
              focusRequest={focusRequest}
              values={worktree}
              onSaveField={sendSave}
              onlyFields={worktreeFields.filter((d) => d.advanced).map((d) => d.field)}
              advancedSubtitle="Bare repositories, workspaces, submodules"
            />
          </div>
        );
      }

      case "theme":
        return (
          <div className="space-y-4">
            <SchemaSection
              section="theme"
              schema={schema}
              focusRequest={focusRequest}
              values={settings?.theme ?? {}}
              onSaveField={saveThemeField}
              onlyFields={fieldsOnTab(schema, "theme", "theme")}
              hideFields={cityhall ? CITYHALL_THEME_HIDDEN : undefined}
            />
            <FontSettings />
          </div>
        );

      case "layout":
        return (
          <div className="space-y-6">
            <div className="space-y-4">
              {schemaGuard() ??
                (settings &&
                  sectionsOnTab(schema, "layout").map((section) => (
                    <SchemaSection
                      key={section}
                      section={section}
                      schema={schema}
                      focusRequest={focusRequest}
                      values={sectionValues(section)}
                      onSaveField={sendSave}
                      onlyFields={fieldsOnTab(schema, section, "layout")}
                    />
                  )))}
              <PanelsSettings />
            </div>
            <SettingsGroup title="Diff">
              {settings ? (
                <div className={`${CARD} overflow-hidden`}>
                  <DiffSettings />
                </div>
              ) : (
                <div className="text-sm text-text-secondary">Loading settings...</div>
              )}
            </SettingsGroup>
          </div>
        );

      case "tmux":
        return (
          <SchemaSection
            section="tmux"
            schema={schema}
            focusRequest={focusRequest}
            values={settings?.tmux ?? {}}
            onSaveField={sendSave}
          />
        );

      case "idle-and-sleep": {
        const sessionHere = fieldsOnTab(schema, "session", "idle-and-sleep");
        return (
          <div className="space-y-6">
            <SettingsGroup title="Idle">
              <SchemaSection
                section="session"
                schema={schema}
                focusRequest={focusRequest}
                values={session}
                onSaveField={sendSave}
                onlyFields={sessionHere.filter((f) => !SLEEP_FIELDS.includes(f))}
              />
              <SchemaSection
                section="acp"
                schema={schema}
                focusRequest={focusRequest}
                values={settings?.acp ?? {}}
                onSaveField={sendSave}
                onlyFields={fieldsOnTab(schema, "acp", "idle-and-sleep")}
                onAfterSave={() => onServerAboutRefresh()}
              />
            </SettingsGroup>
            {titled({
              title: "Sleep",
              section: "session",
              values: session,
              onlyFields: sessionHere.filter((f) => SLEEP_FIELDS.includes(f)),
              advancedSubtitle: "When the computer may sleep again.",
            })}
            {/* Unknown until /api/about answers, so the section appears then rather than showing and vanishing. */}
            {sectionShownOn("idle-and-sleep", "systemd", daemonPlatform) &&
              titled({
                title: "Keep Sessions running",
                testId: "settings-keep-sessions-running",
                section: "systemd",
                values: settings?.systemd ?? {},
                advancedSubtitle: "The slice, and memory and process limits per Session.",
              })}
          </div>
        );
      }

      case "updates":
        return (
          <div className="space-y-6">
            <SchemaSection
              section="updates"
              schema={schema}
              focusRequest={focusRequest}
              values={settings?.updates ?? {}}
              onSaveField={sendSave}
            />
            {titled({ title: "Daemon", section: "serve", values: settings?.serve ?? {} })}
          </div>
        );

      case "usage-data":
        return <TelemetrySettings />;

      case "cityhall":
        return <CityHallSettings />;

      case "logs":
        return (
          <div className="space-y-6">
            {schemaGuard() ??
              (settings && (
                <SchemaSection
                  section="logging"
                  schema={schema}
                  focusRequest={focusRequest}
                  values={settings.logging ?? {}}
                  onSaveField={sendSave}
                  advancedSubtitle="Sink and rotation; some fields require restarting aoe to take effect."
                />
              ))}
            {/* A read-only Daemon keeps its log level visible but not its log output. */}
            {!readOnly && <LogsSettings />}
          </div>
        );

      case "plugins":
        return (
          <PluginsSettings
            list={pluginList}
            readOnly={cityhall}
            initialMarketplaceFilter={
              new URLSearchParams(window.location.search).get("marketplace") === "suggestions"
                ? "suggestions"
                : undefined
            }
            pluginId={pluginId}
            onOpenPlugin={(p) => onOpenPlugin?.(p.id, p.name)}
            onClosePlugin={() => onClosePlugin?.()}
            onPluginsChanged={() => {
              refreshSchema();
              refreshAgents();
            }}
            renderSettings={
              cityhall
                ? undefined
                : (id) =>
                    schemaGuard() ??
                    (schema.some((d) => pluginIdOf(d.section) === id) ? (
                      <PluginSettingsSection
                        pluginId={id}
                        schema={schema}
                        settings={settings}
                        onSaveField={sendSave}
                        focusRequest={focusRequest}
                      />
                    ) : null)
            }
          />
        );

      case "notifications": {
        // Browser-push controls render regardless of schema state; one guard stands in for both schema sections.
        const guard = schemaGuard();
        if (guard) {
          return (
            <div className="space-y-6">
              <NotificationSettings />
              {guard}
            </div>
          );
        }
        return (
          <div className="space-y-6">
            <NotificationSettings />
            {titled({
              title: "Server defaults",
              description: "What sends a push notification, for every browser.",
              section: "web",
              values: web,
              hideFields: [...fieldsOnTab(schema, "web", "layout"), ...fieldsOnTab(schema, "web", "web-terminal")],
              loaded: !!settings,
            })}
            {titled({ title: "Sounds", section: "sound", values: settings?.sound ?? {}, loaded: !!settings })}
          </div>
        );
      }

      case "web-terminal":
        return (
          <div className="space-y-6">
            <TerminalSettings />
            {titled({
              title: "Every browser",
              description: "Saved by AoE, so each browser you use shows the same.",
              section: "web",
              values: web,
              onlyFields: fieldsOnTab(schema, "web", "web-terminal"),
              loaded: !!settings,
              guard: schemaGuard(),
            })}
          </div>
        );
      case "security":
        return <SecuritySettings />;
      case "devices":
        return (
          <>
            <ConnectedDevices />
            <PasskeySettings />
          </>
        );
      case "mcp-servers":
        return (
          <div className="space-y-6">
            {!cityhall &&
              (schemaGuard() ??
                (settings ? (
                  <SchemaSection
                    section="mcp"
                    schema={schema}
                    focusRequest={focusRequest}
                    values={settings.mcp ?? {}}
                    onSaveField={sendSave}
                  />
                ) : (
                  <div className="text-sm text-text-secondary">Loading settings...</div>
                )))}
            <McpServers readOnly={cityhall} />
          </div>
        );
      case "skills":
        return <SkillsManager readOnly={readOnly || cityhall} />;
      case "speech":
        return <SpeechSetup readOnly={readOnly} />;
      case "suggestions":
        return (
          <SuggestionsSettings
            snapshot={suggestions.snapshot}
            failed={suggestions.failed}
            reload={suggestions.reload}
            readOnly={readOnly ?? false}
            onOpenSuggestions={onOpenSuggestions}
            presetFocus={presetFocus}
            pluginSettings={cityhall ? undefined : { schema, settings, onSaveField: sendSave, notice: schemaGuard() }}
          />
        );
    }
  };

  const currentTabLabel = tabs.find((t) => t.id === activeTab)?.label ?? "";
  const themeName = settings?.theme?.web_name || settings?.theme?.name;
  const listValues: Partial<Record<TabId, string>> = {
    theme: typeof themeName === "string" ? themeLabels?.get(themeName) : undefined,
    profiles: profiles.length > 0 ? String(profiles.length) : undefined,
    devices: deviceCount === null ? undefined : String(deviceCount),
  };
  // Intro ids are synced fold keys named after the tabs that first had them.
  const introTab = ({ worktrees: "worktree", defaults: "structured-view" } as Partial<Record<TabId, string>>)[
    activeTab
  ];
  const introCandidate = introTab ?? activeTab;
  const introId = introsKnown && pluginId === null && isSettingsIntroId(introCandidate) ? introCandidate : null;
  const introFolded = introId !== null && foldedIntros.has(introId);
  const showProfilePicker = !cityhall && profileScopedTabs.includes(activeTab);
  const showEveryProfile = !cityhall && showsEveryProfile(schema, activeTab);
  const pageIntro = settingsPage(activeTab).intro;

  return (
    // On a wide screen the nav and the page share the canvas; each section is one card of rows.
    <div
      className="flex-1 flex flex-col overflow-hidden bg-surface-900 md:bg-transparent"
      onFocus={(e) => (lastFocused.current = e.target)}
      // A window losing focus keeps document.activeElement, so that blur keeps the control.
      onBlur={(e) => {
        if (document.activeElement !== e.target) lastFocused.current = null;
      }}
    >
      <SettingsHeader
        onClose={onClose}
        saving={saving}
        saveError={saveError}
        schema={searchSchema}
        sidebar={sidebar}
        plugins={plugins}
        schemaLoading={schemaLoading}
        onSearchJump={handleSearchJump}
        onBackToList={showList ? undefined : pluginId !== null ? onClosePlugin : onShowList}
        sectionLabel={pluginId !== null ? (pluginName ?? "") : (!showList && subPage?.label) || currentTabLabel}
        backLabel={pluginId !== null ? "Back to Plugins" : !showList && subPage ? `Back to ${subPage.back}` : undefined}
      />
      {banner && <div className={`md:hidden mx-4 mb-3 ${PHONE_BANNER_CARD}`}>{banner}</div>}

      {/* Mobile: a grouped section list; picking one pushes its page. */}
      {showList && (
        <nav
          ref={sectionListRef}
          data-testid="settings-section-list"
          className="md:hidden flex-1 overflow-y-auto px-4 pt-1 pb-3"
          style={{ paddingBottom: "env(safe-area-inset-bottom)" }}
        >
          {groupSidebar(sidebar).map((group) => (
            <div key={group.label ?? "top"} className="mb-5">
              {group.label && (
                <div className="px-4 pb-2 text-[12px] md:text-meta font-semibold uppercase tracking-[0.06em] text-text-dim">
                  {group.label}
                </div>
              )}
              {/* One raised card per group, rows split by inset hairlines, as iOS groups a settings list. */}
              <div className="bg-surface-800 border border-surface-700/50 rounded-2xl shadow-md overflow-hidden">
                {group.tabs.map((item) => (
                  <button
                    key={item.id}
                    data-settings-tab={item.id}
                    onClick={() => onSelectTab(item.id)}
                    className="w-full flex items-center gap-3 min-h-12 px-4 text-[16px] text-left text-text-primary cursor-pointer active:bg-surface-700/60 [&:not(:last-child)]:shadow-[inset_0_-1px_0_color-mix(in_srgb,var(--color-surface-600)_45%,transparent)]"
                  >
                    {item.icon}
                    <span className="flex-1">{item.label}</span>
                    {listValues[item.id] && (
                      <span className="text-[15px] text-text-secondary">{listValues[item.id]}</span>
                    )}
                    <svg className="w-3.5 h-3.5 text-text-dim" viewBox="0 0 12 12" aria-hidden="true">
                      <path
                        d="M4.5 2l4.5 4-4.5 4"
                        stroke="currentColor"
                        strokeWidth="1.5"
                        fill="none"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                      />
                    </svg>
                  </button>
                ))}
              </div>
            </div>
          ))}
        </nav>
      )}

      <div className={`flex-1 min-h-0 ${showList ? "hidden md:flex" : "flex"}`}>
        {/* Side tabs (desktop only) */}
        {/* Styled as the session sidebar is: quiet captions, and the open section a filled pill. */}
        <nav ref={sidebarRef} className="hidden md:flex flex-col w-48 shrink-0 px-2 py-2 overflow-y-auto">
          {sidebar.map((item, i) =>
            item.kind === "divider" ? (
              <div
                key={item.label}
                className={`px-3 pb-1 text-[11px] md:text-meta font-semibold uppercase tracking-[0.06em] text-text-dim ${i > 0 ? "pt-4" : "pt-1"}`}
              >
                {item.label}
              </div>
            ) : (
              <button
                key={item.id}
                data-settings-tab={item.id}
                onClick={() => onSelectTab(item.id)}
                aria-current={activeTab === item.id ? "page" : undefined}
                className={`flex items-center gap-2 px-3 py-1.5 rounded-md text-[13px] md:text-body text-left cursor-pointer transition-colors ${
                  activeTab === item.id
                    ? "bg-surface-700/70 text-text-primary"
                    : "text-text-secondary hover:text-text-primary hover:bg-surface-800/60"
                }`}
              >
                {item.icon}
                {item.label}
              </button>
            ),
          )}
        </nav>

        {/* Content area. Owns its bottom home-indicator clearance now that the
            App root no longer reserves it (see index.css .safe-area-inset). */}
        <div className="flex-1 overflow-y-auto" style={{ paddingBottom: "env(safe-area-inset-bottom)" }}>
          {/* Skills renders its own two-pane layout and needs the full window width. Every other page is one
              column beside the nav, so a control stays near its label on a wide screen. */}
          <div
            data-testid="settings-page"
            className={
              activeTab === "skills"
                ? "p-4 md:p-6 space-y-5"
                : "p-4 md:px-8 md:py-8 lg:px-12 md:max-lg:max-w-[calc(760px+4rem)] lg:max-w-[calc(760px+6rem)] space-y-5"
            }
          >
            <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
              <div className="flex items-center gap-3">
                {/* A phone's header carries the section's name. */}
                {pluginId !== null ? (
                  <PluginHeading key={pluginId} name={pluginName ?? ""} onClose={onClosePlugin} />
                ) : (
                  <h2 className="max-md:hidden text-lg font-semibold text-text-primary">{currentTabLabel}</h2>
                )}
                {introId && introFolded && <SettingsIntroReopen onReopen={() => reopenIntro(introId)} />}
              </div>
              {showProfilePicker && (
                <div data-testid="settings-profile-picker">
                  <ProfileSelector
                    selectedProfile={selectedProfile}
                    onSelect={handleSelectProfile}
                    onRenamed={onServerAboutRefresh}
                  />
                </div>
              )}
              {showEveryProfile && (
                <div
                  data-testid="settings-every-profile"
                  className="flex flex-wrap items-center gap-x-2.5 gap-y-1 text-[13px]"
                >
                  <span className="inline-flex h-8 items-center gap-1.5 rounded-md border border-dashed border-surface-600 px-2.5 text-text-primary">
                    <Users className="h-3.5 w-3.5 text-text-secondary" aria-hidden />
                    Every Profile
                  </span>
                  <span className="text-text-secondary">{currentTabLabel} can't be customized per Profile.</span>
                </div>
              )}
            </div>
            {pageIntro && <p className="-mt-3 text-[13.5px] leading-normal text-text-secondary">{pageIntro}</p>}

            {introId && !introFolded && <SettingsIntro key={introId} id={introId} onFold={() => foldIntro(introId)} />}
            {/* Keying on tab + profileEpoch remounts the content subtree on a
                tab switch or a user-initiated profile switch, which resets every
                component-local <CollapsibleSection> "Advanced" fold back to
                collapsed (user story #4) and clears any half-typed field draft so
                it cannot blur-commit into the wrong profile. It also breaks React
                reconciliation between sibling tabs that share the same root
                element shape, e.g. sandbox and worktree both rendering <div
                className="space-y-4">. profileEpoch (not selectedProfile) is used
                so the mount-time fetchProfiles resolution that flips
                selectedProfile from its "" seed to the default does not remount
                mid-interaction and collapse a just-expanded fold. */}
            <fieldset
              key={`${activeTab}-${profileEpoch}-${focusRequest?.nonce ?? 0}`}
              disabled={offline}
              className="space-y-5 disabled:opacity-50 border-0 m-0 p-0 min-w-0"
            >
              <ProfilePageContext.Provider value={showProfilePicker}>{renderTabContent()}</ProfilePageContext.Provider>
            </fieldset>
            {/* Saved on this device, so it works offline too. */}
            {activeTab === "logs" && (
              <div className="pt-6">
                <LiveDebugSetting />
              </div>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
