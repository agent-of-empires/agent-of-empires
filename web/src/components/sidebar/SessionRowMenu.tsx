import { Fragment, useId, useLayoutEffect, useRef, useState, type RefObject } from "react";
import {
  Archive,
  ArrowLeftRight,
  UserRoundCog,
  ChevronRight,
  CircleDot,
  CircleStop,
  Container,
  ExternalLink,
  EyeClosed,
  EyeOff,
  FolderPen,
  FolderPlus,
  Focus,
  Folders,
  ShieldCheck,
  GitFork,
  Moon,
  Pencil,
  Pin,
  Play,
  Plug,
  Plus,
  ScrollText,
  SquareTerminal,
  Sparkles,
  SquareArrowOutUpRight,
  Trash2,
} from "lucide-react";
import type { SessionResponse } from "../../lib/types";
import { triageMenuShape, triageStateOf } from "../../lib/sidebarSort";
import { MENU_ITEM } from "../../lib/surfaces";
import { sandboxCleanupGuidance } from "../../lib/sandboxCleanup";
import type { BulkTriageBuckets } from "../../lib/sidebarBulk";
import { usePluginUiEntries } from "../../lib/pluginUiContext";
import { recordLinkLabel, sessionRecordLinks } from "../../lib/pluginUi";
import type { Surface } from "../../lib/sessionSurface";
import { pluginLinkProps } from "../plugin/slotPayload";
import { MenuChoiceRow, MenuHeading, MenuItem, MenuSeparator } from "../ContextMenu";
import { SNOOZE_PRESETS } from "./format";
import type { NotifyPreset, RowModel } from "./rowModel";
import type { SessionAction } from "./sessionActionTargets";
import type { RowBulkApi } from "./types";

// MenuItem sizes its icon; `className` only turns or tints one.
const icon = (Icon: typeof Pin, className?: string) => <Icon className={className} />;
const PinIcon = () => icon(Pin, "-rotate-45");

/** Count-labelled triage for a multi-selection; single-row actions are absent here. */
export function BulkTriageMenuItems({
  buckets,
  api,
  onDone,
}: {
  buckets: BulkTriageBuckets;
  api: RowBulkApi;
  onDone: () => void;
}) {
  const act = (run: () => void) => () => {
    onDone();
    run();
  };
  const item = (list: typeof buckets.pinnable, verb: string, id: string, glyph: React.ReactNode, run: () => void) =>
    list.length > 0 && (
      <MenuItem testId={`sidebar-context-menu-bulk-${id}`} icon={glyph} onClick={act(run)}>
        {verb} {list.length}
      </MenuItem>
    );
  return (
    <>
      {item(buckets.pinnable, "Pin", "pin", <PinIcon />, () => api.pin(buckets.pinnable, true))}
      {item(buckets.unpinnable, "Unpin", "unpin", <PinIcon />, () => api.pin(buckets.unpinnable, false))}
      {item(buckets.archivable, "Archive", "archive", icon(Archive), () => api.archive(buckets.archivable, true))}
      {item(buckets.unarchivable, "Unarchive", "unarchive", icon(Archive), () =>
        api.archive(buckets.unarchivable, false),
      )}
      {buckets.snoozable.length > 0 && (
        <>
          <MenuHeading>Snooze {buckets.snoozable.length}</MenuHeading>
          <div className="grid grid-cols-4 gap-1 px-2 pb-1">
            {SNOOZE_PRESETS.map((preset) => (
              <button
                key={preset.minutes}
                type="button"
                data-testid="sidebar-context-menu-bulk-snooze"
                onClick={act(() => api.snooze(buckets.snoozable, preset.minutes))}
                className="rounded-lg px-1 py-1.5 max-md:py-2.5 md:text-meta max-md:text-[13px] text-text-secondary hover:bg-surface-700/60 hover:text-text-primary cursor-pointer transition-colors"
              >
                {preset.label}
              </button>
            ))}
          </div>
        </>
      )}
      {item(buckets.unsnoozable, "Unsnooze", "unsnooze", icon(Moon), () => api.snooze(buckets.unsnoozable, null))}
    </>
  );
}

