import { createContext, useContext } from "react";

import type { SettingsResponse } from "./api";
import type { SettingsFieldDescriptor } from "./types";

/** The Daemon's `web.auto_open_*` settings. */
export interface PanelDefaults {
  diff: boolean;
  terminal: boolean;
  plugins: boolean;
}

/** Loading state until settings and the schema arrive, not a copy of the Daemon defaults. */
export const LOADING_PANELS: PanelDefaults = { diff: false, terminal: false, plugins: false };

/** A stored boolean wins, then the schema default, else closed. */
export function parsePanelDefaults(
  settings: SettingsResponse | null | undefined,
  schema: SettingsFieldDescriptor[] | null | undefined,
): PanelDefaults {
  const resolve = (field: "auto_open_diff_pane" | "auto_open_terminal_pane" | "auto_open_plugin_panes") => {
    const stored = settings?.web?.[field];
    if (typeof stored === "boolean") return stored;
    const fallback = schema?.find((d) => d.section === "web" && d.field === field)?.default;
    return fallback === true;
  };
  return {
    diff: resolve("auto_open_diff_pane"),
    terminal: resolve("auto_open_terminal_pane"),
    plugins: resolve("auto_open_plugin_panes"),
  };
}

export const PanelDefaultsContext = createContext<PanelDefaults>(LOADING_PANELS);

export function usePanelDefaults(): PanelDefaults {
  return useContext(PanelDefaultsContext);
}
