import { useContext, useEffect, useId, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { CARD } from "../../lib/surfaces";
import { unitScale } from "../../lib/numberUnits";
import {
  SettingsPageContext,
  TERMINAL_APP_TITLE,
  restartForAll,
  sharedForAll,
  visibleFields,
} from "../../lib/settingRow";
import type { SettingsFieldDescriptor, SettingsValidation } from "../../lib/types";
import { ChoiceField, ListField, SliderField, TextField, ToggleField } from "./FormFields";
import { choiceAsRadios, type ControlPlacement, type RowLabel } from "./rowLabel";
import { CUSTOM_SETTINGS_WIDGETS } from "./customWidgetRegistry";
import { SettingRow } from "./SettingRow";
import { SettingsGroup } from "./SettingsGroup";
import { useSettingsFolds, type FoldKind } from "./foldsContext";
import { UnitNumberField } from "./UnitNumberField";
import { CronField, DynamicSelectField, ObjectListField } from "./StructuredWidgets";

/** Rows from one config section. */
interface Part {
  section: string;
  values: Record<string, unknown>;
  /** CityHall curation: an allowlist and a denylist of field names. */
  onlyFields?: readonly string[];
  hideFields?: readonly string[];
  /** Runs once after any field of this part saves successfully. */
  onAfterSave?: (descriptor: SettingsFieldDescriptor, value: unknown) => Promise<void> | void;
}

interface Props extends Part {
  title: string;
  /** The one line under the heading. */
  description: ReactNode;
  schema: SettingsFieldDescriptor[];
  /** Persist one field; `null` clears a profile override. May be sync or async. */
  onSaveField: (section: string, field: string, value: unknown) => unknown;
  /** Rows from other config sections, in this block's one card after its own. */
  also?: Part[];
  /** A settings-search jump: scroll to and highlight the field, opening its fold if needed. */
  focusRequest?: { section: string; field: string; nonce: number } | null;
  /** A line under a text field's summary, drawn from the text as typed, that also describes the field. */
  notes?: Partial<Record<string, (typed: string) => ReactNode>>;
  /** Shown before a field's control, such as the state of what it picks. A key with a null node keeps the control
   *  in place, so it is not remounted when the node arrives. */
  beside?: Partial<Record<string, ReactNode>>;
  /** Drawn inside the section, above its rows, such as a block's own browser preferences. */
  before?: ReactNode;
  /** Hand-written rows following the schema rows in the same card. */
  afterRows?: ReactNode;
  testId?: string;
  /** Names the section as a region, for a list that needs it. */
  label?: string;
  /** False while the settings load: the heading shows, the rows wait. */
  loaded?: boolean;
  /** The schema's loading or error notice, shown in place of the rows. */
  guard?: ReactNode;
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
  "servers",
]);

/** Composites the row names as a group: they have no single control for the label to focus. */
function isGroup(d: SettingsFieldDescriptor): boolean {
  const w = d.widget;
  return (
    w.kind === "list" ||
    w.kind === "object_list" ||
    (w.kind === "select" && choiceAsRadios(w.options)) ||
    (w.kind === "custom" && WIDE_CUSTOM_WIDGETS.has(w.id))
  );
}

function placement(d: SettingsFieldDescriptor): ControlPlacement {
  const w = d.widget;
  switch (w.kind) {
    case "toggle":
      return "toggle";
    case "number":
      return w.zero || (w.unit && unitScale(w.unit)) ? "unit" : "number";
    case "list":
    case "object_list":
      return "block";
    case "select":
      return choiceAsRadios(w.options) ? "block" : "inline";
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
        <UnitNumberField
          key={d.field}
          {...common}
          value={typeof raw === "number" ? raw : 0}
          onChange={save}
          min={widget.min}
          max={widget.max}
          unit={widget.unit}
          zero={widget.zero}
          fill={widget.on_default ?? (typeof d.default === "number" ? d.default : undefined)}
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
        <ChoiceField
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
      return <Widget key={d.field} descriptor={d} row={row} value={raw} values={values} save={save} />;
    }
  }
}

