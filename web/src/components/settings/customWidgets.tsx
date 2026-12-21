import { useEffect, useId, useState } from "react";
import { fetchAgents, fetchThemes, type ThemeChoice } from "../../lib/api";
import { dispatchThemePickerChanged, useCurrentTheme } from "../../hooks/useResolvedTheme";
import { ThemeSwatchGrid } from "../ThemeSwatchGrid";
import { forgetThemeSwatches } from "../../lib/themeSwatches";
import type { AgentInfo, SettingsFieldDescriptor } from "../../lib/types";
import { CAPTION_INLINE } from "../../lib/surfaces";
import { PanelMessage } from "../panelParts";
import { SelectField, SliderField, TextField, ToggleField } from "./FormFields";
import { CONTROL_CLASS, rowGroupProps, type RowLabel } from "./rowLabel";

export interface CustomWidgetProps {
  descriptor: SettingsFieldDescriptor;
  /** The row draws the label and plain line; the widget draws only its control. */
  row: RowLabel;
  value: unknown;
  /** Returns the save result so a widget can gate side effects on success. */
  save: (value: unknown) => Promise<boolean> | unknown;
}

export type CustomSettingsWidget = (props: CustomWidgetProps) => React.ReactElement;

async function didSave(result: Promise<boolean> | unknown): Promise<boolean> {
  if (result instanceof Promise) return await result;
  return result !== false;
}

/** Installed agents that support one-shot calls; empty if the fetch fails. */
function useOneshotAgents(): AgentInfo[] {
  const [agents, setAgents] = useState<AgentInfo[]>([]);
  useEffect(() => {
    fetchAgents()
      .then((a) => setAgents(a ?? []))
      .catch(() => setAgents([]));
  }, []);
  return agents.filter((a) => a.installed && a.oneshot_capable);
}

/** Saves a theme field, then repaints if that succeeded. */
async function saveTheme(save: CustomWidgetProps["save"], name: string) {
  if (await didSave(save(name))) dispatchThemePickerChanged();
}

/** What the Daemon and the terminal app use while no theme is picked. */
const DEFAULT_THEME = "zinc";

/** Theme picker. Until a theme is picked, the default one shows as checked. */
export function ThemeNameWidget({ value, save, row }: Pick<CustomWidgetProps, "value" | "save" | "row">) {
  const [themes, setThemes] = useState<ThemeChoice[]>([]);
  useEffect(() => {
    // Each visit reads the palettes again, so one changed since the last visit (a plugin update) shows.
    forgetThemeSwatches();
    fetchThemes()
      .then(setThemes)
      .catch(() => setThemes([]));
  }, []);
  return (
    <ThemeSwatchGrid
      themes={themes}
      value={typeof value === "string" && value ? value : DEFAULT_THEME}
      labelledBy={row.labelId}
      describedBy={row.describedBy}
      onChange={(name) => void saveTheme(save, name)}
    />
  );
}

/** The web's own theme, empty while it shares the terminal app's. Turning it on starts from the painted theme. */
export function WebThemeWidget({ descriptor, value, save, row }: CustomWidgetProps) {
  const painted = useCurrentTheme()?.name;
  const on = typeof value === "string" && value !== "";
  const gridLabel = useId();
  return (
    <>
      <div className={CONTROL_CLASS.toggle}>
        <ToggleField
          label={descriptor.label}
          row={row}
          checked={on}
          disabled={!on && !painted}
          onChange={(next) => void saveTheme(save, next && painted ? painted : "")}
        />
      </div>
      {on && (
        <div className={CONTROL_CLASS.block}>
          <span id={gridLabel} className="sr-only">
            Web theme
          </span>
          <ThemeNameWidget value={value} save={save} row={{ ...row, labelId: gridLabel }} />
        </div>
      )}
    </>
  );
}

/** Free-text default agent; empty means auto-detect. */
export function DefaultToolWidget({ descriptor, value, save, row }: CustomWidgetProps) {
  return (
    <TextField
      label={descriptor.label}
      row={row}
      value={typeof value === "string" ? value : ""}
      onChange={(v) => save(v || null)}
      placeholder="Auto-detect"
      mono
    />
  );
}

