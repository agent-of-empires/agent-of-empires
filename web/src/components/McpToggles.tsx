import type { MouseEvent } from "react";
import type { McpPluginListStatus, McpToggleLayer, McpToggleList, McpToggleRow } from "../lib/api";
import { BUTTON_SECONDARY_SM, CARD, ROWS, SECTION_DESCRIPTION, SECTION_HEADING } from "../lib/surfaces";
import { useMcpToggles, type McpToggleScope, type McpTogglesState } from "../hooks/useMcpToggles";
import { PanelMessage, SectionHeading } from "./panelParts";
import { SettingsGroup } from "./settings/SettingsGroup";

type Choice = "inherit" | "on" | "off";

const CHOICES: { choice: Choice; label: string; enabled: boolean | null }[] = [
  { choice: "inherit", label: "Inherit", enabled: null },
  { choice: "on", label: "On", enabled: true },
  { choice: "off", label: "Off", enabled: false },
];

const onOff = (enabled: boolean) => (enabled ? "On" : "Off");

const source = (decidedBy: McpToggleRow["decided_by"]) =>
  decidedBy === "default" ? "by default" : `from ${decidedBy}`;

const stored = (row: McpToggleRow): McpToggleRow =>
  row.stored ? { ...row, enabled: row.stored.enabled, decided_by: row.stored.decided_by } : row;

function decision(effective: McpToggleRow, layer: McpToggleLayer): string {
  const row = stored(effective);
  if (row.decided_by !== layer) return `${onOff(row.enabled)}, ${source(row.decided_by)}`;
  const { inherited } = row;
  const wider = inherited ? ` (inherits ${onOff(inherited.enabled)} ${source(inherited.decided_by)})` : "";
  return `${onOff(row.enabled)}, set here${wider}`;
}

function notes(row: McpToggleRow): string[] {
  const out: string[] = [];
  if (row.builtin) out.push("Built-in aoe server");
  if (row.plugin_id) out.push(`from plugin ${row.plugin_id}`);
  if (row.unknown) out.push("Unknown server");
  if (row.plugin_status === "no_answer") out.push("No answer from plugin, not currently offered");
  if (row.plugin_status === "not_running") out.push("Plugin not running");
  if (row.stored) out.push("Not applied: a toggle setting could not be read, so this server stays Off");
  if (row.loses_collision) out.push("Loses a key collision with another enabled server, not injected");
  if (row.shadowed_by) out.push(`Off here, same name still comes from ${row.shadowed_by}`);
  return out;
}

const SILENT_PLUGIN: Record<McpPluginListStatus, string | null> = {
  offered: null,
  no_answer: "no answer from plugin",
  not_running: "plugin not running",
};

function silentPlugins({ rows, plugins }: McpToggleList): string[] {
  return plugins.flatMap(({ plugin_id, status }) => {
    const note = SILENT_PLUGIN[status];
    return note && !rows.some((row) => row.plugin_id === plugin_id) ? [`${plugin_id}: ${note}`] : [];
  });
}

const ownChoice = (effective: McpToggleRow, layer: McpToggleLayer): Choice => {
  const row = stored(effective);
  return row.decided_by !== layer ? "inherit" : row.enabled ? "on" : "off";
};

export function McpToggleState({ row, layer }: { row: McpToggleRow; layer: McpToggleLayer }) {
  return (
    <>
      <p className="text-meta text-text-secondary">{decision(row, layer)}</p>
      {notes(row).map((note) => (
        <p key={note} className="text-meta text-text-secondary">
          {note}
        </p>
      ))}
    </>
  );
}

