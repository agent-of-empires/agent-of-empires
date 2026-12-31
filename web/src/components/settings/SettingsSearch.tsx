import { useId, useMemo, useRef, useState, type KeyboardEvent } from "react";
import { Command, defaultFilter, useCommandState } from "cmdk";
import { Search, X } from "lucide-react";
import type { SettingsFieldDescriptor } from "../../lib/types";
import { phoneApp } from "../../lib/phoneApp";
import { buildSettingsSearchIndex, THIS_APP_HIT, type SettingsSearchHit } from "./settingsSearchIndex";
import type { SettingsSearchRow } from "./settingsSearchRows";
import type { SidebarItem } from "./settingsSidebar";

interface Props {
  schema: SettingsFieldDescriptor[];
  /** The pages Settings shows, which give every hit its location. */
  sidebar: readonly SidebarItem[];
  /** The installed plugins, each with a page of its own. */
  plugins?: readonly { id: string; name: string }[];
  /** The hand-written rows to offer; all of them by default. */
  rows?: readonly SettingsSearchRow[];
  loading: boolean;
  onJump: (hit: SettingsSearchHit) => void;
}

type Hit = SettingsSearchHit | typeof THIS_APP_HIT;

const KIND_LABEL: Record<Hit["kind"], string> = { page: "Page", app: "Page", row: "Setting", setting: "Setting" };

// cmdk scores a word or prefix match near 0.9 and a scattered or transposed one under 0.1 ("yolo" in "your
// tools"). Pages and rows carry long lines and keywords, so they drop the scattered band; settings keep it as before.
const PAGE_AND_ROW_FLOOR = 0.1;

/** A pasted `section.field` key outranks every fuzzy match, so Enter jumps to it. */
function filter(value: string, search: string, keywords?: string[]): number {
  const query = search.trim().toLowerCase();
  const key = value.slice(0, value.indexOf(" "));
  if (query && key.toLowerCase() === query) return 2;
  // A plugin's name leads to its page, ahead of the settings that carry the name in their keys.
  if (
    query &&
    key.startsWith("page:plugins/") &&
    value
      .slice(key.length + 1)
      .toLowerCase()
      .startsWith(query)
  )
    return 1.5;
  const score = defaultFilter(value, search, keywords);
  return /^(page|row):/.test(key) && score < PAGE_AND_ROW_FLOOR ? 0 : score;
}

/** cmdk's root takes Enter for the highlighted hit and prevents the default, so a button inside it keeps Enter to itself. */
function keepEnter(event: KeyboardEvent<HTMLButtonElement>) {
  if (event.key === "Enter") event.stopPropagation();
}

function noMatch(query: string): string {
  return `No settings match “${query}”`;
}

/**
 * The field's live count, the one status region: at zero it says what matched nothing, which tells more
 * than "0 results", while the field still shows the number. It stays mounted, empty without a query, so
 * a screen reader hears the first count.
 */
function ResultCount({ id, query }: { id: string; query: string }) {
  const count = useCommandState((state) => state.filtered.count);
  const shown = `${count} ${count === 1 ? "result" : "results"}`;
  return (
    <span id={id} role="status" className="shrink-0 whitespace-nowrap text-[12px] md:text-meta text-text-muted">
      {!query ? null : count === 0 ? (
        <>
          <span aria-hidden>{shown}</span>
          <span className="sr-only">{noMatch(query)}</span>
        </>
      ) : (
        shown
      )}
    </span>
  );
}

/** What a query that matches nothing shows, with a way out. */
function SearchEmpty({ query, onClear }: { query: string; onClear: () => void }) {
  return (
    <div data-testid="settings-search-empty" className="flex flex-col items-center px-6 py-8 text-center">
      <Search className="size-7 text-text-muted" strokeWidth={1.25} aria-hidden />
      <p className="mt-2.5 text-[16px] font-semibold text-text-bright">{noMatch(query)}</p>
      <p className="mt-1.5 max-w-[440px] text-[13.5px] md:text-body leading-normal text-text-muted">
        Check the spelling, try a shorter word, or search by config key, like{" "}
        <code className="rounded border border-surface-700 bg-surface-900 px-1 font-mono text-[12px] md:text-meta text-text-primary">
          sandbox.default_image
        </code>
        .
      </p>
      <button
        type="button"
        onClick={onClear}
        onKeyDown={keepEnter}
        className="mt-4 inline-flex h-11 md:h-8 items-center rounded-md bg-surface-700 px-3 text-[13px] md:text-body font-medium text-text-primary cursor-pointer"
      >
        Clear search
      </button>
    </div>
  );
}

