import { useEffect, useId, useRef, useState, type ReactNode } from "react";
import { CARD, FIELD_DESCRIPTION, FIELD_LABEL, INPUT } from "../../lib/surfaces";
import type { SettingsSelectOption } from "../../lib/types";

import { choiceAsRadios, rowGroupProps, rowInputProps, type RowLabel } from "./rowLabel";
import { PlainRow } from "./SettingRow";
import { isImeComposing } from "../../lib/ime";

// INPUT carries focus and placeholder styling itself.
const CONTROL = INPUT;
const FOCUS = "";

/** Label above an optional description above the control. A `label` of `undefined` drops the element. */
function FieldShell({
  label,
  description,
  labelClassName,
  row,
  children,
}: {
  label?: string;
  description?: string;
  labelClassName?: string;
  row?: RowLabel;
  children: ReactNode;
}) {
  if (row) return <>{children}</>;
  return (
    <div>
      {label !== undefined && <label className={labelClassName ?? FIELD_LABEL}>{label}</label>}
      {description && <div className={FIELD_DESCRIPTION}>{description}</div>}
      {children}
    </div>
  );
}

/** A local draft from the first keystroke until it commits, so typing never fights the saved value. Until then
 *  it follows the saved value, focused or not, and commits nothing: a stale draft never overwrites a newer value. */
function useDraft(value: string, onCommit: (draft: string) => void) {
  const [local, setLocal] = useState(value);
  const [editing, setEditing] = useState(false);

  if (!editing && local !== value) setLocal(value);

  const commit = () => {
    if (editing) onCommit(local);
    setEditing(false);
  };
  return {
    commit,
    props: {
      value: local,
      onChange: (e: { target: { value: string } }) => {
        setLocal(e.target.value);
        setEditing(true);
      },
      onBlur: commit,
    },
  };
}

export function CollapsibleSection({
  title,
  subtitle,
  badge,
  children,
  defaultOpen = false,
  onToggle,
}: {
  title: string;
  subtitle?: string;
  badge?: string;
  children: React.ReactNode;
  defaultOpen?: boolean;
  /** Lets a parent restore the fold after it unmounts it. */
  onToggle?: (open: boolean) => void;
}) {
  const [open, setOpen] = useState(defaultOpen);
  return (
    <div className={`${CARD} !px-0 overflow-hidden`}>
      <button
        type="button"
        aria-expanded={open}
        onClick={() => {
          setOpen(!open);
          onToggle?.(!open);
        }}
        className="flex items-center justify-between w-full min-h-12 px-4 py-3 hover:bg-surface-700/30 cursor-pointer transition-colors text-left"
      >
        <div className="flex items-center gap-2">
          <svg
            className={`w-3 h-3 text-text-dim transition-transform ${open ? "rotate-90" : ""}`}
            viewBox="0 0 12 12"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.5"
            strokeLinecap="round"
            strokeLinejoin="round"
          >
            <path d="M4.5 2l4.5 4-4.5 4" />
          </svg>
          <div>
            <span className="text-sm font-medium text-text-primary">{title}</span>
            {subtitle && <div className="text-meta text-text-secondary mt-0.5">{subtitle}</div>}
          </div>
          {badge && (
            <span className="text-[10px] md:text-meta font-mono text-text-dim bg-surface-700 px-1.5 py-0.5 rounded">
              {badge}
            </span>
          )}
        </div>
      </button>
      {open && <div className="px-4 py-3 space-y-4 border-t border-surface-700/40">{children}</div>}
    </div>
  );
}

/** The on/off control alone; `name` gives its accessible name. */
export function Switch({
  checked,
  onChange,
  disabled,
  name,
}: {
  checked: boolean;
  onChange: (v: boolean) => void;
  disabled?: boolean;
  name: Record<string, string | undefined>;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      disabled={disabled}
      {...name}
      onClick={() => onChange(!checked)}
      // iOS's switch proportions: a 51 by 31 track with a 27 knob, scaled to the row. The `before` box takes taps
      // 9px above and below, a 44px target.
      className={`relative inline-flex before:absolute before:inset-x-0 before:-inset-y-[9px] before:content-[''] h-[26px] w-[44px] shrink-0 items-center rounded-full transition-colors duration-200 cursor-pointer disabled:cursor-not-allowed disabled:opacity-50 ${checked ? "bg-brand-600" : "bg-surface-600"}`}
    >
      <span
        className={`inline-block h-[22px] w-[22px] rounded-full bg-white shadow-(--bubble-shadow) transition-transform duration-200 ${checked ? "translate-x-[20px]" : "translate-x-[2px]"}`}
      />
    </button>
  );
}

