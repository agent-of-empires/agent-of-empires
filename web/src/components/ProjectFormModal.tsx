import { useEffect, useEffectEvent, useId, useLayoutEffect, useRef, useState } from "react";
import { shownModals, useFocusTrap } from "../hooks/useFocusTrap";
import { ChevronDown, ChevronRight } from "lucide-react";
import type { AgentInfo, McpAccessChoice, ProjectInfo } from "../lib/types";
import { createProject, fetchAgents, fetchSettings, projectTarget, updateProject } from "../lib/api";
import { MCP_ACCESS_HINT } from "../lib/mcpAccess";
import { globalDefaultLabel, moreOptionsSummary, type OverrideChoice } from "../lib/projectMoreOptions";
import { safeGetItem, safeSetItem } from "../lib/safeStorage";
import { DirectoryBrowser } from "./DirectoryBrowser";
import { McpToggles } from "./McpToggles";
import { type PluginSettingsDraft, ProjectPluginSettings } from "./ProjectPluginSettings";
import { hasFinePointer } from "../lib/platform";
import { BUTTON_SECONDARY, INPUT } from "../lib/surfaces";
import { CancelButton, ConfirmButton, Dialog } from "./Dialog";
import { FIELD_HINT, FIELD_LABEL, CHOICE, CHOICE_SELECTED } from "../lib/surfaces";

interface Props {
  profile: string;
  /** Editing preserves the registration identity and scope. */
  initial?: ProjectInfo | null;
  onClose: () => void;
  /** Refresh the registry before closing after a commit. */
  onSaved: () => void | Promise<void>;
  /** Why nothing can be saved right now. The draft stays. */
  blocked?: string;
}

const fieldClass = INPUT;
const lockedFieldClass = `${fieldClass} !text-text-secondary cursor-not-allowed`;
const labelClass = `${FIELD_LABEL} !mb-0`;
// DESIGN.md's scale: 8px from a label to its field, 16px between fields, 24px between groups.
const FIELD = "flex flex-col gap-2";
const GROUP = "flex flex-col gap-4";
const MORE_OPTIONS_ID = "project-form-more-options";
const MORE_OPTIONS_HEADING_ID = "project-form-more-options-heading";
const MORE_OPTIONS_SUMMARY_ID = "project-form-more-options-summary";
// One name for both states, holding the visible text of each; `aria-expanded` carries the state.
const MORE_OPTIONS_NAME = "More options for new sessions in this project";
// Per-browser view state: whether More options was left open, as New Session's fold remembers it.
const MORE_OPTIONS_KEY = "aoe-project-form-more-options";

interface GlobalDefaults {
  worktree?: boolean;
  container?: boolean;
  rename?: boolean;
}

const SCOPE_LABEL = { global: "Global (all profiles)", profile: "Profile-only" } as const;

const asBool = (v: unknown): boolean | undefined => (typeof v === "boolean" ? v : undefined);

