import { useCallback, useMemo, useState } from "react";
import type { ProjectInfo } from "../../lib/types";
import type { SidebarGroup } from "../../lib/sidebarGroups";
import { useAgentDisplayNames } from "../../lib/agentDisplayName";
import { normalizeProjectPathKey } from "../../lib/registeredProjects";
import { toneTextClass } from "../../lib/pluginUi";
import { useUnreadIndicatorEnabled } from "../../lib/unreadIndicator";
import {
  MENU_STATUSES,
  menuOptionCounts,
  menuTests,
  shownSessions,
  type MenuSelection,
  type MenuStatus,
} from "./filterGroups";
import type { useFacetFilter } from "./useFacetFilter";

export interface MenuOption {
  value: string;
  label: string;
  /** A second line of the label, such as the folder that tells two same-named Projects apart. */
  detail?: string;
  /** The chip's text when the label alone is ambiguous, such as "api (a)". */
  chipLabel?: string;
  count: number;
  checked: boolean;
  status?: MenuStatus;
  className?: string;
  testId: string;
}

export interface MenuSection {
  id: string;
  legend: string;
  /** Set for a plugin's facet, whose option labels can repeat another plugin's. */
  plugin?: boolean;
  options: MenuOption[];
  toggle: (value: string) => void;
}

export interface FilterChip {
  key: string;
  label: string;
  removeLabel: string;
  status?: MenuStatus;
  remove: () => void;
}

type MenuKey = keyof MenuSelection;
const EMPTY: MenuSelection = { status: new Set(), agent: new Set(), project: new Set() };
const segments = (path: string) => normalizeProjectPathKey(path).split(/[\\/]/);
const compareLabels = (a: string, b: string) => a.localeCompare(b, undefined, { sensitivity: "base" });

/** The fewest folders above `path` that tell it from `others`, else the whole path. */
function foldersAbove(path: string, others: string[]): string {
  const above = (p: string, n: number) => segments(p).slice(0, -1).slice(-n).join("/");
  for (let n = 1; n < segments(path).length; n++) {
    const own = above(path, n);
    if (own && others.every((other) => above(other, n) !== own)) return own;
  }
  return path;
}

/** Labels each path by its registered Project's name, else its folder marked as unregistered. Paths that share a
 *  label also name the folders above them that differ. */
export function projectLabeller(paths: string[], projects: ProjectInfo[]) {
  const registered = new Map(projects.map((p) => [normalizeProjectPathKey(p.path), p.name] as const));
  const names = new Map(
    paths.map((p) => [p, registered.get(normalizeProjectPathKey(p)) ?? segments(p).pop() ?? p] as const),
  );
  return (path: string) => {
    const label = names.get(path) ?? path;
    const others = paths.filter((p) => p !== path && names.get(p) === label);
    const folders = others.length > 0 ? foldersAbove(path, others) : undefined;
    const detail = [
      folders,
      registered.has(normalizeProjectPathKey(path)) ? undefined : "not a registered Project",
    ].filter(Boolean);
    return {
      label,
      detail: detail.length > 0 ? detail.join(" · ") : undefined,
      chipLabel: folders ? `${label} (${folders})` : undefined,
    };
  };
}

/** The Filter menu's Status, Agent and Project picks, `saved` at first, plus its sections and chips with the plugin
 *  facets. Counts are over the Sessions of the rows above the footer, as the result line counts, whatever else is on. */
