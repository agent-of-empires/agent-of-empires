import { useId, useLayoutEffect, useRef, useState, type KeyboardEvent } from "react";
import { INPUT } from "../../lib/surfaces";
import { isImeComposing } from "../../lib/ime";
import { ZERO_LABEL, shownIn, unitScale, unitWord } from "../../lib/numberUnits";
import type { NumberUnit, ZeroMeaning } from "../../lib/types";
import { Switch } from "./FormFields";
import { rowInputProps, type RowLabel } from "./rowLabel";
import { PlainRow } from "./SettingRow";

/**
 * A number in the compact cell: the box, then its unit (a picker for time and size, else a word), then a switch
 * where 0 is not an amount. The box and the picker are one draft, saved in the stored unit on Enter or when focus
 * leaves both; until the first edit it shows the saved value in the largest unit that divides it. Leaving 0 fills
 * in `fill`.
 */
export function UnitNumberField({
  label,
  value,
  onChange,
  min,
  max,
  row,
  unit,
  zero,
  fill,
}: {
  label: string;
  value: number;
  onChange: (v: number) => void;
  min?: number;
  max?: number;
  row: RowLabel;
  unit?: NumberUnit;
  zero?: ZeroMeaning;
  fill?: number;
}) {
  const scale = unit ? unitScale(unit) : null;
  const saved = scale ? shownIn(value, scale) : { value, factor: 1 };
  const [draft, setDraft] = useState<{ amount: string; factor: number } | null>(null);
  const amount = draft?.amount ?? String(saved.value);
  const factor = draft?.factor ?? saved.factor;
  const stored = Number(amount) * factor;
  // A unit pick can multiply the value far past the range, so a picked pair outside it is refused; a plain number
  // saves as typed, for the caller to clamp.
  const inRange = (min === undefined || stored >= min) && (max === undefined || stored <= max);
  const valid = amount.trim() !== "" && !Number.isNaN(stored) && (!scale || inRange);
  const atZero = zero !== undefined && value === 0;
  const pair = useRef<HTMLDivElement>(null);
  const root = useRef<HTMLDivElement>(null);
  // Enter on 0 removes the focused box; the switch that stays takes focus.
  const refocus = useRef(false);
  useLayoutEffect(() => {
    if (atZero && refocus.current) root.current?.querySelector<HTMLElement>("[role=switch]")?.focus();
    refocus.current = false;
  }, [atZero]);

  const save = (enter: boolean) => {
    if (!draft) return;
    if (!valid) {
      if (!enter) setDraft(null);
      return;
    }
    refocus.current = enter && zero !== undefined && stored === 0;
    if (stored !== value) onChange(stored);
    setDraft(null);
  };
  const onEnter = (e: KeyboardEvent) => {
    if (e.key === "Enter" && !isImeComposing(e)) save(true);
  };

  // With `off` the switch is the setting itself; the other meanings name what their 0 does, so their switch is
  // named by the setting and those words.
  const words = zero ? ZERO_LABEL[zero] : null;
  const wordsId = useId();
  const leave = () => onChange(fill ?? 1);
  const toggle = zero && (
    <label className="flex shrink-0 items-center gap-2 whitespace-nowrap text-[13px] md:text-body text-text-secondary">
      {words && <span id={wordsId}>{words}</span>}
      <Switch
        checked={words ? atZero : !atZero}
        onChange={(on) => ((words ? on : !on) ? onChange(0) : leave())}
        name={
          words
            ? {
                ...(atZero ? { id: row.controlId } : {}),
                "aria-labelledby": `${row.labelId} ${wordsId}`,
                "aria-describedby": row.describedBy,
              }
            : atZero
              ? rowInputProps(row)
              : { "aria-labelledby": row.labelId }
        }
      />
    </label>
  );

  return (
    <div ref={root} className="flex items-center justify-end gap-2">
      {!atZero && (
        <div
          ref={pair}
          className="flex items-center gap-2"
          onBlur={(e) => {
            if (!pair.current?.contains(e.relatedTarget as Node | null)) save(false);
          }}
        >
          {/* 88px alone; beside a unit, 64px still fits four digits. */}
          <div className={`shrink-0 ${unit ? "w-16" : "w-[5.5rem]"}`}>
            <input
              type="number"
              {...rowInputProps(row)}
              value={amount}
              onChange={(e) => setDraft({ amount: e.target.value, factor })}
              onKeyDown={onEnter}
              aria-invalid={!valid || undefined}
              min={min === undefined ? undefined : Math.ceil(min / factor)}
              max={max === undefined ? undefined : Math.floor(max / factor)}
              // No spin buttons: on hover they cover the value in a 64px box; arrow keys and unit pickers step it.
              className={`${INPUT} text-right tabular-nums [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none`}
            />
          </div>
          {scale ? (
            <div className="w-20 shrink-0">
              <select
                aria-label={`${label} unit`}
                value={factor}
                onChange={(e) => setDraft({ amount, factor: Number(e.target.value) })}
                onKeyDown={onEnter}
                className={INPUT}
              >
                {scale.map(([word, f]) => (
                  <option key={word} value={f}>
                    {word}
                  </option>
                ))}
              </select>
            </div>
          ) : (
            unit && <span className="shrink-0 text-[13px] md:text-body text-text-secondary">{unitWord(unit)}</span>
          )}
        </div>
      )}
      {toggle}
    </div>
  );
}

/** A number preference in the row every Settings setting uses; it commits on blur or Enter. */
export function NumberRow({
  label,
  description,
  value,
  onChange,
  min,
  max,
}: {
  label: string;
  description?: string;
  value: number;
  onChange: (v: number) => void;
  min?: number;
  max?: number;
}) {
  return (
    <PlainRow label={label} summary={description} placement="number">
      {(row) => <UnitNumberField label={label} value={value} onChange={onChange} min={min} max={max} row={row} />}
    </PlainRow>
  );
}
