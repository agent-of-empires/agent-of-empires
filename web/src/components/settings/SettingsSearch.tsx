import { useMemo, useState } from "react";
import { Command, defaultFilter } from "cmdk";
import type { SettingsFieldDescriptor } from "../../lib/types";
import { buildSettingsSearchIndex, type SettingsSearchHit } from "./settingsSearchIndex";
import type { SidebarItem } from "./settingsSidebar";

interface Props {
  schema: SettingsFieldDescriptor[];
  /** The pages Settings shows, which give every hit its location. */
  sidebar: readonly SidebarItem[];
  loading: boolean;
  onJump: (hit: SettingsSearchHit) => void;
}

const KIND_LABEL: Record<SettingsSearchHit["kind"], string> = { page: "Page", row: "Setting", setting: "Setting" };

// cmdk scores a word or prefix match near 0.9 and a scattered or transposed one under 0.1 ("yolo" in "your
// tools"). Pages and rows carry long lines and keywords, so they drop the scattered band; settings keep it as before.
const PAGE_AND_ROW_FLOOR = 0.1;

/** A pasted `section.field` key outranks every fuzzy match, so Enter jumps to it. */
function filter(value: string, search: string, keywords?: string[]): number {
  const query = search.trim().toLowerCase();
  const key = value.slice(0, value.indexOf(" "));
  if (query && key.toLowerCase() === query) return 2;
  const score = defaultFilter(value, search, keywords);
  return /^(page|row):/.test(key) && score < PAGE_AND_ROW_FLOOR ? 0 : score;
}

// Fuzzy settings search over pages, hand-written rows and schema fields; selecting a hit jumps to it.
export function SettingsSearch({ schema, sidebar, loading, onJump }: Props) {
  const [query, setQuery] = useState("");
  const index = useMemo(() => buildSettingsSearchIndex(schema, sidebar), [schema, sidebar]);
  const open = query.trim().length > 0;

  const jump = (hit: SettingsSearchHit) => {
    onJump(hit);
    setQuery("");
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
      <Command.Input
        value={query}
        onValueChange={setQuery}
        placeholder={loading ? "Loading settings..." : "Search settings..."}
        disabled={loading}
        className="w-full h-10 md:h-8 rounded-full float-control px-4 text-[15px] md:text-[13px] text-text-primary outline-none placeholder:text-text-dim focus:border-brand-500 disabled:opacity-50"
      />
      {open && (
        <Command.List className="absolute left-0 right-0 top-full mt-1 z-20 max-h-[40vh] overflow-y-auto rounded-md border border-surface-700 bg-surface-800 p-1 shadow-2xl">
          <Command.Empty className="px-3 py-4 text-center text-sm text-text-muted">No matching settings</Command.Empty>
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
                <span className="shrink-0 text-[10px] font-mono uppercase tracking-wider text-text-muted">
                  {KIND_LABEL[hit.kind]}
                </span>
              </span>
              {(hit.location || hit.plain) && (
                <span data-testid="settings-search-hit-detail" className="truncate text-[12px] text-text-dim">
                  {[hit.location, hit.plain].filter(Boolean).join(" · ")}
                </span>
              )}
              {hit.kind === "setting" && (
                <span className="truncate font-mono text-[11px] text-text-muted">{hit.key}</span>
              )}
            </Command.Item>
          ))}
        </Command.List>
      )}
    </Command>
  );
}
