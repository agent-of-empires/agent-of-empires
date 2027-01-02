import { useRef, useState } from "react";
import { useReportFeatureOnce } from "../hooks/useReportFeatureOnce";
import { ChevronDown, ChevronRight, RefreshCw, Search, Settings, X } from "lucide-react";
import { agoLabel } from "../lib/suggestionTime";
import {
  chipId,
  filterSuggestions,
  keyChipGroups,
  suggestionCards,
  type SuggestionCard,
  type KeyChip,
} from "../lib/suggestionFilter";
import type { SessionResponse, SuggestionItem, SuggestionProvider } from "../lib/types";
import { suggestionKey, useDismissUndo, useSuggestions } from "../hooks/useSuggestions";
import { SuggestionFilterMenu, FilterMenuItem } from "./SuggestionFilterMenu";
import { liveSession, lockTitle, shortRef } from "../lib/suggestionPlan";
import { useAgentNames } from "../hooks/useAgentNames";
import { useSuggestionPresets } from "../hooks/useSuggestionPresets";
import { SuggestionItemActions } from "./SuggestionItemActions";
import { SuggestionHooksReview } from "./SuggestionHooksReview";
import { SuggestionsAgentGuide } from "./SuggestionsAgentGuide";
import { isPluginProvider } from "../lib/suggestionProviders";
import { SuggestionsSetupHint } from "./SuggestionsSetupHint";
import { StartedPromptNote } from "./PromptBlockedNote";
import {
  SUGGESTION_NOTE_CLASS,
  SuggestionRow,
  TAP,
  SuggestionStatusNotes,
  SuggestionsOffNote,
  UndoBar,
} from "./SuggestionRow";
import type { WizardPrefill } from "./session-wizard/SessionWizard";
import { BUTTON_INLINE } from "../lib/surfaces";

interface Props {
  readOnly?: boolean;
  /** Read-only because of CityHall mode, which the copy says. */
  cityhall?: boolean;
  /** Opens on the Dismissed filter. */
  initialDismissed?: boolean;
  onPrepare: (prefill: WizardPrefill) => void;
  onOpenSession: (sessionId: string) => void;
  onOpenSettings?: () => void;
  /** Opens Settings › Suggestions on a kind's preset. */
  onEditPreset?: (providerId: string, criterion: string) => void;
  /** False where the repo-to-Project link cannot be saved (CityHall client mode). */
  canLink?: boolean;
  /** Set when the first-run hint can open the Marketplace (not read-only or CityHall). */
  onOpenMarketplace?: () => void;
  /** Live sessions, so a started row follows its Session's state. */
  sessions?: SessionResponse[];
}

type Filter = "all" | "dismissed" | { provider: string };

const CHIP = "inline-flex h-8 flex-none items-center gap-1.5 rounded-full border px-3 text-xs md:text-meta";

function providerStatus(provider: SuggestionProvider, itemCount: number) {
  if (provider.refreshing) return { text: `⠙ ${provider.name} · refreshing…`, tone: "text-text-muted" };
  if (provider.status === "pending")
    return { text: `${provider.name} · waiting for first results`, tone: "text-text-muted" };
  if (provider.status === "error")
    return {
      text: `${provider.name} · couldn't refresh, ${provider.error ?? "provider error"}`,
      tone: "text-status-error",
    };
  if (itemCount === 0) return { text: `${provider.name} · nothing new`, tone: "text-text-secondary" };
  const updated = provider.updated_at ? `updated ${agoLabel(provider.updated_at * 1000)}` : "updated";
  return { text: `${provider.name} · ${updated}`, tone: "text-text-secondary" };
}

/** Never carry a selection over to a changed draft with the same member ID. */
function selectionKey(item: SuggestionItem) {
  return JSON.stringify([item.memberProfile, item.provider_id, item.id, item.trigger]);
}

function groupByRepo(cards: SuggestionCard[]) {
  const groups = new Map<string, { key: string; name: string; cards: SuggestionCard[] }>();
  for (const card of cards) {
    const key = card.anchor.mapping_key ?? "";
    const name = key === "" ? "Other" : key.slice(key.indexOf("/") + 1);
    const group = groups.get(key) ?? { key, name, cards: [] };
    group.cards.push(card);
    groups.set(key, group);
  }
  return [...groups.values()].sort((a, b) => Number(a.key === "") - Number(b.key === ""));
}