export interface SingleRowActions {
  newSession?: () => void;
  rename: () => void;
  editWorkdir: () => void;
  addProject: () => void;
  editGroup: () => void;
  editMcpAccess: () => void;
  switchView: (sessionId: string) => void;
  switchAgent: (sessionId: string) => void;
  switchAccount: (sessionId: string) => void;
  fork: (sessionId: string) => void;
  autoName: (sessionId: string) => void;
  summarize: (sessionId: string) => void;
  /** Shows only this session in the current window (focus mode). */
  showOnly: (sessionId: string) => void;
  /** Opens the session alone in a new window; absent where a second window cannot open (phones). */
  openOwnWindow?: (sessionId: string) => void;
  stop: (sessionId: string) => void;
  start: (sessionId: string) => void;
  retrySandboxCleanup?: (sessionId: string) => void;
  recreateContainer: (sessionId: string) => void;
  mcpServers?: (sessionId: string) => void;
  notify: (preset: NotifyPreset) => void;
  pin: () => void;
  archive: () => void;
  openSnooze: () => void;
  unsnooze: () => void;
  ignore: (sessionId: string) => void;
  hide: (sessionId: string) => void;
  reclaimOwnership: (sessionId: string) => void;
  unread: () => void;
  remove: () => void;
}

// Default follows the settings, so only the overrides explain themselves.
const NOTIFY_OPTIONS: { preset: NotifyPreset; label: string; hint?: string }[] = [
  { preset: "off", label: "Off", hint: "No notifications from this session" },
  { preset: "default", label: "Default" },
  { preset: "all", label: "All", hint: "Notifies when waiting, idle, or on error" },
];

/** Hide's second line: why a Session hidden by its Group offers Unhide group, or what Hide keeps. */
function hiddenDetail(targets: SessionResponse[]): string | undefined {
  const only = targets.length === 1 ? targets[0]! : null;
  if (only?.hidden_at != null) return undefined;
  if (only?.hidden_group != null) return `Hidden with group ${only.hidden_group}`;
  return "Moves it to Hidden; it keeps running but goes quiet";
}

/** Icon-over-label button for the quick triage row. */
function QuickAction({
  onClick,
  testId,
  glyph,
  pressed,
  children,
}: {
  onClick: () => void;
  testId: string;
  glyph: React.ReactNode;
  /** For an in-place toggle, which keeps the menu open. */
  pressed?: boolean;
  children: React.ReactNode;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      data-testid={testId}
      aria-pressed={pressed}
      className={`flex flex-1 min-w-0 flex-col items-center gap-1 rounded-lg px-1 py-2 max-md:py-2.5 md:text-meta max-md:text-[12px] hover:text-text-primary cursor-pointer transition-colors ${
        pressed ? "bg-brand-600/20 text-text-primary" : "text-text-secondary hover:bg-surface-700/60"
      }`}
    >
      {glyph}
      <span className="truncate max-w-full">{children}</span>
    </button>
  );
}

/** Tiers of menu items, with a separator only between two that show something. */
function Tiers({ tiers }: { tiers: React.ReactNode[][] }) {
  // Keyed by position in `tiers`, so a tier emptying while the menu is open doesn't remount the rest.
  const shown = tiers
    .map((tier, key) => ({ key, items: tier.filter(Boolean) }))
    .filter(({ items }) => items.length > 0);
  return (
    <>
      {shown.map(({ key, items }, n) => (
        <Fragment key={key}>
          {n > 0 && <MenuSeparator />}
          {items}
        </Fragment>
      ))}
    </>
  );
}