export function ProjectFormModal({ initial, profile, onClose, onSaved, blocked }: Props) {
  const dialogRef = useRef<HTMLDivElement>(null);
  useFocusTrap(() => dialogRef.current, { restoreFocus: true });
  useLayoutEffect(() => {
    // Move focus into the dialog without bringing up the software keyboard.
    if (!hasFinePointer()) dialogRef.current?.focus();
  }, []);
  const pathId = useId();
  const isEdit = initial != null;
  const [path, setPath] = useState(initial?.path ?? "");
  const [name, setName] = useState(initial?.name ?? "");
  const [baseBranch, setBaseBranch] = useState(initial?.default_base_branch ?? "");
  const [scope, setScope] = useState<"global" | "profile">(initial?.scope ?? "global");
  const [allowOverride, setAllowOverride] = useState(false);
  const [showBrowser, setShowBrowser] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const overrideChoiceFrom = (v: boolean | undefined): OverrideChoice =>
    v === true ? "on" : v === false ? "off" : "inherit";
  const initialWorktreeChoice = overrideChoiceFrom(initial?.overrides?.worktree_enabled);
  const initialSmartRenameChoice = overrideChoiceFrom(initial?.overrides?.smart_rename);
  const initialSandboxChoice = overrideChoiceFrom(initial?.overrides?.sandbox_enabled);
  const [worktreeOverride, setWorktreeOverride] = useState<OverrideChoice>(initialWorktreeChoice);
  const [smartRenameOverride, setSmartRenameOverride] = useState<OverrideChoice>(initialSmartRenameChoice);
  const [sandboxOverride, setSandboxOverride] = useState<OverrideChoice>(initialSandboxChoice);
  const initialAccess: McpAccessChoice = initial?.overrides?.mcp_access ?? "inherit";
  const [accessOverride, setAccessOverride] = useState<McpAccessChoice>(initialAccess);
  const [pluginDraft, setPluginDraft] = useState<PluginSettingsDraft>({});
  const initialDefaultTool = initial?.overrides?.default_tool ?? "";
  const [defaultTool, setDefaultTool] = useState(initialDefaultTool);
  const [agents, setAgents] = useState<AgentInfo[] | null>(null);
  const defaultToolChanged = defaultTool !== initialDefaultTool;
  const defaultToolId = useId();

  useEffect(() => {
    let live = true;
    void fetchAgents(profile).then((list) => {
      if (live) setAgents(list ? list.filter((a) => a.kind === "custom" || a.installed) : null);
    });
    return () => {
      live = false;
    };
  }, [profile]);
  const [moreOpen, setMoreOpen] = useState(() => safeGetItem(MORE_OPTIONS_KEY) === "open");
  // Base branch takes focus only in a form that opens with More options already open: opening it here leaves
  // focus on the disclosure, so a second Space closes it again.
  const [focusBase, setFocusBase] = useState(moreOpen);
  const [globals, setGlobals] = useState<GlobalDefaults>({});

  useEffect(() => {
    let live = true;
    void fetchSettings(profile)
      .catch(() => null)
      .then((settings) => {
        if (!live || !settings) return;
        setGlobals({
          worktree: asBool(settings.worktree?.enabled),
          container: asBool(settings.sandbox?.enabled_by_default),
          rename: asBool(settings.session?.smart_rename),
        });
      });
    return () => {
      live = false;
    };
  }, [profile]);

  const toggleMore = () => {
    const next = !moreOpen;
    setMoreOpen(next);
    setFocusBase(false);
    safeSetItem(MORE_OPTIONS_KEY, next ? "open" : "closed");
  };

  const close = () => {
    if (submitting) return;
    onClose();
  };
  const dialogRef = useRef<HTMLDivElement>(null);
  // Closing hands focus back to whatever opened the form.
  useFocusTrap(() => dialogRef.current, { restoreFocus: true });

  const onEscape = useEffectEvent((e: KeyboardEvent) => {
    if (e.key !== "Escape" || e.isComposing) return;
    // A dialog or an open list above the form takes Escape itself.
    if (shownModals().at(-1) !== dialogRef.current) return;
    if (
      e.target instanceof Element &&
      e.target.closest('[data-owns-escape="open"], [aria-expanded="true"][data-owns-escape]')
    )
      return;
    // Kept from the app's shortcut, which would close what is behind the form.
    e.stopPropagation();
    if (!e.repeat) close();
  });
  useEffect(() => {
    // On window, so this runs before the app's capture listener on document.
    window.addEventListener("keydown", onEscape, true);
    return () => window.removeEventListener("keydown", onEscape, true);
  }, []);

  const handleSubmit = async () => {
    if (isEdit) {
      const toPatchValue = (c: OverrideChoice): boolean | null => (c === "inherit" ? null : c === "on");
      const overrides = {
        ...(worktreeOverride !== initialWorktreeChoice ? { worktree_enabled: toPatchValue(worktreeOverride) } : {}),
        ...(smartRenameOverride !== initialSmartRenameChoice
          ? { smart_rename: toPatchValue(smartRenameOverride) }
          : {}),
        ...(sandboxOverride !== initialSandboxChoice ? { sandbox_enabled: toPatchValue(sandboxOverride) } : {}),
        ...(defaultToolChanged ? { default_tool: defaultTool || null } : {}),
        ...(accessOverride !== initialAccess
          ? { mcp_access: accessOverride === "inherit" ? null : accessOverride }
          : {}),
        ...(Object.keys(pluginDraft).length > 0 ? { plugin_settings: pluginDraft } : {}),
      };
      const trimmedBaseBranch = baseBranch.trim();
      const patch = {
        ...(trimmedBaseBranch !== (initial.default_base_branch ?? "").trim()
          ? { default_base_branch: trimmedBaseBranch || null }
          : {}),
        ...(Object.keys(overrides).length > 0 ? { overrides } : {}),
      };
      if (Object.keys(patch).length === 0) {
        onClose();
        return;
      }
      setSubmitting(true);
      setError(null);
      const result = await updateProject(initial.path, projectTarget(initial.scope, profile), patch);
      if (!result.ok) {
        setSubmitting(false);
        setError(result.error || "Update failed");
        return;
      }
      await onSaved();
      onClose();
      return;
    }

    const trimmedPath = path.trim();
    if (!trimmedPath) return;
    setSubmitting(true);
    setError(null);
    const result = await createProject({
      path: trimmedPath,
      name: name.trim() || undefined,
      scope,
      profile,
      allow_override: allowOverride || undefined,
      default_base_branch: baseBranch.trim() || undefined,
      overrides: {
        worktree_enabled: worktreeOverride === "inherit" ? undefined : worktreeOverride === "on",
        smart_rename: smartRenameOverride === "inherit" ? undefined : smartRenameOverride === "on",
        sandbox_enabled: sandboxOverride === "inherit" ? undefined : sandboxOverride === "on",
        default_tool: defaultTool || undefined,
        mcp_access: accessOverride === "inherit" ? undefined : accessOverride,
        plugin_settings: Object.keys(pluginDraft).length > 0 ? pluginDraft : undefined,
      },
    });
    if (!result.ok) {
      setSubmitting(false);
      setError(result.error || "Add failed");
      return;
    }
    await onSaved();
    onClose();
  };

  return (
    <Dialog
      id="project-form-modal"
      rootRef={dialogRef}
      title={isEdit ? `Edit project '${initial.name}'` : "Add project"}
      describedBy={false}
      rootRef={dialogRef}
      rootTabIndex={-1}
      panelClassName="md:w-[32rem] md:max-h-[90vh]"
      onDismiss={close}
      footer={
        <>
          {isEdit && <span className="mr-auto text-sm text-text-secondary">Scope: {SCOPE_LABEL[scope]}</span>}
          <CancelButton onClick={close} disabled={submitting} />
          <ConfirmButton onClick={handleSubmit} disabled={(!isEdit && !path.trim()) || submitting || !!blocked}>
            {isEdit ? (submitting ? "Saving…" : "Save") : submitting ? "Adding…" : "Add"}
          </ConfirmButton>
        </>
      }
    >
      <div className="flex flex-col gap-6">
        {blocked && (
          <p role="status" className="text-[15px] md:text-sm text-status-warning-text">
            {blocked}
          </p>
        )}
        {error && (
          <div className="rounded-lg bg-status-error/10 p-3">
            <p className="text-[15px] md:text-sm text-status-error">{error}</p>
          </div>
        )}

        <div className={GROUP}>
          <div className={FIELD}>
            <label htmlFor={pathId} className={labelClass}>
              Path
            </label>
            {isEdit ? (
              <input
                id={pathId}
                type="text"
                value={path}
                disabled
                title="Path is fixed; remove and re-add the project to change it"
                className={`${lockedFieldClass} font-mono`}
              />
            ) : (
              <>
                <div className="flex gap-2">
                  <input
                    id={pathId}
                    type="text"
                    autoFocus={hasFinePointer()}
                    value={path}
                    onChange={(e) => setPath(e.target.value)}
                    placeholder="/path/to/repo"
                    className="flex-1 px-3 py-2 text-sm bg-surface-900 border border-surface-700/40 rounded-md text-text-primary placeholder:text-text-dim focus:outline-none focus:border-brand-600 font-mono"
                  />
                  <button
                    type="button"
                    onClick={() => setShowBrowser((b) => !b)}
                    className={`${BUTTON_SECONDARY} shrink-0`}
                  >
                    {showBrowser ? "Hide browser" : "Browse"}
                  </button>
                </div>
                {showBrowser && (
                  <DirectoryBrowser
                    onSelect={(p) => {
                      setPath(p);
                      setShowBrowser(false);
                    }}
                  />
                )}
              </>
            )}
          </div>

          <div className={FIELD}>
            <label className={labelClass}>Name</label>
            <input
              type="text"
              value={name}
              onChange={(e) => setName(e.target.value)}
              disabled={isEdit}
              placeholder={isEdit ? undefined : "defaults to directory name"}
              title={isEdit ? "Rename is not supported yet; remove and re-add to rename" : undefined}
              className={isEdit ? lockedFieldClass : fieldClass}
            />
          </div>

          {!isEdit && (
            <>
              <div className={FIELD}>
                <label className={labelClass}>Scope</label>
                <div className="flex gap-2">
                  {(["global", "profile"] as const).map((s) => (
                    <button
                      key={s}
                      type="button"
                      onClick={() => setScope(s)}
                      className={`${scope === s ? CHOICE_SELECTED : CHOICE} !w-auto max-md:flex-1 text-[15px] md:text-sm text-text-primary cursor-pointer`}
                    >
                      {SCOPE_LABEL[s]}
                    </button>
                  ))}
                </div>
              </div>

              <label className="flex items-start gap-2 cursor-pointer select-none">
                <input
                  type="checkbox"
                  checked={allowOverride}
                  onChange={(e) => setAllowOverride(e.target.checked)}
                  className="mt-0.5 cursor-pointer"
                />
                <span className="text-[15px] md:text-sm text-text-primary">
                  Allow override
                  <span className={`block mt-0.5 ${FIELD_HINT}`}>
                    Permit registering even if this path already exists in the other scope. The profile entry will
                    shadow the global one in merged views.
                  </span>
                </span>
              </label>
            </>
          )}
        </div>

        <div className={GROUP}>
          <button
            type="button"
            // Editing fixes Path and Name, so a folded More options is the first thing to change.
            autoFocus={isEdit && !moreOpen && hasFinePointer()}
            aria-label={MORE_OPTIONS_NAME}
            aria-expanded={moreOpen}
            // The group exists only while open.
            aria-controls={moreOpen ? MORE_OPTIONS_ID : undefined}
            aria-describedby={moreOpen ? undefined : MORE_OPTIONS_SUMMARY_ID}
            onClick={toggleMore}
            // At least 44px on a phone in both states (DESIGN.md).
            className={`flex w-full min-h-8 max-md:min-h-11 items-center gap-3 text-left cursor-pointer ${
              moreOpen
                ? "justify-between"
                : "rounded-md border border-surface-700/40 px-3 py-2 hover:border-surface-600"
            }`}
          >
            {moreOpen ? (
              <span id={MORE_OPTIONS_HEADING_ID} className="text-sm font-semibold text-text-primary">
                New sessions in this project
              </span>
            ) : (
              <>
                <span className="shrink-0 text-[15px] md:text-sm text-text-primary">More options</span>
                <span
                  id={MORE_OPTIONS_SUMMARY_ID}
                  className="min-w-0 flex-1 truncate text-right text-meta text-text-secondary"
                >
                  {moreOptionsSummary({
                    baseBranch,
                    worktree: worktreeOverride,
                    container: sandboxOverride,
                    rename: smartRenameOverride,
                    agent: defaultTool,
                    mcpAccess: accessOverride,
                  })}
                </span>
              </>
            )}
            {moreOpen ? (
              <ChevronDown aria-hidden className="h-4 w-4 shrink-0 text-text-dim" />
            ) : (
              <ChevronRight aria-hidden className="h-4 w-4 shrink-0 text-text-dim" />
            )}
          </button>

          {moreOpen && (
            <div id={MORE_OPTIONS_ID} role="group" aria-labelledby={MORE_OPTIONS_HEADING_ID} className={GROUP}>
              <div className={FIELD}>
                <label className={labelClass}>Base branch</label>
                <input
                  type="text"
                  autoFocus={isEdit && focusBase && hasFinePointer()}
                  value={baseBranch}
                  onChange={(e) => setBaseBranch(e.target.value)}
                  placeholder="Global default, then the repo's"
                  className={`${INPUT} font-mono`}
                />
                <p className={FIELD_HINT}>A branch picked for one session still wins.</p>
              </div>

              {(
                [
                  ["Worktree", worktreeOverride, setWorktreeOverride, globals.worktree],
                  ["Start in container", sandboxOverride, setSandboxOverride, globals.container],
                  ["Smart rename", smartRenameOverride, setSmartRenameOverride, globals.rename],
                ] as const
              ).map(([label, value, set, global]) => (
                <div key={label} className={FIELD}>
                  <label className={labelClass}>{label}</label>
                  <select value={value} onChange={(e) => set(e.target.value as OverrideChoice)} className={fieldClass}>
                    {/* A global project reaches every profile, each with its own default, so only a profile's can be named. */}
                    <option value="inherit">{globalDefaultLabel(scope === "global" ? undefined : global)}</option>
                    <option value="on">On</option>
                    <option value="off">Off</option>
                  </select>
                </div>
              ))}

              <div className={FIELD}>
                <label htmlFor={defaultToolId} className={labelClass}>
                  Default agent
                </label>
                <select
                  id={defaultToolId}
                  value={defaultTool}
                  onChange={(e) => setDefaultTool(e.target.value)}
                  className={fieldClass}
                >
                  <option value="">Use profile default</option>
                  {agents?.map((a) => (
                    <option key={a.name} value={a.name}>
                      {a.display_name}
                    </option>
                  ))}
                  {initialDefaultTool && !agents?.some((a) => a.name === initialDefaultTool) && (
                    <option value={initialDefaultTool}>
                      {agents ? `${initialDefaultTool} (not available)` : initialDefaultTool}
                    </option>
                  )}
                </select>
              </div>

              <div className={FIELD}>
                <label htmlFor="project-mcp-access" className={labelClass}>
                  How far a Session's aoe tools reach
                </label>
                <select
                  id="project-mcp-access"
                  value={accessOverride}
                  onChange={(e) => setAccessOverride(e.target.value as McpAccessChoice)}
                  className={fieldClass}
                >
                  <option value="inherit">Use the profile or global setting</option>
                  <option value="tree">Own tree</option>
                  <option value="profile">Whole profile</option>
                  <option value="full">Everything</option>
                </select>
                <p className={FIELD_HINT}>{MCP_ACCESS_HINT}</p>
              </div>
            </div>
          )}
        </div>

        <ProjectPluginSettings
          stored={initial?.overrides?.plugin_settings}
          draft={pluginDraft}
          onChange={setPluginDraft}
        />

        {/* These save as they are clicked, so they stop with the Save button. */}
        {isEdit && (
          <fieldset disabled={!!blocked} className="min-w-0">
            <McpToggles scope={{ layer: "project", project: initial.path, profile }} />
          </fieldset>
        )}
      </div>
    </Dialog>
  );
}