/** Agent for one-shot utility calls; empty means the session's agent. */
export function SmartRenameAgentWidget({ descriptor, value, save, row }: CustomWidgetProps) {
  const options = [
    { value: "", label: "Same as session" },
    ...useOneshotAgents().map((a) => ({ value: a.name, label: a.name })),
  ];
  return (
    <SelectField
      label={descriptor.label}
      row={row}
      value={typeof value === "string" ? value : ""}
      onChange={(v) => save(v)}
      options={options}
    />
  );
}

/** Voices the browser offers for speech synthesis, loaded on demand. */
function speechVoices(): { name: string; lang: string }[] {
  if (typeof window === "undefined" || !("speechSynthesis" in window)) return [];
  const synth = window.speechSynthesis;
  if (typeof synth.getVoices !== "function") return [];
  return synth.getVoices().map((voice) => ({ name: voice.name, lang: voice.lang }));
}

/** Voice mode read-aloud voice. The choices are this browser's voices; empty is the browser default. */
export function SpeechVoiceWidget({ descriptor, value, save, row }: CustomWidgetProps) {
  const [voices, setVoices] = useState(() => speechVoices());
  useEffect(() => {
    if (typeof window === "undefined" || !("speechSynthesis" in window)) return;
    const synth = window.speechSynthesis;
    const load = () => setVoices(speechVoices());
    // Some browsers fill the voice list after the first call.
    load();
    if (typeof synth.addEventListener === "function") {
      synth.addEventListener("voiceschanged", load);
      return () => synth.removeEventListener("voiceschanged", load);
    }
  }, []);
  const current = typeof value === "string" ? value : "";
  const options = [{ value: "", label: "Browser default" }];
  const listed = new Set<string>();
  for (const voice of voices) {
    if (listed.has(voice.name)) continue;
    listed.add(voice.name);
    options.push({ value: voice.name, label: `${voice.name} (${voice.lang})` });
  }
  if (current && !listed.has(current)) {
    options.push({ value: current, label: `${current} (not available in this browser)` });
  }
  return <SelectField label={descriptor.label} row={row} value={current} onChange={(v) => save(v)} options={options} />;
}

/** Float volume slider; the generic slider is integer-only. */
export function SoundVolumeWidget({ value, save, row }: CustomWidgetProps) {
  return (
    <SliderField
      row={row}
      value={typeof value === "number" ? value : 1.0}
      onChange={save}
      min={0.1}
      max={1.5}
      step={0.1}
      formatValue={(v) => v.toFixed(1)}
    />
  );
}

// Mirrors `KNOWN_SUB_TARGETS` in src/logging.rs.
const KNOWN_TARGETS: { value: string; group: string }[] = [
  { value: "acp.protocol", group: "Structured view" },
  { value: "acp.protocol.stderr", group: "Structured view" },
  { value: "acp.protocol.tool_dispatch", group: "Structured view" },
  { value: "acp.supervisor", group: "Structured view" },
  { value: "acp.event_store", group: "Structured view" },
  { value: "acp.runner", group: "Structured view" },
  { value: "acp.queue", group: "Structured view" },
  { value: "plugin.host", group: "Plugins" },
  { value: "plugin.install", group: "Plugins" },
  { value: "runtime.ws", group: "Runtime" },
  { value: "terminal.ws", group: "Terminal" },
  { value: "auth.token", group: "Auth" },
  { value: "auth.middleware", group: "Auth" },
  { value: "auth.rate_limit", group: "Auth" },
  { value: "auth.passphrase", group: "Auth" },
  { value: "auth.passkey", group: "Auth" },
  { value: "process.signal", group: "Process" },
  { value: "process.tree", group: "Process" },
  { value: "process.reap", group: "Process" },
  { value: "process.ppid", group: "Process" },
  { value: "process.systemd", group: "Process" },
  { value: "task.panic", group: "Process" },
  { value: "server.file_watch", group: "Server" },
  { value: "server.lifecycle", group: "Server" },
  { value: "server.idle_reap", group: "Server" },
  { value: "server.runtime", group: "Server" },
  { value: "server.session_service", group: "Server" },
  { value: "server.session_store", group: "Server" },
  { value: "server.sleep_inhibit", group: "Server" },
  { value: "server.maintenance", group: "Server" },
  { value: "server.status", group: "Server" },
  { value: "server.sessions", group: "Server" },
  { value: "serve.lifecycle", group: "Server" },
  { value: "serve.shutdown", group: "Server" },
  { value: "http.api.system", group: "Server" },
  { value: "daemon.client", group: "Daemon client" },
  { value: "session.create", group: "Sessions" },
  { value: "session.delete", group: "Sessions" },
  { value: "session.trash", group: "Sessions" },
  { value: "session.restart", group: "Sessions" },
  { value: "session.start", group: "Sessions" },
  { value: "session.restore", group: "Sessions" },
  { value: "session.rename", group: "Sessions" },
  { value: "session.status_change", group: "Sessions" },
  { value: "session.sync", group: "Sessions" },
  { value: "file_watch.service", group: "File watch" },
  { value: "file_watch.subscriber", group: "File watch" },
  { value: "push.wake_fired", group: "Push" },
  { value: "migrations.v036", group: "Migrations" },
  { value: "migrations.v037", group: "Migrations" },
  { value: "migrations.v038", group: "Migrations" },
  { value: "migrations.v039", group: "Migrations" },
  { value: "migrations.v040", group: "Migrations" },
  { value: "migrations.v041", group: "Migrations" },
  { value: "migrations.v043", group: "Migrations" },
  { value: "migrations.v044", group: "Migrations" },
  { value: "migrations.v045", group: "Migrations" },
  { value: "migrations.v046", group: "Migrations" },
  { value: "migrations.v047", group: "Migrations" },
  { value: "migrations.v048", group: "Migrations" },
  { value: "migrations.v052", group: "Migrations" },
  { value: "migrations.v053", group: "Migrations" },
  { value: "migrations.v058", group: "Migrations" },
  { value: "migrations.v061", group: "Migrations" },
  { value: "update.fetch", group: "Update" },
  { value: "update.cache", group: "Update" },
  { value: "update.parse", group: "Update" },
  { value: "containers.image", group: "Containers" },
  { value: "containers.runtime", group: "Containers" },
  { value: "git.command", group: "Git" },
  { value: "git.worktree", group: "Git" },
  { value: "web.client", group: "Web" },
  { value: "http.api.telemetry", group: "Telemetry" },
  { value: "log.runtime", group: "Meta" },
];