export function SingleRowMenuItems({
  model,
  readOnly,
  unreadEnabled,
  actions: a,
  offerFor,
  deviceLocalFor,
  extraItems,
  onClose,
  menuRef,
}: {
  model: RowModel;
  readOnly?: boolean;
  unreadEnabled: boolean;
  actions: SingleRowActions;
  offerFor: (session: SessionResponse) => Surface;
  deviceLocalFor: (session: SessionResponse) => boolean | undefined;
  /** Plugin-contributed items, placed above Move to Trash…. */
  extraItems?: React.ReactNode;
  /** Closes the menu after a link item is picked. */
  onClose?: () => void;
  /** The open menu, for restoring focus when a focused record link unmounts. */
  menuRef?: RefObject<HTMLDivElement | null>;
}) {
  const [moreOpen, setMoreOpen] = useState(false);
  const moreId = useId();
  const [pickerOpen, setPickerOpen] = useState<SessionAction | null>(null);
  const pluginEntries = usePluginUiEntries();
  const recordLinks = sessionRecordLinks(pluginEntries, model.firstSession?.id).filter(
    (link) => link.url !== model.sourceLink?.url,
  );
  const recordRefs = useRef(new Map<string, HTMLAnchorElement>());
  const focusedRecord = useRef<string | null>(null);
  useLayoutEffect(() => {
    const key = focusedRecord.current;
    if (!key) return;
    if (recordRefs.current.get(key)?.isConnected) return;
    focusedRecord.current = null;
    const active = document.activeElement;
    if (active && active !== document.body && active.isConnected) return;
    const root = menuRef?.current;
    const target =
      root?.querySelector<HTMLElement>('[data-testid="sidebar-context-menu-open-link"]') ??
      root?.querySelector<HTMLElement>('[role="menuitem"]:not([aria-disabled="true"]), button:not([disabled])');
    target?.focus({ preventScroll: true });
  });
  const { actionTargets: t } = model;
  const write = !readOnly;
  // A targeted item shows only when some sibling is a target and it can `run`, which by default needs write access.
  const item = (
    action: SessionAction,
    props: Omit<TargetedItemProps, "targets" | "open" | "onToggle" | "onRun">,
    run: ((sessionId: string) => void) | undefined = write ? a[action] : undefined,
    targets: SessionResponse[] = t[action],
  ) =>
    run &&
    targets.length > 0 && (
      <TargetedItem
        key={action}
        {...props}
        targets={targets}
        open={pickerOpen === action}
        onToggle={() => setPickerOpen((o) => (o === action ? null : action))}
        onRun={run}
      />
    );
  const notifyHint = NOTIFY_OPTIONS.find((o) => o.preset === model.notifyPreset)?.hint;
  const moreTiers = [
    // Window entries change no state, so a read-only dashboard offers them too.
    [
      item(
        "showOnly",
        {
          label: "Show only this Session",
          testId: "sidebar-context-menu-show-only",
          glyph: icon(Focus),
          indent: true,
        },
        a.showOnly,
      ),
      item(
        "openOwnWindow",
        {
          label: "Open in its own window",
          testId: "sidebar-context-menu-own-window",
          glyph: icon(SquareArrowOutUpRight),
          indent: true,
        },
        a.openOwnWindow,
      ),
    ],
    [
      item("summarize", {
        label: "Summarize conversation",
        testId: "sidebar-context-menu-summarize",
        glyph: icon(ScrollText),
        indent: true,
      }),
      item("autoName", {
        label: "Auto-name now",
        testId: "sidebar-context-menu-auto-name",
        glyph: icon(Sparkles),
        indent: true,
      }),
      item("switchAgent", {
        label: "Switch agent",
        testId: "sidebar-context-menu-switch-agent",
        glyph: icon(ArrowLeftRight),
        indent: true,
      }),
      item("switchAccount", {
        label: "Switch account",
        testId: "sidebar-context-menu-switch-account",
        glyph: icon(UserRoundCog),
        indent: true,
      }),
      item("mcpServers", {
        label: "MCP servers",
        testId: "sidebar-context-menu-mcp-servers",
        glyph: icon(Plug),
        indent: true,
      }),
    ],
    [
      write && (
        <MenuItem
          key="edit-group"
          onClick={a.editGroup}
          testId="sidebar-context-menu-edit-group"
          icon={icon(Folders)}
          indent
        >
          Move to another group
        </MenuItem>
      ),
      write && !!model.sessionId && (
        <MenuItem
          key="edit-mcp-access"
          onClick={a.editMcpAccess}
          testId="sidebar-context-menu-edit-mcp-access"
          icon={icon(ShieldCheck)}
          indent
        >
          aoe tools reach
        </MenuItem>
      ),
      write && !!model.sessionId && model.canAddProject && (
        <MenuItem
          key="add-project"
          onClick={a.addProject}
          testId="sidebar-context-menu-add-project"
          icon={icon(FolderPlus)}
          indent
        >
          Add project
        </MenuItem>
      ),
      write && model.canEditWorkdir && (
        <MenuItem
          key="edit-workdir"
          onClick={a.editWorkdir}
          testId="sidebar-context-menu-edit-workdir"
          icon={icon(FolderPen)}
          indent
        >
          Rename workdir
        </MenuItem>
      ),
    ],
    [
      item("recreateContainer", {
        label: "Recreate container",
        detail: "Resets anything installed inside it",
        testId: "sidebar-context-menu-recreate-container",
        glyph: icon(Container),
        indent: true,
      }),
    ],
    [
      item("hide", {
        label: "Hide",
        singleLabel: (s) => (s.hidden_at != null ? "Unhide" : s.hidden_group != null ? "Unhide group" : "Hide"),
        targetDetail: (s) =>
          s.hidden_at != null ? "hidden" : s.hidden_group != null ? `hidden with ${s.hidden_group}` : "shown",
        detail: hiddenDetail(t.hide),
        testId: "sidebar-context-menu-hide",
        glyph: icon(EyeClosed),
      }),
    ],
    [
      item("ignore", {
        label: "Ignore managed session",
        singleLabel: (s) => (s.ignored_at != null ? "Unignore session" : "Ignore managed session"),
        targetDetail: (s) => (s.ignored_at != null ? "ignored" : "not ignored"),
        detail: "Keeps it live without archive or trash",
        testId: "sidebar-context-menu-ignore",
        glyph: icon(EyeOff),
      }),
      item("reclaimOwnership", {
        label: "Take ownership",
        singleLabel: (s) => (s.parent_session_id ? "Take ownership back" : "Take ownership"),
        detail: "Removes the manager link and clears Ignore",
        testId: "sidebar-context-menu-reclaim-ownership",
        glyph: icon(UserRoundCog),
      }),
    ],
  ];
  return (
    <Tiers
      tiers={[
        [write && <TriageRow key="triage" model={model} unreadEnabled={unreadEnabled} actions={a} />],
        [
          write && (
            <MenuItem key="rename" onClick={a.rename} testId="sidebar-context-menu-rename" icon={icon(Pencil)}>
              Rename
            </MenuItem>
          ),
          model.sourceLink && (
            <a
              key="open-source"
              role="menuitem"
              href={model.sourceLink.url}
              target="_blank"
              rel="noopener noreferrer"
              data-testid="sidebar-context-menu-open-source"
              className={MENU_ITEM}
              onClick={onClose}
            >
              <span className="flex shrink-0 [&>*]:size-4 max-md:[&>*]:size-[18px]" aria-hidden="true">
                {icon(ExternalLink)}
              </span>
              <span className="min-w-0 flex-1 truncate">Open in {model.sourceLink.provider} ↗</span>
            </a>
          ),
          ...recordLinks.map((link) => {
            const linkProps = pluginLinkProps(link.url);
            return (
              <a
                key={`open-record-${link.key}`}
                ref={(el) => {
                  if (el) recordRefs.current.set(link.key, el);
                  else recordRefs.current.delete(link.key);
                }}
                role="menuitem"
                data-testid="sidebar-context-menu-open-link"
                className={MENU_ITEM}
                {...linkProps}
                onFocus={() => (focusedRecord.current = link.key)}
                onBlur={() => {
                  if (focusedRecord.current === link.key) focusedRecord.current = null;
                }}
                onClick={(e) => {
                  linkProps.onClick(e);
                  onClose?.();
                }}
              >
                <span className="flex shrink-0 [&>*]:size-4 max-md:[&>*]:size-[18px]" aria-hidden="true">
                  {icon(ExternalLink)}
                </span>
                <span className="min-w-0 flex-1 truncate">{recordLinkLabel(link)}</span>
              </a>
            );
          }),
        ],
        [
          item("stop", { label: "Stop", testId: "sidebar-context-menu-stop", glyph: icon(CircleStop) }),
          item("start", { label: "Start", testId: "sidebar-context-menu-start", glyph: icon(Play) }),
          ...model.pendingSandboxCleanup.map((s) => {
            if (!s.sandbox_cleanup || (write && a.retrySandboxCleanup && t.retrySandboxCleanup.includes(s)))
              return null;
            const guidance = sandboxCleanupGuidance(s.sandbox_cleanup, true);
            return (
              <p key={`sandbox-cleanup:${s.id}`} className="px-3 py-1 font-sans text-meta text-text-secondary">
                {model.sessionCount > 1 && <span className="font-mono">{s.title}: </span>}
                {guidance}
              </p>
            );
          }),
          item("retrySandboxCleanup", {
            label: "Retry sandbox cleanup",
            testId: "sidebar-context-menu-retry-sandbox-cleanup",
            glyph: icon(Container),
          }),
          item(
            "switchView",
            {
              label: "Switch view",
              singleLabel: (s) => {
                const structured = offerFor(s) === "structured";
                if (deviceLocalFor(s)) {
                  return structured ? "Show structured view on this device" : "Show terminal on this device";
                }
                return structured ? "Switch to structured view…" : "Switch to terminal…";
              },
              targetDetail: (s) => `${s.status}, ${deviceLocalFor(s) ? "on this device" : "for everyone"}`,
              testId: "sidebar-context-menu-switch-view",
              glyph: icon(SquareTerminal),
            },
            write ? a.switchView : undefined,
            model.actionTargets.switchView,
          ),
        ],
        [
          item("fork", { label: "Fork session", testId: "sidebar-context-menu-fork", glyph: icon(GitFork) }),
          write && a.newSession && (
            <MenuItem
              key="new-session"
              onClick={a.newSession}
              testId="sidebar-context-menu-new-session"
              icon={icon(Plus)}
            >
              New session in this project
            </MenuItem>
          ),
        ],
        [
          moreTiers.some((tier) => tier.some(Boolean)) && (
            <Fragment key="more">
              <MenuItem
                onClick={() => setMoreOpen((o) => !o)}
                testId="sidebar-context-menu-more"
                ariaExpanded={moreOpen}
                ariaControls={moreId}
                icon={icon(ChevronRight, `transition-transform ${moreOpen ? "rotate-90" : ""}`)}
              >
                More
              </MenuItem>
              <div id={moreId} hidden={!moreOpen}>
                <Tiers tiers={moreTiers} />
              </div>
            </Fragment>
          ),
        ],
        [
          <MenuChoiceRow key="notify" label="Notify" hint={notifyHint}>
            <div
              role="group"
              aria-label="Notify"
              className="flex flex-1 rounded-lg border border-surface-700/60 bg-surface-900 p-0.5"
            >
              {NOTIFY_OPTIONS.map(({ preset, label }) => (
                <button
                  key={preset}
                  type="button"
                  onClick={() => a.notify(preset)}
                  data-testid={`sidebar-context-menu-notify-${preset}`}
                  aria-pressed={model.notifyPreset === preset}
                  className={`flex-1 rounded-md px-2 py-1 max-md:py-2 text-[12px] md:text-meta cursor-pointer transition-colors ${
                    model.notifyPreset === preset
                      ? "bg-brand-600/20 text-text-primary"
                      : "text-text-secondary hover:text-text-primary"
                  }`}
                >
                  {label}
                </button>
              ))}
            </div>
          </MenuChoiceRow>,
        ],
        [extraItems && <Fragment key="plugin">{extraItems}</Fragment>],
        [
          write && (
            <MenuItem key="trash" onClick={a.remove} testId="sidebar-context-menu-delete" icon={icon(Trash2)} danger>
              Move to Trash…
            </MenuItem>
          ),
        ],
      ]}
    />
  );
}

