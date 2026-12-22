import { useEffect, useRef, useState, type ReactNode } from "react";
import { CARD } from "../../lib/surfaces";
import { primaryFields, visibleFields } from "../../lib/settingRow";
import type { SettingsFieldDescriptor, SettingsValidation } from "../../lib/types";
import {
  CollapsibleSection,
  ListField,
  NumberField,
  SelectField,
  SliderField,
  TextField,
  ToggleField,
} from "./FormFields";
import type { ControlPlacement, RowLabel } from "./rowLabel";
import { CUSTOM_SETTINGS_WIDGETS } from "./customWidgetRegistry";
import { SettingRow } from "./SettingRow";
import { CronField, DynamicSelectField, ObjectListField } from "./StructuredWidgets";

interface Props {
  section: string;
  schema: SettingsFieldDescriptor[];
  values: Record<string, unknown>;
  /** Persist one field; `null` clears a profile override. May be sync or async. */
  onSaveField: (section: string, field: string, value: unknown) => unknown;
  advancedSubtitle?: string;
  /** Runs once after any field in this section saves successfully. */
  onAfterSave?: (descriptor: SettingsFieldDescriptor, value: unknown) => Promise<void> | void;
  /** A settings-search jump: scroll to and highlight the field, opening Advanced if needed. */
  focusRequest?: { section: string; field: string; nonce: number } | null;
  /** CityHall curation: an allowlist and a denylist of field names. */
  onlyFields?: readonly string[];
  hideFields?: readonly string[];
  /** A line under a text field's summary, drawn from the text as typed, that also describes the field. */
  notes?: Partial<Record<string, (typed: string) => ReactNode>>;
  /** The id of the "Needs restart" tag on the section heading above, so open rows that need a restart leave it off
   *  and are described by it; one that applies at once says "Applies now". */
  restartAbove?: string;
  /** The id of the "Same for every Profile" tag on the section heading above, which open rows leave off. */
  sharedAbove?: string;
  /** Shown before a field's control, such as the state of what it picks. A key with a null node keeps the control
   *  in place, so it is not remounted when the node arrives. */
  beside?: Partial<Record<string, ReactNode>>;
}

/** Client-side list-entry check mirroring the server rule. */
function listValidator(validation: SettingsValidation): ((value: string) => string | null) | undefined {
  switch (validation.rule) {
    case "volume_list":
      return (v) => (v.includes(":") ? null : "Must contain ':' (host:container)");
    case "env_list":
      return (v) =>
        /^[A-Za-z_][A-Za-z0-9_]*(=.*)?$/.test(v) ? null : "Must be KEY or KEY=VALUE (letters, digits, underscores)";
    case "port_mapping_list":
      return (v) =>
        /^\d+:\d+$/.test(v) && v.split(":").every((p) => Number(p) <= 65535)
          ? null
          : "Must be port:port, ports up to 65535 (e.g. 3000:3000)";
    case "volume_ignore_list":
      return (v) =>
        v.trim() === "" || v.startsWith("/") || /[:\\\0]/.test(v) || v.split("/").includes("..")
          ? "Must be a relative path without ':', '\\', or '..' segments"
          : null;
    default:
      return undefined;
  }
}

/** Custom widgets that edit a map or many values, or lay out many choices, so they need the row's full width. */
const WIDE_CUSTOM_WIDGETS = new Set([
  "logging-targets",
  "smart-rename-model",
  "acp-defaults",
  "theme-name",
  "plugin-notifications",
]);

/** Composites the row names as a group: they have no single control for the label to focus. */
function isGroup(d: SettingsFieldDescriptor): boolean {
  const w = d.widget;
  return w.kind === "list" || w.kind === "object_list" || (w.kind === "custom" && WIDE_CUSTOM_WIDGETS.has(w.id));
}

function placement(d: SettingsFieldDescriptor): ControlPlacement {
  const w = d.widget;
  switch (w.kind) {
    case "toggle":
      return "toggle";
    case "number":
      return "number";
    case "list":
    case "object_list":
      return "block";
    case "text":
      return w.multiline ? "block" : "inline";
    case "custom":
      if (w.id === "web-theme") return "split";
      return WIDE_CUSTOM_WIDGETS.has(w.id) || !CUSTOM_SETTINGS_WIDGETS[w.id] ? "block" : "inline";
    default:
      return "inline";
  }
}

