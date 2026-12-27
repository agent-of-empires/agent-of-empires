import { useEffect, useRef, useState } from "react";
import type { AgentInfo, ImportableSession, ProjectOverrides } from "../../../lib/types";
import { DirectoryBrowser } from "../../DirectoryBrowser";
import { hasFinePointer } from "../../../lib/platform";
import { useLatestRef } from "../../../hooks/useLatestRef";
import { ImportSessionPicker } from "./ImportSessionPicker";
import { ProjectSearchList } from "./ProjectSearchList";
import { useProjectPicker } from "./projectPicker";
import type { WizardData } from "../wizardReducer";
import { BUTTON_INLINE } from "../../../lib/surfaces";

type Tab = "recent" | "browse" | "import";

interface Props {
  profile: string | undefined;
  data: WizardData;
  onChange: (field: string, value: unknown) => void;
  initialTab?: Tab;
  /** Only used to offer agents on the import tab. */
  agents?: AgentInfo[];
  /** Called on every path selection with the saved project's overrides, `undefined` when the path is
   *  unregistered or has none, or `null` when the registry could not be loaded (unknown). */
  onSelectSavedProject?: (overrides: ProjectOverrides | undefined | null, path: string) => void;
  /** Called after any pick, so the wizard can return to its form. */
  onPicked?: () => void;
  /** Where the wizard hands focus back to on close; restoring it after a lazy load is not the user moving focus. */
  wizardOpener?: HTMLElement | null;
}

const TAB =
  "min-h-11 md:min-h-0 px-3 py-2 text-[15px] md:text-sm whitespace-nowrap cursor-pointer transition-colors border-b-2 -mb-px";
const TAB_ACTIVE = "border-brand-600 text-text-primary";
const TAB_IDLE = "border-transparent text-text-dim hover:text-text-secondary";

