/* eslint-disable react-refresh/only-export-components */
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { CARD, CAPTION, PHONE_BANNER_CARD } from "../lib/surfaces";

import { useServerDown } from "../lib/connectionState";
import { SandboxLoginStatusRow } from "./SandboxLoginDialog";
import { ConnectedDevices } from "./ConnectedDevices";
import { PasskeySettings } from "./PasskeySettings";
import { McpServers } from "./McpServers";
import { SkillsManager } from "./SkillsManager";
import { NotificationSettings } from "./NotificationSettings";
import { SecuritySettings } from "./SecuritySettings";
import { TerminalSettings } from "./TerminalSettings";
import { FontSettings } from "./settings/FontSettings";
import {
  fetchProfiles,
  getSettingsSchema,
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
import { SchemaSection } from "./settings/SchemaSection";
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
import { PluginSettingsSections } from "./settings/PluginSettingsSections";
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
import { tabOf, fieldsOnTab, type SettingsSearchHit } from "./settings/settingsSearchIndex";
import { groupSidebar, type SidebarItem, type SidebarTab } from "./settings/settingsSidebar";
import { revealSettingsAnchor } from "./settings/settingsSearchRows";
import { isTabId, type TabId } from "./settings/settingsTabs";

// What search shows and matches for each page, besides its label. Both sidebars read it through `page`.
const PAGE_SEARCH: Partial<Record<TabId, { blurb: string; keywords?: readonly string[] }>> = {
  theme: {
    blurb: "Colors for the Web dashboard and the terminal app.",
    keywords: ["dark mode", "light mode", "colour", "appearance"],
  },
  notifications: {
    blurb: "Which Session events alert you in this browser.",
    keywords: ["mute", "silence", "push", "alerts"],
  },
  terminal: { blurb: "How the terminal in the Web dashboard looks and types.", keywords: ["font", "web terminal"] },
  panels: { blurb: "Which side panels show next to a Session.", keywords: ["side panel"] },
  diff: { blurb: "How changes are shown in the diff panel.", keywords: ["changes"] },
  devices: {
    blurb: "Browsers and phones signed in to the Web dashboard.",
    keywords: ["phone", "browser", "sign out", "passkey"],
  },
  security: {
    blurb: "How you sign in to the Web dashboard, and what it lets you do.",
    keywords: ["remote", "tunnel", "password", "passphrase", "token", "auth"],
  },
  profiles: { blurb: "Separate sets of Sessions, Projects and settings." },
  session: { blurb: "How Sessions start, behave and get cleaned up.", keywords: ["trash", "idle"] },
  "structured-view": { blurb: "How Structured view Sessions start and behave.", keywords: ["acp"] },
  mcp: { blurb: "Extra tools your Agents can use.", keywords: ["tools"] },
  skills: { blurb: "Reusable instructions shared with your Agents." },
  suggestions: { blurb: "Sessions your suggestion plugins propose." },
  sandbox: {
    blurb: "Run Agents inside a container, away from your files.",
    keywords: ["container", "docker", "podman", "isolation"],
  },
  worktree: { blurb: "Give each Session its own copy of the branch.", keywords: ["git", "branch"] },
  tmux: { blurb: "How tmux behaves when you attach to a Session in a terminal." },
  systemd: { blurb: "Keep Sessions running across Daemon restarts on Linux.", keywords: ["linux", "service"] },
  sound: { blurb: "Sounds when a Session changes status.", keywords: ["mute", "audio"] },
  updates: { blurb: "When AoE checks for and installs updates.", keywords: ["version", "upgrade"] },
  telemetry: { blurb: "Share anonymous usage data, or don't.", keywords: ["usage data", "analytics", "privacy"] },
  logging: { blurb: "How much AoE writes to its log files.", keywords: ["log level", "debug"] },
  logs: { blurb: "Read recent log output." },
  plugins: { blurb: "Add features to AoE.", keywords: ["extensions", "marketplace"] },
  cityhall: { blurb: "Export your setup as one file that CityHall sets up each workspace from." },
};

function page(id: TabId, label: string, icon?: ReactNode): SidebarTab {
  return { kind: "tab", id, label, icon, ...PAGE_SEARCH[id] };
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

// Dashboard settings lead, since the web is where they apply; tabs that only
// tune the daemon, TUI, or host follow. Exported to test the order without the
// duplicated list and sidebar in the DOM.
export function buildSidebar(readOnly = false, suggestions = false): SidebarItem[] {
  const items: SidebarItem[] = [
    { kind: "divider", label: "Dashboard" },
    page("theme", "Theme"),
    page("notifications", "Notifications"),
    page("terminal", "Terminal"),
    page("panels", "Panels"),
    page("diff", "Diff"),
    page("devices", "Devices"),
    page("security", "Security"),
    { kind: "divider", label: "Sessions" },
    page("profiles", "Profiles", PROFILES_ICON),
    page("session", "Session"),
    page("structured-view", "Structured view"),
    page("mcp", "MCP servers"),
    page("skills", "Skills"),
    ...(suggestions ? [page("suggestions", "Suggestions")] : []),
    { kind: "divider", label: "Environment" },
    page("sandbox", "Sandbox"),
    page("worktree", "Worktree"),
    page("tmux", "Tmux"),
    page("systemd", "Systemd"),
    page("sound", "Sound"),
    { kind: "divider", label: "System" },
    page("updates", "Updates"),
    page("telemetry", "Telemetry"),
    page("logging", "Logging"),
    ...(readOnly ? [] : [page("logs", "Logs")]),
    page("plugins", "Plugins"),
    page("cityhall", "CityHall"),
  ];
  return items;
}

// CityHall client mode (#7): a curated, end-user-safe subset of Settings.
// Theme (trimmed of color-mode / idle-decay below), a Sessions tab reduced to
// the trash toggle, plus the display-only / consent tabs (MCP servers,
// Telemetry, Plugins). No Profiles, no advanced config.
const CITYHALL_SIDEBAR: SidebarItem[] = [
  page("theme", "Theme"),
  page("session", "Sessions"),
  page("mcp", "MCP servers"),
  page("telemetry", "Telemetry"),
  page("plugins", "Plugins"),
];
const CITYHALL_TAB_IDS = new Set<TabId>(["theme", "session", "mcp", "telemetry", "plugins"]);
// The only `session` fields the curated Sessions tab renders, and the `theme`
// fields it drops. Shared with `curateCityhallSchema` below so the search index
// and the rendered tabs cannot drift apart.
const CITYHALL_SESSION_FIELDS = ["delete_to_trash", "confirm_delete", "trash_retention_minutes"];
const CITYHALL_THEME_HIDDEN = ["color_mode", "idle_decay_minutes"];

// Fields the CityHall settings search may surface: only sections whose tab is in
// the curated sidebar, and within those only the fields the curated tabs
// actually render. Without this, search lists every advanced field (type "yolo"
// and the field appears with a badge naming a tab that is not in the sidebar),
// and jumping to a hit lands on Theme because `activeTab` silently clamps. #7.
export function curateCityhallSchema(schema: SettingsFieldDescriptor[]): SettingsFieldDescriptor[] {
  return schema.filter((d) => {
    const tab = tabOf(d);
    if (!tab || !CITYHALL_TAB_IDS.has(tab)) return false;
    if (d.section === "theme") return !CITYHALL_THEME_HIDDEN.includes(d.field);
    if (d.section === "session") return CITYHALL_SESSION_FIELDS.includes(d.field);
    // CityHall mounts no PluginSettingsSections, so a plugin field has no control to land on.
    if (d.section === "mcp" || d.section.startsWith("plugin:")) return false;
    return true;
  });
}

interface Props {
  /** The app's banners on a phone, under the page's header. */
  banner?: ReactNode;
  onClose: () => void;
  tab: string | null;
  onSelectTab: (tab: TabId | string) => void;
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
  /** CityHall client mode: curate Settings to the end-user-safe tabs (Theme,
   *  a trimmed Sessions tab, MCP servers, Telemetry, Plugins), drop the
   *  profile switcher, and hide the color-mode / idle-decay theme knobs. The
   *  advanced settings PATCH is closed server-side in this mode; theme and the
   *  surfaced fields write through their own endpoints. See #7. */
  cityhall?: boolean;
  /** Opens the full Suggested sessions view, optionally on its Dismissed filter. */
  onOpenSuggestions?: (dismissed: boolean) => void;
  /** Opens Settings > Suggestions on one kind's preset editor. */
  presetFocus?: PresetFocus;
  /** The history entry shown (the router location's key). A row hit's reveal belongs to the entry its jump opened. */
  historyKey?: string;
}

const LAST_TAB_KEY = "aoe-settings-last-tab";

// Tabs whose body is rendered (wholly or partly) by the schema-driven
// SchemaSection. They share one loading/error guard so a slow or failed
// `GET /api/settings/schema` shows a single spinner/retry instead of each
// section rendering empty. Tabs absent here are fully hand-written (diff,
// telemetry) or have no config body (terminal, security, devices).
const SCHEMA_BACKED_TABS = new Set<TabId>([
  "session",
  "sandbox",
  "worktree",
  "theme",
  "sound",
  "tmux",
  "systemd",
  "updates",
  "logging",
  "notifications",
  "structured-view",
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

const storedIntroFolds = () => new Set(SETTINGS_INTRO_IDS.filter(isSettingsIntroFolded));

export function SettingsView({
  banner,
  onClose,
  tab,
  onSelectTab: selectTabRoute,
  onShowList,
  onServerAboutRefresh,
  profile,
  onSelectProfile,
  field,
  readOnly,
  cityhall = false,
  onOpenSuggestions,
  presetFocus,
  historyKey,
}: Props) {
  const offline = useServerDown();
  const suggestions = useSuggestionsSnapshot();
  // A failed load keeps the tab, so its error and Retry stay reachable.
  const hasSuggestionProviders = (suggestions.snapshot?.providers.length ?? 0) > 0 || suggestions.failed;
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
    () => (cityhall ? CITYHALL_SIDEBAR : buildSidebar(readOnly, hasSuggestionProviders)),
    [cityhall, readOnly, hasSuggestionProviders],
  );
  const tabs = sidebar.filter((s): s is SidebarTab => s.kind === "tab");
  const allowedTab = (t: unknown): t is TabId =>
    isTabId(t) && (cityhall ? CITYHALL_TAB_IDS.has(t) : sidebar.some((s) => s.kind === "tab" && s.id === t));
  // No tab in the URL: mobile shows the section list, desktop reopens the last visited tab.
  const lastTab = safeGetItem(LAST_TAB_KEY);
  const activeTab: TabId = allowedTab(tab) ? tab : allowedTab(lastTab) ? lastTab : "theme";
  const showList = !allowedTab(tab);
  // A hand-written row hit, revealed once its tab shows the row. Any later navigation drops it, so a row that renders
  // after its fetch can't be revealed over a newer choice.
  const [anchorRequest, setAnchorRequest] = useState<{ id: string; tab: TabId } | null>(null);
  // Whether the jump's own history entry has opened; any entry after it, Back to the same tab included, drops it.
  const [anchorEntryOpened, setAnchorEntryOpened] = useState(false);
  const [seenHistoryKey, setSeenHistoryKey] = useState(historyKey);
  if (seenHistoryKey !== historyKey) {
    setSeenHistoryKey(historyKey);
    if (anchorRequest && !anchorEntryOpened) setAnchorEntryOpened(true);
    else if (anchorRequest) setAnchorRequest(null);
  }
  const onSelectTab = useCallback(
    (next: TabId) => {
      setAnchorRequest(null);
      safeSetItem(LAST_TAB_KEY, next);
      selectTabRoute(next);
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
  const [profiles, setProfiles] = useState<ProfileInfo[]>([]);
  // Settings schema (single source of truth, #1692). The generic SchemaSection
  // renderer builds sandbox/worktree from this; empty until the one-shot fetch
  // resolves, at which point those tabs populate.
  const [schema, setSchema] = useState<SettingsFieldDescriptor[]>([]);
  const [schemaLoading, setSchemaLoading] = useState(true);
  const [schemaError, setSchemaError] = useState<string | null>(null);
  // Search indexes the curated schema in CityHall mode, so it cannot offer a
  // field whose tab is hidden (the jump would clamp back to Theme).
  const searchSchema = useMemo(() => (cityhall ? curateCityhallSchema(schema) : schema), [cityhall, schema]);
  // Tabs holding a profile-overridable field; only these show the profile picker.
  const profileScopedTabs = useMemo(
    () =>
      new Set(
        schema
          .filter((d) => d.profile_overridable && d.web_write.policy !== "local_only")
          .map((d) => tabOf(d))
          .filter(Boolean),
      ),
    [schema],
  );
  // Set when a settings-search hit is chosen: switch to the hit's tab and ask
  // the matching SchemaSection to scroll the field into view and highlight it.
  // The nonce bumps on every jump so re-selecting the same field (or jumping to
  // an advanced field on the current tab) re-triggers the scroll and reopens
  // the Advanced fold via the content-subtree remount key.
  const [focusRequest, setFocusRequest] = useState<{ section: string; field: string; nonce: number } | null>(null);
  const handleSearchJump = useCallback(
    (hit: SettingsSearchHit) => {
      onSelectTab(hit.tab);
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
  if (field && field !== deepLinked && !schemaLoading && !schemaError) {
    setDeepLinked(field);
    const d = searchSchema.find(
      (x) => `${x.section}.${x.field}` === field && x.web_write.policy !== "local_only" && tabOf(x) === activeTab,
    );
    if (d) setFocusRequest((prev) => ({ section: d.section, field: d.field, nonce: (prev?.nonce ?? 0) + 1 }));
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
      setSchema(s);
    } catch {
      setSchemaError("Failed to load settings schema.");
    } finally {
      setSchemaLoading(false);
    }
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
  const sendSave = useCallback(
    (section: string, field: string, value: unknown): Promise<boolean> => {
      if (!selectedProfile) return Promise.resolve(false);
      const patch = { [section]: { [field]: value } };
      // CityHall denies the general save at its boundary; its curated trash
      // toggles are profile overrides with their own narrow endpoint.
      const send = () =>
        cityhall ? updateProfileSettings(selectedProfile, patch) : updateSettings(patch, selectedProfile);
      // The login row re-reads once the credential mode is on the server: when the save commits, or when a fetch confirms an uncertain one.
      const credential = section === "sandbox" && field === "shared_credential";
      const reread = () => setCredentialSaves((n) => n + 1);
      return saveField(selectedProfile, section, field, value, send, 0, credential ? reread : undefined).then((ok) => {
        if (ok && credential) reread();
        return ok;
      });
    },
    [selectedProfile, cityhall],
  );

  const session = settings?.session ?? {};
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
        if (field !== "name" || repainted || !isLatestThemeWrite(field, claim)) return;
        repainted = true;
        dispatchThemePickerChanged(typeof value === "string" && value ? value : undefined);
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
    if (
      !settings &&
      activeTab !== "profiles" &&
      activeTab !== "notifications" &&
      activeTab !== "terminal" &&
      activeTab !== "security" &&
      activeTab !== "devices" &&
      activeTab !== "structured-view" &&
      activeTab !== "mcp" &&
      activeTab !== "skills" &&
      activeTab !== "suggestions" &&
      activeTab !== "plugins" &&
      activeTab !== "telemetry" &&
      activeTab !== "cityhall" &&
      activeTab !== "logs" &&
      activeTab !== "panels"
    ) {
      return <div className="text-sm text-text-secondary">Loading settings...</div>;
    }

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

    // Pure schema tabs (whole body is one SchemaSection) short-circuit on the
    // guard. Mixed tabs (session, notifications) render their non-schema rows
    // regardless and guard only the SchemaSection slot, so a slow or failed
    // schema fetch never hides the default-profile selector or the push block.
    if (SCHEMA_BACKED_TABS.has(activeTab) && activeTab !== "session" && activeTab !== "notifications") {
      const guard = schemaGuard();
      if (guard) return guard;
    }

    switch (activeTab) {
      case "profiles":
        return <ProfilesSection readOnly={readOnly} onRenamed={onServerAboutRefresh} />;

      case "session":
        // CityHall mode reduces this tab to the trash-related options and
        // drops the default-profile selector (a profile-management action).
        if (cityhall) {
          return (
            <div className="space-y-4">
              {schemaGuard() ?? (
                <SchemaSection
                  section="session"
                  schema={schema}
                  focusRequest={focusRequest}
                  values={session}
                  onSaveField={sendSave}
                  onlyFields={CITYHALL_SESSION_FIELDS}
                />
              )}
            </div>
          );
        }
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
            {/* acp_defaults (Structured View Defaults) is now schema-driven via
                the acp-defaults custom widget, so it renders inside this
                SchemaSection alongside the rest of the session fields. The
                guard covers only the schema rows; the selector above always
                shows. */}
            {schemaGuard() ?? (
              <SchemaSection
                section="session"
                schema={schema}
                focusRequest={focusRequest}
                values={session}
                onSaveField={sendSave}
                advancedSubtitle="Idle auto-stop, sleep inhibit, session-id polling, and other session tuning."
              />
            )}
          </div>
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
            />
          </>
        );

      case "worktree":
        return (
          <SchemaSection
            section="worktree"
            schema={schema}
            focusRequest={focusRequest}
            values={worktree}
            onSaveField={sendSave}
            advancedSubtitle="Bare-repo and workspace path templates, branch cleanup, and submodules."
          />
        );

      case "theme":
        return (
          <div className="space-y-4">
            <SchemaSection
              section="theme"
              schema={schema}
              focusRequest={focusRequest}
              values={settings?.theme ?? {}}
              onSaveField={saveThemeField}
              hideFields={cityhall ? CITYHALL_THEME_HIDDEN : undefined}
            />
            <FontSettings />
          </div>
        );
      case "diff":
        return <DiffSettings />;
      case "panels":
        return (
          <div className="space-y-4">
            {schemaGuard() ??
              (settings && (
                <SchemaSection
                  section="web"
                  schema={schema}
                  focusRequest={focusRequest}
                  values={web}
                  onSaveField={sendSave}
                  onlyFields={fieldsOnTab(schema, "web", "panels")}
                />
              ))}
            <PanelsSettings />
          </div>
        );
      case "sound":
        return (
          <SchemaSection
            section="sound"
            schema={schema}
            focusRequest={focusRequest}
            values={settings?.sound ?? {}}
            onSaveField={sendSave}
          />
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
      case "systemd":
        return (
          <SchemaSection
            section="systemd"
            schema={schema}
            focusRequest={focusRequest}
            values={settings?.systemd ?? {}}
            onSaveField={sendSave}
            advancedSubtitle="Per-session memory and task limits."
          />
        );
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
            <div className="space-y-4">
              <h4 className={CAPTION}>Daemon</h4>
              <SchemaSection
                section="serve"
                schema={schema}
                focusRequest={focusRequest}
                values={settings?.serve ?? {}}
                onSaveField={sendSave}
              />
            </div>
          </div>
        );
      case "telemetry":
        return <TelemetrySettings />;
      case "cityhall":
        return <CityHallSettings />;
      case "logging":
        return (
          <div className="space-y-6">
            <SchemaSection
              section="logging"
              schema={schema}
              focusRequest={focusRequest}
              values={settings?.logging ?? {}}
              onSaveField={sendSave}
              advancedSubtitle="Sink and rotation; some fields require restarting aoe to take effect."
            />
            <LiveDebugSetting />
          </div>
        );
      case "logs":
        return <LogsSettings />;

      case "plugins":
        return (
          <div className="space-y-6">
            <PluginsSettings
              readOnly={cityhall}
              initialMarketplaceFilter={
                new URLSearchParams(window.location.search).get("marketplace") === "suggestions"
                  ? "suggestions"
                  : undefined
              }
            />
            {!cityhall &&
              (schemaGuard() ?? (
                <PluginSettingsSections
                  schema={schema}
                  settings={settings}
                  onSaveField={sendSave}
                  focusRequest={focusRequest}
                />
              ))}
          </div>
        );

      case "notifications":
        return (
          <div className="space-y-6">
            {/* Browser-push controls render regardless of schema state. */}
            <NotificationSettings />
            <div className="space-y-4">
              <div>
                <h4 className={CAPTION}>Server defaults</h4>
                <p className="px-1 -mt-1 text-[13px] md:text-body text-text-secondary">
                  Which session events send a push notification, for every browser.
                </p>
              </div>
              {schemaGuard() ??
                (settings && (
                  <SchemaSection
                    section="web"
                    schema={schema}
                    focusRequest={focusRequest}
                    values={web}
                    onSaveField={sendSave}
                    hideFields={[...fieldsOnTab(schema, "web", "panels"), ...fieldsOnTab(schema, "web", "terminal")]}
                  />
                ))}
            </div>
          </div>
        );

      case "terminal":
        return (
          <div className="space-y-6">
            <TerminalSettings />
            <div className="space-y-4">
              <div>
                <h3 className={CAPTION}>Every browser</h3>
                <p className="px-1 -mt-1 text-[13px] md:text-body text-text-secondary">
                  Saved by AoE, so each browser you use shows the same.
                </p>
              </div>
              {schemaGuard() ??
                (settings && (
                  <SchemaSection
                    section="web"
                    schema={schema}
                    focusRequest={focusRequest}
                    values={web}
                    onSaveField={sendSave}
                    onlyFields={fieldsOnTab(schema, "web", "terminal")}
                  />
                ))}
            </div>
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
      case "mcp":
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
      case "structured-view": {
        if (!settings) {
          return <div className="text-sm text-text-secondary">Loading settings...</div>;
        }
        const acp = settings.acp ?? {};
        return (
          <div className="space-y-4">
            <p className="text-meta text-text-secondary">
              Defaults for structured-view (ACP) sessions: which agent starts, how many workers run at once, how much
              history is replayed on reconnect, and the per-agent model, mode, and thinking defaults below. These apply
              when a session renders in the structured view instead of a raw terminal.
            </p>
            <StructuredViewDisplaySettings />
            <SchemaSection
              section="acp"
              schema={schema}
              focusRequest={focusRequest}
              values={acp}
              onSaveField={sendSave}
              // The acp section mirrors three fields into serverAbout, which
              // ToolCards and the composer read live; refresh it after any acp
              // save so those surfaces pick up the change without a reload.
              onAfterSave={() => onServerAboutRefresh()}
              advancedSubtitle="Replay retention caps and daemon watchdog tuning. Touch only when triaging a specific failure mode."
            />
          </div>
        );
      }
    }
  };

  const currentTabLabel = tabs.find((t) => t.id === activeTab)?.label ?? "";
  const introId = introsKnown && isSettingsIntroId(activeTab) ? activeTab : null;
  const introFolded = introId !== null && foldedIntros.has(introId);
  const showProfilePicker = !cityhall && profileScopedTabs.has(activeTab);

  return (
    // On a wide screen the nav sits on the canvas and the section in a card, as a Session's views do.
    <div className="flex-1 flex flex-col overflow-hidden bg-surface-900 md:bg-transparent">
      <SettingsHeader
        onClose={onClose}
        saving={saving}
        saveError={saveError}
        schema={searchSchema}
        sidebar={sidebar}
        schemaLoading={schemaLoading}
        onSearchJump={handleSearchJump}
        onBackToList={showList ? undefined : onShowList}
        sectionLabel={currentTabLabel}
      />
      {banner && <div className={`md:hidden mx-4 mb-3 ${PHONE_BANNER_CARD}`}>{banner}</div>}

      {/* Mobile: a grouped section list; picking one pushes its page. */}
      {showList && (
        <nav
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
                    onClick={() => onSelectTab(item.id)}
                    className="w-full flex items-center gap-3 min-h-12 px-4 text-[16px] text-left text-text-primary cursor-pointer active:bg-surface-700/60 [&:not(:last-child)]:shadow-[inset_0_-1px_0_color-mix(in_srgb,var(--color-surface-600)_45%,transparent)]"
                  >
                    {item.icon}
                    <span className="flex-1">{item.label}</span>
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
        <nav className="hidden md:flex flex-col w-48 shrink-0 px-2 py-2 overflow-y-auto">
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
        <div
          className="flex-1 overflow-y-auto md:mr-2 md:mb-2 md:rounded-xl md:border md:border-surface-700/45 md:bg-surface-900 md:shadow-md"
          style={{ paddingBottom: "env(safe-area-inset-bottom)" }}
        >
          {/* Skills renders its own two-pane layout and needs the full window
              width; every other tab keeps a generous but capped width so
              label-to-control gaps don't stretch across an ultrawide monitor. */}
          <div className={activeTab === "skills" ? "p-4 md:p-6 space-y-5" : "p-4 md:p-6 max-w-5xl mx-auto space-y-5"}>
            <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
              <div className="flex items-center gap-3">
                {/* A phone's header carries the section's name. */}
                <h2 className="max-md:hidden text-lg font-semibold text-text-primary">{currentTabLabel}</h2>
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
            </div>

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
              {renderTabContent()}
            </fieldset>
          </div>
        </div>
      </div>
    </div>
  );
}
