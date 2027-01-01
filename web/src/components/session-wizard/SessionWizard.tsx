import { useCallback, useEffect, useId, useMemo, useReducer, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import type {
  CreateFailure,
  CreateProgress,
  CreateSessionRequest,
  SessionResponse,
  CreationTrustFingerprint,
  GroupInfo,
  ProjectOverrides,
} from "../../lib/types";
import { setAgentNames } from "../../lib/agentDisplayName";
import {
  fetchProfileAgents,
  fetchGroups,
  fetchDockerStatus,
  fetchProfiles,
  fetchProjects,
  fetchSettings,
  createSession,
  approveAgentHooks,
  reviewCreationTrust,
  fetchCreateOrigin,
  fetchCreateProgress,
  CREATE_OUTCOME_UNKNOWN,
  fetchVolumeIgnoresPreview,
  fetchAgentExtensionOffer,
  decideAgentExtension,
  fetchIsGitRepo,
  markVolumeIgnoresGlobsAcknowledged,
  type VolumeIgnoresGlobPreview,
  type HooksNeedTrust,
} from "../../lib/api";
import type { AgentExtensionOffer } from "../../lib/types";
import { AgentExtensionDialog } from "./AgentExtensionDialog";
import { VolumeIgnoresGlobDialog } from "./VolumeIgnoresGlobDialog";
import { HooksTrustDialog } from "./HooksTrustDialog";
import { MissingAgentNotice } from "./MissingAgentNotice";
import { acpAdapterMissing, isAcpCapable, isAcpEligible, structuredAvailable } from "../../lib/acpCapableTools";
import { safeGetItem, safeSetItem } from "../../lib/safeStorage";
import { toastBus } from "../../lib/toastBus";
import {
  creatingSession,
  forgetCreatingSession,
  noteCreatingProgress,
  noteCreatingSession,
} from "../../lib/creatingSessions";
import { normalizeProjectPathKey, overridesForPath } from "../../lib/registeredProjects";
import {
  claimPendingCreate,
  isPendingCreateExpired,
  PENDING_CREATE_EXPIRED_MESSAGE,
  peekPendingCreate,
  registerPendingCreate,
  releasePendingCreate,
  resolvePendingCreate,
  retryBody,
  type PendingCreate,
} from "../../lib/pendingCreates";
import { newRandomId } from "../../lib/randomId";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { hasFinePointer } from "../../lib/platform";
import { useServerDown } from "../../lib/connectionState";
import { ProjectStep } from "./steps/ProjectStep";
import { ExtraReposPicker } from "./steps/ExtraReposPicker";
import { AgentPanel } from "./steps/AgentPanel";
import { WorktreePanel } from "./steps/WorktreePanel";
import { InfoPopover } from "./InfoPopover";
import { WorktreeInfo } from "./WorktreeInfo";
import { SandboxPanel } from "./steps/SandboxPanel";
import { ProfilePresetPicker } from "./steps/ProfilePresetPicker";
import { GroupCombobox } from "./steps/GroupCombobox";
import { CreateFailureBox } from "./CreateFailureBox";
import { failureFields, failureView, type FailureAction } from "./createFailureView";
import { FieldRow, NavRow, PanelHeader, ROW_INPUT, RowGroup, SegmentedRow, SwitchRow } from "./WizardRows";
import { MCP_ACCESS_SUMMARY } from "../../lib/mcpAccess";
import { LaunchFooter } from "./LaunchFooter";
import {
  agentMissing,
  agentsView,
  applyEdits,
  initialData,
  PROFILE_FIELDS,
  reducer,
  type WizardData,
} from "./wizardReducer";
import { loadDraft, saveDraft, settleDraft } from "./sessionDraft";
import { slugifyBranch } from "./sessionNames";
import { buildCreateRequest, launchEligible } from "./createRequest";
import { commandMapsFromSettings, EMPTY_COMMAND_MAPS, type CommandMaps } from "./commandMaps";
import { profileDefaults, type ProfileDefaults } from "./profileDefaults";
import { useSandboxImageRowStatus } from "./useSandboxImageRowStatus";
import { useLatestReader, useLatestRef } from "../../hooks/useLatestRef";
import {
  PULL_GATED_HINT,
  PULL_LATEST_HINT,
  pullChoiceRef,
  pullLatestChecked,
  pullLatestOffer,
} from "./pullLatestImage";
import { WaitForUpdateChoice } from "./WaitForUpdateChoice";
import { CopyCommand } from "../SandboxImageBanner";
import { notifySandboxImagePulled, notifySandboxImagePullStarted } from "../../lib/sandboxImageEvents";
import { BUTTON_INLINE, BUTTON_SECONDARY } from "../../lib/surfaces";
import { CloseButton, DialogHeader, ModalFrame } from "../Dialog";
import { DIALOG_BODY } from "../../lib/surfaces";

const LAST_USED_TOOL_KEY = "aoe-acp-last-tool";
const LAST_USED_INSTRUCTION_KEY = "aoe-new-session-last-instruction";

const MCP_ACCESS_LABEL: Record<WizardData["mcpAccess"], string> = {
  inherit: "Default",
  tree: "Tree",
  profile: "Profile wide",
  full: "Full",
};

// Path of the last launched session, seeded into a plain open: an absolute path, or
// LAST_PROJECT_SCRATCH so a user who works in Scratch isn't sent back to a project each time.
const LAST_USED_PROJECT_KEY = "aoe-new-session-last-project";
const LAST_PROJECT_SCRATCH = "scratch";

/** A prefill that turns on a setting the folded rows hold, so the user sees it before launching. */
function prefillSetsHiddenRow(prefill: WizardPrefill | undefined): boolean {
  if (!prefill) return false;
  return !!(prefill.yoloMode || prefill.sandboxEnabled || prefill.useSandbox || prefill.useWorktree || prefill.group);
}

// Validated against the loaded agents list, since another install may have written it.
function loadLastUsedTool(): string {
  return safeGetItem(LAST_USED_TOOL_KEY) || "";
}

export interface WizardPrefill {
  path?: string;
  tool?: string;
  yoloMode?: boolean;
  sandboxEnabled?: boolean;
  profile?: string;
  group?: string;
  initialTab?: "recent" | "browse";
  scratch?: boolean;
  /** The registered project's worktree override for `path`; `undefined` means none. */
  worktreeEnabled?: boolean;
  /** Kept over the profile's view default, as a direct edit would be. */
  useStructuredView?: boolean;
  /** A preset's worktree choice, kept over project and profile defaults like a direct edit. */
  useWorktree?: boolean;
  /** A preset's sandbox choice, kept over project and profile defaults like a direct edit. */
  useSandbox?: boolean;
  initialPrompt?: string;
  title?: string;
  /** Where a suggested session came from, shown as the "From" strip. */
  source?: {
    label: string;
    title: string;
    url: string;
    kindLabel?: string;
    /** Untrusted provider text; sent as `issue_text` only when the Issue text toggle is on. */
    text?: string;
    /** The Start that just failed, so the dialog says why. */
    failure?: { reason: string; hint?: string };
  };
  /** Set when a kind's preset produced `initialPrompt`. */
  template?: { providerId: string; criterion: string };
  /** Suggestion to link the created Session to. */
  suggestion?: { provider_id: string; id: string };
}

function initialWizardData(prefill: WizardPrefill | undefined, nameOnly: boolean): WizardData {
  // A name-only wizard's path is derived server-side, so it is never seeded.
  const lastProject = nameOnly ? "" : (safeGetItem(LAST_USED_PROJECT_KEY) ?? "");
  const base = {
    ...initialData,
    path: lastProject.startsWith("/") ? lastProject : "",
    scratch: lastProject === LAST_PROJECT_SCRATCH,
    tool: loadLastUsedTool(),
    baseTool: loadLastUsedTool(),
    rememberedTool: loadLastUsedTool(),
    customInstruction: safeGetItem(LAST_USED_INSTRUCTION_KEY) ?? "",
  };
  if (!prefill) return base;
  // A prefill without a path (group-only) keeps the remembered project; a tab-only one asks for one.
  const keepsLast = !prefill.path && !prefill.initialTab;
  const scratch = prefill.scratch ?? (keepsLast && base.scratch);
  return {
    ...base,
    path: scratch ? "" : prefill.path || (keepsLast ? base.path : ""),
    tool: prefill.tool || base.tool,
    baseTool: prefill.tool || base.tool,
    // A prefilled agent is a choice for this session; the project's own must not replace it.
    toolDirty: !!prefill.tool,
    yoloMode: prefill.yoloMode ?? false,
    sandboxEnabled: prefill.sandboxEnabled ?? false,
    profile: prefill.profile || "",
    group: prefill.group || "",
    // A name-only wizard shows no Prompt row, so a provider draft would be sent unseen.
    initialPrompt: nameOnly ? "" : (prefill.initialPrompt ?? ""),
    title: prefill.title ?? "",
    worktreeBranch: prefill.title ? slugifyBranch(prefill.title) : base.worktreeBranch,
    scratch,
    useWorktree: scratch ? false : (prefill.worktreeEnabled ?? base.useWorktree),
    // Seeded here rather than dispatched so APPLY_PROFILE_DEFAULTS cannot clobber it.
    projectWorktreeOverride: scratch ? undefined : prefill.worktreeEnabled,
    extraRepoPaths: scratch ? [] : base.extraRepoPaths,
    ...(prefill.useStructuredView !== undefined && {
      useStructuredView: prefill.useStructuredView,
      structuredViewDirty: true,
    }),
    ...(prefill.useWorktree !== undefined && !scratch && { useWorktree: prefill.useWorktree, worktreeDirty: true }),
    ...(prefill.useSandbox !== undefined && {
      sandboxEnabled: prefill.useSandbox,
      sandboxDirty: true,
    }),
  };
}

type Panel = "project" | "repos" | "profile" | "agent" | "worktree" | "sandbox";

const PANEL_TITLE: Record<Panel, string> = {
  project: "Project",
  repos: "Extra repos",
  profile: "Profile",
  agent: "Agent",
  worktree: "Worktree",
  sandbox: "Sandbox",
};

const PROJECT_FETCH_DELAY_MS = 300;
/** The agent-list project key of a scratch create; NUL can't occur in a path. */
const SCRATCH_PROJECT = "\0scratch";
const PROGRESS_POLL_MS = 700;
/** Misses in a row after which the closed form hands its create to the Session's own view. */
const BACKGROUND_POLL_MISSES = 5;
// The progress route 404s until the create registers, just after the request lands.
const REGISTER_RETRY_MS = 100;
// Misses past this many are a failure, not a registration race, and retry at the poll rate.
const REGISTER_RETRIES = 10;
// Retries after a dropped connection; the idempotency key makes them join the running create.
const NETWORK_RETRIES = 3;
const MAX_RETRY_DELAY_MS = 30_000;
const UNKNOWN_OUTCOME_ERROR =
  "Lost connection while creating. The session may still be created; Launch retries the same request.";
const AGENTS_UNAVAILABLE_ERROR = "Couldn't load the agent list, so Yolo mode can't be shown yet. Retrying…";
const profileMissingError = (profile: string) =>
  `The profile "${profile}" no longer exists. Choose another profile to launch.`;

/** One Launch. A form on Server default also keeps the Profile served when its request was built. */
interface LaunchAttempt {
  servedProfile: string | undefined;
}

const STALE_REQUEST_ERROR =
  "The server's Profile changed or is being checked, so nothing was sent. Check the form, then launch again.";
const CLOSED_BEFORE_SEND = "The New session form was closed before its launch was sent, so nothing was created.";

const REGISTRY_UNRESOLVED_ERROR =
  "Could not load this project's settings, so its sandbox and worktree defaults are unknown. Select the project again to retry.";

function waitUntilOnline(): Promise<void> {
  if (typeof navigator === "undefined" || navigator.onLine !== false) return Promise.resolve();
  return new Promise((resolve) => window.addEventListener("online", () => resolve(), { once: true }));
}

function waitUntilVisible(): Promise<void> {
  if (typeof document === "undefined" || document.visibilityState === "visible") return Promise.resolve();
  return new Promise((resolve) => {
    const onChange = () => {
      if (document.visibilityState !== "visible") return;
      document.removeEventListener("visibilitychange", onChange);
      resolve();
    };
    document.addEventListener("visibilitychange", onChange);
  });
}

/** Below these summary widths the lead (cue and status) leaves the image no room, so it takes its own line.
 *  The longest lead is 159px without a cue and 260px with one, plus about 64px for the image. */
const STACK_UNDER = {
  status: {
    row: "@max-[14rem]:flex-col",
    lead: "@max-[14rem]:whitespace-normal",
    sep: "@max-[14rem]:hidden",
  },
  cue: {
    row: "@max-[21rem]:flex-col",
    lead: "@max-[21rem]:whitespace-normal",
    sep: "@max-[21rem]:hidden",
  },
};

/** The failure cue and status stay whole and only the image truncates, so a narrow row still says what
 *  went wrong and whether to update. Sized by the summary's width, not the viewport. */
function SandboxImageSummary({ cue, status, image }: { cue: string | null; status: string | null; image: string }) {
  const stack = cue ? STACK_UNDER.cue : STACK_UNDER.status;
  return (
    <span className="@container block min-w-0">
      <span className={`flex min-w-0 ${stack.row}`}>
        {(cue || status) && (
          <span data-testid="sandbox-image-status" className={`shrink-0 whitespace-pre ${stack.lead}`}>
            {cue && <span className="text-status-error">{cue}</span>}
            {cue && status && " · "}
            {status}
            <span className={stack.sep}> · </span>
          </span>
        )}
        <span className="min-w-0 truncate">{image || "default image"}</span>
      </span>
    </span>
  );
}

/** Worktree row summary: branch name, attach mode and base. */
function worktreeSummary(data: WizardData): string {
  const name = data.worktreeBranch.trim() || "auto";
  if (data.attachExisting) return `${name}, existing branch`;
  const branch = data.baseBranch.trim() ? `${name}, new from ${data.baseBranch.trim()}` : `${name}, new branch`;
  return data.useWorkspace || data.extraRepoPaths.length > 0 ? `${branch}, workspace` : branch;
}

const basename = (path: string) => path.replace(/\/+$/, "").split("/").pop() || path;

/** A refused create and the form that sent it, to reopen the wizard on its failure box. */
export interface WizardRestore {
  data: WizardData;
  failure: CreateFailure;
  /** The create's last progress snapshot, for a failed hook's output tail. */
  progress?: CreateProgress | null;
  suggestion?: WizardPrefill["suggestion"];
  /** The source text the Issue text switch offers; the reopened wizard has no prefill to read it from. */
  issueText?: string;
  /** The failed create was a Create without setup, which Allow and launch resends. */
  skipOnCreate?: boolean;
  /** Whether the form it came from sent its prompt in either view, as a suggestion's does. */
  promptShown?: boolean;
}

interface Props {
  onClose: () => void;
  /** The element focused before the wizard opened, when something above a lazy boundary captured it. */
  opener?: HTMLElement | null;
  /** Opens a Settings tab in the app, on `field` when given; the wizard closes first. */
  onOpenSettingsTab: (tab: string, field?: string) => void;
  onCreated: (session?: SessionResponse) => void;
  /** The Daemon accepted the create and its Session exists: open it and close the wizard, which then
   *  reports the outcome through `onCreatedInBackground` or a failure toast. */
  onOpenCreating?: (sessionId: string) => void;
  /** A create that outlived the wizard finished. */
  onCreatedInBackground?: (session?: SessionResponse) => void;
  /** Reopens the wizard on a background create's failure, from its toast. */
  onReopenFailure?: (restore: WizardRestore) => boolean | void;
  /** Opens on this failure and form instead of the prefill and profile defaults. */
  restore?: WizardRestore;
  prefill?: WizardPrefill;
  /** Authority for implicit reads; the machine default is not the served profile. */
  servedProfile?: string;
  /** Set while a Daemon change leaves `servedProfile` unconfirmed: an implicit create could go to another one. */
  servedProfileCheck?: "checking" | "failed";
  onRetryServedProfile?: () => Promise<void>;
  /** CityHall client mode: only a title is asked; the server derives the rest. */
  nameOnly?: boolean;
  /** Opens the preset that produced the prefilled fields for editing. */
  onEditPreset?: (preset: NonNullable<WizardPrefill["template"]>) => void;
}

const NO_GROUPS: GroupInfo[] = [];

/** The rows a first session can leave at their defaults, folded under one toggle. */
function MoreOptions({
  open,
  onToggle,
  summary,
  children,
}: {
  open: boolean;
  onToggle: () => void;
  /** The folded settings that are on, so a hidden choice is never a surprise. */
  summary: string;
  children: ReactNode;
}) {
  const id = useId();
  return (
    <div>
      <button
        type="button"
        data-testid="wizard-more-options"
        aria-expanded={open}
        aria-controls={open ? id : undefined}
        onClick={onToggle}
        className="flex w-full min-h-11 md:min-h-8 items-center gap-2 px-1 text-left text-[15px] md:text-sm text-text-secondary hover:text-text-primary cursor-pointer transition-colors"
      >
        <svg className={`w-3 h-3 shrink-0 ${open ? "rotate-90" : ""}`} viewBox="0 0 12 12" aria-hidden="true">
          <path
            d="M4.5 2l4.5 4-4.5 4"
            stroke="currentColor"
            strokeWidth="1.5"
            fill="none"
            strokeLinecap="round"
            strokeLinejoin="round"
          />
        </svg>
        <span className="shrink-0">More options</span>
        {!open && summary && <span className="min-w-0 truncate text-meta text-text-secondary">{summary}</span>}
      </button>
      {open && (
        <div id={id} className="mt-2 space-y-3">
          {children}
        </div>
      )}
    </div>
  );
}

function SourceStrip({ source }: { source: NonNullable<WizardPrefill["source"]> }) {
  return (
    <div
      data-testid="wizard-source"
      className="flex flex-wrap items-center gap-2 rounded-md border border-surface-700/60 bg-surface-900 px-2.5 py-2 text-xs md:text-meta text-text-secondary"
    >
      <span className="font-mono font-medium">{source.label}</span>
      <span className="min-w-[200px] flex-1 text-text-primary">{source.title}</span>
      <span className="text-meta text-text-secondary">issue text not included</span>
      {/^https?:\/\//i.test(source.url) && (
        <a href={source.url} target="_blank" rel="noreferrer" className="text-brand-500 hover:underline">
          Open &#8599;
        </a>
      )}
      {source.failure && (
        <p data-testid="wizard-source-failure" className="w-full text-status-error">
          Couldn&apos;t start: {source.failure.reason}.{source.failure.hint ? ` ${source.failure.hint}` : ""}
        </p>
      )}
    </div>
  );
}