/** The wizard's project panel: recent and saved projects, browse, import, or scratch. */
export function ProjectStep({
  data,
  profile,
  onChange,
  initialTab,
  agents = [],
  onSelectSavedProject,
  onPicked,
  wizardOpener,
}: Props) {
  // Until a tab is picked, show Recent while loading or when there are picks, else Browse.
  const [manualTab, setManualTab] = useState<Tab | null>(initialTab ?? null);
  const { loading, error, retry, registryAvailable, saved, query, setQuery, filteredSaved, filteredRecent, hasPicks } =
    useProjectPicker(profile);
  const activeTab: Tab = manualTab ?? (!loading && !hasPicks ? "browse" : "recent");
  // Scratch is a pick, not a view: it reads as selected until another tab is opened.
  const scratchShown = data.scratch && manualTab === null;

  const searchRef = useRef<HTMLInputElement>(null);
  const filterRef = useRef<HTMLInputElement>(null);
  const importRef = useRef<HTMLSelectElement>(null);
  const opener = useRef(document.activeElement);
  const wizardOpenerRef = useLatestRef(wizardOpener);
  const tabFocusRequested = useRef(false);
  // The fields mount only once projects load: focus them then, unless the user moved focus since the panel opened.
  // A tab click is explicit intent, so it focuses once regardless.
  useEffect(() => {
    const requested = tabFocusRequested.current;
    tabFocusRequested.current = false;
    if (loading || !hasFinePointer()) return;
    const active = document.activeElement;
    if (
      !requested &&
      active &&
      active !== document.body &&
      active !== opener.current &&
      active !== wizardOpenerRef.current
    )
      return;
    (searchRef.current ?? filterRef.current ?? importRef.current)?.focus();
    // `manualTab` too: leaving Scratch for the tab already active is a click that changes no tab.
  }, [loading, activeTab, manualTab, wizardOpenerRef]);

  const normalizePath = (p: string) => p.replace(/\/+$/, "") || "/";

  const selectPath = (path: string) => {
    onChange("path", path);
    const matched = saved.find((project) => normalizePath(project.path) === normalizePath(path));
    // A failed registry request reports `null`: the overrides are unknown, which is not "none".
    onSelectSavedProject?.(registryAvailable ? matched?.overrides : null, path);
    onPicked?.();
  };

  // Import resumes through the ACP adapter the server reports for the row, so it needs the CLI,
  // that adapter, and the policy. A plugin-provided tool qualifies only where the host still
  // owns the adapter; a configured custom adapter never grants import.
  const importAgents = agents
    .filter((a) => a.kind !== "custom" && a.acp_capable && a.installed && a.acp_installed && a.acp_allowed !== false)
    .sort((a, b) => Number(!!b.default) - Number(!!a.default))
    .map((a) => a.name);

  const tabs: { id: Tab; label: string }[] = [
    ...(hasPicks ? [{ id: "recent" as Tab, label: "Recent" }] : []),
    { id: "browse", label: "Browse" },
    ...(importAgents.length > 0 ? [{ id: "import" as Tab, label: "Import session" }] : []),
  ];

  // Native imports resume in their host cwd, without worktrees, extra repos or a sandbox.
  const handleImportSelect = (s: ImportableSession, agent: string) => {
    onChange("scratch", false);
    onChange("path", s.cwd);
    onChange("tool", agent);
    onChange("useStructuredView", true);
    onChange("useWorktree", false);
    onChange("extraRepoPaths", []);
    onChange("repoBases", {});
    onChange("sandboxEnabled", false);
    onChange("attachExisting", false);
    onChange("importAcpSessionId", s.session_id);
    if (s.title) onChange("title", s.title.slice(0, 60));
    onChange("worktreeBranch", "");
    onChange("baseBranch", "");
    onPicked?.();
  };

  return (
    <div>
      {error && (
        <div
          role="alert"
          className="mb-4 rounded-lg border border-status-warning/40 bg-status-warning/5 px-3 py-2 text-[15px] md:text-sm text-text-secondary"
        >
          Projects could not be loaded. Browse and Scratch are still available.
          <button type="button" onClick={retry} className={`${BUTTON_INLINE} ml-2`}>
            Retry
          </button>
        </div>
      )}
      {!loading && (
        <div className="flex gap-1 mb-4 border-b border-surface-700/30 overflow-x-auto">
          {tabs.map((tab) => (
            <button
              key={tab.id}
              type="button"
              onClick={() => {
                if (tab.id === activeTab && !scratchShown) return;
                setManualTab(tab.id);
                tabFocusRequested.current = true;
              }}
              className={`${TAB} ${!scratchShown && activeTab === tab.id ? TAB_ACTIVE : TAB_IDLE}`}
            >
              {tab.label}
            </button>
          ))}
          <button
            type="button"
            aria-pressed={data.scratch}
            title="A new folder, deleted with the session"
            onClick={() => {
              onChange("scratch", true);
              onPicked?.();
            }}
            className={`${TAB} ${scratchShown ? TAB_ACTIVE : TAB_IDLE}`}
          >
            Scratch
          </button>
        </div>
      )}

      {loading && (
        <div className="animate-pulse space-y-2">
          {[...Array(3)].map((_, i) => (
            <div key={i} className="h-[60px] bg-surface-900 border border-surface-700/40 rounded-xl" />
          ))}
        </div>
      )}

      {!loading && activeTab === "recent" && hasPicks && (
        <ProjectSearchList
          query={query}
          onQueryChange={setQuery}
          filteredSaved={filteredSaved}
          filteredRecent={filteredRecent}
          isSelected={(path) => !data.scratch && data.path === path}
          onSelect={(path) => selectPath(path)}
          emptyMessage="No projects match that search. Try the Browse tab."
          inputRef={searchRef}
        />
      )}

      {!loading && activeTab === "browse" && <DirectoryBrowser onSelect={selectPath} inputRef={filterRef} />}

      {!loading &&
        activeTab === "import" &&
        importAgents.length > 0 &&
        (data.sandboxRequired ? (
          <p className="text-[15px] md:text-sm text-text-muted">
            Imported sessions run on the host, and <code>sandbox.required</code> is on in the global config.
          </p>
        ) : profile ? (
          <ImportSessionPicker
            agents={importAgents}
            profile={profile}
            onSelect={handleImportSelect}
            selectedSessionId={data.importAcpSessionId}
            selectRef={importRef}
          />
        ) : (
          <p className="text-[15px] md:text-sm text-text-muted">
            Resolve the server profile or select a profile to import a session.
          </p>
        ))}
    </div>
  );
}
