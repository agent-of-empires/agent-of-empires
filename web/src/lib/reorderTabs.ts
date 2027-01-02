import { arrayMove } from "@dnd-kit/sortable";

/** The list once its tab at `from` took the place of the one at `to`. The movable tabs between them make room; the
 *  others keep their places in the list. */
export function reorderTabs<T extends { movable?: boolean }>(tabs: T[], from: number, to: number): T[] {
  const moving = tabs.filter((t) => t.movable);
  const order = arrayMove(moving, moving.indexOf(tabs[from]!), moving.indexOf(tabs[to]!));
  return tabs.map((t) => (t.movable ? order.shift()! : t));
}
