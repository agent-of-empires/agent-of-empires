/** `order` with `active` moved next to `over`: after it when the drag went down the list, before it when up. */
export function moveId(order: readonly string[], active: string, over: string, after: boolean): string[] {
  const rest = order.filter((id) => id !== active);
  const at = rest.indexOf(over);
  if (at < 0) return [active, ...rest];
  rest.splice(after ? at + 1 : at, 0, active);
  return rest;
}

/** The ids of `first` in their order, each once, then those of `rest` not already listed. */
export function orderStartingWith(first: readonly string[], rest: readonly string[]): string[] {
  return [...new Set([...first, ...rest])];
}

/** `shown` with each `saved` id it lacks put back after its saved predecessor, so a header not on screen keeps
 *  its place. */
export function keepUnshown(shown: readonly string[], saved: readonly string[]): string[] {
  const out = [...shown];
  let previous: string | undefined;
  for (const id of saved) {
    if (!out.includes(id)) {
      const at = previous === undefined ? out.findIndex((x) => saved.includes(x)) : out.indexOf(previous) + 1;
      out.splice(at < 0 ? out.length : at, 0, id);
    }
    previous = id;
  }
  return out;
}

/** `saved` after `active` moves next to `over` in `shown`, the order on screen, which a sort tier or nesting can make
 *  differ from `saved`. The ids of `shown` take back the places they held in `saved`, in their moved order; every other
 *  id keeps its own. Each id of `shown` must be in `saved`. */
export function moveInShown(
  saved: readonly string[],
  shown: readonly string[],
  active: string,
  over: string,
  after: boolean,
): string[] {
  const moved = moveId(shown, active, over, after);
  const inShown = new Set(shown);
  let next = 0;
  return saved.map((id) => (inShown.has(id) ? (moved[next++] ?? id) : id));
}

/** `saved` with each id of `shown` it lacks put just before the first one it lists, in their order on screen, so
 *  `moveInShown` has a place for every shown row and every other row keeps its own. */
export function withShown(saved: readonly string[], shown: readonly string[]): string[] {
  const missing = shown.filter((id) => !saved.includes(id));
  if (missing.length === 0) return [...saved];
  const at = saved.findIndex((id) => shown.includes(id));
  const out = [...saved];
  out.splice(at < 0 ? out.length : at, 0, ...missing);
  return out;
}

/** A row of one header's list as the drag sees it. */
export interface ListRow {
  key: string;
  workspaceId: string;
  /** `key` of the row it nests under; absent at the top level. */
  parentKey?: string;
  pinned?: boolean;
}

/** The row among the siblings of the dragged row (those under `parentKey`) that holds the row `overKey`: that row
 *  itself, or the ancestor of it that is such a sibling. A row dropped inside another row's children thus moves
 *  before or after that whole family, since nesting would put the children back under their parent anyway.
 *  Undefined when no such row holds it: a child dropped outside its parent's children. */
export function dropTargetAmongSiblings(
  rows: readonly ListRow[],
  overKey: string,
  parentKey: string | undefined,
): ListRow | undefined {
  const byKey = new Map(rows.map((r) => [r.key, r] as const));
  const seen = new Set<string>();
  let row = byKey.get(overKey);
  while (row && row.parentKey !== parentKey && !seen.has(row.key)) {
    seen.add(row.key);
    row = row.parentKey === undefined ? undefined : byKey.get(row.parentKey);
  }
  return row?.parentKey === parentKey ? row : undefined;
}