export function McpToggleChoices({
  row,
  layer,
  busy,
  onPick,
}: {
  row: McpToggleRow;
  layer: McpToggleLayer;
  busy: boolean;
  onPick: (enabled: boolean | null) => void;
}) {
  const own = ownChoice(row, layer);
  return (
    <div
      role="group"
      aria-label={`${row.key} at this layer`}
      className="flex shrink-0 rounded-lg border border-surface-700/60 bg-surface-900 p-0.5"
    >
      {CHOICES.map(({ choice, label, enabled }) => (
        <button
          key={choice}
          type="button"
          disabled={busy}
          aria-pressed={own === choice}
          onClick={() => own !== choice && onPick(enabled)}
          className={`rounded-md px-2.5 py-1 max-md:py-2.5 text-[12px] md:text-meta cursor-pointer transition-colors disabled:cursor-default ${
            own === choice ? "bg-brand-600/20 text-text-primary" : "text-text-secondary hover:text-text-primary"
          }`}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

function ToggleRow({
  row,
  own = row,
  layer,
  busy,
  readOnly,
  onPick,
}: {
  row: McpToggleRow;
  own?: McpToggleRow;
  layer: McpToggleLayer;
  busy: boolean;
  readOnly: boolean;
  onPick: (enabled: boolean | null) => void | Promise<void>;
}) {
  const remove = async (e: MouseEvent<HTMLButtonElement>) => {
    const rowEl = e.currentTarget.closest<HTMLElement>("[data-mcp-toggle-row]");
    const next = rowEl?.nextElementSibling ?? rowEl?.previousElementSibling ?? rowEl?.parentElement;
    await onPick(null);
    if (next instanceof HTMLElement && next.isConnected) next.focus();
  };
  return (
    <div
      data-testid={`mcp-toggle-${row.key}`}
      data-mcp-toggle-row=""
      tabIndex={-1}
      className="flex flex-wrap items-center gap-x-3 gap-y-1 py-2 outline-none"
    >
      <div className="min-w-0 flex-1">
        <span className="break-all font-mono text-[13px] md:text-body text-text-primary">{row.key}</span>
        <McpToggleState row={row} layer={layer} />
      </div>
      {!readOnly && row.unknown && ownChoice(own, layer) !== "inherit" && (
        <button
          type="button"
          disabled={busy}
          onClick={(e) => void remove(e)}
          aria-label={`Remove ${row.key}`}
          className={BUTTON_SECONDARY_SM}
        >
          Remove
        </button>
      )}
      {!readOnly && <McpToggleChoices row={own} layer={layer} busy={busy} onPick={onPick} />}
    </div>
  );
}

function ToggleRows({
  rows,
  ownRows,
  layer,
  toggles,
  readOnly,
}: {
  rows: McpToggleRow[];
  ownRows?: McpToggleRow[];
  layer: McpToggleLayer;
  toggles: McpTogglesState;
  readOnly: boolean;
}) {
  return (
    <div tabIndex={-1} className={`${CARD} ${ROWS} outline-none`}>
      {rows.map((row) => (
        <ToggleRow
          key={row.key}
          row={row}
          own={ownRows?.find((candidate) => candidate.key === row.key)}
          layer={layer}
          busy={toggles.busy}
          readOnly={readOnly}
          onPick={(enabled) => toggles.pick(row.key, enabled)}
        />
      ))}
    </div>
  );
}

export function McpToggleNotices({ toggles }: { toggles: McpTogglesState }) {
  const { list, failed, reload } = toggles;
  return (
    <>
      {list?.layers_unreadable && (
        <PanelMessage tone="warning" role="status" testId="mcp-toggles-unreadable" className="px-1 mb-2">
          A toggle setting could not be read. Only Session choices apply and other servers stay off until it is fixed.
        </PanelMessage>
      )}
      {failed && (
        <PanelMessage tone="error" role="alert" testId="mcp-toggles-failed" className="px-1 mb-2">
          Could not load MCP server toggles.{" "}
          <button type="button" onClick={reload} className="underline cursor-pointer">
            Retry
          </button>
        </PanelMessage>
      )}
    </>
  );
}

function SilentPlugins({ list }: { list: McpToggleList }) {
  const lines = silentPlugins(list);
  if (lines.length === 0) return null;
  return (
    <div data-testid="mcp-toggle-plugins" className="mt-2 px-1">
      {lines.map((line) => (
        <p key={line} className="text-meta text-text-secondary">
          {line}
        </p>
      ))}
    </div>
  );
}

export function McpUnlistedToggles({
  toggles,
  own,
  readOnly,
}: {
  toggles: McpTogglesState;
  own?: McpToggleList | null;
  readOnly: boolean;
}) {
  const { list } = toggles;
  if (list === null) return null;
  const rows = list.rows.filter((row) => row.builtin || row.plugin_id !== null || row.unknown);
  if (rows.length === 0 && silentPlugins(list).length === 0) return null;
  return (
    <SettingsGroup
      title="Built-in, plugin and unknown servers"
      description="The aoe server AoE gives each session, servers plugins offer, and saved switches for servers AoE no longer finds."
      testId="mcp-toggles-unlisted"
    >
      {rows.length > 0 && (
        <ToggleRows rows={rows} ownRows={own?.rows} layer="global" toggles={toggles} readOnly={readOnly} />
      )}
      <SilentPlugins list={list} />
    </SettingsGroup>
  );
}

const TOGGLES_TITLE = "MCP servers";
const TOGGLES_DESCRIPTION = "Switch a server on or off here, or inherit the wider setting.";

export function McpToggles({
  scope,
  readOnly = false,
  settingsHeading = false,
}: {
  scope: McpToggleScope;
  readOnly?: boolean;
  /** A Settings page section's heading in place of the caption the dialogs keep. */
  settingsHeading?: boolean;
}) {
  const toggles = useMcpToggles(scope);
  const { list, failed, notice } = toggles;

  return (
    <div data-testid={`mcp-toggles-${scope.layer}`}>
      {settingsHeading ? (
        <div className="mb-2.5 space-y-1">
          <h4 className={SECTION_HEADING}>{TOGGLES_TITLE}</h4>
          <p className={SECTION_DESCRIPTION}>{TOGGLES_DESCRIPTION}</p>
        </div>
      ) : (
        <SectionHeading as="h4" title={TOGGLES_TITLE} description={TOGGLES_DESCRIPTION} />
      )}
      {scope.layer === "session" && scope.running && (
        <PanelMessage className="px-1 mb-2">An idle session restarts to apply a change.</PanelMessage>
      )}
      {notice && (
        <PanelMessage tone="warning" role="status" className="px-1 mb-2">
          {notice}
        </PanelMessage>
      )}
      <McpToggleNotices toggles={toggles} />
      {list === null ? (
        failed ? null : (
          <PanelMessage className="px-1">Loading...</PanelMessage>
        )
      ) : list.rows.length === 0 ? (
        <PanelMessage className="px-1">No servers to toggle.</PanelMessage>
      ) : (
        <ToggleRows rows={list.rows} layer={scope.layer} toggles={toggles} readOnly={readOnly} />
      )}
      {list && <SilentPlugins list={list} />}
    </div>
  );
}
