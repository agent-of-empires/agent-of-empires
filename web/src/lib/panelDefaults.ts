import { createContext, useContext } from "react";

import type { SettingsResponse } from "./api";

/** The Daemon's `web.auto_open_*` settings. */
export interface PanelDefaults {
  diff: boolean;
  terminal: boolean;
  plugins: boolean;
}

/** State before settings arrive, not a copy of the Daemon defaults. */
export const LOADING_PANELS: PanelDefaults = { diff: false, terminal: false, plugins: false };

/** A stored boolean opens the panel, anything else leaves it closed. */
export function parsePanelDefaults(settings: SettingsResponse | null | undefined): PanelDefaults {
  const resolve = (field: "auto_open_diff_pane" | "auto_open_terminal_pane" | "auto_open_plugin_panes") => {
    return settings?.web?.[field] === true;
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
