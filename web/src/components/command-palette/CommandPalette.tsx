import { type KeyboardEvent as ReactKeyboardEvent, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Command, defaultFilter } from "cmdk";
import { ArrowRight } from "lucide-react";
import { StatusGlyph } from "../StatusGlyph";
import { CheatOverlay } from "./CheatOverlay";
import { GROUPS_AFTER_PLUGINS, GROUPS_BEFORE_PLUGINS, type BuiltInGroup, type PaletteTab } from "./groups";
import type { CommandAction, CommandActionGroup, PluginSearchGroup } from "./types";
import { Marked } from "./Marked";
import { matchCheat, type CheatEffect } from "../../lib/cheats";
import { shortAge } from "../../lib/shortAge";
import { wordPattern } from "../../lib/wordMarks";
import { reportInfo } from "../../lib/toastBus";
import { reportFeatureUse } from "../../lib/featureUse";
import { BACKDROP, DIALOG } from "../../lib/surfaces";

const KBD =
  "font-mono text-[10px] md:text-meta px-1.5 py-0.5 rounded-md bg-surface-900 border border-surface-700 text-text-muted";
// MENU_ITEM's rows, as cmdk items: cmdk marks the highlighted one with data-selected.
const ITEM = "flex gap-2 px-3 py-1.5 min-h-9 max-md:py-2 max-md:min-h-11 rounded-lg md:text-body max-md:text-[15px]";

function actionText(a: CommandAction): string {
  return [a.title, a.subtitle ?? "", ...(a.keywords ?? [])].join(" ");
}

// What a row is found by.
function haystack(a: CommandAction): string {
  return `${a.id} ${actionText(a)}`;
}

// Short queries scatter-match across id and keywords at ~0.15; real hits score ~0.9.
const MIN_SCORE = 0.3;

// Hits that a plugin's group shows before its "All" row.
const PLUGIN_HITS_SHOWN = 3;

/** How well a row fits. Conversations matched by content on the server, so their hits are always kept. */
function score(action: CommandAction, search: string): number {
  if (!search || action.group === "Conversations") return 1;
  const fit = defaultFilter!(haystack(action), search) ?? 0;
  return fit >= MIN_SCORE ? fit : 0;
}

/** The rows that fit, best first; equal ones keep their order. */
function matching(actions: CommandAction[], search: string): CommandAction[] {
  return actions
    .map((action) => ({ action, fit: score(action, search) }))
    .filter(({ fit }) => fit > 0)
    .sort((a, b) => b.fit - a.fit)
    .map(({ action }) => action);
}

/** The title with the row's state at its end, and the lines under it. A phone puts the subtitle and the facts on lines
 *  of their own. */
function RowText({ action, words }: { action: CommandAction; words: RegExp | null }) {
  const { title, subtitle, detail, meta, state, shortcut } = action;
  const age = state?.at ? shortAge(state.at) : "";
  return (
    <span className="min-w-0 flex-1">
      <span className="flex min-w-0 items-baseline gap-x-2 max-md:flex-wrap">
        {/* On a wide row both grow from nothing up to their text: a long one gets what a short one leaves. */}
        <span className="flex-1 truncate md:max-w-max">
          <Marked text={title} words={words} />
        </span>
        {subtitle && (
          <span className="truncate text-meta text-text-secondary md:max-w-max md:flex-1 max-md:order-last max-md:basis-full">
            <Marked text={subtitle} words={words} />
          </span>
        )}
        {state && (
          <span className={`ml-auto shrink-0 text-meta ${state.className ?? "text-text-muted"}`}>
            {[state.text, age].filter(Boolean).join(" · ")}
          </span>
        )}
        {shortcut && <kbd className={`${KBD} ml-auto shrink-0 max-md:hidden`}>{shortcut}</kbd>}
      </span>
      {(detail || meta) && (
        <span className="mt-0.5 flex min-w-0 items-baseline gap-x-3 text-meta text-text-secondary max-md:block">
          <span className="min-w-0 flex-1 truncate max-md:line-clamp-2 max-md:whitespace-normal">
            {detail && <Marked text={detail} words={words} />}
          </span>
          {meta && <span className="shrink-0 text-text-muted max-md:block max-md:truncate">{meta}</span>}
        </span>
      )}
    </span>
  );
}

