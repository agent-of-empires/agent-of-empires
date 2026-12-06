import { createContext, useContext } from "react";

import type { SettingsResponse } from "./api";

/** The Daemon's `web.mobile_key_bar`: when the phone key row shows. */
export type MobileKeyBar = "always" | "keyboard";

export function parseMobileKeyBar(settings: SettingsResponse | null | undefined): MobileKeyBar {
  return settings?.web?.mobile_key_bar === "keyboard" ? "keyboard" : "always";
}

export const MobileKeyBarContext = createContext<MobileKeyBar>("always");

export function useMobileKeyBar(): MobileKeyBar {
  return useContext(MobileKeyBarContext);
}
