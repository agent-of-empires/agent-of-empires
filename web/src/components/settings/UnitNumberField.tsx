import { INPUT } from "../../lib/surfaces";
import { ZERO_LABEL, shownIn, unitScale, unitWord } from "../../lib/numberUnits";
import type { NumberUnit, ZeroMeaning } from "../../lib/types";
import { NumberField, Switch } from "./FormFields";
import { rowInputProps, type RowLabel } from "./rowLabel";
import { PlainRow } from "./SettingRow";

/**
 * A number in the compact cell: the box, then its unit (a picker for time and size, else a word), then a switch
 * where 0 is not an amount. The value is always saved in the stored unit; the picker shows the largest of its units
 * that divides it evenly. Leaving 0 fills in `fill`.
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
  const { value: shown, factor } = scale ? shownIn(value, scale) : { value, factor: 1 };
  const atZero = zero !== undefined && value === 0;
  // With `off` the switch is the setting itself; the other meanings name what their 0 does.
  const words = zero ? ZERO_LABEL[zero] : null;
  const leave = () => onChange(fill ?? 1);
  const toggle = zero && (
    <label className="flex shrink-0 items-center gap-2 whitespace-nowrap text-[13px] md:text-body text-text-secondary">
      {words}
      <Switch
        checked={words ? atZero : !atZero}
        onChange={(on) => ((words ? on : !on) ? onChange(0) : leave())}
        name={words ? { "aria-label": words } : atZero ? rowInputProps(row) : { "aria-labelledby": row.labelId }}
      />
    </label>
  );

  return (
    <div className="flex items-center justify-end gap-2">
      {!atZero && (
        <>
          {/* 88px alone; beside a unit, 64px still fits four digits. */}
          <div className={`shrink-0 ${unit ? "w-16" : "w-[5.5rem]"}`}>
            <NumberField
              label={label}
              row={row}
              value={shown}
              onChange={(n) => onChange(n * factor)}
              min={min === undefined ? undefined : Math.ceil(min / factor)}
              max={max === undefined ? undefined : Math.floor(max / factor)}
            />
          </div>
          {scale ? (
            <div className="w-20 shrink-0">
              <select
                aria-label={`${label} unit`}
                value={factor}
                onChange={(e) => onChange(shown * Number(e.target.value))}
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
        </>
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
