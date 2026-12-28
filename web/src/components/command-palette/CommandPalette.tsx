import { type KeyboardEvent as ReactKeyboardEvent, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Command, defaultFilter } from "cmdk";
import { StatusGlyph } from "../StatusGlyph";
import { CheatOverlay } from "./CheatOverlay";
import { GROUP_ORDER, TAB_ORDER, type PaletteTab } from "./groups";
import type { CommandAction, CommandActionGroup } from "./types";
import { matchCheat, type CheatEffect } from "../../lib/cheats";
import { reportInfo } from "../../lib/toastBus";
import { reportFeatureUse } from "../../lib/featureUse";
import { BACKDROP, DIALOG } from "../../lib/surfaces";

const KBD =
  "font-mono text-[10px] md:text-meta px-1.5 py-0.5 rounded-md bg-surface-900 border border-surface-700 text-text-muted";
// MENU_ITEM's rows, as cmdk items: cmdk marks the highlighted one with data-selected.
const ITEM = "flex items-center gap-2 px-3 h-9 max-md:h-11 rounded-lg md:text-body max-md:text-[15px]";

// The cmdk item value; the pre-filter and <Command.Item> must use the same string.
function actionValue(a: CommandAction): string {
  return `${a.id} ${[a.title, a.subtitle ?? "", ...(a.keywords ?? [])].join(" ")}`;
}

// Short queries scatter-match across id and keywords at ~0.15; real hits score ~0.9.
const MIN_SCORE = 0.3;

// Shared by the group pre-filter and <Command filter>. Conversation hits were
// matched server-side by content, so they are always kept.
function scoreValue(value: string, search: string): number {
  if (value.startsWith("conversation:")) return 1;
  if (!search) return 1;
  const score = defaultFilter!(value, search) ?? 0;
  return score >= MIN_SCORE ? score : 0;
}

function matches(a: CommandAction, search: string): boolean {
  return scoreValue(actionValue(a), search) > 0;
}

interface Props {
  open: boolean;
  onClose: () => void;
  actions: CommandAction[];
  /** Receives the search text so the host can run a conversation-content search. */
  onSearchChange?: (query: string) => void;
  searching?: boolean;
}