interface Props {
  open: boolean;
  onClose: () => void;
  actions: CommandAction[];
  /** Receives the search text so the host can run a conversation-content search. */
  onSearchChange?: (query: string) => void;
  /** The conversation search is still out. */
  searching?: boolean;
  plugins?: PluginSearchGroup[];
  /** A plugin has not answered the current text yet. */
  pluginsSearching?: boolean;
}

interface Section {
  id: CommandActionGroup;
  title: string;
  items: CommandAction[];
  plugin?: PluginSearchGroup;
}

const NO_PLUGINS: PluginSearchGroup[] = [];

/** With results of a plugin, what lacks a typed word and only has the letters scattered goes below them. So do settings
 *  whose title lacks one: they have many keywords. */
function rankSections(sections: Section[], search: string): Section[] {
  if (!sections.some(({ plugin, items }) => plugin && items.length > 0)) return sections;
  const typed = search.trim().toLowerCase().split(/\s+/);
  const isNamed = (text: string) => typed.every((word) => text.toLowerCase().includes(word));
  const split = sections.flatMap((section) => {
    if (section.id !== "Settings") return section;
    const named = section.items.filter((action) => isNamed(action.title));
    const rest = section.items.filter((action) => !named.includes(action));
    if (named.length === 0 || rest.length === 0) return section;
    return [
      { ...section, items: named },
      { ...section, title: "More settings", items: rest },
    ];
  });
  const rank = ({ id, items, plugin }: Section) => {
    if (plugin) return plugin.stale ? 3 : 1;
    if (id === "Conversations") return 2;
    if (!items.some((action) => isNamed(actionText(action)))) return 4;
    return id !== "Settings" || isNamed(items[0]!.title) ? 0 : 2;
  };
  return split.sort((a, b) => rank(a) - rank(b));
}