export function ToggleField({
  label,
  description,
  checked,
  onChange,
  disabled,
  row,
}: {
  label: string;
  description?: string;
  checked: boolean;
  onChange: (v: boolean) => void;
  disabled?: boolean;
  row?: RowLabel;
}) {
  const toggle = (
    <Switch
      checked={checked}
      onChange={onChange}
      disabled={disabled}
      name={row ? rowInputProps(row) : { "aria-label": label }}
    />
  );
  if (row) return toggle;
  return (
    <div className="flex items-center justify-between gap-3">
      <div>
        <div className="text-sm text-text-primary">{label}</div>
        {description && <div className="text-meta text-text-secondary mt-0.5">{description}</div>}
      </div>
      {toggle}
    </div>
  );
}

export function TextField({
  label,
  description,
  value,
  onChange,
  placeholder,
  mono,
  multiline,
  row,
  onDraft,
}: {
  label: string;
  description?: string;
  value: string;
  onChange: (v: string) => void;
  placeholder?: string;
  mono?: boolean;
  multiline?: boolean;
  row?: RowLabel;
  /** Called with the text the field shows while it is being edited, and with null when it shows the saved value. */
  onDraft?: (draft: string | null) => void;
}) {
  const draft = useDraft(value, (next) => {
    onDraft?.(null);
    if (next !== value) onChange(next);
  });
  const inputProps = onDraft
    ? {
        ...draft.props,
        onChange: (e: { target: { value: string } }) => {
          draft.props.onChange(e);
          onDraft(e.target.value);
        },
      }
    : draft.props;

  const cls = `${CONTROL} placeholder:text-text-dim ${FOCUS} ${mono ? "font-mono" : ""}`;
  return (
    <FieldShell label={label} description={description} row={row}>
      {multiline ? (
        <textarea
          {...rowInputProps(row)}
          {...inputProps}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !isImeComposing(e) && !e.shiftKey) {
              e.preventDefault();
              draft.commit();
            }
          }}
          placeholder={placeholder}
          rows={3}
          className={cls + " resize-y"}
        />
      ) : (
        <input
          type="text"
          {...rowInputProps(row)}
          {...inputProps}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !isImeComposing(e)) draft.commit();
          }}
          placeholder={placeholder}
          className={cls}
        />
      )}
    </FieldShell>
  );
}

export function SelectField({
  label,
  description,
  value,
  onChange,
  options,
  labelClassName,
  row,
}: {
  label: string;
  description?: string;
  value: string;
  onChange: (v: string) => void;
  options: { value: string; label: string }[];
  /** Overrides the label classes; `""` hides the label. */
  labelClassName?: string;
  row?: RowLabel;
}) {
  return (
    <FieldShell label={label || undefined} description={description} labelClassName={labelClassName} row={row}>
      <select
        {...rowInputProps(row)}
        value={value}
        onChange={(e) => onChange(e.target.value)}
        className={`${CONTROL} ${FOCUS}`}
      >
        {options.map((opt) => (
          <option key={opt.value} value={opt.value}>
            {opt.label}
          </option>
        ))}
      </select>
    </FieldShell>
  );
}

/** A schema choice: radio rows, each with its own line, or a dropdown (see `choiceAsRadios`). */
export function ChoiceField({
  label,
  value,
  onChange,
  options,
  row,
}: {
  label: string;
  value: string;
  onChange: (v: string) => void;
  options: SettingsSelectOption[];
  row?: RowLabel;
}) {
  const name = useId();
  if (!choiceAsRadios(options)) {
    return <SelectField label={label} value={value} onChange={onChange} options={options} row={row} />;
  }
  return (
    <div {...(row ? rowGroupProps(row) : { "aria-label": label })} role="radiogroup">
      {options.map((o) => (
        <label key={o.value} className="flex cursor-pointer items-start gap-3 py-1.5 max-md:py-2.5">
          <input
            type="radio"
            name={name}
            value={o.value}
            checked={value === o.value}
            onChange={() => onChange(o.value)}
            className="mt-0.5 h-4 w-4 shrink-0 cursor-pointer accent-brand-600"
          />
          <span className="min-w-0">
            <span className="block text-[15px] md:text-sm text-text-primary">{o.label}</span>
            <span className="block text-[13px] md:text-body leading-normal text-text-secondary">{o.description}</span>
          </span>
        </label>
      ))}
    </div>
  );
}

