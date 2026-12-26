import { useEffect, useState } from "react";
import {
  fetchMcpTools,
  setMcpToggle,
  type McpSwitchState,
  type McpToggleLayer,
  type McpToggleSwitch,
  type McpToolList,
} from "../lib/api";
import { targetOf, type McpToggleScope } from "../hooks/useMcpToggles";
import { PanelMessage } from "./panelParts";

const CHOICES: { label: string; enabled: boolean | null }[] = [
  { label: "Inherit", enabled: null },
  { label: "On", enabled: true },
  { label: "Off", enabled: false },
];

export function McpChoiceButtons({
  label,
  own,
  busy,
  onPick,
}: {
  label: string;
  own: boolean | null;
  busy: boolean;
  onPick: (enabled: boolean | null) => void;
}) {
  return (
    <div
      role="group"
      aria-label={label}
      className="flex shrink-0 rounded-lg border border-surface-700/60 bg-surface-900 p-0.5"
    >
      {CHOICES.map((choice) => (
        <button
          key={choice.label}
          type="button"
          disabled={busy}
          aria-pressed={own === choice.enabled}
          onClick={() => own !== choice.enabled && onPick(choice.enabled)}
          className={`rounded-md px-2.5 py-1 max-md:py-2.5 text-[12px] md:text-meta cursor-pointer transition-colors disabled:cursor-default ${
            own === choice.enabled ? "bg-brand-600/20 text-text-primary" : "text-text-secondary hover:text-text-primary"
          }`}
        >
          {choice.label}
        </button>
      ))}
    </div>
  );
}

function describe(state: McpSwitchState, layer: McpToggleLayer): string {
  const value = state.enabled ? "On" : "Off";
  if (state.decided_by === "default") return `${value}, by default`;
  return state.decided_by === layer ? `${value}, set here` : `${value}, from ${state.decided_by}`;
}

function SwitchRow({
  name,
  note,
  state,
  layer,
  label,
  busy,
  onPick,
}: {
  name: string;
  note?: string;
  state: McpSwitchState;
  layer: McpToggleLayer;
  label: string;
  busy: boolean;
  onPick: (enabled: boolean | null) => void;
}) {
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 py-1.5">
      <div className="min-w-0 flex-1">
        <span className="break-all font-mono text-[12px] md:text-meta text-text-primary">{name}</span>
        <p className="text-meta text-text-secondary">
          {note && `${note}. `}
          {describe(state, layer)}
        </p>
      </div>
      <McpChoiceButtons label={label} own={state.own} busy={busy} onPick={onPick} />
    </div>
  );
}

const hint = (readOnly: boolean | null) =>
  readOnly === null ? "Not listed by the server" : readOnly ? "Read" : "Write";

function ToolList({ serverKey, scope }: { serverKey: string; scope: McpToggleScope }) {
  const [list, setList] = useState<McpToolList | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [generation, setGeneration] = useState(0);
  const { profile, project, session } = targetOf(scope);

  useEffect(() => {
    let live = true;
    void fetchMcpTools(serverKey, { profile, project, session }).then((result) => {
      if (!live) return;
      setError(result.ok ? null : result.message);
      if (result.ok) setList(result.list);
    });
    return () => {
      live = false;
    };
  }, [serverKey, profile, project, session, generation]);

  const reload = () => setGeneration((n) => n + 1);

  const pick = async (which: McpToggleSwitch, enabled: boolean | null) => {
    setBusy(true);
    const result = await setMcpToggle(scope.layer, serverKey, enabled, targetOf(scope), which);
    setBusy(false);
    setNotice(
      result.ok
        ? null
        : result.code === "elevation_required"
          ? "Confirm your passphrase, then pick again."
          : result.message,
    );
    reload();
  };

  const of = serverKey || "all servers";

  return (
    <div className="border-l border-surface-700/50 pl-3">
      {notice && (
        <PanelMessage tone="warning" role="status">
          {notice}
        </PanelMessage>
      )}
      {(error ?? list?.error) && (
        <PanelMessage tone="warning" role="status">
          {error ?? list?.error}{" "}
          <button type="button" onClick={reload} className="underline cursor-pointer">
            Retry
          </button>
        </PanelMessage>
      )}
      {list === null ? (
        !error && <PanelMessage>Loading...</PanelMessage>
      ) : (
        <>
          {(["read", "write"] as const).map((group) => (
            <SwitchRow
              key={group}
              name={group === "read" ? "All read tools" : "All write tools"}
              state={list[group]}
              layer={scope.layer}
              label={`${group} tools of ${of} at this layer`}
              busy={busy}
              onPick={(enabled) => void pick({ group }, enabled)}
            />
          ))}
          {list.tools.map((tool) => (
            <SwitchRow
              key={tool.name}
              name={tool.name}
              note={hint(tool.read_only)}
              state={tool}
              layer={scope.layer}
              label={`${tool.name} of ${of} at this layer`}
              busy={busy}
              onPick={(enabled) => void pick({ tool: tool.name }, enabled)}
            />
          ))}
        </>
      )}
    </div>
  );
}

/** A disclosure with a server's tool switches; an empty key holds the groups of all servers. */
export function McpToolSwitches({ serverKey, scope }: { serverKey: string; scope: McpToggleScope }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="w-full">
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen((was) => !was)}
        className="py-1 text-meta text-text-secondary underline cursor-pointer hover:text-text-primary"
      >
        {serverKey ? `Tools of ${serverKey}` : "Read and write tools of all servers"}
      </button>
      {open && <ToolList serverKey={serverKey} scope={scope} />}
    </div>
  );
}
