import { useEffect, useState } from "react";

import { fetchTelemetryStatus, setTelemetryConsent, type TelemetryStatus } from "../../lib/api";
import { CARD } from "../../lib/surfaces";
import { onTelemetryConsent } from "../../lib/telemetryConsentEvents";
import { PanelMessage } from "../panelParts";
import { ToggleField } from "./FormFields";

/// Uses the dedicated consent endpoint, which also creates or deletes the install id.
export function TelemetrySettings() {
  const [status, setStatus] = useState<TelemetryStatus | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    let active = true;
    void (async () => {
      try {
        const s = await fetchTelemetryStatus();
        if (active) setStatus(s);
      } catch {
        // Keep the panel rendered even if the fetch throws.
      }
    })();
    // The usage-counts banner can answer while this panel is open.
    const unsubscribe = onTelemetryConsent((s) => {
      active = false;
      setStatus(s);
    });
    return () => {
      active = false;
      unsubscribe();
    };
  }, []);

  const onToggle = async (enabled: boolean) => {
    setSaving(true);
    try {
      // The saved status arrives through `onTelemetryConsent`, which skips a superseded save.
      await setTelemetryConsent(enabled);
    } finally {
      setSaving(false);
    }
  };

  const dnt = status?.do_not_track ?? false;
  const enabled = status?.enabled ?? false;

  return (
    <div className={`${CARD} py-4 space-y-3`}>
      <ToggleField
        label="Enable usage telemetry"
        description="Anonymous, opt-in usage telemetry: counts of sessions, agents/models, your aoe version, and OS. Off by default. Never sends prompts, paths, names, branches, or commands. Honors DO_NOT_TRACK."
        checked={enabled && !dnt}
        onChange={(v) => {
          if (!dnt && !saving) void onToggle(v);
        }}
      />
      {dnt && (
        <PanelMessage>
          DO_NOT_TRACK is set in the server environment, so telemetry stays off and no install id is generated
          regardless of this toggle.
        </PanelMessage>
      )}
    </div>
  );
}