export function useMenuFilters(
  groups: SidebarGroup[],
  projects: ProjectInfo[],
  facets: ReturnType<typeof useFacetFilter>,
  saved: MenuSelection = EMPTY,
) {
  const [selection, setSelection] = useState(saved);
  const toggle = useCallback(
    (key: MenuKey, value: string) =>
      setSelection((prev) => {
        const next = new Set(prev[key]);
        if (next.has(value)) next.delete(value);
        else next.add(value);
        return { ...prev, [key]: next };
      }),
    [],
  );
  const clear = useCallback(() => setSelection(EMPTY), []);
  const unreadOn = useUnreadIndicatorEnabled();
  const tests = useMemo(() => menuTests(selection, unreadOn), [selection, unreadOn]);
  const counts = useMemo(() => menuOptionCounts(groups, unreadOn), [groups, unreadOn]);
  const sessions = useMemo(() => shownSessions(groups).map((l) => l.session), [groups]);
  // Recomputed only when the plugin entries, facets or Sessions change, not on every sidebar render.
  const { facetSpecs, tally } = facets;
  const facetCounts = useMemo(() => {
    const ids = sessions.map((s) => s.id);
    return new Map(facetSpecs.map((f) => [`${f.pluginId}\u0000${f.entryId}`, tally(f, ids)]));
  }, [facetSpecs, tally, sessions]);
  const agentName = useAgentDisplayNames();

  // A pick whose last Session went, or that its plugin no longer offers, keeps its row, so nothing filters
  // without a control that turns it off.
  const present = (key: MenuKey) => [...new Set([...counts[key].keys(), ...selection[key]])];
  const option = (key: MenuKey, value: string, label: Omit<MenuOption, "value" | "count" | "checked" | "testId">) => ({
    value,
    ...label,
    count: counts[key].get(value) ?? 0,
    checked: selection[key].has(value),
    testId: `sidebar-filter-option-${key}-${value}`,
  });
  const projectPaths = present("project");
  const projectLabel = projectLabeller(projectPaths, projects);
  const byLabel = (values: string[], label: (v: string) => string) =>
    values.sort((a, b) => compareLabels(label(a), label(b)) || a.localeCompare(b));

  const statuses = new Set(present("status"));
  if (!unreadOn) statuses.delete("Unread");
  const sections: MenuSection[] = [
    {
      id: "status",
      legend: "Status",
      options: MENU_STATUSES.filter((s) => statuses.has(s)).map((s) => option("status", s, { label: s, status: s })),
      toggle: (v: string) => toggle("status", v),
    },
    {
      id: "agent",
      legend: "Agent",
      options: byLabel(present("agent"), agentName).map((a) => option("agent", a, { label: agentName(a) })),
      toggle: (v: string) => toggle("agent", v),
    },
    {
      id: "project",
      legend: "Project",
      options: byLabel(projectPaths, (p) => projectLabel(p).label).map((p) => option("project", p, projectLabel(p))),
      toggle: (v: string) => toggle("project", v),
    },
    ...facetSpecs.map((f) => {
      const selected = facets.selectedValues(f.pluginId, f.entryId);
      const offered = new Set(f.options.map((o) => o.value));
      const dropped = [...(selected ?? [])]
        .filter((v) => !offered.has(v))
        .map((value) => ({ value, label: value, tone: undefined }));
      return {
        id: `facet-${f.pluginId}-${f.entryId}`,
        legend: f.label,
        plugin: true,
        options: [...f.options, ...dropped].map((o) => ({
          value: o.value,
          label: o.label,
          className: toneTextClass(o.tone),
          count: facetCounts.get(`${f.pluginId}\u0000${f.entryId}`)?.get(o.value) ?? 0,
          checked: selected?.has(o.value) ?? false,
          testId: `sidebar-facet-option-${f.entryId}-${o.value}`,
        })),
        toggle: (v: string) => facets.toggleValue(f.pluginId, f.entryId, v),
      };
    }),
  ].filter((s) => s.options.length > 0);

  const chips: FilterChip[] = sections.flatMap((s) =>
    s.options
      .filter((o) => o.checked)
      .map((o) => ({
        key: `${s.id}\u0000${o.value}`,
        label: o.chipLabel ?? o.label,
        removeLabel: `Remove filter: ${s.plugin ? `${s.legend} ${o.label}` : (o.chipLabel ?? o.label)}`,
        status: o.status,
        remove: () => s.toggle(o.value),
      })),
  );

  /** Drops the saved picks of what is gone: an Agent no Session has, a Project without Sessions that isn't registered,
   *  and a value its plugin doesn't offer. The Trash, loaded only when it was opened, counts as gone. */
  const dropGone = () => {
    const rows = groups.flatMap((g) => g.workspaces.map((v) => v.workspace));
    const live = rows.filter((w) => w.sessions.some((s) => s.trashed_at == null));
    const agents = new Set(live.flatMap((w) => w.sessions.filter((s) => s.trashed_at == null).map((s) => s.tool)));
    const paths = new Set(
      [...live.map((w) => w.projectPath), ...projects.map((p) => p.path)].map(normalizeProjectPathKey),
    );
    const pickedNow = (key: MenuKey, value: string) => !saved[key].has(value);
    setSelection({
      ...selection,
      agent: new Set([...selection.agent].filter((a) => agents.has(a) || pickedNow("agent", a))),
      project: new Set(
        [...selection.project].filter((p) => paths.has(normalizeProjectPathKey(p)) || pickedNow("project", p)),
      ),
    });
    facets.dropGone();
  };

  return { selection, sections, chips, sessionTest: tests.session, pathTest: tests.path, clear, dropGone };
}