/** One titled Settings block of schema rows in one card. Its `advanced` rows and its terminal-app-only ones go to the
 *  page's Advanced and Terminal app sections (`SettingsFolds`); `local_only` fields are skipped. */
export function SchemaSection({
  title,
  description,
  schema,
  onSaveField,
  also,
  focusRequest,
  notes,
  beside,
  before,
  afterRows,
  testId,
  label,
  loaded = true,
  guard = null,
  ...own
}: Props) {
  const { register, host, terminalRows } = useSettingsFolds();
  const { profilePage } = useContext(SettingsPageContext);
  const [typed, setTyped] = useState<Record<string, string | null>>({});
  const parts = [own, ...(also ?? [])];
  const rows = parts.flatMap((part) =>
    visibleFields(schema, part.section, part.onlyFields, part.hideFields).map((d) => ({ d, part })),
  );
  // One terminal app row on a page stays open in its block, with its tag.
  const inlineTerminal = terminalRows <= 1;
  const isOpen = (d: SettingsFieldDescriptor) => !d.advanced && !(d.tui_only && !inlineTerminal);
  const open = rows.filter((r) => isOpen(r.d));
  const advanced = rows.filter((r) => r.d.advanced && !r.d.tui_only);
  const terminal = rows.filter((r) => r.d.tui_only && !inlineTerminal);

  const slug = `${own.section}-${title.replace(/\W+/g, "-")}`;
  // The heading's tags speak for the card's open rows, a page's one open terminal app row included; folds keep theirs.
  const shown = open.map((r) => r.d);
  const restartAbove = !guard && restartForAll(shown) ? `settings-restart-${slug}` : undefined;
  const sharedAbove = !guard && profilePage && sharedForAll(shown) ? `settings-shared-${slug}` : undefined;

  const id = useId();
  const marker = useRef<HTMLSpanElement | null>(null);
  const advancedLabels = advanced.map((r) => r.d.label).join("\n");
  const terminalLabels = rows
    .filter((r) => r.d.tui_only)
    .map((r) => r.d.label)
    .join("\n");
  const showRows = loaded && !guard;
  const targetSection = focusRequest?.section;
  const targetField = rows.some((r) => r.d.section === targetSection && r.d.field === focusRequest?.field)
    ? focusRequest!.field
    : null;
  const targetFold: FoldKind | null = !targetField
    ? null
    : advanced.some((r) => r.d.field === targetField)
      ? "advanced"
      : terminal.some((r) => r.d.field === targetField)
        ? "terminal"
        : null;
  useLayoutEffect(() => {
    if (!showRows || !marker.current) return register(id, null);
    register(id, {
      marker: marker.current,
      advanced: advancedLabels ? advancedLabels.split("\n") : [],
      terminal: terminalLabels ? terminalLabels.split("\n") : [],
      target: targetFold,
    });
  }, [register, id, showRows, advancedLabels, terminalLabels, targetFold]);
  useLayoutEffect(() => () => register(id, null), [register, id]);
  const advancedHost = host("advanced", id);
  const terminalHost = host("terminal", id);
  const targetRef = useRef<HTMLDivElement | null>(null);
  const targetMounted = targetFold === "advanced" ? !!advancedHost : targetFold === "terminal" ? !!terminalHost : true;

  useEffect(() => {
    // A link can name a row before its settings load; the scroll waits for the row.
    if (!showRows || !targetField || !targetMounted || !targetRef.current) return;
    const el = targetRef.current;
    const reduce = window.matchMedia?.("(prefers-reduced-motion: reduce)")?.matches ?? false;
    const raf = requestAnimationFrame(() =>
      el.scrollIntoView({ block: "center", behavior: reduce ? "auto" : "smooth" }),
    );
    return () => cancelAnimationFrame(raf);
  }, [showRows, targetField, targetMounted]);

  // The note follows the text the field shows: the draft while it is edited, else the saved value, so a rejected save
  // rolls both back together.
  const noteFor = ({ d, part }: Row) => {
    const note = notes?.[d.field];
    if (!note) return undefined;
    const saved = part.values[d.field];
    return note(typed[d.field] ?? (typeof saved === "string" ? saved : ""));
  };
  const onDraftFor = (d: SettingsFieldDescriptor) =>
    notes?.[d.field] ? (text: string | null) => setTyped((prev) => ({ ...prev, [d.field]: text })) : undefined;

  const makeSave =
    ({ d, part }: Row) =>
    async (value: unknown): Promise<boolean> => {
      const result = onSaveField(d.section, d.field, value);
      const ok = result instanceof Promise ? await result : result !== false;
      // The setting is already persisted, so a failing hook must not report failure.
      if (ok && part.onAfterSave) {
        try {
          await part.onAfterSave(d, value);
        } catch (err) {
          console.warn("settings onAfterSave hook failed", err);
        }
      }
      return ok;
    };

  // A row under the heading leaves off the tags the heading carries; a folded row keeps its own, less what its fold's
  // heading says.
  const wrap = (row: Row, fold?: FoldKind) => {
    const underHeading = !fold;
    const { d } = row;
    const isTarget = d.field === targetField && d.section === targetSection;
    return (
      <div
        key={`${d.section}.${d.field}`}
        ref={isTarget ? targetRef : undefined}
        data-settings-field={`${d.section}.${d.field}`}
        className={isTarget ? "animate-settings-highlight" : undefined}
      >
        <SettingRow
          descriptor={d}
          placement={placement(d)}
          group={isGroup(d)}
          note={noteFor(row)}
          restartAbove={underHeading ? restartAbove : undefined}
          sharedAbove={underHeading ? sharedAbove : undefined}
          heading={fold === "terminal" ? TERMINAL_APP_TITLE : fold ? undefined : title}
        >
          {(label) => {
            const node = renderField(d, row.part.values, makeSave(row), label, onDraftFor(d));
            return beside && d.field in beside ? (
              <div className="flex items-center gap-2.5">
                {beside[d.field]}
                <div className="min-w-0 flex-1">{node}</div>
              </div>
            ) : (
              node
            );
          }}
        </SettingRow>
      </div>
    );
  };

  const card =
    open.length > 0 || afterRows ? (
      // One raised card of rows split by hairlines, as a phone groups its settings.
      // overflow-hidden keeps a row's edge-to-edge hover tint inside the card's corners.
      <div className={`${CARD} overflow-hidden`}>
        <div className="divide-y divide-surface-700/40">
          {showRows && open.map((r) => wrap(r))}
          {afterRows}
        </div>
      </div>
    ) : null;

  return (
    <>
      <span ref={marker} hidden />
      {(guard || !loaded || card || before) && (
        <SettingsGroup
          title={title}
          description={description}
          restartId={restartAbove}
          sharedId={sharedAbove}
          testId={testId}
          label={label}
        >
          {before}
          <div data-settings-section={own.section}>
            {guard}
            {(afterRows || showRows) && card}
          </div>
        </SettingsGroup>
      )}
      {showRows &&
        advancedHost &&
        createPortal(
          advanced.map((r) => wrap(r, "advanced")),
          advancedHost,
        )}
      {showRows &&
        terminalHost &&
        createPortal(
          terminal.map((r) => wrap(r, "terminal")),
          terminalHost,
        )}
    </>
  );
}

type Row = { d: SettingsFieldDescriptor; part: Part };

/** One schema field's row in its own card, outside a Settings page, such as a project's plugin overrides. */
export function SchemaField({
  descriptor: d,
  values,
  onSave,
}: {
  descriptor: SettingsFieldDescriptor;
  values: Record<string, unknown>;
  onSave: (value: unknown) => boolean;
}) {
  return (
    <div className={`${CARD} overflow-hidden`} data-settings-field={`${d.section}.${d.field}`}>
      <SettingRow descriptor={d} placement={placement(d)} group={isGroup(d)}>
        {(label) => renderField(d, values, async (value) => onSave(value), label)}
      </SettingRow>
    </div>
  );
}
