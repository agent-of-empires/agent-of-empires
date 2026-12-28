/* eslint-disable react-refresh/only-export-components */
// Structured view display preferences from the daemon's resolved `[acp]` config, republished from `/api/about` so deep tool cards need no prop drilling.

import { createContext, useContext, type ReactNode } from "react";

export interface AcpPrefs {
  showToolDurations: boolean;
  /** Initial line-wrap state of tool output blocks. */
  wrapToolOutput: boolean;
  /** Transcript retention cap; 0 means unlimited. */
  replayEvents: number;
  compactionReminder: boolean;
  compactionReminderPercent: number;
  /** How agent notices show: until dismissed, auto-dismissed, or never. Errors always persist. */
  noticeDisplay: "persistent" | "timeout" | "hidden";
  noticeTimeoutSecs: number;
  /** Show when each message was sent. */
  showMessageTimes: boolean;
}

const DEFAULT_PREFS: AcpPrefs = {
  showToolDurations: true,
  wrapToolOutput: false,
  replayEvents: 0,
  compactionReminder: false,
  compactionReminderPercent: 75,
  noticeDisplay: "persistent",
  noticeTimeoutSecs: 10,
  showMessageTimes: false,
};

const AcpPrefsContext = createContext<AcpPrefs>(DEFAULT_PREFS);

export function AcpPrefsProvider({ value, children }: { value: AcpPrefs; children: ReactNode }) {
  return <AcpPrefsContext.Provider value={value}>{children}</AcpPrefsContext.Provider>;
}

export function useAcpPrefs(): AcpPrefs {
  return useContext(AcpPrefsContext);
}
