import { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { ChevronDown, ListFilter } from "lucide-react";
import { MENU } from "../../lib/surfaces";
import { STATUS_TEXT_CLASS } from "../../lib/session";
import { StatusGlyph } from "../StatusGlyph";
import type { MenuStatus } from "./filterGroups";
import { useFitInList } from "./useFitInList";
import type { MenuSection } from "./useMenuFilters";

/** The unread dot, or a Status's static glyph in its colour, as the list draws them. */
export function StatusMark({ status }: { status: MenuStatus }) {
  const unread = status === "Unread";
  return (
    <span
      aria-hidden
      className={`inline-flex w-3 justify-center font-mono ${unread ? "text-status-unread" : STATUS_TEXT_CLASS[status]}`}
    >
      {unread ? "●" : <StatusGlyph status={status} createdAt={null} animate={false} />}
    </span>
  );
}

/** The bar's Filter button and its popover of checkboxes: Status, Agent, Project and each plugin facet. The popover
 *  sizes to its nearest positioned ancestor, the bar's search row. */
export function FilterMenu({ sections, activeCount }: { sections: MenuSection[]; activeCount: number }) {
  const [open, setOpen] = useState(false);
  const panelId = useId();
  const wrapRef = useRef<HTMLDivElement>(null);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  useFitInList(panelRef, open);
  // Unchecking a pick kept only because it was on unmounts its checkbox, so focus moves to a neighbour.
  const handoff = useRef<{ from: HTMLInputElement; to: HTMLElement } | null>(null);
  const toggleFrom = (input: HTMLInputElement, toggle: () => void) => {
    const inputs = [...(panelRef.current?.querySelectorAll<HTMLInputElement>("input") ?? [])];
    const i = inputs.indexOf(input);
    const to = inputs[i + 1] ?? inputs[i - 1] ?? panelRef.current;
    handoff.current = to ? { from: input, to } : null;
    toggle();
  };
  useLayoutEffect(() => {
    const pending = handoff.current;
    handoff.current = null;
    if (pending && !pending.from.isConnected) pending.to.focus();
  });

  useEffect(() => {
    if (!open) return;
    panelRef.current?.querySelector<HTMLInputElement>("input")?.focus();
    const onMouseDown = (e: MouseEvent) => {
      if (!wrapRef.current?.contains(e.target as Node)) setOpen(false);
    };
    document.addEventListener("mousedown", onMouseDown);
    return () => document.removeEventListener("mousedown", onMouseDown);
  }, [open]);

  return (
    <div
      ref={wrapRef}
      className="shrink-0"
      // The app's Escape closes the open file; here it closes the popover instead.
      data-owns-escape={open ? "open" : undefined}
      onKeyDown={(e) => {
        if (e.key !== "Escape" || !open) return;
        e.preventDefault();
        e.stopPropagation();
        setOpen(false);
        buttonRef.current?.focus();
      }}
    >
      <button
        ref={buttonRef}
        type="button"
        onClick={() => setOpen((o) => !o)}
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-controls={open ? panelId : undefined}
        aria-label={activeCount > 0 ? `Filter, ${activeCount} active` : "Filter"}
        data-testid="sidebar-filter-menu"
        className={`inline-flex items-center gap-1 h-8 max-md:h-11 px-2 rounded-md border text-[12px] md:text-meta cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500 ${
          open || activeCount > 0
            ? "border-surface-600 bg-surface-700/60 text-text-primary"
            : "border-surface-700 text-text-secondary hover:text-text-primary hover:bg-surface-700/40"
        }`}
      >
        <ListFilter size={13} aria-hidden />
        Filter
        {activeCount > 0 && (
          <span
            aria-hidden
            className="tabular-nums rounded-full bg-text-primary text-surface-950 px-1.5 text-[11px] md:text-meta"
          >
            {activeCount}
          </span>
        )}
        <ChevronDown size={12} aria-hidden />
      </button>
      {open && (
        <div
          ref={panelRef}
          id={panelId}
          role="dialog"
          aria-label="Filter Sessions"
          tabIndex={-1}
          data-testid="sidebar-filter-menu-panel"
          className={`${MENU} absolute right-0 top-full mt-1 z-50 w-60 max-w-full focus:outline-none overflow-y-auto overscroll-contain px-1.5`}
        >
          {sections.length === 0 && (
            <p className="px-2 py-2 text-[12px] md:text-meta text-text-muted">No Sessions to filter.</p>
          )}
          {sections.map((section) => (
            <fieldset
              key={section.id}
              className="min-w-0 border-0 m-0 p-0 [&+&]:border-t [&+&]:border-surface-700/60 [&+&]:mt-1"
            >
              <legend className="px-2 pt-2 pb-1 text-[10px] md:text-meta font-mono uppercase tracking-wider text-text-dim">
                {section.legend}
              </legend>
              {section.options.map((o) => (
                <label
                  key={o.value}
                  className="flex items-center gap-2 min-h-[30px] max-md:min-h-11 px-2 rounded-md text-[13px] md:text-body text-text-secondary hover:bg-surface-700/50 hover:text-text-primary cursor-pointer"
                >
                  <input
                    type="checkbox"
                    checked={o.checked}
                    onChange={(e) => toggleFrom(e.currentTarget, () => section.toggle(o.value))}
                    data-testid={o.testId}
                    className="size-3.5 accent-brand-500"
                  />
                  {o.status && <StatusMark status={o.status} />}
                  <span className={`min-w-0 flex-1 ${o.className ?? ""}`}>
                    <span className="block truncate">{o.label}</span>
                    {o.detail && <span className="block truncate text-meta text-text-secondary">{o.detail}</span>}
                  </span>
                  <span className="font-mono text-[11px] md:text-meta text-text-dim tabular-nums">
                    {o.count}
                    <span className="sr-only"> Sessions</span>
                  </span>
                </label>
              ))}
            </fieldset>
          ))}
        </div>
      )}
    </div>
  );
}