/** Keeps a schema/web mismatch visible instead of silently dropping the field. */
function UnsupportedCustomWidget({ d, id }: { d: SettingsFieldDescriptor; id: string }) {
  return (
    <div className="text-xs md:text-meta text-status-error bg-status-error/10 rounded-lg p-3">
      No web control registered for "{d.label}" (custom widget "{id}"). Edit it from the TUI or <code>config.toml</code>
      .
    </div>
  );
}

function renderField(
  d: SettingsFieldDescriptor,
  values: Record<string, unknown>,
  save: (value: unknown) => Promise<boolean>,
  row: RowLabel,
  onDraft?: (typed: string | null) => void,
) {
  const raw = values[d.field];
  const widget = d.widget;
  const common = { label: d.label, row };
  const str = typeof raw === "string" ? raw : "";

  switch (widget.kind) {
    case "toggle":
      return <ToggleField key={d.field} {...common} checked={typeof raw === "boolean" ? raw : false} onChange={save} />;
    case "text":
      return (
        <TextField
          key={d.field}
          {...common}
          value={str}
          onChange={(v) => save(v)}
          mono={widget.mono}
          multiline={widget.multiline}
          onDraft={onDraft}
        />
      );
    case "optional_text":
      return <TextField key={d.field} {...common} value={str} onChange={(v) => save(v || null)} mono={widget.mono} />;
    case "number":
      return (
        <NumberField
          key={d.field}
          {...common}
          value={typeof raw === "number" ? raw : 0}
          onChange={save}
          min={widget.min}
          max={widget.max}
        />
      );
    case "slider":
      return (
        <SliderField
          key={d.field}
          row={row}
          value={typeof raw === "number" ? raw : widget.min}
          onChange={save}
          min={widget.min}
          max={widget.max}
          step={widget.step}
        />
      );
    case "select":
      return (
        <SelectField
          key={d.field}
          {...common}
          value={typeof raw === "string" ? raw : (widget.options[0]?.value ?? "")}
          onChange={save}
          options={widget.options}
        />
      );
    case "list":
      return (
        <ListField
          key={d.field}
          {...common}
          items={Array.isArray(raw) ? (raw as string[]) : []}
          onChange={save}
          validate={listValidator(d.validation)}
        />
      );
    case "dynamic_select":
      return (
        <DynamicSelectField
          key={d.field}
          row={row}
          section={d.section}
          source={widget.source}
          dependsOn={widget.depends_on ?? []}
          sectionValues={values}
          value={str}
          onChange={save}
        />
      );
    case "cron":
      return <CronField key={d.field} {...common} value={str} onChange={save} />;
    case "object_list":
      return (
        <ObjectListField
          key={d.field}
          row={row}
          section={d.section}
          idField={widget.id_field}
          fields={widget.fields}
          minItems={widget.min_items}
          maxItems={widget.max_items}
          items={Array.isArray(raw) ? (raw as Record<string, unknown>[]) : []}
          onChange={save}
        />
      );
    case "custom": {
      const Widget = CUSTOM_SETTINGS_WIDGETS[widget.id];
      if (!Widget) {
        return <UnsupportedCustomWidget key={d.field} d={d} id={widget.id} />;
      }
      return <Widget key={d.field} descriptor={d} row={row} value={raw} save={save} />;
    }
  }
}

