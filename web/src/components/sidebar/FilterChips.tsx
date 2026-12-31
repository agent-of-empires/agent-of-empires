import { useRef, type RefObject } from "react";
import { X } from "lucide-react";
import { StatusMark } from "./FilterMenu";
import type { FilterChip } from "./useMenuFilters";

/** One chip per Filter menu option that's on. Removing one hands focus to the next chip, else the previous, else
 *  `fallbackRef`. */
export function FilterChips({
  chips,
  fallbackRef,
}: {
  chips: FilterChip[];
  fallbackRef: RefObject<HTMLElement | null>;
}) {
  // Keyed chips keep their nodes across the removal, so a neighbour found before it is still mounted after.
  const nodes = useRef(new Map<string, HTMLButtonElement>());
  const remove = (i: number) => {
    const next = chips[i + 1] ?? chips[i - 1];
    const target = (next && nodes.current.get(next.key)) ?? fallbackRef.current;
    chips[i]!.remove();
    target?.focus();
  };
  return chips.map((chip, i) => (
    <button
      key={chip.key}
      ref={(el) => {
        if (el) nodes.current.set(chip.key, el);
        else nodes.current.delete(chip.key);
      }}
      type="button"
      aria-label={chip.removeLabel}
      data-testid="sidebar-filter-chip"
      onClick={() => remove(i)}
      className="shrink-0 inline-flex items-center gap-1 h-[26px] max-md:h-11 max-w-full px-2 rounded-full border border-surface-600 bg-surface-700/60 text-[12px] md:text-meta text-text-primary cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
    >
      {chip.status && <StatusMark status={chip.status} />}
      <span className="truncate">{chip.label}</span>
      <X size={12} aria-hidden className="text-text-secondary" />
    </button>
  ));
}