const LEVELS = [
  { value: "", label: "(default)" },
  { value: "trace", label: "trace" },
  { value: "debug", label: "debug" },
  { value: "info", label: "info" },
  { value: "warn", label: "warn" },
  { value: "error", label: "error" },
];

/** `{ target: level }` map; "(default)" removes the override. */
export function LoggingTargetsWidget({ value, save, row }: CustomWidgetProps) {
  const targets = (value ?? {}) as Record<string, string>;
  const saveTarget = (target: string, level: string) => {
    const next = { ...targets };
    if (level === "") {
      delete next[target];
    } else {
      next[target] = level;
    }
    save(next);
  };
  const grouped = KNOWN_TARGETS.reduce<Record<string, typeof KNOWN_TARGETS>>((acc, t) => {
    (acc[t.group] ||= []).push(t);
    return acc;
  }, {});
  return (
    <div {...rowGroupProps(row)} className="space-y-4">
      {Object.entries(grouped).map(([group, items]) => (
        <div key={group} className="space-y-2">
          <h5 className={CAPTION_INLINE}>{group}</h5>
          <div className="grid gap-3 sm:grid-cols-2">
            {items.map((t) => (
              <SelectField
                key={t.value}
                label={t.value}
                value={(targets[t.value] as string) ?? ""}
                onChange={(v) => saveTarget(t.value, v)}
                options={LEVELS}
              />
            ))}
          </div>
        </div>
      ))}
    </div>
  );
}

/** `{ agent: model }` map for one-shot calls; clearing a row restores the built-in default. */
export function SmartRenameModelWidget({ value, save, row }: CustomWidgetProps) {
  const tunable = useOneshotAgents();
  const models = (value ?? {}) as Record<string, string>;
  const saveModel = (agent: string, model: string) => {
    const next = { ...models };
    const trimmed = model.trim();
    if (trimmed === "") {
      delete next[agent];
    } else {
      next[agent] = trimmed;
    }
    save(next);
  };
  return (
    <div {...rowGroupProps(row)} className="space-y-4">
      {tunable.length === 0 ? (
        <PanelMessage>No one-shot-capable agents installed.</PanelMessage>
      ) : (
        <div className="grid gap-3 sm:grid-cols-2">
          {tunable.map((a) => (
            <TextField
              key={a.name}
              label={a.name}
              value={models[a.name] ?? ""}
              onChange={(v) => saveModel(a.name, v)}
              placeholder="Built-in default"
              mono
            />
          ))}
        </div>
      )}
    </div>
  );
}