export function CommandPalette({ open, onClose, actions, onSearchChange, searching }: Props) {
  const inputRef = useRef<HTMLInputElement>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);
  const [search, setSearch] = useState("");
  const [activeTab, setActiveTab] = useState<PaletteTab>("All");
  // `id` is the overlay key, so retyping the same cheat replays it.
  const [cheat, setCheat] = useState<{ effect: CheatEffect; id: number } | null>(null);

  const handleSearchChange = (value: string) => {
    const hit = matchCheat(value);
    if (hit) {
      reportFeatureUse("cheat_code");
      reportInfo(hit.toast);
      setCheat((prev) => ({ effect: hit.effect, id: (prev?.id ?? 0) + 1 }));
      setSearch("");
      onSearchChange?.("");
      return;
    }
    setSearch(value);
    onSearchChange?.(value);
  };

  // Restore focus to the launcher on close; captured before focusing the input.
  useEffect(() => {
    if (!open) return;
    previousFocusRef.current = document.activeElement as HTMLElement | null;
    const t = setTimeout(() => inputRef.current?.focus(), 0);
    return () => {
      clearTimeout(t);
      const prev = previousFocusRef.current;
      // A focus primer only carried the tap's gesture so iOS would raise the keyboard; refocusing it reopens it.
      if (prev?.isConnected && !prev.hasAttribute("data-focus-primer")) prev.focus();
      // An action can replace the pane its launcher lived in. Focus the surface that took its
      // place rather than dropping keyboard navigation on the page body. The dashboard keeps
      // other Sessions' views mounted and inert, so target the one that is not.
      else if (!prev?.isConnected) {
        const fallback = [...document.querySelectorAll<HTMLElement>("[data-focus-fallback]")].find(
          (element) => !element.closest("[inert]"),
        );
        fallback?.focus({ preventScroll: true });
      }
    };
  }, [open]);

  // Reset on the open->closed edge during render.
  const [wasOpen, setWasOpen] = useState(open);
  if (open !== wasOpen) {
    setWasOpen(open);
    if (!open) {
      setSearch("");
      setCheat(null);
      setActiveTab("All");
    }
  }

  // Stable so typing does not reset the overlay timer.
  const clearCheat = useCallback(() => setCheat(null), []);

  // Only rows that survive the filter, so tabs and the count match what renders.
  const grouped = useMemo(() => {
    const map = new Map<CommandActionGroup, CommandAction[]>();
    for (const g of GROUP_ORDER) map.set(g, []);
    for (const a of actions) {
      const arr = map.get(a.group);
      if (arr && matches(a, search)) arr.push(a);
    }
    return map;
  }, [actions, search]);

  // Conversations stays reachable while its content search is in flight.
  const tabs = useMemo(
    () =>
      TAB_ORDER.filter(
        (t) => t === "All" || (grouped.get(t)?.length ?? 0) > 0 || (t === "Conversations" && !!searching),
      ),
    [grouped, searching],
  );

  if (activeTab !== "All" && !tabs.includes(activeTab)) setActiveTab("All");

  const visibleGroups = activeTab === "All" ? GROUP_ORDER : [activeTab];
  const visibleCount = visibleGroups.reduce((n, g) => n + (grouped.get(g)?.length ?? 0), 0);

  if (!open) return null;

  const run = (action: CommandAction) => {
    onClose();
    queueMicrotask(() => action.perform());
  };

  const cycleTab = (dir: 1 | -1) => {
    if (tabs.length < 3) return;
    const i = tabs.indexOf(activeTab);
    const next = tabs[(i + dir + tabs.length) % tabs.length];
    if (next) setActiveTab(next);
  };

  const onKeyDown = (e: ReactKeyboardEvent) => {
    if (e.key !== "Tab") return;
    e.preventDefault();
    cycleTab(e.shiftKey ? -1 : 1);
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label="Command palette"
      className={`fixed inset-0 z-[60] flex items-start justify-center ${BACKDROP} animate-fade-in pt-[15vh] max-md:pt-[max(12px,env(safe-area-inset-top))] px-3`}
      onClick={onClose}
      onKeyDown={onKeyDown}
      data-testid="command-palette-backdrop"
    >
      <Command
        label="Command palette"
        loop
        filter={(value, searchText) => scoreValue(value, searchText)}
        className={`${DIALOG} w-full max-w-[600px] overflow-hidden animate-slide-up`}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center gap-2 px-4 h-12 max-md:h-14 border-b border-surface-700/50">
          <svg
            width="16"
            height="16"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.5"
            strokeLinecap="round"
            strokeLinejoin="round"
            className="text-text-muted shrink-0"
          >
            <circle cx="11" cy="11" r="7" />
            <line x1="21" y1="21" x2="16.65" y2="16.65" />
          </svg>
          <Command.Input
            ref={inputRef}
            value={search}
            onValueChange={handleSearchChange}
            placeholder="Search actions, sessions, settings…"
            className="flex-1 min-w-0 bg-transparent outline-none text-[16px] md:text-[15px] text-text-primary placeholder:text-text-dim"
          />
          <kbd className={`${KBD} max-md:hidden`}>esc</kbd>
        </div>

        {tabs.length > 2 && (
          <div
            role="tablist"
            aria-label="Result categories"
            className="flex items-center gap-1 px-2 h-9 max-md:h-11 border-b border-surface-700/50 overflow-x-auto"
          >
            {tabs.map((tab) => (
              <button
                key={tab}
                type="button"
                role="tab"
                aria-selected={activeTab === tab}
                onClick={() => setActiveTab(tab)}
                className={`shrink-0 px-2.5 py-1 max-md:py-2 rounded-md text-meta font-medium transition-colors ${
                  activeTab === tab
                    ? "bg-surface-700 text-text-bright"
                    : "text-text-muted hover:text-text-primary hover:bg-surface-700/50"
                }`}
              >
                {tab}
              </button>
            ))}
            <span className="flex-1" />
            <kbd className={`${KBD} max-md:hidden`}>tab</kbd>
          </div>
        )}

        <Command.List className="max-h-[50vh] max-md:max-h-[50dvh] overflow-y-auto p-1">
          <Command.Empty className="px-4 py-8 text-center text-sm text-text-muted">No matches</Command.Empty>

          {visibleGroups.map((groupName) => {
            const items = grouped.get(groupName) ?? [];
            const showSpinner = groupName === "Conversations" && !!searching;
            if (items.length === 0 && !showSpinner) return null;
            return (
              <Command.Group
                key={groupName}
                heading={groupName}
                // MENU_HEADING, applied to cmdk's own heading element.
                className="mb-1 [&_[cmdk-group-heading]]:px-3 [&_[cmdk-group-heading]]:pt-2 [&_[cmdk-group-heading]]:pb-1 [&_[cmdk-group-heading]]:text-[11px] md:[&_[cmdk-group-heading]]:text-meta [&_[cmdk-group-heading]]:font-semibold [&_[cmdk-group-heading]]:uppercase [&_[cmdk-group-heading]]:tracking-[0.06em] [&_[cmdk-group-heading]]:text-text-dim"
              >
                {showSpinner && (
                  <Command.Item value="conversation:__loading__" disabled className={`${ITEM} text-text-muted`}>
                    <span className="h-3 w-3 shrink-0 animate-spin rounded-full border-2 border-text-muted border-t-transparent" />
                    <span>Searching conversations…</span>
                  </Command.Item>
                )}
                {items.map((action) => (
                  <Command.Item
                    key={action.id}
                    value={actionValue(action)}
                    onSelect={() => run(action)}
                    className={`${ITEM} cursor-pointer text-text-secondary data-[selected=true]:bg-surface-700/60 data-[selected=true]:text-text-primary`}
                  >
                    {action.status && (
                      <span className="font-mono text-text-muted w-4 shrink-0 text-center">
                        <StatusGlyph status={action.status} createdAt={action.statusCreatedAt ?? null} />
                      </span>
                    )}
                    {action.icon && <span className="shrink-0 text-text-muted">{action.icon}</span>}
                    <span className="truncate">{action.title}</span>
                    {action.subtitle && (
                      <span className="truncate text-meta text-text-secondary">{action.subtitle}</span>
                    )}
                    <span className="flex-1" />
                    {action.shortcut && <kbd className={`${KBD} max-md:hidden`}>{action.shortcut}</kbd>}
                  </Command.Item>
                ))}
              </Command.Group>
            );
          })}
        </Command.List>

        <div className="flex items-center justify-between px-4 h-8 border-t border-surface-700/50 text-[11px] md:text-meta font-mono text-text-dim max-md:hidden">
          <span>↑↓ navigate · ↵ select · esc close</span>
          <span>
            {visibleCount} action{visibleCount === 1 ? "" : "s"}
          </span>
        </div>
      </Command>
      {cheat && <CheatOverlay key={cheat.id} effect={cheat.effect} onDone={clearCheat} />}
    </div>
  );
}
