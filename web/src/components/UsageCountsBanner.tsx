import { useEffect, useState } from "react";
import { BarChart3 } from "lucide-react";
import { fetchTelemetryStatus, setTelemetryConsent } from "../lib/api";
import { BUTTON_INLINE } from "../lib/surfaces";

export const USAGE_COUNTS_DECLINE_LABEL = "Don't share usage counts";

/** Asks for anonymous usage counts until answered, off unless accepted. DO_NOT_TRACK never asks. */
export function UsageCountsBanner({ hidden = false }: { hidden?: boolean }) {
  const [ask, setAsk] = useState(false);
  const [saving, setSaving] = useState(false);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    let live = true;
    void fetchTelemetryStatus().then((s) => {
      if (live) setAsk(!!s && !s.responded && !s.do_not_track);
    });
    return () => {
      live = false;
    };
  }, []);

  if (hidden || !ask) return null;

  const answer = async (enabled: boolean) => {
    setSaving(true);
    const saved = await setTelemetryConsent(enabled);
    setSaving(false);
    setFailed(!saved);
    if (saved) setAsk(false);
  };

  return (
    <div
      role="region"
      aria-label="Usage counts"
      className="relative grid grid-cols-[auto_minmax(0,1fr)] gap-x-2.5 border-b border-brand-500/30 bg-brand-500/10 py-2 pl-3 pr-11 text-[13px] leading-[1.45] text-text-primary animate-fade-in"
    >
      <BarChart3 className="mt-2 h-4 w-4 text-brand-300" aria-hidden="true" />
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
        <span>
          <span className="font-semibold">Share anonymous usage counts?</span>{" "}
          <span className="text-text-subtle">Never prompts or paths.</span>
        </span>
        <button type="button" disabled={saving} onClick={() => void answer(true)} className={BUTTON_INLINE}>
          Share
        </button>
        {failed && (
          <span role="alert" className="text-status-error-text">
            Couldn't save. Try again.
          </span>
        )}
      </div>
      <button
        type="button"
        aria-label={USAGE_COUNTS_DECLINE_LABEL}
        title="Don't share. Change it in Settings › Telemetry."
        disabled={saving}
        onClick={() => void answer(false)}
        className="absolute right-1.5 top-1 inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-md text-base leading-none text-text-subtle hover:text-text-primary"
      >
        &times;
      </button>
    </div>
  );
}