export function NumberField({
  label,
  description,
  value,
  onChange,
  min,
  max,
  row,
}: {
  label: string;
  description?: string;
  value: number;
  onChange: (v: number) => void;
  min?: number;
  max?: number;
  row?: RowLabel;
}) {
  const draft = useDraft(String(value), (next) => {
    const n = Number(next);
    // A cleared box isn't 0: it reverts to the saved value.
    if (next.trim() !== "" && !isNaN(n) && n !== value) onChange(n);
  });

  return (
    <FieldShell label={label} description={description} row={row}>
      <input
        type="number"
        {...rowInputProps(row)}
        {...draft.props}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !isImeComposing(e)) draft.commit();
        }}
        min={min}
        max={max}
        // No spin buttons: on hover they cover the value in a 64px box; arrow keys and unit pickers step it.
        className={`${CONTROL} ${FOCUS} text-right tabular-nums [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none`}
      />
    </FieldShell>
  );
}

/** An on/off preference in the row every Settings setting uses. */
export function ToggleRow({
  label,
  description,
  checked,
  onChange,
}: {
  label: string;
  description?: string;
  checked: boolean;
  onChange: (v: boolean) => void;
}) {
  return (
    <PlainRow label={label} summary={description} placement="toggle">
      {(row) => <ToggleField label={label} checked={checked} onChange={onChange} row={row} />}
    </PlainRow>
  );
}

export function SliderField({
  value,
  onChange,
  min,
  max,
  step,
  formatValue,
  row,
}: {
  value: number;
  onChange: (v: number) => void;
  min: number;
  max: number;
  step: number;
  formatValue?: (v: number) => string;
  row: RowLabel;
}) {
  const inputRef = useRef<HTMLInputElement>(null);
  const [draft, setDraft] = useState<number | null>(null);
  const displayed = draft ?? value;

  // Native change commits a range adjustment; React's onChange fires on every input.
  useEffect(() => {
    const input = inputRef.current;
    if (!input) return;

    const commit = () => {
      const next = Number(input.value);
      setDraft(null);
      if (next !== value) onChange(next);
    };

    input.addEventListener("change", commit);
    return () => input.removeEventListener("change", commit);
  }, [value, onChange]);

  return (
    <div className="flex items-center gap-3">
      <input
        ref={inputRef}
        type="range"
        {...rowInputProps(row)}
        min={min}
        max={max}
        step={step}
        value={displayed}
        onInput={(e) => {
          const next = e.currentTarget.valueAsNumber;
          setDraft(next === value ? null : next);
        }}
        onPointerCancel={() => setDraft(null)}
        className="w-36 accent-brand-600 h-1.5"
      />
      <span className="min-w-8 text-right text-sm font-mono text-text-primary">
        {formatValue ? formatValue(displayed) : displayed}
      </span>
    </div>
  );
}

/** Where the entry at `index` of `prev` sits in `next`, or null once it can't be identified. */
function followEdit(prev: string[], next: string[], index: number): number | null {
  let at = index;
  if (next.length === prev.length - 1) {
    // One entry was removed. Equal neighbours make its exact position ambiguous,
    // so work out the range of positions that fit and bail out if it can reach the edited row.
    let last = 0;
    while (last < next.length && prev[last] === next[last]) last++;
    let tail = 0;
    while (tail < next.length && prev[prev.length - 1 - tail] === next[next.length - 1 - tail]) tail++;
    const first = next.length - tail;
    if (first > last || (first <= index && index <= last)) return null;
    if (last < index) at = index - 1;
  }
  return next[at] === prev[index] ? at : null;
}

