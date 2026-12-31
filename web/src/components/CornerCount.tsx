import { countText } from "../lib/countText";

/** A count on the corner of an icon, inside its `relative` box. Decorative: the control's name carries the count. */
export function CornerCount({
  count,
  testId,
  right = "-right-2.5",
  waiting = false,
}: {
  count: number;
  testId?: string;
  right?: "-right-2.5" | "-right-2";
  /** It counts what waits for you. */
  waiting?: boolean;
}) {
  if (count <= 0) return null;
  return (
    <span
      data-testid={testId}
      aria-hidden="true"
      className={`pointer-events-none absolute -top-1.5 ${right} min-w-[1rem] rounded-full border border-surface-600 px-1 text-[10px] md:text-meta font-semibold leading-[0.875rem] tabular-nums text-center ${waiting ? "bg-surface-900 text-status-waiting-badge-text" : "bg-surface-800 text-text-secondary"}`}
    >
      {countText(count)}
    </span>
  );
}
