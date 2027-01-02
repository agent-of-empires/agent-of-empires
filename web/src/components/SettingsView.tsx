/* eslint-disable react-refresh/only-export-components */
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { NavigationType } from "react-router-dom";
import { ChevronRight, Users } from "lucide-react";
import { CARD, PHONE_BANNER_CARD } from "../lib/surfaces";
import { EVERY_PROFILE_TAG, SettingsPageContext } from "../lib/settingRow";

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
  fetchSpeech,
  fetchProfiles,
  fetchThemes,
  getSettingsSchema,
  refreshSettingsSchema,
  setDefaultProfile,
  updateProfileSettings,
  updateSettings,
  updateTheme,
  type PluginListResponse,
  type PluginView,
  type SaveOutcome,
  type SettingsResponse,
} from "../lib/api";
import { claimThemeWrite, confirmThemeWrite, isLatestThemeWrite } from "../lib/themeWrites";
import { dispatchThemePickerChanged } from "../hooks/useResolvedTheme";
import { loadSettings, saveField, trackSave, useProfileSettings } from "../lib/settingsStore";
import type { ProfileInfo, SettingsFieldDescriptor } from "../lib/types";
import { SchemaSection } from "./settings/SchemaSection";
import { SettingsFolds, SettingsFoldsOutlet } from "./settings/SettingsFolds";
import { SettingsGroup } from "./settings/SettingsGroup";
import { SelectField } from "./settings/FormFields";
import { DiffSettings } from "./settings/DiffSettings";
import { PanelsSettings } from "./settings/PanelsSettings";
import { ThisApp } from "./settings/ThisApp";
import { TelemetrySettings } from "./settings/TelemetrySettings";
import { CityHallSettings } from "./settings/CityHallSettings";
import { PluginsSettings } from "./settings/PluginsSettings";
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
import { revealSettingsAnchor, SETTINGS_SEARCH_ROWS, SUGGEST_WORDS_ROW } from "./settings/settingsSearchRows";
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
  settingsPage,
  profileScopedPages,
  allWebOnly,
  showsEveryProfile,
  tabOf,
  type TabId,
  describePluginField,
  pluginIdOf,
} from "./settings/settingsRoutes";
import { RuntimeHintText, RuntimeStatusBadge } from "./settings/RuntimeStatus";
import { runtimeStatusView, useRuntimeStatus } from "./settings/sandboxRuntimeStatus";
import { usePluginList } from "./settings/pluginFlows";
import { usePluginUiGeneration, usePluginUiRegistryRevision } from "../lib/pluginUiContext";

