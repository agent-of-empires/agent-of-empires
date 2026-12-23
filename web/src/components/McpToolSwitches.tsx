import { useCallback, useEffect, useRef, useState } from "react";
import {
  fetchMcpTools,
  type McpKnownTool,
  setMcpToggle,
  type McpSwitchState,
  type McpToggleLayer,
  type McpToggleSwitch,
  type McpToolList,
} from "../lib/api";
import {
  mcpSwitchesChanged,
  onMcpServersChanged,
  onMcpSwitchesChanged,
  targetOf,
  type McpToggleScope,
} from "../hooks/useMcpToggles";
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
          aria-disabled={busy}
          aria-pressed={own === choice.enabled}
          onClick={() => !busy && own !== choice.enabled && onPick(choice.enabled)}
          className={`rounded-md px-2.5 py-1 max-md:py-2.5 text-[12px] md:text-meta cursor-pointer transition-colors aria-disabled:cursor-default ${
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
  const [listError, setListError] = useState<{ message: string; final: boolean } | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [generation, setGeneration] = useState(0);
  const [loaded, setLoaded] = useState(0);
  const panel = useRef<HTMLDivElement>(null);
  // What the last start of the server listed; a switch write reuses it.
  const known = useRef<{ of: string; tools: McpKnownTool[] } | null>(null);
  const { profile, project, session } = targetOf(scope);
  // Locked until the list shows what the last write left.
  const busy = saving || loaded < generation;

  useEffect(() => {
    let live = true;
    const of = JSON.stringify([serverKey, profile, project, session]);
    const reused = known.current?.of === of ? known.current.tools : undefined;
    void fetchMcpTools(serverKey, { profile, project, session }, reused).then((result) => {
      if (!live) return;
      setError(result.ok ? null : result.message);
      if (result.ok) {
        const { tools, error: failed, no_retry } = result.list;
        setList(result.list);
        if (!reused) {
          const listed = tools.flatMap(({ name, read_only }) => (read_only === null ? [] : [{ name, read_only }]));
          known.current = { of, tools: listed };
          setListError(failed ? { message: failed, final: !!no_retry } : null);
        }
      }
      setLoaded(generation);
    });
    return () => {
      live = false;
    };
  }, [serverKey, profile, project, session, generation]);

  const refresh = useCallback(() => setGeneration((n) => n + 1), []);
  const reload = useCallback(() => {
    known.current = null;
    refresh();
  }, [refresh]);
  useEffect(() => onMcpSwitchesChanged(refresh), [refresh]);
  useEffect(() => onMcpServersChanged(reload), [reload]);

  const pick = async (which: McpToggleSwitch, enabled: boolean | null) => {
    setSaving(true);
    const result = await setMcpToggle(scope.layer, serverKey, enabled, targetOf(scope), which);
    setSaving(false);
    setNotice(
      result.ok
        ? null
        : result.code === "elevation_required"
          ? "Confirm your passphrase, then pick again."
          : result.message,
    );
    mcpSwitchesChanged();
  };

  // Retry goes away once it succeeds, so focus moves to the panel first.
  const retry = () => {
    panel.current?.focus();
    reload();
  };

  const of = serverKey || "all servers";

  return (
    <div ref={panel} tabIndex={-1} className="border-l border-surface-700/50 pl-3 outline-none">
      {notice && (
        <PanelMessage tone="warning" role="status">
          {notice}
        </PanelMessage>
      )}
      {(error ?? listError) && (
        <PanelMessage tone="warning" role="status">
          {error ?? listError?.message}{" "}
          {(error || !listError?.final) && (
            <button type="button" onClick={retry} className="underline cursor-pointer">
              Retry
            </button>
          )}
        </PanelMessage>
      )}
      {list?.replaced_by_project && (
        <PanelMessage tone="warning" role="status">
          This repository&apos;s .mcp.json has a server of the same name, which replaces this one here. These switches
          do not reach it.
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