export function SuggestionsView({
  readOnly = false,
  cityhall = false,
  initialDismissed = false,
  onPrepare,
  onOpenSession,
  onOpenSettings,
  onEditPreset,
  canLink = true,
  onOpenMarketplace,
  sessions,
}: Props) {
  const ctrl = useSuggestions(onPrepare, onOpenSession);
  const { snapshot, loading, loadFailed, refreshing, busy, notice, failures, offline, act, refresh, load } = ctrl;
  const agentName = useAgentNames();
  const presetOf = useSuggestionPresets();
  const { undo, dismiss, dismissForever, stop } = useDismissUndo(act);
  useReportFeatureOnce("suggest_from_page", snapshot !== null);
  const [filter, setFilter] = useState<Filter>(initialDismissed ? "dismissed" : "all");
  const [query, setQuery] = useState("");
  const [keyChips, setKeyChips] = useState<KeyChip[]>([]);
  const [kinds, setKinds] = useState<string[]>([]);
  const [collapsed, setCollapsed] = useState<string[]>([]);
  const [expanded, setExpanded] = useState<string[]>([]);
  const [selected, setSelected] = useState<string[]>([]);
  const [batching, setBatching] = useState(false);

  // A source chip belongs to the list it was picked in, so it does not outlive a tab change.
  const changeFilter = (next: Filter) => {
    setFilter(next);
    setKeyChips([]);
    setKinds([]);
  };

  const disabled = readOnly || offline;
  const unavailableTitle = lockTitle(readOnly, offline, cityhall);

  const items = snapshot?.items ?? [];
  const active = items.filter((item) => !item.dismissed);
  const activeCount = suggestionCards(active).length;
  const dismissedCount = suggestionCards(items.filter((i) => i.dismissed)).length;
  const showDismissed = filter === "dismissed";
  const listed =
    filter === "all"
      ? active
      : showDismissed
        ? items.filter((i) => i.dismissed)
        : active.filter((i) => i.provider_id === filter.provider);
  const chipGroups = keyChipGroups(listed);
  const narrowed = query.trim() !== "" || keyChips.length > 0 || kinds.length > 0;
  const kindId = (i: { provider_id: string; criterion: string }) => `${i.provider_id}:${i.criterion}`;
  const filtered = filterSuggestions(listed, query, keyChips).filter(
    (i) => kinds.length === 0 || kinds.includes(kindId(i)),
  );
  const toggleChip = (chip: KeyChip) =>
    setKeyChips((current) =>
      current.some((c) => chipId(c) === chipId(chip))
        ? current.filter((c) => chipId(c) !== chipId(chip))
        : [...current, chip],
    );
  const chipSelected = (chip: KeyChip) => keyChips.some((c) => chipId(c) === chipId(chip));
  const providers = snapshot?.providers.filter((p) => p.enabled) ?? [];
  const allOff = !!snapshot && snapshot.providers.length > 0 && providers.length === 0;
  const anyRefreshing = refreshing || providers.some((p) => p.refreshing);
  const cards = suggestionCards(filtered);
  const groups = groupByRepo(cards);
  const members = (card: SuggestionCard) =>
    expanded.includes(card.key) ? [card.anchor, ...card.others] : [card.anchor];
  const visible = cards.filter((card) => !collapsed.includes(card.anchor.mapping_key ?? "")).flatMap(members);
  const toggleMembers = (card: SuggestionCard) => {
    const open = expanded.includes(card.key);
    setExpanded((keys) => (open ? keys.filter((k) => k !== card.key) : [...keys, card.key]));
    if (open) {
      const hidden = new Set(card.others.map(selectionKey));
      setSelected((keys) => keys.filter((k) => !hidden.has(k)));
    }
  };
  // What Start would act on: not dismissed, closed or already started.
  const startable = (i: SuggestionItem) => !i.dismissed && !i.stale && !i.started_session;
  const canSelect = !readOnly && !offline;
  const chosen = visible.filter((i) => startable(i) && selected.includes(selectionKey(i)));
  const allChosen = visible.filter(startable).length > 0 && visible.filter(startable).every((i) => chosen.includes(i));
  const toggleSelected = (key: string, on: boolean) =>
    setSelected((c) => (on ? (c.includes(key) ? c : [...c, key]) : c.filter((k) => k !== key)));
  const startChosen = async () => {
    setBatching(true);
    setSelected([]);
    await ctrl.startMany(chosen);
    setBatching(false);
  };
  const kindOptions = providers.flatMap((p) =>
    p.sources
      .map((src) => ({ id: kindId({ provider_id: p.id, criterion: src.criterion }), label: src.label }))
      .filter((k) => listed.some((i) => kindId(i) === k.id)),
  );
  const toggleKind = (id: string) => setKinds((c) => (c.includes(id) ? c.filter((k) => k !== id) : [...c, id]));
  const toggleCollapsed = (key: string) =>
    setCollapsed((c) => (c.includes(key) ? c.filter((k) => k !== key) : [...c, key]));
  const repoLabel =
    keyChips.length === 0
      ? "All repos"
      : keyChips.length === 1
        ? "key" in keyChips[0]!
          ? keyChips[0].key.slice(keyChips[0].key.indexOf("/") + 1)
          : `${keyChips[0]!.org}/`
        : `${keyChips.length} repos`;
  const kindLabel =
    kinds.length === 0
      ? "All kinds"
      : kinds.length === 1
        ? (kindOptions.find((k) => k.id === kinds[0])?.label ?? "1 kind")
        : `${kinds.length} kinds`;

  const chip = (selected: boolean) =>
    `${CHIP} ${selected ? "border-brand-500 bg-brand-500/10 text-text-primary" : "border-surface-700 text-text-secondary hover:bg-surface-800"}`;

  const headingRef = useRef<HTMLHeadingElement>(null);
  const noProviderNote = (
    <>
      <SuggestionsAgentGuide />
      {!readOnly && onOpenMarketplace ? (
        <SuggestionsSetupHint
          ignoreDismissed
          noProvider
          onOpenMarketplace={onOpenMarketplace}
          onFinished={() => {
            headingRef.current?.focus();
            void load();
          }}
          fallback="No plugin provides suggestions."
        />
      ) : (
        "No plugin provides suggestions."
      )}
    </>
  );

  return (
    <main className="flex-1 min-h-0 overflow-y-auto bg-surface-900 text-text-primary">
      <div className="mx-auto max-w-4xl p-4 md:p-8">
        <header className="flex items-center justify-between gap-4">
          <div className="min-w-0">
            <h1 ref={headingRef} tabIndex={-1} className="text-lg font-semibold outline-none">
              Suggested sessions
            </h1>
            {snapshot && snapshot.providers.length > 0 && (
              <ul aria-label="Provider status" className="mt-1 flex flex-wrap gap-x-3 text-meta text-text-secondary">
                <li>
                  {activeCount} suggestion{activeCount === 1 ? "" : "s"}
                </li>
                {providers.map((provider) => {
                  const { text, tone } = providerStatus(
                    provider,
                    items.filter((i) => i.provider_id === provider.id).length,
                  );
                  return (
                    <li key={provider.id} className={tone}>
                      {text}
                    </li>
                  );
                })}
              </ul>
            )}
          </div>
          <div className="flex flex-none items-center gap-1">
            {snapshot?.providers.length !== 0 && (
              <button
                type="button"
                aria-label="Refresh"
                onClick={() => void refresh()}
                disabled={anyRefreshing || disabled}
                title={unavailableTitle}
                className={`${TAP} inline-flex h-8 items-center gap-2 rounded-md border border-surface-700 px-2.5 text-sm text-text-secondary hover:bg-surface-800 disabled:opacity-50 md:px-3`}
              >
                <RefreshCw className={`h-4 w-4 ${anyRefreshing ? "animate-spin" : ""}`} />
                <span className="hidden md:inline">{anyRefreshing ? "Refreshing…" : "Refresh"}</span>
              </button>
            )}
            {onOpenSettings && (
              <button
                type="button"
                aria-label="Settings › Suggestions"
                title={
                  readOnly
                    ? cityhall
                      ? "Off in CityHall mode"
                      : "Read-only: settings can't be changed"
                    : "Settings › Suggestions"
                }
                disabled={readOnly}
                onClick={onOpenSettings}
                className={`${TAP} inline-flex h-8 w-8 items-center justify-center rounded-md text-text-secondary hover:bg-surface-800 disabled:opacity-50`}
              >
                <Settings className="h-4 w-4" />
              </button>
            )}
          </div>
        </header>

        {(notice || loadFailed) && (
          <div
            role="alert"
            className="mt-4 rounded-md border border-status-error/40 bg-status-error/10 p-3 text-sm text-status-error"
          >
            {notice ?? "Could not load suggestions."}
            {!notice && (
              <>
                {" "}
                <button type="button" onClick={() => void load()} className={BUTTON_INLINE}>
                  Try again
                </button>
              </>
            )}
          </div>
        )}

        {snapshot && (
          <div className="mt-3 flex flex-col gap-2">
            <div className="relative flex flex-wrap items-center gap-2">
              <label className="relative min-w-[160px] flex-1">
                <Search className="pointer-events-none absolute left-2.5 top-2 h-4 w-4 text-text-dim" />
                <input
                  type="search"
                  aria-label="Search suggestions"
                  placeholder="Search"
                  value={query}
                  onChange={(e) => setQuery(e.target.value)}
                  className="h-8 w-full rounded-md border border-surface-700 bg-surface-800 pl-8 pr-2 text-sm text-text-primary placeholder:text-text-dim"
                />
              </label>
              {chipGroups.length > 0 && (
                <SuggestionFilterMenu label={repoLabel} active={keyChips.length > 0}>
                  <FilterMenuItem
                    selected={keyChips.length === 0}
                    count={listed.length}
                    onClick={() => setKeyChips([])}
                  >
                    All repos
                  </FilterMenuItem>
                  {chipGroups.flatMap((group) => {
                    const keyItems = group.keys.map(({ key, label, count }) => (
                      <FilterMenuItem
                        key={`key:${key}`}
                        selected={chipSelected({ key })}
                        title={key}
                        indent={group.org !== null}
                        count={count}
                        onClick={() => toggleChip({ key })}
                      >
                        {label}
                      </FilterMenuItem>
                    ));
                    if (group.org === null) return keyItems;
                    const org = { org: group.org };
                    return [
                      <FilterMenuItem
                        key={`org:${group.org}`}
                        selected={chipSelected(org)}
                        title={`Everything under ${group.org}/`}
                        count={group.count}
                        onClick={() => toggleChip(org)}
                      >
                        {group.org} (org)
                      </FilterMenuItem>,
                      ...keyItems,
                    ];
                  })}
                </SuggestionFilterMenu>
              )}
              {kindOptions.length > 1 && (
                <SuggestionFilterMenu label={kindLabel} active={kinds.length > 0}>
                  <FilterMenuItem selected={kinds.length === 0} count={listed.length} onClick={() => setKinds([])}>
                    All kinds
                  </FilterMenuItem>
                  {kindOptions.map((k) => (
                    <FilterMenuItem
                      key={k.id}
                      selected={kinds.includes(k.id)}
                      count={listed.filter((i) => kindId(i) === k.id).length}
                      onClick={() => toggleKind(k.id)}
                    >
                      {k.label}
                    </FilterMenuItem>
                  ))}
                </SuggestionFilterMenu>
              )}
              {narrowed && (
                <button
                  type="button"
                  onClick={() => {
                    setQuery("");
                    setKeyChips([]);
                    setKinds([]);
                  }}
                  className="inline-flex h-8 flex-none items-center gap-1 rounded-md px-2.5 text-xs md:text-meta text-text-secondary hover:bg-surface-800"
                >
                  <X className="h-3.5 w-3.5" />
                  Clear filters
                </button>
              )}
            </div>
            {canSelect && visible.filter(startable).length > 1 && (
              <label className="flex items-center gap-2 text-xs md:text-meta text-text-secondary">
                <input
                  type="checkbox"
                  aria-label="Select all shown"
                  checked={allChosen}
                  onChange={(e) => setSelected(e.target.checked ? visible.filter(startable).map(selectionKey) : [])}
                  className="h-4 w-4 cursor-pointer accent-brand-500"
                />
                Select all shown
              </label>
            )}
            {(providers.length > 1 || dismissedCount > 0 || showDismissed) && (
              <div className="flex gap-2 overflow-x-auto" role="group" aria-label="Filter suggestions">
                {providers.length > 1 && (
                  <>
                    <button
                      type="button"
                      aria-pressed={filter === "all"}
                      onClick={() => changeFilter("all")}
                      className={chip(filter === "all")}
                    >
                      All <span className="text-text-dim">{activeCount}</span>
                    </button>
                    {providers.map((p) => {
                      const selected = typeof filter === "object" && filter.provider === p.id;
                      return (
                        <button
                          key={p.id}
                          type="button"
                          aria-pressed={selected}
                          onClick={() => changeFilter({ provider: p.id })}
                          className={chip(selected)}
                        >
                          {p.name}{" "}
                          <span className="text-text-dim">
                            {suggestionCards(active.filter((i) => i.provider_id === p.id)).length}
                          </span>
                        </button>
                      );
                    })}
                  </>
                )}
                {(dismissedCount > 0 || showDismissed) && (
                  <button
                    type="button"
                    aria-pressed={showDismissed}
                    onClick={() => changeFilter(showDismissed ? "all" : "dismissed")}
                    className={chip(showDismissed)}
                  >
                    Dismissed <span className="text-text-dim">{dismissedCount}</span>
                  </button>
                )}
              </div>
            )}
          </div>
        )}

        {loading && !snapshot && (
          <p role="status" className="py-10 text-center text-sm text-text-secondary">
            Loading suggestions…
          </p>
        )}
        {snapshot && (
          <>
            {groups.map((group) => {
              const closed = collapsed.includes(group.key);
              const unlinked =
                group.key !== "" &&
                group.cards.every((c) => !c.anchor.resolved_project && c.others.every((i) => !i.resolved_project));
              return (
                <section key={group.key} aria-label={`Repo ${group.name}`}>
                  <h2 className="mx-1 mb-1.5 mt-4 font-mono text-xs md:text-meta text-text-secondary">
                    <button
                      type="button"
                      aria-expanded={!closed}
                      title={group.key || undefined}
                      onClick={() => toggleCollapsed(group.key)}
                      className="inline-flex cursor-pointer items-center gap-1.5 hover:text-text-primary"
                    >
                      {closed ? <ChevronRight className="h-3.5 w-3.5" /> : <ChevronDown className="h-3.5 w-3.5" />}
                      {group.name} <span className="text-text-dim">{group.cards.length}</span>
                      {unlinked && (
                        <span className="font-sans text-meta text-text-secondary"> · No Project linked</span>
                      )}
                    </button>
                  </h2>
                  {!closed && (
                    <ul className="rounded-lg border border-surface-700/40 bg-surface-900">
                      {group.cards.flatMap((card) =>
                        members(card).map((item) => {
                          const key = suggestionKey(item);
                          const primary = item === card.anchor;
                          const open = expanded.includes(card.key);
                          return (
                            <SuggestionRow
                              key={selectionKey(item)}
                              nested={!primary}
                              title={item.title}
                              inlineRef={
                                snapshot.prefs.show_source_ref
                                  ? item.mapping_key !== card.anchor.mapping_key
                                    ? item.source_ref
                                    : shortRef(item.source_ref)
                                  : ""
                              }
                              sourceUrl={item.source_url}
                              providerName={
                                snapshot.providers.find((p) => p.id === item.provider_id)?.name ?? item.provider_id
                              }
                              reason={item.reason}
                              author={item.author}
                              session={liveSession(item.started_session, sessions)}
                              stale={item.stale}
                              failure={failures[key]}
                              select={
                                canSelect && startable(item)
                                  ? {
                                      checked: selected.includes(selectionKey(item)),
                                      onChange: (on) => toggleSelected(selectionKey(item), on),
                                      label: `Select ${item.title}`,
                                    }
                                  : undefined
                              }
                              note={
                                <>
                                  {primary && item.memberGroup && (
                                    <div className="mt-1 flex flex-wrap items-center gap-x-2 text-meta text-text-muted">
                                      {card.others.length > 0 && (
                                        <button
                                          type="button"
                                          aria-expanded={open}
                                          aria-label={
                                            (open ? "Hide" : "Show") + " related suggestions for " + item.title
                                          }
                                          className="inline-flex min-h-11 cursor-pointer items-center gap-1 text-brand-500 hover:underline md:min-h-7"
                                          onClick={() => toggleMembers(card)}
                                        >
                                          {open ? (
                                            <ChevronDown className="h-3.5 w-3.5" />
                                          ) : (
                                            <ChevronRight className="h-3.5 w-3.5" />
                                          )}
                                          {card.others.length + 1} related
                                        </button>
                                      )}
                                      <span>Manual start · Separate drafts</span>
                                    </div>
                                  )}
                                  <StartedPromptNote
                                    session={liveSession(item.started_session, sessions)}
                                    onTryAgain={() => ctrl.retryBlocked(item)}
                                    disabled={disabled}
                                  />
                                  {item.auto_note && !item.started_session && (
                                    <p className="mt-0.5 break-words text-meta text-text-secondary">{item.auto_note}</p>
                                  )}
                                </>
                              }
                              actions={
                                <SuggestionItemActions
                                  item={item}
                                  snapshot={snapshot}
                                  ctrl={ctrl}
                                  readOnly={readOnly}
                                  cityhall={cityhall}
                                  agentName={agentName}
                                  presetOf={presetOf}
                                  onOpenSession={onOpenSession}
                                  onToggleDismiss={() => void dismiss(item, !item.dismissed)}
                                  onDismissForever={() => void dismissForever(item)}
                                  onEditPreset={onEditPreset}
                                  canLink={canLink}
                                />
                              }
                            />
                          );
                        }),
                      )}
                    </ul>
                  )}
                </section>
              );
            })}
            <ul className="mt-4 rounded-lg border border-surface-700/40 bg-surface-900 empty:hidden">
              {allOff && (
                <SuggestionsOffNote
                  providers={snapshot.providers}
                  readOnly={readOnly}
                  disabled={busy !== null || disabled}
                  act={act}
                />
              )}
              {cards.length === 0 && !allOff && (
                <li className={SUGGESTION_NOTE_CLASS}>
                  {narrowed && listed.length > 0
                    ? "No suggestions match the filters."
                    : showDismissed
                      ? "No dismissed suggestions."
                      : !snapshot.providers.some(isPluginProvider)
                        ? noProviderNote
                        : "Nothing to suggest right now."}
                </li>
              )}
              {!allOff &&
                snapshot.providers
                  .filter((p) => !p.enabled)
                  .map((p) => (
                    <li key={p.id} className={SUGGESTION_NOTE_CLASS}>
                      {readOnly
                        ? `${p.name} suggestions are hidden because ${p.name} is off. Read-only: this dashboard can't turn it on.`
                        : `${p.name} suggestions are hidden because ${p.name} is off in Settings › Suggestions. `}
                      {!readOnly && onOpenSettings && (
                        <button type="button" onClick={onOpenSettings} className={BUTTON_INLINE}>
                          Turn it on
                        </button>
                      )}
                    </li>
                  ))}
              <SuggestionStatusNotes readOnly={readOnly} offline={offline} cityhall={cityhall} />
            </ul>
            {chosen.length > 0 && (
              <div
                role="region"
                aria-label="Selected suggestions"
                className="sticky bottom-3 mt-4 flex items-center gap-2 rounded-lg border border-surface-700 bg-surface-800 px-3 py-2 shadow-lg"
              >
                <span className="flex-1 text-sm text-text-primary">{chosen.length} selected</span>
                <button
                  type="button"
                  onClick={() => setSelected([])}
                  className="inline-flex h-8 items-center rounded-md px-3 text-xs md:text-meta text-text-secondary hover:bg-surface-700/50"
                >
                  Clear
                </button>
                <button
                  type="button"
                  disabled={batching || disabled}
                  onClick={() => void startChosen()}
                  className="inline-flex h-8 items-center rounded-md bg-brand-600 px-3 text-xs md:text-meta font-medium text-text-on-brand hover:bg-brand-hover disabled:opacity-50"
                >
                  {batching ? "Starting…" : `Start ${chosen.length}`}
                </button>
              </div>
            )}
            {undo && (
              <UndoBar
                // A new dismissal gets a fresh bar, not the last one's Stop state.
                key={suggestionKey(undo)}
                title={undo.title}
                disabled={busy !== null || disabled}
                onUndo={() => void dismiss(undo, false)}
                onDismissForever={() => void dismissForever(undo)}
                permanent={undo.dismissal === "item"}
                stopLabel={snapshot?.providers
                  .find((p) => p.id === undo.provider_id)
                  ?.sources.find((src) => src.criterion === undo.criterion)
                  ?.label.toLowerCase()}
                onStop={() => stop(undo)}
                onResume={() => stop(undo, true)}
              />
            )}
          </>
        )}
      </div>
      <SuggestionHooksReview ctrl={ctrl} />
    </main>
  );
}