/** Schema-driven form for one settings section; `local_only` fields are skipped, `advanced` and `tui_only` ones folded. */
export function SchemaSection({
  section,
  schema,
  values,
  onSaveField,
  advancedSubtitle,
  onAfterSave,
  focusRequest,
  onlyFields,
  hideFields,
  notes,
  restartAbove,
  sharedAbove,
  beside,
}: Props) {
  const [typed, setTyped] = useState<Record<string, string | null>>({});
  const fields = visibleFields(schema, section, onlyFields, hideFields);
  const primary = primaryFields(fields);
  const advanced = fields.filter((d) => d.advanced && !d.tui_only);
  const tuiOnly = fields.filter((d) => d.tui_only);

  const targetField = focusRequest && focusRequest.section === section ? focusRequest.field : null;
  const targetAdvanced = !!targetField && advanced.some((d) => d.field === targetField);
  const targetTuiOnly = !!targetField && tuiOnly.some((d) => d.field === targetField);
  const targetRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!targetField || !targetRef.current) return;
    const el = targetRef.current;
    const reduce = window.matchMedia?.("(prefers-reduced-motion: reduce)")?.matches ?? false;
    const raf = requestAnimationFrame(() =>
      el.scrollIntoView({ block: "center", behavior: reduce ? "auto" : "smooth" }),
    );
    return () => cancelAnimationFrame(raf);
  }, [targetField]);

  // The note follows the text the field shows: the draft while it is edited, else the saved value, so a rejected save
  // rolls both back together.
  const noteFor = (d: SettingsFieldDescriptor) => {
    const note = notes?.[d.field];
    if (!note) return undefined;
    const saved = values[d.field];
    return note(typed[d.field] ?? (typeof saved === "string" ? saved : ""));
  };
  const onDraftFor = (d: SettingsFieldDescriptor) =>
    notes?.[d.field] ? (text: string | null) => setTyped((prev) => ({ ...prev, [d.field]: text })) : undefined;

  const wrap = (d: SettingsFieldDescriptor, node: (row: RowLabel) => React.ReactNode, open = false) => {
    const isTarget = d.field === targetField;
    return (
      <div
        key={d.field}
        ref={isTarget ? targetRef : undefined}
        data-settings-field={`${d.section}.${d.field}`}
        className={isTarget ? "animate-settings-highlight" : undefined}
      >
        <SettingRow
          descriptor={d}
          placement={placement(d)}
          group={isGroup(d)}
          note={noteFor(d)}
          restartAbove={open ? restartAbove : undefined}
          sharedAbove={open ? sharedAbove : undefined}
        >
          {(row) =>
            beside && d.field in beside ? (
              <div className="flex items-center gap-2.5">
                {beside[d.field]}
                <div className="min-w-0 flex-1">{node(row)}</div>
              </div>
            ) : (
              node(row)
            )
          }
        </SettingRow>
      </div>
    );
  };

  const makeSave =
    (d: SettingsFieldDescriptor) =>
    async (value: unknown): Promise<boolean> => {
      const result = onSaveField(d.section, d.field, value);
      const ok = result instanceof Promise ? await result : result !== false;
      // The setting is already persisted, so a failing hook must not report failure.
      if (ok && onAfterSave) {
        try {
          await onAfterSave(d, value);
        } catch (err) {
          console.warn("settings onAfterSave hook failed", err);
        }
      }
      return ok;
    };

  return (
    <div className="space-y-4" data-settings-section={section}>
      {primary.length > 0 && (
        // One raised card of rows split by hairlines, as a phone groups its settings; the folds below match it.
        // overflow-hidden keeps a row's edge-to-edge hover tint inside the card's corners.
        <div className={`${CARD} overflow-hidden`}>
          <div className="divide-y divide-surface-700/40">
            {primary.map((d) => wrap(d, (row) => renderField(d, values, makeSave(d), row, onDraftFor(d)), true))}
          </div>
        </div>
      )}
      {advanced.length > 0 && (
        <CollapsibleSection title="Advanced" subtitle={advancedSubtitle} defaultOpen={targetAdvanced}>
          <div className="divide-y divide-surface-700/40">
            {advanced.map((d) => wrap(d, (row) => renderField(d, values, makeSave(d), row, onDraftFor(d))))}
          </div>
        </CollapsibleSection>
      )}
      {tuiOnly.length > 0 && (
        <CollapsibleSection
          title="Terminal UI"
          subtitle="Only the aoe terminal app reads these; they do not change this dashboard."
          defaultOpen={targetTuiOnly}
        >
          <div className="divide-y divide-surface-700/40">
            {tuiOnly.map((d) => wrap(d, (row) => renderField(d, values, makeSave(d), row, onDraftFor(d))))}
          </div>
        </CollapsibleSection>
      )}
    </div>
  );
}
