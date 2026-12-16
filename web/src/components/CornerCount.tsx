import { countText } from "../lib/countText";

/** A count on the corner of an icon, inside its `relative` box. Decorative: the control's name carries the count. */
export function CornerCount({
  count,
  testId,
  right = "-right-2.5",
}: {
  count: number;
  testId?: string;
  right?: "-right-2.5" | "-right-2";
}) {
  if (count <= 0) return null;
  return (
    <span
      data-testid={testId}
      aria-hidden="true"
      className={`pointer-events-none absolute -top-1.5 ${right} min-w-[1rem] rounded-full border border-surface-600 bg-surface-800 px-1 text-[10px] md:text-meta font-semibold leading-[0.875rem] tabular-nums text-text-secondary text-center`}
    >
      {countText(count)}
    </span>
  );
}
