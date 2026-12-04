import { useId, useRef, type ReactNode, type Ref } from "react";
import { MENU } from "../../lib/surfaces";
import { INSET_CARD } from "../../lib/surfaces";
import { Toggle } from "./steps/Toggle";

// The card's radius, so a row's hover fill and outline follow its corners.
const ROUNDED = "first:rounded-t-xl last:rounded-b-xl max-md:first:rounded-t-2xl max-md:last:rounded-b-2xl";
const ROW_EDGE = `min-h-12 md:min-h-9 px-4 md:px-3 border-b border-surface-700/40 last:border-b-0 ${ROUNDED}`;
const ROW = `flex items-center gap-3 ${ROW_EDGE}`;
const LABEL = "w-24 shrink-0 text-[15px] md:text-sm text-text-secondary";

function Chevron() {
  return (
    <svg className="w-3 h-3 shrink-0 text-text-dim" viewBox="0 0 12 12" aria-hidden="true">
      <path
        d="M4.5 2l4.5 4-4.5 4"
        stroke="currentColor"
        strokeWidth="1.5"
        fill="none"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function Label({ children, info }: { children: ReactNode; info?: ReactNode }) {
  return (
    <span className={`${LABEL} inline-flex items-center gap-0.5`}>
      {children}
      {info}
    </span>
  );
}

/** A card of one-line wizard rows, inset darker than the dialog it sits in. */
export function RowGroup({ children }: { children: ReactNode }) {
  return <div className={INSET_CARD}>{children}</div>;
}

/** A row whose value is edited in a sub-panel, like a TUI Ctrl+P overlay. */
export function NavRow({
  label,
  value,
  placeholder,
  onOpen,
  testId,
  highlight = false,
}: {
  label: string;
  value: ReactNode;
  /** Shown dimmed when `value` is empty. */
  placeholder?: string;
  onOpen: () => void;
  testId?: string;
  /** Draws attention to a required, still-empty row, or to one a failed create blames. */
  highlight?: boolean | "error";
}) {
  return (
    <button
      type="button"
      onClick={onOpen}
      data-testid={testId}
      className={`${ROW} w-full text-left cursor-pointer hover:bg-surface-800 transition-colors ${highlightClass(
        highlight,
      )}`}
    >
      <Label>{label}</Label>
      <span className="flex-1 min-w-0 truncate text-[15px] md:text-sm font-mono text-text-primary">
        {value || <span className="text-text-dim">{placeholder}</span>}
      </span>
      <Chevron />
    </button>
  );
}

/** A compact button naming one choice; its sub-panel edits it. */
export function ChipButton({
  label,
  value,
  placeholder,
  onOpen,
  testId,
  title,
  highlight = false,
  autoFocus = false,
  buttonRef,
}: {
  /** Read before the value by assistive tech, as in "Project: my-repo". */
  label: string;
  value: ReactNode;
  /** Shown when `value` is empty. */
  placeholder?: string;
  onOpen: () => void;
  testId?: string;
  title?: string;
  highlight?: boolean | "error";
  autoFocus?: boolean;
  buttonRef?: Ref<HTMLButtonElement>;
}) {
  return (
    <button
      ref={buttonRef}
      type="button"
      onClick={onOpen}
      data-testid={testId}
      title={title}
      autoFocus={autoFocus}
      // Plain :focus, since the form focuses a chip on open and browsers skip :focus-visible for that.
      className={`inline-flex max-w-full min-h-11 md:min-h-8 items-center gap-1.5 rounded-lg border border-surface-700/60 bg-surface-800 px-3 md:px-2.5 text-[15px] md:text-sm font-mono text-text-primary cursor-pointer hover:bg-surface-700/60 focus:border-brand-600 transition-colors ${highlightClass(
        highlight,
      )}`}
    >
      <span className="sr-only">{label}: </span>
      <span className="min-w-0 truncate">
        {value || <span className="font-sans text-text-secondary">{placeholder}</span>}
      </span>
      <svg className="w-3 h-3 shrink-0 rotate-90 text-text-dim" viewBox="0 0 12 12" aria-hidden="true">
        <path
          d="M4.5 2l4.5 4-4.5 4"
          stroke="currentColor"
          strokeWidth="1.5"
          fill="none"
          strokeLinecap="round"
          strokeLinejoin="round"
        />
      </svg>
    </button>
  );
}

/** A switch row; `onConfigure` adds a tappable summary that opens its sub-panel. */
export function SwitchRow({
  label,
  checked,
  onChange,
  switchLabel,
  summary,
  onConfigure,
  disabled = false,
  testId,
  highlight,
  info,
}: {
  label: string;
  checked: boolean;
  onChange: (v: boolean) => void;
  switchLabel: string;
  summary?: ReactNode;
  onConfigure?: () => void;
  disabled?: boolean;
  testId?: string;
  /** Outlines a row a failed create blames; its summary carries the text cue. */
  highlight?: "error";
  /** Sits after the label, such as an info popover's icon. */
  info?: ReactNode;
}) {
  const summaryText = <span className="flex-1 min-w-0 truncate text-[13px] md:text-xs text-text-dim">{summary}</span>;
  return (
    <div className={`${ROW} ${highlightClass(highlight)}`} data-testid={testId}>
      <Label info={info}>{label}</Label>
      {onConfigure ? (
        <button
          type="button"
          onClick={onConfigure}
          aria-label={`Configure ${label.toLowerCase()}`}
          className="flex-1 min-w-0 self-stretch flex items-center gap-2 text-left cursor-pointer hover:text-text-secondary"
        >
          {summaryText}
          <Chevron />
        </button>
      ) : (
        summaryText
      )}
      <Toggle checked={checked} onChange={onChange} disabled={disabled} label={switchLabel} />
    </div>
  );
}

function highlightClass(highlight: boolean | "error" | undefined): string {
  if (!highlight) return "";
  return `outline outline-1 -outline-offset-1 ${highlight === "error" ? "outline-status-error" : "outline-brand-600"}`;
}

export interface SegmentOption<T extends string> {
  value: T;
  /** Visible text. */
  label: string;
  /** Accessible name, when the visible text is shorter. */
  name: string;
  disabled?: boolean;
}

/** A choice between equal options, as a radio group of segments. Below `md` the
 *  summary wraps under the label and segments; at `md` the row is one line. A `note`
 *  wraps on its own line under both, and describes the disabled options. */
export function SegmentedRow<T extends string>({
  label,
  options,
  value,
  onChange,
  summary,
  testId,
  groupRef,
  note,
}: {
  label: string;
  options: SegmentOption<T>[];
  value: T;
  onChange: (value: T) => void;
  summary: ReactNode;
  testId?: string;
  groupRef?: Ref<HTMLDivElement>;
  note?: ReactNode;
}) {
  const refs = useRef<(HTMLButtonElement | null)[]>([]);
  const summaryId = useId();
  const noteId = useId();
  const enabled = options.filter((o) => !o.disabled);
  const move = (step: 1 | -1) => {
    const at = enabled.findIndex((o) => o.value === value);
    const next = enabled[(at + step + enabled.length) % enabled.length];
    if (!next) return;
    if (next.value !== value) onChange(next.value);
    refs.current[options.indexOf(next)]?.focus();
  };
  return (
    <div
      className={`flex flex-wrap items-center gap-x-2 gap-y-1 py-2 ${note ? "" : "md:flex-nowrap md:py-0"} ${ROW_EDGE}`}
      data-testid={testId}
    >
      <Label>{label}</Label>
      <span
        id={summaryId}
        title={typeof summary === "string" ? summary : undefined}
        className="order-last basis-full text-[13px] md:text-xs text-text-dim md:order-none md:basis-auto md:flex-1 md:min-w-0 md:truncate"
      >
        {summary}
      </span>
      <div
        ref={groupRef}
        role="radiogroup"
        aria-label={label}
        aria-describedby={summaryId}
        className="ml-auto flex shrink-0 rounded-lg border border-surface-700 bg-surface-950 p-0.5"
        onKeyDown={(e) => {
          if (e.key === "ArrowRight" || e.key === "ArrowDown") {
            e.preventDefault();
            move(1);
          } else if (e.key === "ArrowLeft" || e.key === "ArrowUp") {
            e.preventDefault();
            move(-1);
          }
        }}
      >
        {options.map((option, i) => {
          const selected = option.value === value;
          return (
            <button
              key={option.value}
              ref={(el) => {
                refs.current[i] = el;
              }}
              type="button"
              role="radio"
              aria-checked={selected}
              aria-label={option.name}
              aria-describedby={option.disabled && note ? noteId : undefined}
              disabled={option.disabled}
              tabIndex={selected ? 0 : -1}
              // Re-picking the selected option must not overwrite a choice the row is overriding.
              onClick={() => option.value !== value && onChange(option.value)}
              className={`min-h-10 md:min-h-7 rounded-md px-3 md:px-2 text-[13px] md:text-xs font-medium transition-colors disabled:cursor-not-allowed disabled:opacity-40 ${
                selected ? "bg-brand-600 text-text-on-brand" : "text-text-primary hover:bg-surface-800"
              }`}
            >
              {option.label}
            </button>
          );
        })}
      </div>
      {note && (
        <div id={noteId} className="order-last basis-full text-[13px] md:text-xs text-text-secondary">
          {note}
        </div>
      )}
    </div>
  );
}

/** A row holding an inline control, such as the title input. */
export function FieldRow({ label, htmlFor, children }: { label: string; htmlFor?: string; children: ReactNode }) {
  return (
    <div className={ROW}>
      <label htmlFor={htmlFor} className={LABEL}>
        {label}
      </label>
      <div className="flex-1 min-w-0">{children}</div>
    </div>
  );
}

// 16px text keeps iOS from zooming on focus; the placeholder matches the rows' 14px sans.
export const ROW_INPUT =
  "w-full min-w-0 bg-transparent py-2 text-base md:text-sm font-mono text-text-primary placeholder:font-sans placeholder:text-sm placeholder:text-text-dim focus:outline-none";

/** Header of a sub-panel that replaces the main form, with a Back action. */
export function PanelHeader({ title, onBack }: { title: string; onBack: () => void }) {
  return (
    <div className="flex items-center gap-2 mb-4">
      <button
        type="button"
        onClick={onBack}
        className="flex items-center gap-1 min-h-11 md:min-h-8 -ml-1 px-1 text-[15px] md:text-sm text-brand-500 hover:text-brand-400 cursor-pointer"
      >
        <svg className="w-3 h-3 rotate-180" viewBox="0 0 12 12" aria-hidden="true">
          <path
            d="M4.5 2l4.5 4-4.5 4"
            stroke="currentColor"
            strokeWidth="1.5"
            fill="none"
            strokeLinecap="round"
            strokeLinejoin="round"
          />
        </svg>
        Back
      </button>
      <h2 className="text-[15px] md:text-sm font-semibold text-text-primary">{title}</h2>
    </div>
  );
}

/** A suggestion list dropping under a field; the caller positions it. */
export const LISTBOX = `${MENU} overflow-y-auto`;

/** One suggestion; LISTBOX_OPTION_ACTIVE is the keyboard or hover highlight. */
export const LISTBOX_OPTION =
  "flex items-center justify-between gap-2 px-3 py-1.5 max-md:py-3 text-[13px] max-md:text-[15px] font-mono cursor-pointer text-text-secondary hover:bg-surface-700/60 hover:text-text-primary";
export const LISTBOX_OPTION_ACTIVE = `${LISTBOX_OPTION} bg-surface-700/60 text-text-primary`;