export function CommandPalette({
  open,
  onClose,
  actions,
  onSearchChange,
  searching,
  plugins = NO_PLUGINS,
  pluginsSearching = false,
}: Props) {
  const inputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);
  const [search, setSearch] = useState("");
  const [activeTab, setActiveTab] = useState<PaletteTab>("All");
  const [selected, setSelected] = useState("");
  // The user has moved the highlight; until then it goes to the top row.
  const [moved, setMoved] = useState(false);
  const [lastTop, setLastTop] = useState<string | null>(null);
  // cmdk also highlights rows by itself; only what it does while handling a key or the pointer is the user's.
  const userEvent = useRef(false);
  const highlightTop = () => {
    setMoved(false);
    setLastTop(null);
  };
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
    highlightTop();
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
      highlightTop();
    }
  }

  // Stable so typing does not reset the overlay timer.
  const clearCheat = useCallback(() => setCheat(null), []);

  // Only rows that survive the filter, so tabs and the count match what renders.
  const sections = useMemo(() => {
    const builtIn = (id: BuiltInGroup): Section => ({
      id,
      title: id,
      items: matching(
        actions.filter((action) => action.group === id),
        search,
      ),
    });
    return [
      ...GROUPS_BEFORE_PLUGINS.map(builtIn),
      ...plugins
        .filter((plugin) => plugin.failed || plugin.actions.length > 0)
        .map((plugin): Section => ({ id: plugin.id, title: plugin.title, items: plugin.actions, plugin })),
      ...GROUPS_AFTER_PLUGINS.map(builtIn),
    ];
  }, [actions, plugins, search]);

  /** A tab names the plugin too when another group could be meant. */
  const tabTitle = ({ title, plugin }: Pick<Section, "title" | "plugin">) => {
    const titles = [...GROUPS_BEFORE_PLUGINS, ...GROUPS_AFTER_PLUGINS, "All", ...plugins.map((other) => other.title)];
    const same = titles.filter((other) => other.toLowerCase() === title.toLowerCase());
    return plugin && same.length > 1 ? `${title} · ${plugin.pluginId}` : title;
  };

  const ranked = useMemo(() => rankSections(sections, search), [sections, search]);
  // Conversations stays reachable while its content search is in flight.
  const tabs = useMemo(
    () => [
      { id: "All" as PaletteTab, title: "All", plugin: undefined },
      ...sections.filter(({ id, items }) => items.length > 0 || (id === "Conversations" && !!searching)),
    ],
    [sections, searching],
  );

  if (activeTab !== "All" && !tabs.some((tab) => tab.id === activeTab)) setActiveTab("All");

  const visibleSections = activeTab === "All" ? ranked : sections.filter((section) => section.id === activeTab);
  // An old result on top leaves nothing highlighted, so Enter waits for the answer.
  const topSection = visibleSections.find(({ items }) => items.length > 0);
  const top = topSection && !topSection.plugin?.stale ? topSection.items[0]!.id : "";
  // A result the user may be about to open keeps the highlight when a plugin answers above it.
  const isResult = ({ id, plugin }: Section) => (plugin ? !plugin.stale : id === "Conversations");
  const keepsHit =
    !!lastTop && visibleSections.some((section) => isResult(section) && section.items[0]?.id === selected);
  if (top !== lastTop) {
    setLastTop(top);
    if (!moved && !keepsHit) setSelected(top);
  }
  const visibleCount = visibleSections.reduce((n, { items, plugin }) => n + (plugin?.total ?? items.length), 0);
  const failed = visibleSections.some((section) => section.plugin?.failed);

  const words = useMemo(() => wordPattern(search), [search]);
  const nothing = visibleCount === 0 && !searching && !pluginsSearching && !failed;

  if (!open) return null;

  const run = (action: CommandAction) => {
    onClose();
    queueMicrotask(() => action.perform());
  };

  const showTab = (id: PaletteTab) => {
    setActiveTab(id);
    highlightTop();
    if (listRef.current) listRef.current.scrollTop = 0;
  };

  const cycleTab = (dir: 1 | -1) => {
    if (tabs.length < 3) return;
    const i = tabs.findIndex((tab) => tab.id === activeTab);
    const next = tabs[(i + dir + tabs.length) % tabs.length];
    if (next) showTab(next.id);
  };

  const onKeyDown = (e: ReactKeyboardEvent) => {
    userEvent.current = false;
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
      onKeyDownCapture={() => (userEvent.current = true)}
      onKeyDown={onKeyDown}
      data-testid="command-palette-backdrop"
    >
      <Command
        label="Command palette"
        loop
        // Filtered and sorted above: cmdk sorts by moving nodes, which rows that arrive later end up out of order in.
        shouldFilter={false}
        value={selected}
        onValueChange={(value) => {
          if (!userEvent.current) return;
          setMoved(true);
          setSelected(value);
        }}
        className={`${DIALOG} w-full max-w-[600px] overflow-hidden animate-slide-up`}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center gap-2 px-4 h-12 max-md:h-14 border-b border-surface-700/50 has-[input:focus-visible]:shadow-[inset_0_-2px_0_var(--color-brand-600)]">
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
            className="flex-1 min-w-0 bg-transparent outline-hidden! text-[16px] md:text-[15px] text-text-primary placeholder:text-text-dim"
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
                key={tab.id}
                type="button"
                role="tab"
                aria-selected={activeTab === tab.id}
                onClick={() => showTab(tab.id)}
                className={`shrink-0 px-2.5 py-1 max-md:py-2 rounded-md text-meta font-medium transition-colors ${
                  activeTab === tab.id
                    ? "bg-surface-700 text-text-bright"
                    : "text-text-muted hover:text-text-primary hover:bg-surface-700/50"
                }`}
              >
                {tabTitle(tab)}
              </button>
            ))}
            <span className="flex-1" />
            <kbd className={`${KBD} max-md:hidden`}>tab</kbd>
          </div>
        )}

        <Command.List
          ref={listRef}
          onPointerMoveCapture={() => (userEvent.current = true)}
          onPointerMove={() => (userEvent.current = false)}
          className="max-h-[50vh] max-md:max-h-[50dvh] overflow-y-auto p-1"
        >
          <Command.Empty className="px-4 py-8 text-center text-sm text-text-muted">
            {pluginsSearching ? "Searching…" : `Nothing matches “${search.trim()}”`}
          </Command.Empty>

          {visibleSections.map(({ id, title, items, plugin }) => {
            const showSpinner = id === "Conversations" && !!searching;
            if (items.length === 0 && !showSpinner && !plugin) return null;
            const inTab = activeTab !== "All";
            const shown = plugin && !inTab ? items.slice(0, PLUGIN_HITS_SHOWN) : items;
            return (
              <Command.Group
                key={`${id} ${title}`}
                heading={
                  plugin ? (
                    <span className="flex">
                      <span className="min-w-[5ch] shrink-[999] truncate">{title}</span>
                      <span className="overflow-hidden text-ellipsis whitespace-pre font-normal normal-case tracking-normal">
                        {` · ${plugin.pluginId}`}
                      </span>
                    </span>
                  ) : (
                    title
                  )
                }
                // MENU_HEADING, applied to cmdk's own heading element.
                className="mb-1 [&_[cmdk-group-heading]]:px-3 [&_[cmdk-group-heading]]:pt-2 [&_[cmdk-group-heading]]:pb-1 [&_[cmdk-group-heading]]:text-[11px] md:[&_[cmdk-group-heading]]:text-meta [&_[cmdk-group-heading]]:font-semibold [&_[cmdk-group-heading]]:uppercase [&_[cmdk-group-heading]]:tracking-[0.06em] [&_[cmdk-group-heading]]:text-text-dim"
              >
                {showSpinner && (
                  <Command.Item
                    value="conversation:__loading__"
                    disabled
                    className={`${ITEM} items-center text-text-muted`}
                  >
                    <span className="h-3 w-3 shrink-0 animate-spin rounded-full border-2 border-text-muted border-t-transparent" />
                    <span>Searching conversations…</span>
                  </Command.Item>
                )}
                {shown.map((action) => (
                  <Command.Item
                    key={action.id}
                    value={action.id}
                    disabled={plugin?.stale}
                    onSelect={() => run(action)}
                    className={`${ITEM} cursor-pointer data-[disabled=true]:cursor-default text-text-secondary data-[selected=true]:bg-surface-700/60 data-[selected=true]:text-text-primary`}
                  >
                    {action.status && (
                      <span className="font-mono text-text-muted w-4 shrink-0 text-center leading-5 max-md:leading-6">
                        <StatusGlyph
                          status={action.status}
                          createdAt={action.statusCreatedAt ?? null}
                          idleEnteredAt={action.idleEnteredAt}
                          dormant={action.dormant}
                        />
                      </span>
                    )}
                    {action.icon && (
                      <span className="flex h-5 max-md:h-6 shrink-0 items-center text-text-muted">{action.icon}</span>
                    )}
                    <RowText action={action} words={words} />
                  </Command.Item>
                ))}
                {plugin && !inTab && plugin.total > shown.length && (
                  <Command.Item
                    value={`${id}:all`}
                    disabled={plugin.stale}
                    onSelect={() => showTab(id)}
                    // The palette stays open, so the field keeps the focus.
                    onMouseDown={(e) => e.preventDefault()}
                    className={`${ITEM} cursor-pointer data-[disabled=true]:cursor-default items-center text-text-secondary data-[selected=true]:bg-surface-700/60 data-[selected=true]:text-text-primary`}
                  >
                    <ArrowRight className="size-4 shrink-0 text-text-muted" />
                    All {plugin.total} on {title}
                  </Command.Item>
                )}
                {plugin && inTab && plugin.total > shown.length && (
                  <p className="px-3 py-2 text-meta text-text-muted">
                    The first {shown.length} of {plugin.total}
                  </p>
                )}
                {plugin?.failed && (
                  <Command.Item value={`${id}:failed`} disabled className={`${ITEM} items-center text-text-muted`}>
                    No answer from {title}. Change the text to ask again.
                  </Command.Item>
                )}
              </Command.Group>
            );
          })}
        </Command.List>

        <div className="flex items-center justify-between px-4 h-8 border-t border-surface-700/50 text-[11px] md:text-meta font-mono text-text-dim max-md:hidden">
          <span>↑↓ navigate · ↵ select · esc close</span>
          <span>
            {visibleCount} result{visibleCount === 1 ? "" : "s"}
          </span>
        </div>
      </Command>
      <div role="status" className="sr-only">
        {nothing && search ? "Nothing found" : ""}
      </div>
      {cheat && <CheatOverlay key={cheat.id} effect={cheat.effect} onDone={clearCheat} />}
    </div>
  );
}
