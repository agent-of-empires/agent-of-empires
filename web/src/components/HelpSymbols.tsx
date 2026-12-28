import type { ReactNode } from "react";
import { Pin } from "lucide-react";
import { StatusGlyph } from "./StatusGlyph";
import { statusLegend, type StatusLegendRow, type StatusMeaning } from "../lib/statusLegend";
import { MARK_MEANING } from "../lib/sidebarMarks";
import { STATUS_DOT_CLASS } from "../lib/session";

function LegendGlyph({ row }: { row: StatusLegendRow }) {
  // The fresh and Dormant rows draw Idle's glyph in their variant.
  const status = row.statuses[0] ?? "Idle";
  return (
    <StatusGlyph status={status} createdAt={null} fresh={row.variant === "fresh"} dormant={row.variant === "dormant"} />
  );
}

function Row({ mark, meaning, testId }: { mark: ReactNode; meaning: StatusMeaning; testId?: string }) {
  return (
    <li className="flex items-baseline gap-2.5 py-1" data-testid={testId}>
      <span className="w-4 shrink-0 text-center font-mono text-sm leading-none" aria-hidden="true">
        {mark}
      </span>
      <span className="min-w-0 text-[13px] md:text-body text-text-primary">
        {meaning.label}
        <span className="text-text-secondary"> · {meaning.description}</span>
      </span>
    </li>
  );
}

/** What the sidebar's glyphs and marks mean. */
export function HelpSymbols() {
  return (
    <>
      <ul>
        {statusLegend().map((row) => (
          <Row
            key={row.label}
            mark={
              <span className={row.colorClass}>
                <LegendGlyph row={row} />
              </span>
            }
            meaning={row}
            testId="help-symbol-status"
          />
        ))}
      </ul>
      <ul className="mt-1 border-t border-surface-700/50 pt-1">
        <Row mark={<span className="text-status-unread">●</span>} meaning={MARK_MEANING.unread} />
        <Row mark={<Pin className="inline h-3 w-3 -rotate-45 text-brand-400" />} meaning={MARK_MEANING.pinned} />
        <Row
          mark={<span className="text-[10px] md:text-meta text-text-dim">◆</span>}
          meaning={MARK_MEANING.pinnedProject}
        />
        <Row mark={<span className="text-[10px] md:text-meta text-text-dim">◇</span>} meaning={MARK_MEANING.project} />
        <Row
          mark={<span className={`inline-block h-2 w-2 rounded-full ${STATUS_DOT_CLASS.Running}`} />}
          meaning={MARK_MEANING.groupDot}
        />
      </ul>
    </>
  );
}