interface TargetedItemProps {
  label: string;
  /** A second line under the label. */
  detail?: string;
  /** Label when exactly one sibling is a target and no choice is needed. */
  singleLabel?: (s: SessionResponse) => string;
  /** Each sibling's line in the picker. */
  targetDetail?: (s: SessionResponse) => string;
  testId: string;
  glyph: React.ReactNode;
  indent?: boolean;
  targets: SessionResponse[];
  open: boolean;
  onToggle: () => void;
  onRun: (sessionId: string) => void;
}

/** A session-scoped action: runs on its only target, or discloses a list of siblings to choose from. */
function TargetedItem({
  label,
  detail,
  singleLabel,
  targetDetail = (s) => s.status,
  testId,
  glyph,
  indent,
  targets,
  open,
  onToggle,
  onRun,
}: TargetedItemProps) {
  const pickerId = useId();
  const titleOf = (s: SessionResponse) => s.title.trim() || "Untitled session";
  // Siblings can share a title (a worktree's default is its branch) and a status; an id tells them apart.
  const clashes = (s: SessionResponse) =>
    targets.some((t) => t !== s && titleOf(t) === titleOf(s) && targetDetail(t) === targetDetail(s));
  if (targets.length === 0) return null;
  if (targets.length === 1) {
    const only = targets[0]!;
    return (
      <MenuItem onClick={() => onRun(only.id)} testId={testId} icon={glyph} indent={indent} detail={detail}>
        {singleLabel?.(only) ?? label}
      </MenuItem>
    );
  }
  return (
    <>
      <MenuItem
        onClick={onToggle}
        testId={testId}
        ariaExpanded={open}
        ariaControls={pickerId}
        icon={glyph}
        indent={indent}
        detail={detail}
      >
        {label}…
      </MenuItem>
      <div id={pickerId} hidden={!open} className="pl-3">
        {targets.map((s) => (
          <MenuItem
            key={s.id}
            onClick={() => onRun(s.id)}
            testId={`${testId}-target`}
            indent
            trailing={`${targetDetail(s)}${clashes(s) ? ` #${s.id.slice(0, 8)}` : ""}`}
          >
            <span className="text-text-primary">{titleOf(s)}</span>
          </MenuItem>
        ))}
      </div>
    </>
  );
}

/** Pin, archive, snooze and read state as one row, gated so contradictory toggles never show; see `triageMenuShape`. */
function TriageRow({
  model,
  unreadEnabled,
  actions: a,
}: {
  model: RowModel;
  unreadEnabled: boolean;
  actions: SingleRowActions;
}) {
  const shape = triageMenuShape(
    triageStateOf({
      isPinned: model.effectivePinned,
      isArchived: model.effectiveArchived,
      isSnoozed: model.effectiveSnoozed,
    }),
  );
  const glyph = (Icon: typeof Pin, className = "") => <Icon className={`h-4 w-4 ${className}`.trim()} />;
  return (
    <div className="flex gap-1 px-2 py-1">
      {(shape.showPin || shape.showUnpin) && (
        <QuickAction
          onClick={a.pin}
          testId="sidebar-context-menu-pin"
          glyph={glyph(Pin, "-rotate-45")}
          pressed={shape.showUnpin}
        >
          {shape.showPin ? "Pin" : "Pinned"}
        </QuickAction>
      )}
      {(shape.showArchive || shape.showUnarchive) && (
        <QuickAction onClick={a.archive} testId="sidebar-context-menu-archive" glyph={glyph(Archive)}>
          {shape.showArchive ? "Archive" : "Unarchive"}
        </QuickAction>
      )}
      {shape.showSnooze && (
        <QuickAction onClick={a.openSnooze} testId="sidebar-context-menu-snooze" glyph={glyph(Moon)}>
          Snooze
        </QuickAction>
      )}
      {shape.showUnsnooze && (
        <QuickAction onClick={a.unsnooze} testId="sidebar-context-menu-unsnooze" glyph={glyph(Moon)}>
          Unsnooze
        </QuickAction>
      )}
      {unreadEnabled && (
        <QuickAction
          onClick={a.unread}
          testId="sidebar-context-menu-unread"
          glyph={glyph(CircleDot)}
          pressed={model.effectiveUnread}
        >
          Unread
        </QuickAction>
      )}
    </div>
  );
}
