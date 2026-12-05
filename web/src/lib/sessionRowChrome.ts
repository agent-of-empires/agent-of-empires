// Class recipe for a session row's active and selected chrome, resolved in one place so the states don't fight by stylesheet order.

/** The open row is a soft filled pill with brighter text, as in Claude Code desktop; `aria-current` names it to
 *  assistive tech. Selection gets a thin translucent ring. Hover is withheld from the open row, and also comes from
 *  a `group/row` parent so the row stays lit under its ⋯. A row waiting for you is tinted amber unless it's open. */
export function sessionRowChromeClass(isActive: boolean, isSelected: boolean, waiting = false): string {
  if (isActive) {
    return isSelected
      ? "bg-surface-700/70 text-text-primary ring-1 ring-inset ring-brand-500/60"
      : "bg-surface-700/70 text-text-primary";
  }
  if (waiting) {
    const tint = "bg-status-waiting/12 hover:bg-status-waiting/20 group-hover/row:bg-status-waiting/20";
    return isSelected ? `ring-1 ring-inset ring-brand-500/60 ${tint}` : tint;
  }
  return isSelected
    ? "ring-1 ring-inset ring-brand-500/60 bg-brand-500/10 hover:bg-surface-800/60 group-hover/row:bg-surface-800/60"
    : "hover:bg-surface-800/60 group-hover/row:bg-surface-800/60";
}