// Fuzzy settings search over pages, hand-written rows and schema fields; selecting a hit jumps to it.
export function SettingsSearch({ schema, sidebar, plugins, rows, loading, onJump }: Props) {
  const [query, setQuery] = useState("");
  const openApp = phoneApp()?.openSettings;
  const index = useMemo<Hit[]>(
    () => [...(openApp ? [THIS_APP_HIT] : []), ...buildSettingsSearchIndex(schema, sidebar, rows, plugins)],
    [openApp, schema, sidebar, rows, plugins],
  );
  const open = query.trim().length > 0;
  const countId = useId();
  const input = useRef<HTMLInputElement>(null);

  const jump = (hit: Hit) => {
    if (hit.kind === "app") openApp?.();
    else onJump(hit);
    setQuery("");
  };

  const clear = () => {
    setQuery("");
    input.current?.focus();
  };

  return (
    <Command
      label="Search settings"
      data-testid="settings-search"
      className="relative"
      filter={filter}
      // Let the click on a result fire before the list unmounts on blur.
      onClick={(e) => e.stopPropagation()}
    >
      <div className="relative">
        <Command.Input
          ref={input}
          value={query}
          onValueChange={setQuery}
          placeholder={loading ? "Loading settings..." : "Search settings..."}
          disabled={loading}
          aria-describedby={open ? countId : undefined}
          className={`w-full h-10 md:h-8 rounded-full float-control px-4 text-[15px] md:text-body text-text-primary outline-none placeholder:text-text-dim focus:border-brand-500 disabled:opacity-50 ${open ? "pr-28" : ""}`}
        />
        <div className="absolute inset-y-0 right-1 flex items-center gap-1">
          <ResultCount id={countId} query={query.trim()} />
          {open && (
            <button
              type="button"
              onClick={clear}
              onKeyDown={keepEnter}
              aria-label="Clear search"
              className="size-8 md:size-6 flex items-center justify-center rounded-full text-text-muted hover:text-text-bright cursor-pointer"
            >
              <X className="size-3.5" strokeWidth={1.75} aria-hidden />
            </button>
          )}
        </div>
      </div>
      {open && (
        <Command.List className="absolute left-0 right-0 top-full mt-1 z-20 max-h-[40vh] overflow-y-auto rounded-md border border-surface-700 bg-surface-800 p-1 shadow-2xl">
          <Command.Empty>
            <SearchEmpty query={query.trim()} onClear={clear} />
          </Command.Empty>
          {index.map((hit) => (
            <Command.Item
              key={hit.key}
              value={`${hit.key} ${hit.searchText}`}
              keywords={[...hit.keywords]}
              onSelect={() => jump(hit)}
              data-testid={`settings-search-hit-${hit.kind === "setting" ? `${hit.section}-${hit.field}` : hit.key.replace(":", "-")}`}
              className="flex flex-col gap-0.5 px-3 py-2 rounded-md cursor-pointer text-sm text-text-primary data-[selected=true]:bg-surface-700 data-[selected=true]:text-text-bright"
            >
              <span className="flex items-center gap-2 min-w-0">
                <span className="truncate">{hit.label}</span>
                <span className="flex-1" />
                <span className="shrink-0 text-[10px] md:text-meta font-mono uppercase tracking-wider text-text-muted">
                  {KIND_LABEL[hit.kind]}
                </span>
              </span>
              {(hit.location || hit.plain) && (
                <span data-testid="settings-search-hit-detail" className="truncate text-meta text-text-secondary">
                  {[hit.location, hit.plain].filter(Boolean).join(" · ")}
                </span>
              )}
              {hit.kind === "setting" && (
                <span className="truncate font-mono text-[11px] md:text-meta text-text-muted">{hit.key}</span>
              )}
            </Command.Item>
          ))}
        </Command.List>
      )}
    </Command>
  );
}
