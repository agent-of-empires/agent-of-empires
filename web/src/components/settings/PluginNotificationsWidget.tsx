import { useEffect, useState } from "react";
import { fetchPlugins, type PluginView } from "../../lib/api";
import { PanelMessage } from "../panelParts";
import type { CustomWidgetProps } from "./customWidgets";
import { ToggleField } from "./FormFields";
import { rowGroupProps } from "./rowLabel";

/** One switch per plugin that may notify. The setting stores the ids turned off. */
export function PluginNotificationsWidget({ value, save, row }: CustomWidgetProps) {
  const [plugins, setPlugins] = useState<PluginView[] | "loading" | "failed">("loading");
  useEffect(() => {
    let cancelled = false;
    void fetchPlugins().then((list) => {
      if (!cancelled) setPlugins(list?.plugins ?? "failed");
    });
    return () => {
      cancelled = true;
    };
  }, []);

  const muted = Array.isArray(value) ? (value as string[]) : [];
  const notifying =
    typeof plugins === "string"
      ? []
      : plugins.filter((p) => p.enabled && !p.withdrawn && p.capabilities.includes("notifications"));

  return (
    // 18px apart, so each switch's 44px tap box stops short of the next one's.
    <div {...rowGroupProps(row)} className="space-y-[18px]">
      {plugins === "loading" ? (
        <PanelMessage>Loading plugins…</PanelMessage>
      ) : plugins === "failed" ? (
        <PanelMessage tone="error">Failed to load plugins.</PanelMessage>
      ) : notifying.length === 0 ? (
        <PanelMessage>None of your plugins sends notifications.</PanelMessage>
      ) : (
        notifying.map((p) => (
          <ToggleField
            key={p.id}
            label={p.name}
            checked={!muted.includes(p.id)}
            onChange={(on) => save(on ? muted.filter((id) => id !== p.id) : [...muted, p.id])}
          />
        ))
      )}
    </div>
  );
}