export function ListField({
  label,
  description,
  items,
  onChange,
  placeholder,
  validate,
  row,
}: {
  label: string;
  description?: string;
  items: string[];
  onChange: (items: string[]) => void;
  placeholder?: string;
  validate?: (value: string) => string | null;
  row?: RowLabel;
}) {
  const ownId = useId();
  const inputId = row?.controlId ?? ownId;
  const [adding, setAdding] = useState(false);
  const [draft, setDraft] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<number | null>(null);
  const [seen, setSeen] = useState(items);

  const cancel = () => {
    setAdding(false);
    setEditing(null);
    setDraft("");
    setError(null);
  };

  // Keep the edit pointed at the same entry when the parent changes the list.
  if (seen.length !== items.length || seen.some((v, i) => v !== items[i])) {
    setSeen(items);
    if (editing !== null) {
      const at = followEdit(seen, items, editing);
      if (at === null) cancel();
      else setEditing(at);
    }
  }

  const startEdit = (i: number) => {
    setAdding(false);
    setEditing(i);
    setDraft(items[i]!);
    setError(null);
  };

  const submit = () => {
    const trimmed = draft.trim();
    if (!trimmed) return;
    const err = validate?.(trimmed);
    if (err) {
      setError(err);
      return;
    }
    onChange(editing === null ? [...items, trimmed] : items.map((item, i) => (i === editing ? trimmed : item)));
    cancel();
  };

  const draftInput = (
    <div className="mt-2">
      <div className="flex gap-2">
        <input
          id={inputId}
          aria-labelledby={row?.labelId}
          type="text"
          value={draft}
          onChange={(e) => {
            setDraft(e.target.value);
            setError(null);
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !isImeComposing(e)) submit();
            if (e.key === "Escape") cancel();
          }}
          placeholder={placeholder}
          autoFocus
          className={`flex-1 bg-surface-900 border rounded-md px-3 py-1.5 text-sm font-mono text-text-primary placeholder:text-text-dim focus:outline-none ${error ? "border-red-500" : "border-surface-700 focus:border-brand-600"}`}
        />
        <button
          onClick={submit}
          className="px-3 py-1.5 rounded-md bg-brand-600 hover:bg-brand-hover text-sm font-medium text-text-on-brand cursor-pointer"
        >
          {editing === null ? "Add" : "Save"}
        </button>
        <button
          onClick={cancel}
          className="px-2 py-1.5 text-sm text-text-secondary hover:text-text-primary cursor-pointer"
        >
          Cancel
        </button>
      </div>
      {error && <div className="text-xs md:text-meta text-red-400 mt-1">{error}</div>}
    </div>
  );

  const addButton = !adding && editing === null && (
    <button
      onClick={() => setAdding(true)}
      className="text-xs md:text-meta text-brand-500 hover:text-brand-400 cursor-pointer"
    >
      + Add
    </button>
  );
  return (
    <div {...(row ? rowGroupProps(row) : {})}>
      {row ? (
        addButton && <div className="flex justify-end mb-1">{addButton}</div>
      ) : (
        <>
          <div className="flex items-center justify-between mb-1">
            <label htmlFor={inputId} className="text-sm text-text-bright">
              {label}
            </label>
            {addButton}
          </div>
          {description && <div className="text-meta text-text-secondary mb-2">{description}</div>}
        </>
      )}
      {items.length === 0 && !adding && (
        <div className="text-meta text-text-secondary italic py-2">No items configured</div>
      )}
      <div className="space-y-1 max-h-[320px] overflow-y-auto">
        {items.map((item, i) =>
          editing === i ? (
            <div key={i}>{draftInput}</div>
          ) : (
            <div key={i} className="flex items-center justify-between gap-2 pl-2 pr-1 py-0.5 bg-surface-900 rounded">
              <span className="text-sm font-mono text-text-primary truncate">{item}</span>
              <div className="flex items-center gap-2 shrink-0">
                <button
                  onClick={() => startEdit(i)}
                  className="p-2 text-text-dim hover:text-text-primary cursor-pointer"
                  title={`Edit ${item}`}
                >
                  <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" fill="currentColor">
                    <path d="M12.146.146a.5.5 0 0 1 .708 0l3 3a.5.5 0 0 1 0 .708l-10 10a.5.5 0 0 1-.168.11l-5 2a.5.5 0 0 1-.65-.65l2-5a.5.5 0 0 1 .11-.168zM11.207 2.5 13.5 4.793 14.793 3.5 12.5 1.207zm1.586 3L10.5 3.207 4 9.707V10h.5a.5.5 0 0 1 .5.5v.5h.5a.5.5 0 0 1 .5.5v.5h.293zm-9.761 5.175-.106.106-1.528 3.821 3.821-1.528.106-.106A.5.5 0 0 1 5 12.5V12h-.5a.5.5 0 0 1-.5-.5V11h-.5a.5.5 0 0 1-.468-.325" />
                  </svg>
                </button>
                <button
                  onClick={() => onChange(items.filter((_, j) => j !== i))}
                  className="p-2 text-text-dim hover:text-red-400 cursor-pointer"
                  title={`Remove ${item}`}
                >
                  <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" fill="currentColor">
                    <path d="M5.5 5.5A.5.5 0 0 1 6 6v6a.5.5 0 0 1-1 0V6a.5.5 0 0 1 .5-.5m2.5 0a.5.5 0 0 1 .5.5v6a.5.5 0 0 1-1 0V6a.5.5 0 0 1 .5-.5m3 .5a.5.5 0 0 0-1 0v6a.5.5 0 0 0 1 0z" />
                    <path d="M14.5 3a1 1 0 0 1-1 1H13v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V4h-.5a1 1 0 0 1 0-2H6a1 1 0 0 1 1-1h2a1 1 0 0 1 1 1h3.5a1 1 0 0 1 1 1M4.118 4 4 4.059V13a1 1 0 0 0 1 1h6a1 1 0 0 0 1-1V4.059L11.882 4z" />
                  </svg>
                </button>
              </div>
            </div>
          ),
        )}
      </div>
      {adding && draftInput}
    </div>
  );
}