export function SessionWizard({
  onClose,
  opener,
  onOpenSettingsTab,
  onCreated,
  onOpenCreating,
  onCreatedInBackground,
  onReopenFailure,
  restore,
  prefill: openedWith,
  servedProfile,
  servedProfileCheck,
  onRetryServedProfile,
  nameOnly = false,
  onEditPreset,
}: Props) {
  // The form is seeded once, so a later prefill (a slow Start with changes) must not swap its provenance.
  const [prefill] = useState(openedWith);
  const issueText = prefill?.source?.text ?? restore?.issueText;
  // A suggestion's prompt shows in either view; a plain form offers a First message only in Structured view.
  const [showPrompt] = useState(
    () =>
      !nameOnly &&
      (restore
        ? (restore.promptShown ?? !!restore.suggestion)
        : !!(prefill?.initialPrompt || prefill?.source || prefill?.template)),
  );
  // Only a plain open keeps a draft: a suggestion, a reopened failure or CityHall's form has its own content.
  const [plain] = useState(() => !prefill && !restore && !nameOnly);
  const [{ edits: draft, raw: loadedDraft }] = useState(() => (plain ? loadDraft() : { edits: [], raw: null }));
  const editedRef = useRef(new Set(draft.map(([field]) => field)));
  // A restored draft closed untouched leaves storage alone: another tab may have saved a newer one.
  const touchedRef = useRef(false);
  // The stored draft this form restored or saved; only that one is its to drop.
  const ownDraftRef = useRef(loadedDraft);
  const draftDoneRef = useRef(false);
  const [state, dispatch] = useReducer(reducer, {
    data: restore?.data ?? applyEdits(initialWizardData(prefill, nameOnly), draft),
    servedProfile: servedProfile ?? "",
    isSubmitting: false,
    error: null,
    failure: restore?.failure ?? null,
    agents: [],
    agentsStatus: "loading",
    agentsFor: null,
    agentsProject: null,
    groups: [],
    groupsFor: null,
    profiles: [],
    dockerAvailable: false,
    dockerRuntimeName: null,
    dockerChecked: false,
  });

  const [panel, setPanel] = useState<Panel | null>(null);
  const [moreOpen, setMoreOpen] = useState(() => !restore && prefillSetsHiddenRow(prefill));
  const toggleMore = () => setMoreOpen(!moreOpen);
  const [hiddenRowNeeded, setHiddenRowNeeded] = useState(false);
  // A Retry found the Container runtime still down after a sandbox_unavailable failure.
  const [runtimeDown, setRuntimeDown] = useState(false);
  const [rechecking, setRechecking] = useState(false);
  const panelRef = useRef<HTMLDivElement>(null);
  const closeRef = useRef<HTMLButtonElement>(null);
  useFocusTrap(() => panelRef.current, { restoreFocus: true, opener });
  // A fine pointer's fields focus themselves; a coarse one starts on Close, which opens no keyboard.
  useEffect(() => {
    if (!hasFinePointer() && !panelRef.current?.contains(document.activeElement)) closeRef.current?.focus();
  }, []);
  const pullLatestRef = useRef<HTMLDivElement>(null);
  const projectRowRef = useRef<HTMLButtonElement>(null);
  const messageRef = useRef<HTMLTextAreaElement>(null);
  const messageFocusTried = useRef(false);
  const agentRowRef = useRef<HTMLButtonElement>(null);
  // Read as the field unmounts, while it can still hold focus.
  const messageHadFocus = useRef(false);
  const trackMessage = useCallback((el: HTMLTextAreaElement) => {
    messageRef.current = el;
    return () => {
      messageHadFocus.current = document.activeElement === el;
      messageRef.current = null;
    };
  }, []);
  // The create joined a running download, so its pull stage waits rather than pulls.
  const waitingForUpdateRef = useRef(false);
  // The failure box grows the footer and shrinks the form above it; keep the pull box it blames in view.
  useEffect(() => {
    if (state.failure && failureFields(state.failure).includes("pullLatestImage"))
      pullLatestRef.current?.scrollIntoView?.({ block: "nearest" });
  }, [state.failure]);
  const offline = useServerDown();
  const [progress, setProgress] = useState<CreateProgress | null>(restore?.progress ?? null);
  // The latest snapshot, which a backgrounded create keeps polling once the wizard is gone.
  const lastProgressRef = useRef<CreateProgress | null>(null);
  // Polls can overlap, so a response older than the last one accepted is dropped.
  const progressSeqRef = useRef({ sent: 0, accepted: 0 });
  const fetchNewerProgress = async (key: string, untilNamed = false) => {
    const seq = ++progressSeqRef.current.sent;
    const p = await fetchCreateProgress(key, untilNamed);
    if (!p || p === CREATE_OUTCOME_UNKNOWN || seq <= progressSeqRef.current.accepted) return null;
    progressSeqRef.current.accepted = seq;
    return p;
  };
  const backgroundPollRef = useRef<{ timer?: ReturnType<typeof setTimeout> } | null>(null);
  const stopBackgroundPoll = () => {
    clearTimeout(backgroundPollRef.current?.timer);
    backgroundPollRef.current = null;
  };
  const [progressKey, setProgressKeyState] = useState<string | null>(null);
  const progressKeyRef = useRef<string | null>(null);
  const setProgressKey = (key: string | null) => {
    progressKeyRef.current = key;
    setProgressKeyState(key);
  };
  // A create whose response never arrived; Launch and reconnects retry it under its key.
  // Seeded from a create an earlier wizard left unresolved, so Launch retries it under its key.
  // A wizard reopened from a failure resends its own form, never another create.
  const [unknownOutcome, setUnknownOutcome] = useState<PendingCreate | null>(() =>
    restore ? null : peekPendingCreate(),
  );
  const unknownOutcomeRef = useRef(unknownOutcome);
  useEffect(() => {
    unknownOutcomeRef.current = unknownOutcome;
  }, [unknownOutcome]);
  // Set once the user leaves a create running, so its outcome is reported, not navigated to.
  const backgroundRef = useRef(false);
  const unmountedRef = useRef(false);
  const approvingRef = useRef(false);
  const extensionDecisionPendingRef = useRef<LaunchAttempt | null>(null);

  // Launch-command preview maps, derived from the settings already fetched.
  const [commandMaps, setCommandMaps] = useState<CommandMaps>(EMPTY_COMMAND_MAPS);
  // Creates paused on a confirm dialog, replayed once the user proceeds.
  const [globConfirm, setGlobConfirm] = useState<{
    globs: VolumeIgnoresGlobPreview[];
    body: CreateSessionRequest;
    attempt: LaunchAttempt;
    sent: WizardData;
  } | null>(null);
  // A create paused on the Daemon's companion extension offer, replayed once the user answers.
  const [extensionOffer, setExtensionOffer] = useState<{
    offer: AgentExtensionOffer;
    body: CreateSessionRequest;
    attempt: LaunchAttempt;
    sent?: WizardData;
  } | null>(null);
  const [extensionOfferNotice, setExtensionOfferNotice] = useState<string | null>(null);
  const [hooksTrust, setHooksTrust] = useState<{
    info: HooksNeedTrust;
    body: CreateSessionRequest;
    attempt: LaunchAttempt;
    tool: string;
    fingerprint: CreationTrustFingerprint;
    mcpSummaries: string[];
    sent?: WizardData;
  } | null>(null);
  const [defaultsProfile, setDefaultsProfile] = useState<string | null>(null);
  // Each value the form holds is keyed by the Profile it was loaded for; handlers read these, not a render's state.
  const defaultsFor = useRef<string | null>(null);
  const markDefaults = (profile: string) => {
    defaultsFor.current = profile;
    setDefaultsProfile(profile);
  };
  // A served Profile whose defaults failed to load over another's: Launch would send the other's.
  const [defaultsFailed, setDefaultsFailed] = useState<string | null>(null);
  // A retry after the first load failed, rerun without resetting the form's edits.
  const [defaultsReload, setDefaultsReload] = useState(0);
  // A plain First message typed before the settings confirmed the runtime, or restored
  // from the draft. It stays shown when Terminal view cannot send it, so the user can
  // copy or discard it.
  const [unconfirmedPromptTyped, setUnconfirmedPromptTyped] = useState(() => {
    if (!plain || showPrompt || nameOnly) return false;
    const prompt = draft.reduce<string>(
      (value, [field, next]) => (field === "initialPrompt" ? String(next ?? "") : value),
      "",
    );
    return prompt.trim() !== "";
  });
  const defaultsReady = defaultsProfile !== null && defaultsProfile === (state.data.profile || servedProfile);
  // Read inside handleChange without a new callback identity.
  const settingsReadNow = useLatestReader(defaultsReady && commandMaps !== EMPTY_COMMAND_MAPS);
  const defaultsGeneration = useRef(0);
  const overridesFor = useRef<string | null>(null);
  const seedOverrides = (profile: string, overrides: ProjectOverrides | undefined, path?: string) => {
    overridesFor.current = overrides ? profile : null;
    dispatch({ type: "SEED_PROJECT_OVERRIDES", overrides, path });
  };
  // An unedited image is the Profile's, so another Profile's gives way even to none.
  const seedImage = (image: unknown, replacing: boolean) => {
    if (editedRef.current.has("sandboxImage")) return;
    if (typeof image === "string" && image) dispatch({ type: "SET_FIELD", field: "sandboxImage", value: image });
    else if (replacing) dispatch({ type: "SET_FIELD", field: "sandboxImage", value: "" });
  };
  const servedRef = useLatestRef(servedProfile);
  const servedCheckRef = useLatestRef(servedProfileCheck);
  // The attempt the form waits on; one that is cancelled, or replaced by a later Launch, is no longer it.
  const attemptRef = useRef<LaunchAttempt | null>(null);
  // The Profile of the launch the failure box is about.
  const [failedOn, setFailedOn] = useState<string>();
  const startAttempt = (servedProfile: string | undefined) => (attemptRef.current = { servedProfile });
  // Shown until the next Launch; the new Profile's values would clear a form error as they load.
  const [launchDropped, setLaunchDropped] = useState(false);
  useEffect(() => {
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler -- the drop happens in a render
    if (launchDropped) attemptRef.current = null;
  }, [launchDropped]);
  // What the form opened with outranks the defaults until a Profile pick resets it.
  const openedRef = useRef<Pick<Props, "prefill" | "restore">>({ prefill, restore });
  const editsSincePick = useRef(new Set<string>());
  /** A pick resets what came before it, not choices made while it loaded. */
  const keepEditsSincePick = (latest: WizardData) => {
    openedRef.current = {};
    const since = editsSincePick.current;
    // The list already replaced an Agent it doesn't offer, so that edit is gone.
    if (!latest.toolDirty) since.delete("tool");
    for (const field of PROFILE_FIELDS) if (!since.has(field)) editedRef.current.delete(field);
    const edits = PROFILE_FIELDS.filter((field) => since.has(field));
    dispatch({ type: "KEEP_EDITS", edits: edits.map((field) => [field, latest[field]]) });
  };
  const selectedProfile = useRef<string | null>(null);
  const resetImplicitDefaults = useRef(false);
  const profileSwitchRef = useRef(0);
  const [profileSwitching, setProfileSwitching] = useState(false);
  const [registryUnresolved, setRegistryUnresolved] = useState(false);
  const resolutionRef = useRef(0);
  const knownResolutionRef = useRef<string | null>(null);
  // Runtime checks can answer out of order; only the newest one sets the Sandbox row.
  const dockerSeq = useRef(0);
  const dataRef = useRef(state.data);
  useEffect(() => {
    dataRef.current = state.data;
  }, [state.data]);
  // The Daemon can serve another Profile while the form is open; agent lists answer for the new one.
  useEffect(() => dispatch({ type: "SET_SERVED_PROFILE", profile: servedProfile ?? "" }), [servedProfile]);
  // Saved as the form closes: Esc, the backdrop, Close and the app all close it by unmounting.
  useEffect(
    () => () => {
      // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
      if (plain && touchedRef.current && !draftDoneRef.current && !dataRef.current.importAcpSessionId)
        ownDraftRef.current = saveDraft(dataRef.current, editedRef.current, ownDraftRef.current);
    },
    [plain],
  );
  // The form as Launch read it. It stays editable while the create runs.
  const sentDataRef = useRef<WizardData | null>(null);
  const dropDraft = () => {
    // An adopted create is an earlier form's: this form sent nothing, so its draft stays.
    if (!plain || draftDoneRef.current || !sentDataRef.current) return;
    draftDoneRef.current = true;
    ownDraftRef.current = settleDraft(dataRef.current, sentDataRef.current, editedRef.current, ownDraftRef.current);
  };
  const [resolvingServedProfile, setResolvingServedProfile] = useState(
    !servedProfile && !prefill?.profile && Boolean(onRetryServedProfile),
  );
  const retryServedProfile = useCallback(async () => {
    if (!onRetryServedProfile) return;
    setResolvingServedProfile(true);
    try {
      await onRetryServedProfile();
    } finally {
      setResolvingServedProfile(false);
    }
  }, [onRetryServedProfile]);
  useEffect(() => {
    if (servedProfile || prefill?.profile || !onRetryServedProfile) return;
    let active = true;
    void onRetryServedProfile().finally(() => {
      if (active) setResolvingServedProfile(false);
    });
    return () => {
      active = false;
    };
  }, [servedProfile, prefill?.profile, onRetryServedProfile]);

  // Groups are per profile, so the list follows the selected one, or the served one, which can
  // change while the Daemon runs. A list is shown only for the profile it was fetched for.
  const groupsKey = state.data.profile || `served:${servedProfile ?? ""}`;
  useEffect(() => {
    let alive = true;
    void fetchGroups(state.data.profile || undefined).then((groups) => {
      if (alive) dispatch({ type: "SET_GROUPS", groups, groupsFor: groupsKey });
    });
    return () => {
      alive = false;
    };
  }, [state.data.profile, groupsKey]);

  // A list is read only for the profile it was fetched for, and its `acp_create_ready` only for
  // the live project; until the debounced fetch answers, Structured view stays available.
  const agentsProfile = state.data.profile || servedProfile;
  const agentsKey = agentsProfile ?? "";
  const projectKey = state.data.scratch ? SCRATCH_PROJECT : state.data.path;
  const [fetchProjectKey, setFetchProjectKey] = useState(projectKey);
  useEffect(() => {
    const delay = setTimeout(() => setFetchProjectKey(projectKey), PROJECT_FETCH_DELAY_MS);
    return () => clearTimeout(delay);
  }, [projectKey]);
  const { agents, agentsStatus } = useMemo(
    () => agentsView(state, agentsKey, projectKey),
    [state, agentsKey, projectKey],
  );
  useEffect(() => {
    let alive = true;
    let retry: ReturnType<typeof setTimeout> | undefined;
    const scratch = fetchProjectKey === SCRATCH_PROJECT;
    const project = { path: scratch ? "" : fetchProjectKey, scratch };
    const load = (attempt: number) =>
      void fetchProfileAgents(agentsProfile || undefined, project).then((list) => {
        if (!alive) return;
        if (Array.isArray(list)) {
          // The app-wide names describe the served profile; the project doesn't change them.
          if (agentsProfile === servedProfile) setAgentNames(list);
          // A held agent cannot run, so a default naming it falls back as if it were not listed.
          const agents = list.filter((a) => !a.held_by_remote);
          return dispatch({
            type: "SET_AGENTS",
            agents,
            agentsFor: agentsKey,
            agentsProject: fetchProjectKey,
          });
        }
        const missing = list === "profile_not_found";
        dispatch({ type: "AGENTS_FAILED", agentsFor: agentsKey, missing });
        if (!missing) retry = setTimeout(() => load(attempt + 1), Math.min(1000 * 2 ** attempt, 15000));
      });
    load(0);
    return () => {
      alive = false;
      clearTimeout(retry);
    };
  }, [agentsProfile, agentsKey, servedProfile, fetchProjectKey]);

  useEffect(() => {
    const generations = defaultsGeneration;
    const switches = profileSwitchRef;
    const seq = ++dockerSeq.current;
    fetchDockerStatus().then((d) => {
      if (seq !== dockerSeq.current) return;
      dispatch({ type: "SET_DOCKER", available: d.available, runtimeName: d.runtime_name ?? null });
    });
    fetchProfiles()
      .then((profiles) => dispatch({ type: "SET_PROFILES", profiles }))
      .catch(() => {});
    return () => {
      generations.current++;
      switches.current++;
    };
  }, []);

  useEffect(() => {
    const generations = defaultsGeneration;
    if (selectedProfile.current !== null) return;
    const effectiveProfile = state.data.profile || servedProfile;
    if (!effectiveProfile) return;
    const generation = ++generations.current;
    const initialPath = state.data.path;
    const initialResolution = resolutionRef.current;
    const resetDefaults = resetImplicitDefaults.current;
    const { prefill, restore } = resetDefaults ? {} : openedRef.current;
    const reseeding = overridesFor.current !== null && overridesFor.current !== effectiveProfile;
    let loaded = false;
    const projectSeed =
      initialPath && !restore && !state.data.scratch && !state.data.importAcpSessionId
        ? fetchProjects({ profile: effectiveProfile }).then((projects) => {
            if (generation !== generations.current) return;
            const current = dataRef.current;
            if (
              current.importAcpSessionId ||
              current.scratch ||
              normalizeProjectPathKey(current.path) !== normalizeProjectPathKey(initialPath)
            )
              return;
            if (!projects) {
              if (resolutionRef.current === initialResolution) setRegistryUnresolved(true);
              return;
            }
            const overrides = overridesForPath(projects, initialPath);
            // Seeding nothing would reset a prefilled override; after another served Profile, it clears that one's.
            if (
              overrides?.worktree_enabled !== undefined ||
              overrides?.sandbox_enabled !== undefined ||
              overrides?.default_tool !== undefined ||
              (reseeding &&
                (current.projectWorktreeOverride !== undefined ||
                  current.projectSandboxOverride !== undefined ||
                  current.projectToolOverride !== undefined))
            ) {
              seedOverrides(effectiveProfile, overrides, initialPath);
            }
            knownResolutionRef.current = normalizeProjectPathKey(initialPath);
            setRegistryUnresolved(false);
          })
        : Promise.resolve();
    void Promise.all([fetchSettings(effectiveProfile), projectSeed])
      .then(([settings]) => {
        if (generation !== generations.current || !settings) return;
        loaded = true;
        setCommandMaps(commandMapsFromSettings(settings));
        dispatch({ type: "SET_SANDBOX_REQUIRED", required: settings.sandbox?.required === true });
        // A restored form already holds what was sent.
        if (restore) return;
        // A chosen image, typed or from the draft, outranks the profile's.
        seedImage(settings.sandbox?.default_image, defaultsFor.current !== null);
        const latest = dataRef.current;
        const defaults = profileDefaults(settings, prefill?.tool ?? "", latest.baseTool || latest.tool);
        dispatch({
          type: "APPLY_PROFILE_DEFAULTS",
          ...defaults,
          yoloMode: prefill?.yoloMode ?? defaults.yoloMode,
          sandboxEnabled: prefill?.sandboxEnabled ?? defaults.sandboxEnabled,
          skipIfDirty: !resetDefaults,
          // An edit or a restored draft marks the profile dirty before these arrive; only what it edited stays.
          edited: [...editedRef.current],
        });
        if (resetDefaults) keepEditsSincePick(latest);
        resetImplicitDefaults.current = false;
      })
      .catch(() => {})
      .finally(() => {
        if (generation !== generations.current) return;
        // Without settings, the form's own first values or this Profile's earlier ones can launch, not another's.
        const ready = loaded || (!resetDefaults && [null, effectiveProfile].includes(defaultsFor.current));
        if (ready) markDefaults(effectiveProfile);
        setDefaultsFailed(loaded ? null : effectiveProfile);
      });
    return () => {
      if (generation !== generations.current) return;
      generations.current++;
      // The load left behind can have replaced some values, so the next one must finish before Launch.
      setDefaultsProfile(null);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [servedProfile, defaultsReload]);

  // Only a definitive probe answer applies; a failed probe (null) keeps the optimistic default.
  const probePath = state.data.scratch ? "" : state.data.path;
  useEffect(() => {
    if (!probePath) return;
    let cancelled = false;
    fetchIsGitRepo(probePath).then((isRepo) => {
      if (!cancelled && isRepo !== null) {
        dispatch({ type: "SET_FIELD", field: "pathIsGitRepo", value: isRepo });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [probePath]);

  const handleChange = useCallback(
    (field: string, value: unknown) => {
      editsSincePick.current.add(field);
      editedRef.current.add(field);
      touchedRef.current = true;
      // An Agent or command edit that keeps the same runtime keeps a held First message.
      if (field === "tool" || field === "commandOverride") {
        const current = dataRef.current;
        const next = applyEdits(current, [[field, value]], agents);
        const runtime = (data: WizardData) =>
          structuredAvailable(
            agents.find((a) => a.name === data.tool),
            data,
          ) && data.useStructuredView;
        if (runtime(current) !== runtime(next)) setUnconfirmedPromptTyped(false);
      }
      if (field === "initialPrompt" && !showPrompt) {
        if (String(value).trim() === "") setUnconfirmedPromptTyped(false);
        else if (!settingsReadNow() && !nameOnly) setUnconfirmedPromptTyped(true);
      }
      dispatch({ type: "SET_FIELD", field, value });
    },
    [showPrompt, nameOnly, settingsReadNow, agents],
  );

  const adoptSavedProject = (profile: string, overrides: ProjectOverrides | null | undefined, path: string) => {
    const key = normalizeProjectPathKey(path);
    if (overrides === null) {
      // Unknown, not "none": a resolution that exists for this very project stays. Otherwise
      // another project's overrides are dropped and Launch waits for this one to load.
      if (key === normalizeProjectPathKey(dataRef.current.path) && knownResolutionRef.current === key) return;
      knownResolutionRef.current = null;
      seedOverrides(profile, undefined);
      setRegistryUnresolved(true);
      return;
    }
    // Only a successful lookup replaces what an earlier, slower one may still report.
    resolutionRef.current += 1;
    knownResolutionRef.current = key;
    setRegistryUnresolved(false);
    seedOverrides(profile, overrides ?? undefined);
  };

  // With nothing remembered and a single registered Project, that Project is the obvious choice.
  useEffect(() => {
    const d = dataRef.current;
    if (nameOnly || restore || d.path || d.scratch || d.importAcpSessionId || prefill?.initialTab) return;
    const profile = d.profile || servedProfile;
    if (!profile) return;
    const switchAt = profileSwitchRef.current;
    let cancelled = false;
    void fetchProjects({ profile }).then((projects) => {
      const [only, ...others] = projects ?? [];
      const now = dataRef.current;
      // After a profile switch, even one still loading, this is another profile's Project.
      const switched = profileSwitchRef.current !== switchAt;
      if (cancelled || switched || !only || others.length > 0 || now.path || now.scratch) return;
      // Not an edit, so it stays out of the draft.
      dispatch({ type: "SET_FIELD", field: "path", value: only.path });
      adoptSavedProject(profile, only.overrides, only.path);
    });
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [servedProfile]);

  const handleApplyProfileDefaults = useCallback((defaults: ProfileDefaults & { commandMaps?: CommandMaps }) => {
    const { commandMaps: maps, ...rest } = defaults;
    if (maps) setCommandMaps(maps);
    dispatch({ type: "APPLY_PROFILE_DEFAULTS", ...rest });
  }, []);

  // The Session the running create opened, which the wizard no longer waits on.
  const openedIdRef = useRef<string | null>(null);
  // The request in flight, remembered once the Daemon names its Session: it has launched by then.
  const sendingRef = useRef<{ body: CreateSessionRequest; tool: string; remembered?: boolean } | null>(null);
  const rememberLaunch = (body: CreateSessionRequest, tool: string) => {
    if (isAcpCapable(agents.find((a) => a.name === tool)?.acp_capable)) safeSetItem(LAST_USED_TOOL_KEY, tool);
    safeSetItem(LAST_USED_INSTRUCTION_KEY, body.custom_instruction ?? "");
    if (body.scratch) safeSetItem(LAST_USED_PROJECT_KEY, LAST_PROJECT_SCRATCH);
    else if (body.path.startsWith("/")) safeSetItem(LAST_USED_PROJECT_KEY, body.path);
  };
  const openCreating = (id: string, key: string) => {
    // A naming answer that lands after the create settled would register an entry nothing removes.
    if (!onOpenCreating || backgroundRef.current || unmountedRef.current || progressKeyRef.current !== key) return;
    if (sendingRef.current) {
      rememberLaunch(sendingRef.current.body, sendingRef.current.tool);
      sendingRef.current.remembered = true;
    }
    backgroundRef.current = true;
    openedIdRef.current = id;
    noteCreatingSession(id, {
      key,
      waitingForUpdate: waitingForUpdateRef.current,
      progress: lastProgressRef.current,
    });
    dropDraft();
    onOpenCreating(id);
  };
  const openCreatingRef = useLatestRef(openCreating);
  // Long-polls until the Daemon names the Session, then polls the output tail.
  useEffect(() => {
    if (!progressKey) return;
    let cancelled = false;
    let named = false;
    let misses = 0;
    void (async () => {
      while (!cancelled) {
        const p = await fetchNewerProgress(progressKey, !named);
        if (cancelled) return;
        misses = p ? 0 : misses + 1;
        if (p) {
          lastProgressRef.current = p;
          setProgress(p);
          if (openedIdRef.current) noteCreatingProgress(openedIdRef.current, p);
          if (p.session_id && !named) {
            named = true;
            openCreatingRef.current(p.session_id, progressKey);
          }
        }
        const soon = !named && misses <= REGISTER_RETRIES;
        await new Promise((r) => setTimeout(r, soon ? REGISTER_RETRY_MS : PROGRESS_POLL_MS));
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [progressKey, openCreatingRef]);

  const handleProfileChange = async (profileName: string) => {
    const d = state.data;
    if (d.profileDirty || d.structuredViewDirty) {
      if (!window.confirm("Selecting a profile will reset your settings to that profile's defaults. Continue?")) return;
    }
    setPanel(null);
    editsSincePick.current.clear();
    dispatch({ type: "RESET_STRUCTURED_VIEW_DIRTY" });
    // Launch waits for this switch, and a response for a superseded profile is dropped.
    const switchId = ++profileSwitchRef.current;
    const isCurrent = () => profileSwitchRef.current === switchId;
    let effectiveProfile = profileName || servedProfile;
    if (!effectiveProfile) {
      setProfileSwitching(false);
      selectedProfile.current = null;
      resetImplicitDefaults.current = true;
      handleChange("profile", "");
      setDefaultsProfile(null);
      await retryServedProfile();
      return;
    }
    setProfileSwitching(true);
    try {
      const read = (profile: string) =>
        Promise.all([fetchProjects({ profile }), fetchSettings(profile).catch(() => null)]);
      let [projects, settings] = await read(effectiveProfile);
      // The Daemon can serve another Profile by the time a Server default pick is read.
      while (isCurrent() && !profileName && servedRef.current && servedRef.current !== effectiveProfile) {
        effectiveProfile = servedRef.current;
        [projects, settings] = await read(effectiveProfile);
      }
      if (!isCurrent()) return;
      const latest = dataRef.current;
      const needsProject = latest.path && !latest.scratch && !latest.importAcpSessionId;
      if (needsProject && !projects) {
        dispatch({
          type: "SUBMIT_ERROR",
          error: "Could not load project settings for profile " + effectiveProfile + ". The profile was not changed.",
        });
        return;
      }
      defaultsGeneration.current++;
      selectedProfile.current = profileName || null;
      resetImplicitDefaults.current = !profileName && !settings;
      handleChange("profile", profileName);
      knownResolutionRef.current = needsProject ? normalizeProjectPathKey(latest.path) : null;
      resolutionRef.current++;
      if (needsProject && projects)
        seedOverrides(effectiveProfile, overridesForPath(projects, latest.path), latest.path);
      setRegistryUnresolved(false);
      if (settings) {
        dispatch({ type: "SET_SANDBOX_REQUIRED", required: settings.sandbox?.required === true });
        seedImage(settings.sandbox?.default_image, true);
        handleApplyProfileDefaults({
          ...profileDefaults(settings, "", latest.baseTool || latest.tool),
          commandMaps: commandMapsFromSettings(settings),
        });
        keepEditsSincePick(latest);
        markDefaults(effectiveProfile);
      } else setDefaultsProfile(null);
      setDefaultsFailed(settings ? null : effectiveProfile);
    } finally {
      if (isCurrent()) setProfileSwitching(false);
    }
  };

  const closeConfirmations = () => {
    setGlobConfirm(null);
    setExtensionOffer(null);
    setExtensionOfferNotice(null);
    setHooksTrust(null);
    dispatch({ type: "SUBMIT_CANCEL" });
  };
  const cancelPending = () => {
    attemptRef.current = null;
    closeConfirmations();
  };

  // A confirmation open for a Profile the Daemon no longer serves goes with it.
  const [confirmingFor, setConfirmingFor] = useState(servedProfile);
  if (servedProfile && confirmingFor !== servedProfile) {
    setConfirmingFor(servedProfile);
    const confirming = globConfirm ?? extensionOffer ?? hooksTrust;
    if (confirming?.attempt.servedProfile) {
      closeConfirmations();
      setLaunchDropped(true);
    }
  }

  /** Whether a launch was cancelled or replaced before it was sent. Closing the form cancels it too: a closed form
   *  can't confirm anything, nor learn that another Profile is served. */
  const isCancelled = (attempt: LaunchAttempt): boolean => {
    if (attemptRef.current !== attempt) return true;
    if (!unmountedRef.current) return false;
    attemptRef.current = null;
    toastBus.handler?.info(CLOSED_BEFORE_SEND);
    return true;
  };

  /** Whether a launch must stop before its first send: it is cancelled, or it is on Server default and the
   *  Daemon may serve another Profile than it was built for, which is dropped here. Checked after each wait, before
   *  the form changes; a retry of a sent request keeps going. `answered` is the Profile the Daemon itself just named. */
  const dropStaleRequest = (attempt: LaunchAttempt, answered?: string): boolean => {
    if (isCancelled(attempt)) return true;
    if (!attempt.servedProfile) return false;
    // A change the app hasn't noticed yet, so it must ask, or the next Launch would stop here too.
    const unnoticed = !!answered && answered !== servedRef.current;
    if (!unnoticed && !servedCheckRef.current && servedRef.current === attempt.servedProfile) return false;
    if (unnoticed) void onRetryServedProfile?.();
    cancelPending();
    setLaunchDropped(true);
    return true;
  };

  /** Reviews the repository's hooks for a create, showing the trust dialog when it asks
   *  for one, and returns the body to send when the review asks for no trust at all. */
  const openHooksTrust = async (
    body: CreateSessionRequest,
    tool: string,
    attempt: LaunchAttempt,
    sent?: WizardData,
  ): Promise<CreateSessionRequest | null> => {
    const review = await reviewCreationTrust({
      path: body.path,
      profile: body.profile,
      scratch: body.scratch,
    });
    if (isCancelled(attempt)) return null;
    if (!review.ok) {
      dispatch({ type: "SUBMIT_ERROR", error: review.error });
      return null;
    }
    if (!review.review.hooks_need_trust && !review.review.mcp_need_trust) {
      return { ...body, trust_hooks: undefined, trust_review: undefined };
    }
    if (dropStaleRequest(attempt)) return null;
    setHooksTrust({
      info: {
        onCreate: review.review.merged_hooks.on_create ?? [],
        onLaunch: review.review.merged_hooks.on_launch ?? [],
        onDestroy: review.review.merged_hooks.on_destroy ?? [],
        needsMcpTrust: review.review.mcp_need_trust,
      },
      body,
      attempt,
      tool,
      fingerprint: review.review.fingerprint,
      mcpSummaries: review.review.mcp_summaries,
      sent,
    });
    return null;
  };

  // `resume` continues a create whose first send already went out: every send is then
  // a retry naming the daemon run that took the first one.
  /** `sent` is the form `body` came from; an adopted create has none, so it can't be reopened. */
  const runCreate = async (
    body: CreateSessionRequest,
    tool: string,
    attempt: LaunchAttempt,
    resume?: PendingCreate,
    sent?: WizardData,
  ) => {
    if (!resume && dropStaleRequest(attempt)) return;
    // The last snapshot outlives the request: a failed hook's output tail comes from it.
    setProgress(null);
    lastProgressRef.current = null;
    resumedRef.current = sent ? null : { body, tool, servedProfile: attempt.servedProfile };
    try {
      await sendCreate(body, tool, attempt, resume, sent);
    } finally {
      stopBackgroundPoll();
    }
  };

  const sendCreate = async (
    body: CreateSessionRequest,
    tool: string,
    attempt: LaunchAttempt,
    resume?: PendingCreate,
    sent?: WizardData,
  ) => {
    sendingRef.current = { body, tool };
    // A create can be sent twice: once, then again after a review that asks for no trust.
    for (let resend = 0; ; resend++) {
      setUnknownOutcome(null);
      setProgressKey(body.idempotency_key ?? null);
      const key = body.idempotency_key;
      const since = resume?.since ?? Date.now();
      // Checked before every send, the first included, since a resumed request can be old
      // and the waits below are unbounded: past the replay window, stop without sending.
      const expired = () => !!key && isPendingCreateExpired(since);
      // The opened Session's view then asks the Daemon instead of waiting on this create.
      const settle = () => {
        if (progressKeyRef.current === key) setProgressKey(null);
        if (openedIdRef.current) forgetCreatingSession(openedIdRef.current);
      };
      const giveUp = () => {
        if (key) resolvePendingCreate(key);
        settle();
        if (backgroundRef.current) {
          toastBus.handler?.error(PENDING_CREATE_EXPIRED_MESSAGE);
        } else {
          dispatch({ type: "SUBMIT_ERROR", error: PENDING_CREATE_EXPIRED_MESSAGE });
        }
      };
      if (expired()) return giveUp();
      const daemon = resume || !key ? null : await fetchCreateOrigin();
      if (!resume && dropStaleRequest(attempt, daemon?.profile)) return settle();
      const pending: PendingCreate | null = key
        ? {
            body: { ...body, idempotency_key: key },
            tool,
            since,
            origin: resume ? resume.origin : (daemon?.bootId ?? null),
          }
        : null;
      // Recorded before the request goes out, so a reload mid-flight still has the key.
      if (pending) registerPendingCreate(pending, { claimed: true });
      const send = (retry: boolean) => {
        // Decided at each send, network retries and resends included: the download this create
        // would join may have ended.
        waitingForUpdateRef.current = !!body.pull_latest_image && !!pullOfferRef.current?.running;
        return createSession(pending && retry ? retryBody(pending) : body);
      };
      if (body.pull_latest_image) notifySandboxImagePullStarted();
      let result = await send(!!resume);
      for (let attempt = 0; result.network && pending && attempt < NETWORK_RETRIES; attempt++) {
        await waitUntilOnline();
        await waitUntilVisible();
        await new Promise((r) => setTimeout(r, Math.min(1000 * (attempt + 1), MAX_RETRY_DELAY_MS)));
        if (expired()) return giveUp();
        result = await send(true);
      }
      settle();
      const background = backgroundRef.current;
      // No answer is not a refusal: the detached server create may still finish, so
      // keep the key and reconcile under it rather than report a failure.
      if (result.network && pending) {
        if (background) {
          // The wizard is gone, so the app-level owner keeps retrying under this key.
          releasePendingCreate(pending.body.idempotency_key);
        } else {
          setUnknownOutcome(pending);
          dispatch({ type: "SUBMIT_ERROR", error: UNKNOWN_OUTCOME_ERROR });
        }
        return;
      }
      if (key) resolvePendingCreate(key);
      if (result.outcomeUnknown) {
        // The server restarted and cannot say whether the first attempt ran; retrying could
        // run it twice, so this is where it stops.
        if (background) toastBus.handler?.error(result.error ?? "Unknown outcome");
        else dispatch({ type: "SUBMIT_ERROR", error: result.error ?? "Unknown outcome" });
        return;
      }
      if (result.ok) {
        dispatch({ type: "SUBMIT_SUCCESS" });
        dropDraft();
        // Remembered once: a later launch from another form may have been remembered since.
        if (!sendingRef.current?.remembered) rememberLaunch(body, tool);
        for (const w of result.session?.warnings ?? []) toastBus.handler?.error(w);
        // An empty image is the Daemon's default, which only the banner's status resolves.
        if (body.pull_latest_image) notifySandboxImagePulled(body.sandbox_image || undefined);
        if (background) onCreatedInBackground?.(result.session);
        else onCreated(result.session);
      } else if (background) {
        const failure = result.failure;
        if (failure && onReopenFailure && sent) {
          const restored = {
            // Named, so the values launched on one Profile don't go to another served since.
            data: { ...sent, profile: body.profile ?? "" },
            failure,
            progress: lastProgressRef.current,
            suggestion: body.suggestion,
            issueText,
            skipOnCreate: !!body.skip_on_create,
            promptShown: showPrompt,
          };
          const { title } = failureView(failure, {
            sandboxEnabled: restored.data.sandboxEnabled,
            runtimeDown: false,
          });
          const reference = failure.reference ? ` Reference ${failure.reference.slice(0, 8)}… · in debug.log` : "";
          toastBus.handler?.action(`Session was not created: ${title}.${reference}`, "Reopen", () =>
            onReopenFailure(restored),
          );
        } else {
          toastBus.handler?.error(`Session was not created: ${result.error || "Unknown error"}`);
        }
      } else if (result.trustChanged || (result.hooksNeedTrust && !body.trust_hooks)) {
        // A changed hook set is reviewed again from scratch, so the answer to send is dropped.
        const reviewed = await openHooksTrust(
          result.trustChanged ? { ...body, trust_hooks: undefined, trust_review: undefined } : body,
          tool,
          attempt,
          sent,
        );
        if (!reviewed) return;
        if (resend > 0) {
          dispatch({ type: "SUBMIT_ERROR", error: result.error || "Unknown error" });
          return;
        }
        body = reviewed;
        continue;
      } else if (result.failure) {
        setFailedOn(body.profile);
        dispatch({ type: "SUBMIT_FAILED", failure: result.failure });
      } else {
        dispatch({ type: "SUBMIT_ERROR", error: result.error || "Unknown error" });
      }
      return;
    }
  };

  // `overrides` and `runtimeUp` were dispatched in the same event, which `state` doesn't hold yet.
  // `skipOnCreate` stays out of the form, so a reopened or later Launch runs setup again.
  // The ref holds the last send's choice for Allow and launch, which resends that request.
  const sentSkipOnCreateRef = useRef(restore?.skipOnCreate ?? false);
  // A create with no `sent` form was not built from this one, so Allow and launch resends its body.
  const resumedRef = useRef<{ body: CreateSessionRequest; tool: string; servedProfile?: string } | null>(null);
  // The Daemon refuses a resumed create from another run, so its answer is about the Profile served now.
  const resumeCreate = (pending: PendingCreate) =>
    runCreate(pending.body, pending.tool, startAttempt(pending.body.profile ? undefined : servedRef.current), pending);
  const handleSubmit = async (
    overrides: Partial<WizardData> = {},
    runtimeUp = false,
    { skipOnCreate = false }: { skipOnCreate?: boolean } = {},
  ) => {
    dispatch({ type: "SUBMIT_START" });
    setLaunchDropped(false);
    setRuntimeDown(false);
    if (unknownOutcome) {
      await resumeCreate(unknownOutcome);
      return;
    }
    sentSkipOnCreateRef.current = skipOnCreate;
    const attempt = startAttempt(state.data.profile ? undefined : servedProfile);
    const chosen = { ...state.data, ...overrides };
    const agent = agents.find((a) => a.name === chosen.tool);
    const edited = chosen;
    const structured = structuredAvailable(agent, edited);
    const firstTurn = edited.initialPrompt.trim() !== "" || (edited.includeIssueText && !!issueText?.trim());
    // A plain form shows First message only for a predicted Structured session; keep it worker-only
    // and refuse to guess while the profile settings that decide the runtime are unconfirmed.
    const plainWorkerPrompt = !showPrompt && structured && edited.useStructuredView && firstTurn;
    const viewConfirmed = settingsRead || (agent?.worker_only === true && !edited.commandOverride.trim());
    if (plainWorkerPrompt && !viewConfirmed) {
      dispatch({
        type: "SUBMIT_ERROR",
        error:
          "Couldn't confirm this Agent's runtime, so First message was not sent. Retry the profile settings, then launch again.",
      });
      return;
    }
    // A First message held from an unconfirmed runtime is not dropped when the settings pick
    // Terminal: launch waits until the user clears or discards it.
    if (!showPrompt && !nameOnly && firstTurn && unconfirmedPromptTyped && !(structured && edited.useStructuredView)) {
      dispatch({
        type: "SUBMIT_ERROR",
        error:
          "First message will not be sent in Terminal view. Copy it and clear First message to launch without it, or choose a Profile that uses Structured view.",
      });
      return;
    }
    const predictedView = structured && edited.useStructuredView ? "structured" : "terminal";
    // Without the profile settings, preserve the runtime the form showed so its displayed
    // permissions stay the ones the launch gets. Import and a manual view already send one.
    const preserveUnconfirmedView = !viewConfirmed && !edited.importAcpSessionId && !edited.structuredViewDirty;
    // A plain form's First message goes only to a Structured session: a terminal agent's popup can swallow typed text.
    const d = showPrompt || (structured && edited.useStructuredView) ? edited : { ...edited, initialPrompt: "" };
    // A seeded default can leave the sandbox on while it is unavailable; the server would reject it.
    const blocked = runtimeUp ? (isHostOnly ? hostOnlyReason : null) : sandboxBlocked;
    if (d.sandboxEnabled && blocked) {
      setMoreOpen(true);
      dispatch({
        type: "SUBMIT_ERROR",
        error: `Sandbox unavailable: ${blocked}.${d.sandboxRequired ? " sandbox.required is on." : " Turn it off to launch."}`,
      });
      return;
    }
    if (d.useWorktree && worktreeBlocked) {
      setMoreOpen(true);
      dispatch({
        type: "SUBMIT_ERROR",
        error: `Worktree unavailable: ${worktreeBlocked}. Turn it off to launch.`,
      });
      return;
    }
    const body = {
      ...buildCreateRequest(d, structured, {
        skipOnCreate,
        pullLatest: pullLatestChecked(pullOfferRef.current, d.pullLatestImage),
        issueText,
      }),
      // A plain First message goes only to a worker; name the runtime so the Daemon cannot fall back to a pane.
      ...(plainWorkerPrompt ? { view: "structured" as const } : {}),
      ...(preserveUnconfirmedView ? { view: predictedView as "structured" | "terminal" } : {}),
      // Always named: the Daemon that takes the request may serve another Profile than the form shows.
      profile: d.profile || servedProfile,
      suggestion: prefill?.suggestion ?? restore?.suggestion,
      idempotency_key: newRandomId(),
    };
    // Taken before any await, so every path that sends this body keeps later edits as the draft.
    sentDataRef.current = { ...state.data, ...overrides };
    // A failed preview counts as nothing to confirm, so it never blocks creation.
    if (d.sandboxEnabled && !d.scratch && d.path) {
      const preview = await fetchVolumeIgnoresPreview(d.path, body.profile);
      if (dropStaleRequest(attempt)) return;
      if (preview && !preview.acknowledged && preview.globs.length > 0) {
        setGlobConfirm({ globs: preview.globs, body, attempt, sent: d });
        return;
      }
    }
    if (await promptExtensionOffer(body, attempt, d)) {
      await runCreate(body, d.tool, attempt, undefined, d);
    }
  };

  /** Asks the Daemon for the agent's companion extension offer and pauses on the dialog when
   *  there is one. A failed or empty answer sends the create as it is. */
  const promptExtensionOffer = async (
    body: CreateSessionRequest,
    attempt: LaunchAttempt,
    sent?: WizardData,
  ): Promise<boolean> => {
    const answer = await fetchAgentExtensionOffer({
      tool: body.tool,
      profile: body.profile ?? "",
      path: body.path,
      sandbox: !!body.sandbox,
    });
    if (dropStaleRequest(attempt)) return false;
    if (answer.ok && answer.offer) {
      setExtensionOfferNotice(null);
      setExtensionOffer({ offer: answer.offer, body, attempt, sent });
      return false;
    }
    return true;
  };

  // Own the adopted create while open; on close, hand an unresolved create back to the
  // app-level owner. A create still in flight at close stays claimed by its request and
  // reports through the background path.
  useEffect(() => {
    // Setup restores foreground ownership: StrictMode runs setup, cleanup, setup on one mount.
    backgroundRef.current = false;
    unmountedRef.current = false;
    const adopted = unknownOutcomeRef.current;
    if (adopted) claimPendingCreate(adopted.body.idempotency_key);
    return () => {
      backgroundRef.current = true;
      unmountedRef.current = true;
      // A create still in flight reports its failure later, so keep its output tail current. This
      // is the create's only poller once the form is gone: the opened Session's view reads it.
      const key = progressKeyRef.current;
      if (key) {
        // One request at a time, so a stalled Daemon never piles them up.
        const poll: { timer?: ReturnType<typeof setTimeout> } = {};
        backgroundPollRef.current = poll;
        let misses = 0;
        const next = () => {
          poll.timer = setTimeout(() => {
            void fetchNewerProgress(key).then((p) => {
              if (backgroundPollRef.current !== poll) return;
              const opened = openedIdRef.current;
              // The create settled, or the Session's view took it over.
              if (progressKeyRef.current !== key || (opened && !creatingSession(opened))) {
                stopBackgroundPoll();
                return;
              }
              if (p) {
                misses = 0;
                lastProgressRef.current = p;
                if (opened) noteCreatingProgress(opened, p);
              } else if (++misses >= BACKGROUND_POLL_MISSES) {
                // A miss may be a blip; a run of them (a 404 once the row left Creating) is not.
                // The view then asks the Daemon itself, and stops when the row does.
                stopBackgroundPoll();
                if (opened) forgetCreatingSession(opened);
                return;
              }
              next();
            });
          }, PROGRESS_POLL_MS);
        };
        next();
      }
      if (unknownOutcomeRef.current) releasePendingCreate(unknownOutcomeRef.current.body.idempotency_key);
    };
  }, []);

  // Reconnecting reconciles an unknown outcome without waiting for another Launch.
  useEffect(() => {
    if (!unknownOutcome || state.isSubmitting) return;
    const retry = () => {
      dispatch({ type: "SUBMIT_START" });
      void resumeCreate(unknownOutcome);
    };
    window.addEventListener("online", retry);
    return () => window.removeEventListener("online", retry);
    // runCreate is recreated each render; the outcome and submit state are what matter.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [unknownOutcome, state.isSubmitting]);

  const handleGlobConfirm = async (dontShowAgain: boolean) => {
    const pending = globConfirm;
    if (!pending) return;
    if (dontShowAgain) await markVolumeIgnoresGlobsAcknowledged();
    if (dropStaleRequest(pending.attempt)) return;
    setGlobConfirm(null);
    if (await promptExtensionOffer(pending.body, pending.attempt, pending.sent)) {
      await runCreate(pending.body, pending.body.tool, pending.attempt, undefined, pending.sent);
    }
  };

  /** Sends the offer answer to the Daemon, then creates the session whatever the answer. */
  const handleExtensionOfferDecision = async (install: boolean): Promise<boolean | void> => {
    const pending = extensionOffer;
    if (!pending || extensionDecisionPendingRef.current === pending.attempt) return false;
    if (dropStaleRequest(pending.attempt)) return false;
    extensionDecisionPendingRef.current = pending.attempt;
    try {
      setExtensionOfferNotice(null);
      const result = await decideAgentExtension({
        plugin_id: pending.offer.plugin_id,
        plugin_version: pending.offer.plugin_version,
        tool: pending.offer.tool,
        profile: pending.body.profile ?? "",
        path: pending.body.path,
        targets: pending.offer.targets,
        action: install ? "install" : "skip",
      });
      if (attemptRef.current !== pending.attempt) return false;
      if (!result.ok && result.code === "elevation_required" && install) {
        setExtensionOfferNotice("Confirm your passphrase, then try again.");
        return false;
      }
      // The dialog hands focus back where it was, unless that was Launch, which is disabled now.
      // A modal opened over the offer, such as the passphrase prompt, keeps it.
      const holder = document.activeElement?.closest<HTMLElement>('[aria-modal="true"]');
      if (!holder || holder.dataset.testid === "agent-extension-dialog") panelRef.current?.focus();
      setExtensionOffer(null);
      setExtensionOfferNotice(null);
      if (!result.ok && install && !result.code && !result.message) {
        // No answer in time is no refusal: the Daemon goes on with an install it has started.
        const [what, missing] = pending.offer.is_update ? ["update", "the new version"] : ["install", "it"];
        toastBus.handler?.error(
          `Companion extension ${what} not confirmed. It may still finish, so this session may not have ${missing}.`,
        );
      } else if (!result.ok && (install || result.code !== "elevation_required")) {
        toastBus.handler?.error(
          `Companion extension not ${install ? "installed" : "saved"}: ${result.message ?? "the Daemon did not confirm it"}`,
        );
      }
      await runCreate(pending.body, pending.body.tool, pending.attempt, undefined, pending.sent);
    } finally {
      if (extensionDecisionPendingRef.current === pending.attempt) extensionDecisionPendingRef.current = null;
    }
  };

  const handleHooksTrustConfirm = async () => {
    const pending = hooksTrust;
    if (!pending) return;
    setHooksTrust(null);
    await runCreate(
      { ...pending.body, trust_hooks: true, trust_review: pending.fingerprint },
      pending.tool,
      pending.attempt,
      undefined,
      pending.sent,
    );
  };

  const handleFailureAction = async (action: FailureAction) => {
    // Allow and launch on an adopted create resends that create, on its own Profile.
    const relaunches =
      action !== "change_image" && action !== "choose_project" && !(action === "allow_hooks" && resumedRef.current);
    const moved = !state.data.profile && failedOn && servedProfile && failedOn !== servedProfile;
    if (
      relaunches &&
      moved &&
      !window.confirm(`This launch failed on profile "${failedOn}". Launch on "${servedProfile}" instead?`)
    )
      return;
    switch (action) {
      case "retry_runtime": {
        // The wizard's runtime check is from when it opened; ask again before resending.
        setRechecking(true);
        const seq = ++dockerSeq.current;
        const status = await fetchDockerStatus();
        // Closed during the check: the user dismissed this create, so don't send it.
        if (unmountedRef.current) return;
        setRechecking(false);
        if (seq !== dockerSeq.current) return;
        dispatch({
          type: "SET_DOCKER",
          available: status.available,
          runtimeName: status.runtime_name ?? null,
        });
        setRuntimeDown(!status.available);
        if (!status.available) return;
        // Launch may be blocked now, or an edit made this closure's form stale; Retry stays offered.
        if (!canResendRef.current || dataRef.current !== state.data) return;
        await handleSubmit({}, true);
        return;
      }
      case "launch_without_sandbox": {
        const data = state.data;
        const agent = agents.find((a) => a.name === data.tool);
        const withoutSandbox = { ...data, sandboxEnabled: false };
        const firstTurn = data.initialPrompt.trim() !== "" || (data.includeIssueText && !!issueText?.trim());
        if (
          data.useStructuredView &&
          firstTurn &&
          (!showPrompt || agent?.kind === "custom" || !!data.commandOverride.trim()) &&
          structuredAvailable(agent, data) &&
          !structuredAvailable(agent, withoutSandbox)
        ) {
          dispatch({
            type: "SUBMIT_ERROR",
            error:
              "Turning Sandbox off would start this Session in Terminal instead of Structured view and leave out First message. Keep Sandbox on and clear First message, or install Structured view's adapter, then try again.",
          });
          return;
        }
        const forcedYolo = (launch: WizardData) =>
          (launch.useStructuredView && structuredAvailable(agent, launch)
            ? agent?.acp_always_yolo
            : agent?.always_yolo) === true;
        const beforeYolo = data.yoloMode || forcedYolo(data);
        const afterYolo = data.yoloMode || forcedYolo(withoutSandbox);
        if (beforeYolo !== afterYolo) {
          const hostPermissions = afterYolo
            ? "always runs with Yolo mode, which skips permission prompts"
            : "asks before running commands";
          if (
            !window.confirm(
              `Turning Sandbox off runs ${data.tool} on the host, where it ${hostPermissions}. Launch without Sandbox?`,
            )
          )
            return;
        }
        handleChange("sandboxEnabled", false);
        // A relaunch, not a retry: handleSubmit sends it under a new key.
        await handleSubmit({ sandboxEnabled: false });
        return;
      }
      case "change_image":
        // Back from the panel lands on the Sandbox row, so it must be unfolded.
        setMoreOpen(true);
        setPanel("sandbox");
        return;
      case "choose_project":
        setPanel("project");
        return;
      case "launch_with_current_image":
        handleChange("pullLatestImage", false);
        await handleSubmit({ pullLatestImage: false });
        return;
      case "try_again":
        await handleSubmit();
        return;
      case "allow_hooks": {
        // A ref, since a second click can land before `rechecking` disables the box.
        if (approvingRef.current) return;
        approvingRef.current = true;
        setRechecking(true);
        let error: string | null;
        try {
          error = await approveAgentHooks();
        } finally {
          approvingRef.current = false;
        }
        // Closed during the request: the user dismissed this create.
        if (unmountedRef.current) return;
        setRechecking(false);
        // The box stays for a retry, such as after the passphrase prompt.
        if (error !== null) {
          toastBus.handler?.error(error);
          return;
        }
        const resumed = resumedRef.current;
        if (resumed) {
          // A new key: the server answers a reused key with the refusal's stored result.
          dispatch({ type: "SUBMIT_START" });
          const attempt = startAttempt(resumed.servedProfile);
          await runCreate({ ...resumed.body, idempotency_key: newRandomId() }, resumed.tool, attempt);
          return;
        }
        // Launch may be blocked now, or an edit made this closure's form stale.
        if (!canResendRef.current || dataRef.current !== state.data) return;
        await handleSubmit({}, false, { skipOnCreate: sentSkipOnCreateRef.current });
        return;
      }
      case "create_without_setup":
        // A new key: the server answers a reused key with the failed create's stored result.
        await handleSubmit({}, false, { skipOnCreate: true });
        return;
    }
  };

  const d = state.data;
  const failed =
    state.failure &&
    failureView(state.failure, {
      sandboxEnabled: d.sandboxEnabled,
      sandboxRequired: d.sandboxRequired,
      runtimeDown,
      canSkipSetup: !nameOnly,
    });
  // A scratch session has no project whose overrides could be unknown.
  const projectUnresolved = registryUnresolved && !d.scratch && !d.importAcpSessionId;
  // A name-only form has no Agent row, so it waits for the list to settle the Agent but not for a list that fails.
  const formReady =
    defaultsReady &&
    (agentsStatus === "ready" || (nameOnly && agentsStatus !== "loading")) &&
    !profileSwitching &&
    !projectUnresolved &&
    !(servedProfileCheck && !state.data.profile);
  const canResend = launchEligible(d, { ready: formReady, offline, nameOnly });
  const canResendRef = useRef(canResend);
  useEffect(() => {
    canResendRef.current = canResend;
  }, [canResend]);
  const resendBlocked = (action: FailureAction) => {
    if (action === "change_image" || action === "choose_project") return false;
    // Retry checks the runtime itself, and Launch without Sandbox doesn't need it.
    const resendsSandbox = action === "try_again" || action === "create_without_setup" || action === "allow_hooks";
    return !canResend || (resendsSandbox && d.sandboxEnabled && !state.dockerChecked);
  };
  const selectedAgent = agents.find((a) => a.name === d.tool);
  const acpCapable = isAcpEligible(selectedAgent);
  // `agents` is the list loaded for the selected Profile and project, whose hooks `acp_create_ready` counts.
  const adapterMissing = acpCapable && acpAdapterMissing(selectedAgent, d);
  // Until the agent list answers, the view is unknown: show neither a terminal guess nor a block.
  const viewPending = !nameOnly && (agentsStatus === "loading" || agentsStatus === "failed");
  const structuredOn = acpCapable && !adapterMissing && d.useStructuredView;
  // Launch works with the form's own values when the Settings can't be read; the notice needs the real ones.
  const settingsRead = defaultsReady && commandMaps !== EMPTY_COMMAND_MAPS;
  const missingAgent =
    settingsRead &&
    !viewPending &&
    agentMissing(selectedAgent, agents, {
      sandboxEnabled: d.sandboxEnabled,
      commandOverride: d.commandOverride || commandMaps.agentCommandOverride[d.tool],
    })
      ? selectedAgent
      : null;
  const isHostOnly = selectedAgent?.host_only ?? false;
  const hostOnlyReason = `${d.tool} runs on the host only`;
  const worktreeBlocked = d.scratch
    ? "not for scratch sessions"
    : !d.pathIsGitRepo
      ? "not a git repository"
      : isHostOnly
        ? hostOnlyReason
        : null;
  const sandboxCue = failed?.row === "sandbox" ? failed.cue : null;
  const sandboxBlocked = isHostOnly
    ? hostOnlyReason
    : !state.dockerAvailable
      ? `${state.dockerRuntimeName ?? "Container runtime"} is not running`
      : null;
  const imageStatus = useSandboxImageRowStatus(
    d.sandboxImage,
    defaultsReady && d.sandboxEnabled && !sandboxBlocked,
    d.profile || servedProfile,
  );
  const pullOffer = pullLatestOffer(imageStatus?.reply, {
    sandbox: d.sandboxEnabled && !sandboxBlocked,
    structured: structuredOn,
  });
  const pullOfferRef = useLatestRef(pullOffer);
  // The folded rows unfold when one of them must be seen to launch: a failure that blames the
  // sandbox, or a switch left on that can't launch.
  const needsHiddenRow =
    !nameOnly &&
    ((!!state.failure && failureFields(state.failure).some((f) => f !== "path")) ||
      (d.sandboxEnabled && state.dockerChecked && !!sandboxBlocked) ||
      (d.useWorktree && !!worktreeBlocked));
  if (needsHiddenRow !== hiddenRowNeeded) {
    setHiddenRowNeeded(needsHiddenRow);
    if (needsHiddenRow) setMoreOpen(true);
  }
  // Locked on without touching the stored value, so another agent gets it back.
  const alwaysYolo = (structuredOn ? selectedAgent?.acp_always_yolo : selectedAgent?.always_yolo) === true;
  // The Daemon types a first prompt only into an agent it knows: not a custom command or an override.
  const promptUndeliverable =
    showPrompt &&
    !structuredOn &&
    (!!d.initialPrompt.trim() || (d.includeIssueText && !!issueText?.trim())) &&
    (selectedAgent?.kind === "custom" || !!d.commandOverride);
  const agentCustomized = !!(d.extraArgs || d.commandOverride || d.customInstruction);
  const firstTurnText = d.initialPrompt.trim() !== "" || (d.includeIssueText && !!issueText?.trim());
  // A First message typed before the settings confirmed the runtime stays shown, editable, when
  // the loaded settings no longer send it, so the user can copy or discard it before Launch.
  const heldMessage =
    unconfirmedPromptTyped && !showPrompt && !nameOnly && firstTurnText && !structuredOn && !viewPending;
  // Held in place, disabled, while the view is pending, so the form doesn't grow when it resolves.
  const messageShown = !nameOnly && (showPrompt || structuredOn || (viewPending && d.useStructuredView) || heldMessage);
  const messageHeld = messageShown && !showPrompt && !structuredOn && !heldMessage;
  const plainMessageReady = messageShown && !messageHeld && !heldMessage && !showPrompt && (d.scratch || !!d.path);
  const discardHeldMessage = () => {
    handleChange("initialPrompt", "");
    if (d.includeIssueText) handleChange("includeIssueText", false);
  };
  // Once, when a preselected project's First message appears; only from the Project row focused on open.
  useEffect(() => {
    // The project and the agent list that shows the field arrive asynchronously, with no handler to do this in.
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (!plainMessageReady || messageFocusTried.current || !hasFinePointer()) return;
    messageFocusTried.current = true;
    if (document.activeElement === projectRowRef.current) messageRef.current?.focus();
  }, [plainMessageReady]);
  // A late agent choice without a Structured view removes the field; focus goes to the row that changed it.
  useEffect(() => {
    // The overrides that hide it arrive asynchronously, with no handler to do this in.
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (messageShown || !messageHadFocus.current) return;
    messageHadFocus.current = false;
    if (document.activeElement === document.body) agentRowRef.current?.focus();
  }, [messageShown]);
  const openPanel = (next: Panel) => () => setPanel(next);
  // A deleted Profile needs a way out even when only one other is left, and a failed defaults read a pick to retry.
  const profileRowShown =
    state.profiles.length > 1 ||
    agentsStatus === "missing" ||
    (!!defaultsFailed && defaultsFailed === (d.profile || servedProfile));
  // The title-only form has no Profile row to retry from.
  const retryDefaults = nameOnly && !defaultsReady && !!defaultsFailed && defaultsFailed === servedProfile;
  // The first load failed, yet the form's own values let Launch run without the settings.
  const settingsUnread = !!defaultsFailed && defaultsReady && defaultsFailed === (d.profile || servedProfile);
  const retryServed = !d.profile && ((!nameOnly && !servedProfile) || servedProfileCheck === "failed");
  const retryDefaultsAction = () => {
    if (retryServed) void retryServedProfile();
    else if (retryDefaults) void handleProfileChange("");
    else setDefaultsReload((n) => n + 1);
  };
  const serverDefault = servedProfile ? `Server default (${servedProfile})` : "Server default";
  const foldedSummary = [
    d.extraRepoPaths.length > 0 && "extra repos",
    (alwaysYolo || d.yoloMode) && "yolo",
    d.mcpAccess !== "inherit" && `aoe tools ${MCP_ACCESS_LABEL[d.mcpAccess].toLowerCase()}`,
    d.useWorktree && "worktree",
    d.sandboxEnabled && "sandbox",
    d.group && `group ${d.group}`,
    // Last, so a long title cannot truncate the switches out of the one-line summary.
    d.title.trim() && `title ${d.title.trim()}`,
  ]
    .filter(Boolean)
    .join(", ");
  const effectiveProfile = d.profile || servedProfile;

  const renderPanel = (p: Panel) => {
    switch (p) {
      case "project":
        return (
          <ProjectStep
            data={d}
            wizardOpener={opener}
            profile={effectiveProfile}
            onChange={handleChange}
            initialTab={prefill?.initialTab}
            agents={agents}
            onSelectSavedProject={(overrides, path) => adoptSavedProject(effectiveProfile ?? "", overrides, path)}
            onPicked={() => setPanel(null)}
          />
        );
      case "repos":
        return (
          <ExtraReposPicker
            profile={effectiveProfile}
            primaryPath={d.path}
            selectedPaths={d.extraRepoPaths}
            onChange={(paths) => handleChange("extraRepoPaths", paths)}
            repoBases={d.repoBases}
            onRepoBasesChange={(bases) => handleChange("repoBases", bases)}
            basesEnabled={d.useWorktree && !d.attachExisting}
          />
        );
      case "profile":
        return (
          <ProfilePresetPicker
            profiles={state.profiles}
            selected={d.profile}
            dirty={d.profileDirty}
            onSelect={(name) => void handleProfileChange(name)}
          />
        );
      case "agent":
        return <AgentPanel data={d} onChange={handleChange} agents={agents} commandMaps={commandMaps} />;
      case "worktree":
        return <WorktreePanel data={d} onChange={handleChange} />;
      case "sandbox":
        return <SandboxPanel data={d} onChange={handleChange} />;
    }
  };

  const titleRow = (
    <FieldRow label="Title" htmlFor="wizard-title">
      <input
        id="wizard-title"
        type="text"
        // The only field of a name-only form.
        autoFocus={hasFinePointer() && nameOnly}
        value={d.title}
        onChange={(e) => handleChange("title", e.target.value)}
        placeholder={messageShown ? "From the first message if empty" : "Auto-generated if empty"}
        className={ROW_INPUT}
      />
    </FieldRow>
  );

  const form = nameOnly ? (
    <RowGroup>{titleRow}</RowGroup>
  ) : (
    <div className="space-y-4">
      {prefill?.source && <SourceStrip source={prefill.source} />}
      <RowGroup>
        <NavRow
          label="Project"
          testId="wizard-project-row"
          buttonRef={projectRowRef}
          autoFocus={hasFinePointer() && !showPrompt}
          title={d.scratch ? undefined : d.path || undefined}
          value={
            d.scratch ? (
              "Scratch"
            ) : d.path ? (
              <>
                {basename(d.path)}
                {failed?.row === "project" && <span className="text-status-error"> · {failed.cue}</span>}
              </>
            ) : (
              ""
            )
          }
          placeholder="Choose a project"
          highlight={failed?.row === "project" ? "error" : !d.scratch && !d.path}
          onOpen={openPanel("project")}
        />
        {profileRowShown && (
          <NavRow
            label="Profile"
            value={`${d.profile || serverDefault}${d.profile && d.profileDirty ? " (custom)" : ""}`}
            wrapValue
            onOpen={openPanel("profile")}
          />
        )}
        <NavRow
          label="Agent"
          testId="wizard-agent-row"
          buttonRef={agentRowRef}
          value={`${d.tool}${agentCustomized ? " (customized)" : ""}`}
          onOpen={openPanel("agent")}
        />
        {missingAgent && <MissingAgentNotice agent={missingAgent} agents={agents} onPickAgent={openPanel("agent")} />}
        {messageShown && (
          <textarea
            id="wizard-initial-prompt"
            ref={trackMessage}
            aria-label="First message"
            placeholder="First message (optional)"
            value={d.initialPrompt}
            onChange={(e) => handleChange("initialPrompt", e.target.value)}
            disabled={messageHeld}
            autoFocus={hasFinePointer() && showPrompt}
            rows={4}
            className={`${ROW_INPUT} block resize-y px-4 md:px-3`}
          />
        )}
        {heldMessage && (
          <p
            data-testid="wizard-prompt-held"
            className="px-4 md:px-3 pb-2 text-[11px] md:text-meta text-status-warning-text"
          >
            First message will not be sent in Terminal view. Copy it, then clear the field to launch, or choose a
            Profile that uses Structured view.
            <button type="button" onClick={discardHeldMessage} className={`${BUTTON_INLINE} ml-2`}>
              Discard message
            </button>
          </p>
        )}
        {promptUndeliverable && (
          <p
            data-testid="wizard-prompt-undeliverable"
            className="px-4 md:px-3 pb-2 text-[11px] md:text-meta text-status-warning-text"
          >
            {selectedAgent?.kind === "custom" ? "A custom agent" : "An agent with a command override"} won't receive
            this prompt; type it in the session once it starts.
          </p>
        )}
        {prefill?.template && onEditPreset && (
          <p data-testid="wizard-template" className="px-4 md:px-3 pb-2 text-meta text-text-secondary">
            From the {prefill.source?.kindLabel ?? prefill.template.criterion} preset
            {" \u00b7 "}
            <button type="button" onClick={() => onEditPreset(prefill.template!)} className={BUTTON_INLINE}>
              Edit preset
            </button>
          </p>
        )}
        {issueText && (
          <div data-testid="wizard-issue-text-row" className="border-t border-surface-700/40 [&>div]:border-b-0">
            <SwitchRow
              label="Issue text"
              switchLabel="Add the issue text to the prompt"
              checked={d.includeIssueText}
              onChange={(v) => handleChange("includeIssueText", v)}
            />
            <p className="px-4 pb-2 md:px-3 text-meta text-text-secondary">Not checked by AoE.</p>
          </div>
        )}
      </RowGroup>

      <MoreOptions open={moreOpen} onToggle={toggleMore} summary={foldedSummary}>
        <RowGroup>
          {d.path && !d.scratch && (
            <NavRow
              label="Extra repos"
              value={d.extraRepoPaths.map(basename).join(", ")}
              placeholder="none"
              onOpen={openPanel("repos")}
            />
          )}
          {titleRow}
          <SwitchRow
            label="Yolo mode"
            switchLabel="Yolo mode"
            testId="wizard-yolo-row"
            checked={alwaysYolo || d.yoloMode}
            onChange={(v) => handleChange("yoloMode", v)}
            disabled={alwaysYolo}
            summary={
              agentsStatus !== "ready"
                ? "checking the agent…"
                : alwaysYolo
                  ? `always on for ${d.tool}`
                  : d.yoloMode
                    ? "skips permission prompts"
                    : "asks before running commands"
            }
          />
          <div className="hidden md:contents">
            <SegmentedRow
              label="aoe tools"
              testId="wizard-mcp-access-row"
              value={d.mcpAccess}
              onChange={(v) => handleChange("mcpAccess", v)}
              options={[
                {
                  value: "inherit",
                  label: MCP_ACCESS_LABEL.inherit,
                  name: "Use the project, profile or global setting",
                },
                { value: "tree", label: MCP_ACCESS_LABEL.tree, name: "Own tree" },
                { value: "profile", label: MCP_ACCESS_LABEL.profile, name: "Whole profile" },
                { value: "full", label: MCP_ACCESS_LABEL.full, name: "Everything" },
              ]}
              summary={MCP_ACCESS_SUMMARY[d.mcpAccess]}
              note={
                d.mcpAccess === "inherit"
                  ? undefined
                  : "Setting a reach other than the default needs a recent passphrase."
              }
            />
          </div>
          <SwitchRow
            label="Worktree"
            switchLabel="Create a worktree"
            testId="wizard-worktree-row"
            // A blocked switch left on still shows on and can be turned off; it is what the create sends.
            checked={d.useWorktree}
            onChange={(v) => handleChange("useWorktree", v)}
            disabled={!!worktreeBlocked && !d.useWorktree}
            summary={worktreeBlocked ?? (d.useWorktree ? worktreeSummary(d) : "run in the repo folder")}
            onConfigure={!worktreeBlocked && d.useWorktree ? openPanel("worktree") : undefined}
            info={
              <WorktreeInfo
                onOpenSettings={() => {
                  onClose();
                  onOpenSettingsTab("worktrees");
                }}
              />
            }
          />
          <SwitchRow
            label="Sandbox"
            switchLabel="Run in a safe container"
            testId="wizard-sandbox-row"
            checked={d.sandboxEnabled}
            onChange={(v) => handleChange("sandboxEnabled", v)}
            disabled={d.sandboxRequired || (!!sandboxBlocked && !d.sandboxEnabled)}
            highlight={failed?.row === "sandbox" ? "error" : undefined}
            summary={
              sandboxBlocked == null && d.sandboxEnabled ? (
                <SandboxImageSummary cue={sandboxCue} status={imageStatus?.label ?? null} image={d.sandboxImage} />
              ) : (
                <>
                  {sandboxCue && <span className="text-status-error">{sandboxCue} · </span>}
                  {sandboxBlocked ?? "run on the host"}
                </>
              )
            }
            onConfigure={!sandboxBlocked && d.sandboxEnabled ? openPanel("sandbox") : undefined}
            info={
              d.sandboxRequired && (
                <InfoPopover title="Why is the Sandbox required?">
                  <p className="mt-1 text-text-secondary">
                    <code>sandbox.required</code> is on in the global config on the computer running AoE, so every
                    Session runs in a Sandbox. It can&apos;t be changed from the dashboard.
                  </p>
                </InfoPopover>
              )
            }
          />
          <FieldRow label="Group" htmlFor="wizard-group">
            <GroupCombobox
              id="wizard-group"
              value={d.group}
              onChange={(v) => handleChange("group", v)}
              groups={state.groupsFor === groupsKey ? state.groups : NO_GROUPS}
            />
          </FieldRow>
        </RowGroup>
        {pullOffer?.running && (
          <div ref={pullLatestRef}>
            <WaitForUpdateChoice
              progress={pullOffer.running}
              wait={pullLatestChecked(pullOffer, d.pullLatestImage)}
              onChange={(wait) => handleChange("pullLatestImage", wait)}
            />
          </div>
        )}
        {pullOffer && !pullOffer.running && (
          <div ref={pullLatestRef} className="flex flex-col gap-1" data-testid="wizard-pull-latest">
            <label className={`flex items-center gap-2 ${pullOffer.command ? "" : "cursor-pointer"}`}>
              <input
                ref={pullChoiceRef}
                type="checkbox"
                className="accent-brand-600"
                checked={pullLatestChecked(pullOffer, d.pullLatestImage)}
                disabled={!!pullOffer.command}
                onChange={(e) => handleChange("pullLatestImage", e.target.checked)}
                aria-describedby="wizard-pull-latest-hint"
              />
              <span className={`text-sm ${pullOffer.command ? "text-text-dim" : "text-text-secondary"}`}>
                Pull latest image first
              </span>
            </label>
            <div id="wizard-pull-latest-hint" className="pl-6 text-meta text-text-secondary" aria-live="polite">
              {pullOffer.command ? (
                <>
                  <CopyCommand command={pullOffer.command} />
                  <span className="block">{PULL_GATED_HINT}</span>
                </>
              ) : (
                PULL_LATEST_HINT
              )}
            </div>
          </div>
        )}
      </MoreOptions>
    </div>
  );

  const footerClass = "px-5 max-md:px-4 py-3 border-t border-surface-700/50";

  // Portaled to the body: under the app shell's fixed layers its z-[60] would only rank
  // inside theirs, and body-level z-50 layers (hover tooltips) would paint over it.
  return createPortal(
    <ModalFrame
      layer="z-[60]"
      onBackdrop={onClose}
      // Phones get a bottom sheet sized to its content, so Launch sits under the last row
      // within thumb reach; a long panel grows it to just below the notch and scrolls.
      panelClassName="outline-none md:max-w-lg md:max-h-[min(720px,90vh)]"
      panelProps={{
        ref: panelRef,
        tabIndex: -1,
        "data-testid": "session-wizard",
        "data-no-bare-shortcuts": true,
        role: "dialog",
        "aria-modal": true,
        "aria-labelledby": "session-wizard-title",
      }}
      outside={
        <>
          {globConfirm && (
            <VolumeIgnoresGlobDialog globs={globConfirm.globs} onConfirm={handleGlobConfirm} onCancel={cancelPending} />
          )}
          {extensionOffer && (
            <AgentExtensionDialog
              offer={extensionOffer.offer}
              notice={extensionOfferNotice}
              onInstall={() => handleExtensionOfferDecision(true)}
              onSkip={() => handleExtensionOfferDecision(false)}
            />
          )}
          {hooksTrust && (
            <HooksTrustDialog
              onCreate={hooksTrust.info.onCreate}
              onLaunch={hooksTrust.info.onLaunch}
              onDestroy={hooksTrust.info.onDestroy}
              needsMcpTrust={hooksTrust.info.needsMcpTrust}
              mcpSummaries={hooksTrust.mcpSummaries}
              onConfirm={handleHooksTrustConfirm}
              onCancel={cancelPending}
            />
          )}
        </>
      }
    >
      <DialogHeader
        as="h1"
        titleId="session-wizard-title"
        title="New session"
        end={<CloseButton buttonRef={closeRef} onClick={onClose} />}
      />
      <div data-wizard-scroll className={DIALOG_BODY}>
        {(retryServed || retryDefaults || settingsUnread) && (
          <div
            role="alert"
            className="mb-4 rounded-lg border border-status-warning/40 bg-status-warning/5 px-3 py-2 text-[15px] md:text-sm text-text-secondary"
          >
            {/* Which Profile is served decides whose defaults to load, so that retry comes first. */}
            {retryServed
              ? "The server profile could not be loaded. Session defaults cannot be resolved yet."
              : `Could not load the defaults for profile ${defaultsFailed}.`}
            <button
              type="button"
              disabled={
                retryServed
                  ? resolvingServedProfile || !onRetryServedProfile
                  : retryDefaults && (profileSwitching || servedProfileCheck === "checking")
              }
              onClick={retryDefaultsAction}
              className={`${BUTTON_INLINE} ml-2`}
            >
              {retryServed ? "Retry server profile" : "Retry defaults"}
            </button>
          </div>
        )}
        {panel ? (
          <>
            <PanelHeader title={PANEL_TITLE[panel]} onBack={() => setPanel(null)} />
            {renderPanel(panel)}
          </>
        ) : (
          form
        )}
      </div>
      {!panel ? (
        <div className={footerClass}>
          <LaunchFooter
            data={d}
            isSubmitting={state.isSubmitting}
            held={rechecking}
            failure={
              state.failure &&
              failed && (
                <CreateFailureBox
                  key={state.failure.reference ?? ""}
                  failure={state.failure}
                  view={failed}
                  output={progress?.output ?? []}
                  onAction={(action) => void handleFailureAction(action)}
                  busy={rechecking}
                  blocked={resendBlocked}
                />
              )
            }
            error={
              state.error ??
              // A deleted Profile also fails the project lookup, which reselecting can't fix.
              (!nameOnly && agentsStatus === "missing" ? profileMissingError(agentsKey) : null) ??
              (projectUnresolved ? REGISTRY_UNRESOLVED_ERROR : null) ??
              (defaultsFailed && !defaultsReady && defaultsFailed === (d.profile || servedProfile) && !retryDefaults
                ? `Could not load the defaults for profile ${defaultsFailed}. Choose a Profile to retry.`
                : null) ??
              // A name-only form hides Yolo, so the list matters there only while it leaves no Agent to launch.
              (agentsStatus === "failed" && (!nameOnly || !d.tool) ? AGENTS_UNAVAILABLE_ERROR : null) ??
              (unknownOutcome ? UNKNOWN_OUTCOME_ERROR : null) ??
              (launchDropped ? STALE_REQUEST_ERROR : null)
            }
            onSubmit={() => void handleSubmit()}
            onChooseProject={!nameOnly && !d.scratch && !d.path && !unknownOutcome ? openPanel("project") : undefined}
            nameOnly={nameOnly}
            defaultsReady={formReady && !(d.sandboxEnabled && !state.dockerChecked)}
          />
        </div>
      ) : (
        <div className={footerClass}>
          <button type="button" onClick={() => setPanel(null)} className={`${BUTTON_SECONDARY} w-full`}>
            Done
          </button>
        </div>
      )}
    </ModalFrame>,
    document.body,
  );
}