function samePluginSettingsSource(current: PluginView, previous: PluginView | undefined): boolean {
  return (
    previous !== undefined &&
    current.version === previous.version &&
    current.revision === previous.revision &&
    current.source === previous.source &&
    current.enabled === previous.enabled &&
    current.granted === previous.granted &&
    current.needs_reapproval === previous.needs_reapproval &&
    !previous.withdrawn
  );
}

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
  "voice",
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
  const pluginList = usePluginList(false);
  const { reload: reloadPluginList, setData: setPluginList, retireRead: retirePluginRead } = pluginList;
  const registryRevision = usePluginUiRegistryRevision();
  const daemonGeneration = usePluginUiGeneration();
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
  /** Null while nothing is suggested, as with a cloud provider. */
  const [suggestedWords, setSuggestedWords] = useState<number | null>(null);
  const searchRows = useMemo(
    () => SETTINGS_SEARCH_ROWS.filter((row) => row !== SUGGEST_WORDS_ROW || suggestedWords !== null),
    [suggestedWords],
  );
  const countSuggestedWords = () =>
    void fetchSpeech().then((status) => {
      if (status && status !== "refused") setSuggestedWords(status.suggestions?.waiting ?? null);
    });
  useEffect(countSuggestedWords, []);
  const [deviceCount, setDeviceCount] = useState<number | null>(null);
  const [themeLabels, setThemeLabels] = useState<ReadonlyMap<string, string> | null>(null);
  const [wasPhoneList, setWasPhoneList] = useState(phoneList);
  if (wasPhoneList !== phoneList) {
    // Values belong to this list visit, not to the hidden Settings page.
    setWasPhoneList(phoneList);
    setDeviceCount(null);
    setThemeLabels(null);
  }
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
  const [schemaRead, setSchemaRead] = useState<{
    fields: SettingsFieldDescriptor[];
    list: PluginListResponse | null;
  } | null>(null);
  const [schemaError, setSchemaError] = useState<string | null>(null);
  const schemaLoading = schemaRead === null && schemaError === null;
  const schema = useMemo(() => {
    if (!schemaRead) return [];
    if (!plugins) return schemaRead.fields;
    const current = new Map(plugins.map((plugin) => [plugin.id, plugin]));
    const previous = new Map(schemaRead.list?.plugins.map((plugin) => [plugin.id, plugin]));
    return schemaRead.fields.filter((field) => {
      const id = pluginIdOf(field.section);
      if (id === undefined) return true;
      const plugin = current.get(id);
      return plugin && !plugin.withdrawn && samePluginSettingsSource(plugin, previous.get(id));
    });
  }, [schemaRead, plugins]);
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

  // List reads and writes retire both halves of any older refresh. Pair the schema
  // only with the list the loader actually accepted, never an overtaken response.
  const settingsRead = useRef(0);
  const schemaLoaded = useRef(false);
  const schemaRequested = useRef(false);
  const settingsMounted = useRef(false);
  const readSchema = useCallback(async (ticket: number, list: PluginListResponse | null, fresh: boolean) => {
    schemaRequested.current = true;
    try {
      const fields = await (fresh ? refreshSettingsSchema() : getSettingsSchema());
      if (ticket !== settingsRead.current) return;
      if (fields) {
        schemaLoaded.current = true;
        setSchemaRead({ fields: fields.map(describePluginField), list });
        setSchemaError(null);
      } else {
        setSchemaError("Failed to load settings schema.");
      }
    } catch {
      if (ticket === settingsRead.current) setSchemaError("Failed to load settings schema.");
    }
  }, []);

  const reloadSettingsPlugins = useCallback(
    async (fresh = true) => {
      if (!settingsMounted.current) return null;
      const ticket = ++settingsRead.current;
      setSchemaError(null);
      const list = await reloadPluginList();
      if (ticket !== settingsRead.current) return null;
      if (!list && schemaLoaded.current) {
        setSchemaError("Failed to refresh plugin settings.");
      } else {
        void readSchema(ticket, list, fresh);
      }
      return list;
    },
    [readSchema, reloadPluginList],
  );

  const commitSettingsPlugins = useCallback(
    (list: PluginListResponse, expected?: number) => {
      if (!settingsMounted.current || !setPluginList(list, expected)) return false;
      void readSchema(++settingsRead.current, list, true);
      return true;
    },
    [readSchema, setPluginList],
  );

  useLayoutEffect(() => {
    settingsMounted.current = true;
    const before = settingsRead.current;
    const timer = setTimeout(() => {
      if (settingsRead.current === before) {
        void reloadSettingsPlugins(schemaRequested.current || registryRevision !== 0 || daemonGeneration !== 0);
      }
    }, 0);
    return () => {
      clearTimeout(timer);
      settingsMounted.current = false;
      settingsRead.current += 1;
      retirePluginRead();
    };
  }, [daemonGeneration, registryRevision, reloadSettingsPlugins, retirePluginRead]);

  // Returning to Plugins still rereads installs made on older daemons that do not send a revision.
  const showingPlugins = activeTab === "plugins" && (!showList || wideViewport);
  const previouslyShowingPlugins = useRef(showingPlugins);
  useLayoutEffect(() => {
    const entering = showingPlugins && !previouslyShowingPlugins.current;
    previouslyShowingPlugins.current = showingPlugins;
    if (!entering) return;
    const before = settingsRead.current;
    const timer = setTimeout(() => {
      if (settingsRead.current === before) void reloadSettingsPlugins();
    }, 0);
    return () => clearTimeout(timer);
  }, [reloadSettingsPlugins, showingPlugins]);

  // Follow `?profile=` when it changes after mount (e.g. a second deep-link
  // from the Profiles page while Settings stays mounted).
  if (profile && profile !== selectedProfile) {
    setSelectedProfile(profile);
  }

  const defaultProfile = profiles.find((p) => p.is_default)?.name ?? "default";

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
      // The login row and the runtime badge re-read once the change is on the server: when the save commits, or when
      // a fetch confirms an uncertain one.
      const reread =
        section === "serve" && field === "enabled"
          ? reloadSettings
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
    [selectedProfile, cityhall, reloadSettings],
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

    const common = { schema, focusRequest, onSaveField: sendSave };

    // Only the first load replaces the section. A background failure leaves
    // the still-current fields visible and offers the same retry above them.
    const schemaGuard = () => {
      if (schemaLoading) {
        return <div className="text-sm text-text-secondary">Loading settings schema...</div>;
      }
      if (!schemaRead) return schemaRetry;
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
            editTabsError={
              !schemaRead && schemaError
                ? { message: schemaError, retry: () => void reloadSettingsPlugins(false) }
                : null
            }
          />
        );

      case "defaults": {
        const acp = settings?.acp ?? {};
        return (
          <div className="space-y-4">
            {/* Non-schema row: choosing the default profile is a profile-
                management action, not a config field. */}
            <SettingsGroup title="Profile" description="Which Profile new Sessions start in.">
              <div className={`${CARD} py-3`}>
                <SelectField
                  label="Default profile"
                  description="Profile used for new sessions"
                  value={defaultProfile}
                  onChange={(v) => handleSetDefault(v)}
                  options={profiles.map((p) => ({ value: p.name, label: p.name }))}
                />
              </div>
            </SettingsGroup>
            {schemaGuard() ?? (
              <>
                <SchemaSection
                  {...common}
                  title="Agent"
                  description="Which Agent a new Session starts, and how."
                  section="session"
                  values={session}
                  onlyFields={fieldsOnTab(schema, "session", "defaults")}
                />
                <SchemaSection
                  {...common}
                  title="Structured view"
                  description="Defaults for Structured view sessions: which agent starts, how many workers run at once, how much history is replayed on reconnect, and the per-agent model, mode, and thinking defaults below. These apply when a session renders in the structured view instead of a raw terminal."
                  before={<StructuredViewDisplaySettings />}
                  section="acp"
                  values={acp}
                  onlyFields={fieldsOnTab(schema, "acp", "defaults")}
                  onAfterSave={() => onServerAboutRefresh()}
                />
              </>
            )}
          </div>
        );
      }

      case "trash":
        return (
          <SchemaSection
            {...common}
            title="Deleted Sessions"
            description="What happens to a Session you delete."
            section="session"
            values={session}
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
              {...common}
              title="Containers"
              description="How each sandboxed Session's container is set up."
              section="sandbox"
              values={sandbox}
              beside={{
                container_runtime: runtime ? <RuntimeStatusBadge state={runtime.state} label={runtime.label} /> : null,
              }}
              notes={runtime?.hint ? { container_runtime: () => <RuntimeHintText hint={runtime.hint!} /> } : undefined}
            />
          </>
        );

      case "worktrees":
        return (
          <SchemaSection
            {...common}
            title="Worktrees"
            description="One branch and folder per Session."
            section="worktree"
            values={worktree}
            notes={WORKTREE_NOTES}
            also={[{ section: "session", values: session, onlyFields: fieldsOnTab(schema, "session", "worktrees") }]}
          />
        );

      case "theme":
        return (
          <div className="space-y-4">
            <SchemaSection
              {...common}
              title="Colors"
              description="Used by the Web dashboard and the terminal app."
              section="theme"
              values={settings?.theme ?? {}}
              onSaveField={saveThemeField}
              onlyFields={fieldsOnTab(schema, "theme", "theme")}
              hideFields={cityhall ? CITYHALL_THEME_HIDDEN : undefined}
            />
            <FontSettings />
          </div>
        );

      case "layout": {
        // The web section holds this page's panel switches (from the former Panels tab) and its sidebar count.
        const webFields = fieldsOnTab(schema, "web", "layout");
        const panels = webFields.filter((f) =>
          schema.some((d) => d.section === "web" && d.field === f && d.web_tab === "panels"),
        );
        const guard = schemaGuard();
        const loaded = !!settings;
        return (
          <>
            <SchemaSection
              {...common}
              title="Panels that open with a Session"
              description="Turn on to open these beside each Session."
              section="web"
              values={web}
              onlyFields={panels}
              loaded={loaded}
              guard={guard}
            />
            <SchemaSection
              {...common}
              title="Sidebar"
              description="The Session list on the left."
              section="web"
              values={web}
              onlyFields={webFields.filter((f) => !panels.includes(f))}
              also={[
                {
                  section: "theme",
                  values: sectionValues("theme"),
                  onlyFields: fieldsOnTab(schema, "theme", "layout"),
                },
              ]}
              loaded={loaded}
              guard={guard}
            />
            <SettingsGroup title="Files pane" description="The file browser beside a Session.">
              <PanelsSettings />
            </SettingsGroup>
            <SettingsGroup title="Diff" description="How changed files look in the diff panel.">
              {settings ? (
                <div className={`${CARD} overflow-hidden`}>
                  <DiffSettings />
                </div>
              ) : (
                <div className="text-sm text-text-secondary">Loading settings...</div>
              )}
            </SettingsGroup>
          </>
        );
      }

      case "tmux":
        return (
          <SchemaSection
            {...common}
            title="tmux"
            description="How AoE runs its tmux server."
            section="tmux"
            values={settings?.tmux ?? {}}
          />
        );

      case "idle-and-sleep": {
        const sessionHere = fieldsOnTab(schema, "session", "idle-and-sleep");
        return (
          <div className="space-y-6">
            <SchemaSection
              {...common}
              title="Idle"
              description="Stop Sessions you aren't using, to free memory."
              section="session"
              values={session}
              onlyFields={sessionHere.filter((f) => !SLEEP_FIELDS.includes(f))}
              also={[
                {
                  section: "acp",
                  values: settings?.acp ?? {},
                  onlyFields: fieldsOnTab(schema, "acp", "idle-and-sleep"),
                  onAfterSave: () => onServerAboutRefresh(),
                },
              ]}
            />
            <SchemaSection
              {...common}
              title="Sleep"
              description="Stop the computer sleeping while Agents work."
              section="session"
              values={session}
              onlyFields={sessionHere.filter((f) => SLEEP_FIELDS.includes(f))}
            />
            {/* Unknown until /api/about answers, so the section appears then rather than showing and vanishing. */}
            {sectionShownOn("idle-and-sleep", "systemd", daemonPlatform) && (
              <SchemaSection
                {...common}
                title="Keep Sessions running"
                description="Each Session in its own systemd scope."
                testId="settings-keep-sessions-running"
                section="systemd"
                values={settings?.systemd ?? {}}
              />
            )}
          </div>
        );
      }

      case "updates":
        return (
          <div className="space-y-6">
            <SchemaSection
              {...common}
              title="When a new version of AoE is out"
              description="For AoE itself. Plugins are below."
              section="updates"
              values={settings?.updates ?? {}}
              hideFields={["auto_update_plugins"]}
            />
            <SchemaSection
              {...common}
              title="Plugins"
              description="Installed plugins only."
              section="updates"
              values={settings?.updates ?? {}}
              onlyFields={["auto_update_plugins"]}
            />
            <SchemaSection
              {...common}
              title="Daemon"
              description="How AoE starts its Daemon in the background."
              section="serve"
              values={settings?.serve ?? {}}
            />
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
                  {...common}
                  title="What gets logged"
                  description="How much AoE writes to its log, and for which areas."
                  section="logging"
                  values={settings.logging ?? {}}
                />
              ))}
            <SettingsFoldsOutlet />
            {/* A read-only Daemon keeps its log level visible but not its log output. */}
            {!readOnly && <LogsSettings />}
          </div>
        );

      case "plugins":
        return (
          <PluginsSettings
            list={{ ...pluginList, reload: reloadSettingsPlugins, setData: commitSettingsPlugins }}
            readOnly={cityhall}
            initialMarketplaceFilter={
              new URLSearchParams(window.location.search).get("marketplace") === "suggestions"
                ? "suggestions"
                : undefined
            }
            pluginId={pluginId}
            onOpenPlugin={(p) => onOpenPlugin?.(p.id, p.name)}
            onClosePlugin={() => onClosePlugin?.()}
            renderSettings={
              cityhall
                ? undefined
                : (id) => {
                    const guard = schemaGuard();
                    return guard || schema.some((d) => pluginIdOf(d.section) === id) ? (
                      <PluginSettingsSection
                        pluginId={id}
                        schema={schema}
                        settings={settings}
                        onSaveField={sendSave}
                        focusRequest={focusRequest}
                        guard={guard}
                      />
                    ) : null;
                  }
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
            <SchemaSection
              {...common}
              title="Server defaults"
              description="What sends a push notification, for every browser."
              section="web"
              values={web}
              onlyFields={fieldsOnTab(schema, "web", "notifications")}
              loaded={!!settings}
            />
            <SchemaSection
              {...common}
              title="Sounds"
              description="A sound when a Session changes status."
              section="sound"
              values={settings?.sound ?? {}}
              loaded={!!settings}
            />
          </div>
        );
      }

      case "web-terminal":
        return (
          <div className="space-y-6">
            <TerminalSettings />
            <SchemaSection
              {...common}
              title="Every browser"
              description="Saved by AoE, so each browser you use shows the same."
              section="web"
              values={web}
              onlyFields={fieldsOnTab(schema, "web", "web-terminal")}
              loaded={!!settings}
              guard={schemaGuard()}
            />
          </div>
        );
      case "security":
        return (
          <>
            <SecuritySettings />
            <SchemaSection
              {...common}
              title="Servers"
              description="Other computers where you run AoE."
              section="web"
              values={web}
              onlyFields={fieldsOnTab(schema, "web", "security")}
              // Drawn by the servers row, so a jump to it goes there.
              hideFields={["server_name"]}
              focusRequest={
                focusRequest?.field === "server_name" ? { ...focusRequest, field: "servers" } : focusRequest
              }
              loaded={!!settings}
              guard={schemaGuard()}
            />
          </>
        );
      case "devices":
        return (
          <>
            <ConnectedDevices canAdd={!readOnly && !cityhall} />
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
                    {...common}
                    title="Built-in"
                    description="Come with AoE, or with a plugin you've installed."
                    section="mcp"
                    values={settings.mcp ?? {}}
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
        return (
          <SpeechSetup
            readOnly={readOnly}
            onSuggested={countSuggestedWords}
            showSuggested={anchorRequest?.id === SUGGEST_WORDS_ROW.id ? anchorRequest : null}
          />
        );
      case "voice":
        return (
          <SchemaSection
            {...common}
            title="Voice"
            description="Realtime voice sessions. Calls are not available yet."
            section="voice"
            values={settings?.voice ?? {}}
          />
        );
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
    speech: suggestedWords ? String(suggestedWords) : undefined,
  };
  const showProfilePicker = !cityhall && profileScopedTabs.includes(activeTab);
  const showEveryProfile = !cityhall && showsEveryProfile(searchSchema, activeTab);
  const allWeb = allWebOnly(searchSchema, activeTab);
  const pageIntro = pluginId === null ? settingsPage(activeTab).intro : undefined;
  const schemaRetry = schemaError && (
    <div className="space-y-3">
      <div className="text-sm text-status-error">{schemaError}</div>
      <button
        type="button"
        onClick={() => void reloadSettingsPlugins(schemaRead !== null)}
        className="rounded px-3 py-1 text-xs md:text-meta font-medium bg-surface-700 text-text-secondary hover:bg-surface-600 cursor-pointer"
      >
        Retry
      </button>
    </div>
  );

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
        searchRows={searchRows}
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
          <ThisApp />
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
          <ThisApp wide />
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
                {item.id === "speech" && listValues.speech && (
                  <span className="ml-auto text-meta tabular-nums text-text-secondary">
                    <span className="sr-only">, suggested words: </span>
                    {listValues.speech}
                  </span>
                )}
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
                    {EVERY_PROFILE_TAG}
                  </span>
                  <span className="text-text-secondary">{currentTabLabel} can't be customized per Profile.</span>
                </div>
              )}
            </div>
            {pageIntro && <p className="-mt-3 text-[13.5px] leading-normal text-text-secondary">{pageIntro}</p>}
            {schemaRead && schemaRetry}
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
              <SettingsPageContext.Provider
                value={{
                  profilePage: showProfilePicker,
                  allWeb,
                  readOnly,
                  trackSave: (save) => trackSave(selectedProfile, save),
                }}
              >
                <SettingsFolds>{renderTabContent()}</SettingsFolds>
              </SettingsPageContext.Provider>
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
