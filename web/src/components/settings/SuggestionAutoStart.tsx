import { useLayoutEffect, useMemo, useRef, useState } from "react";
import { putSuggestionAutoStart } from "../../lib/api";
import type { SuggestionProvider, SuggestionSource } from "../../lib/types";
import { SuggestionSwitch } from "./suggestionsShared";

const CAPS = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
const DEFAULT_CAP = 3;
const DEFAULT_IN_FLIGHT = 3;

// Serializes saves for one kind across component instances, so a save started
// before navigation finishes before the next one reads the shared snapshot.
const pendingSaves = new Map<string, Promise<void>>();

const BUTTON =
  "inline-flex h-8 items-center rounded-md border border-surface-700 bg-surface-800 px-3 text-xs md:text-meta font-medium text-text-primary hover:bg-surface-700/50 disabled:opacity-50";
const GHOST =
  "inline-flex h-8 items-center rounded-md px-3 text-xs md:text-meta font-medium text-text-secondary hover:bg-surface-800 disabled:opacity-50";

interface Props {
  provider: SuggestionProvider;
  source: SuggestionSource;
  /** The saved preset's yolo mode; auto start leaves such a kind alone. */
  yolo: boolean;
  disabled: boolean;
  /** The setting changed on the server; reload the snapshot. */
  onChanged: () => Promise<void>;
  /** Keep the saved value in the shared snapshot, so it survives a failed reload. */
  patchAutoStart?: (
    providerId: string,
    criterion: string,
    autoStart: { cap: number; in_flight: number; retained: boolean } | null,
  ) => void;
}

interface Acknowledged {
  enabled: boolean;
  cap: number;
  inFlight: number;
  retained: boolean;
}

/** The auto start switch of one kind. Turning it on asks first: nobody reads what it starts. */
export function SuggestionAutoStart({ provider, source, yolo, disabled, onChanged, patchAutoStart }: Props) {
  const server = source.auto_start;
  const [ack, setAck] = useState<(Acknowledged & { server: typeof server }) | null>(null);
  const [confirming, setConfirming] = useState(false);
  const [cap, setCap] = useState(server?.cap ?? DEFAULT_CAP);
  const [inFlight, setInFlight] = useState(server?.in_flight ?? DEFAULT_IN_FLIGHT);
  const [retained, setRetained] = useState(server?.retained ?? false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const off = disabled || busy;
  // A failed reload leaves the snapshot stale; keep the saved values until a reload succeeds.
  const kept = ack && ack.server === server ? ack : null;
  const current = useMemo(
    () =>
      kept
        ? kept.enabled
          ? { cap: kept.cap, in_flight: kept.inFlight, retained: kept.retained }
          : null
        : server,
    [kept, server],
  );
  // Latest saved value, re-read after a serialized save finishes.
  const currentRef = useRef(current);
  useLayoutEffect(() => {
    currentRef.current = current;
  }, [current]);

  const save = async (patch: {
    enabled?: boolean;
    cap?: number;
    inFlight?: number;
    retained?: boolean;
  }) => {
    const key = `${provider.id}/${source.criterion}`;
    const prior = pendingSaves.get(key);
    if (prior) await prior;
    // Let React flush updates from the prior save before reading the saved value.
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    const base = currentRef.current;
    const enabled = patch.enabled ?? (base !== null);
    const nextCap = patch.cap ?? base?.cap ?? DEFAULT_CAP;
    const nextInFlight = patch.inFlight ?? base?.in_flight ?? DEFAULT_IN_FLIGHT;
    const nextRetained = patch.retained ?? base?.retained ?? false;

    const run = async () => {
      setBusy(true);
      setError(null);
      const result = await putSuggestionAutoStart(
        provider.id,
        source.criterion,
        enabled,
        nextCap,
        nextInFlight,
        nextRetained,
      );
      if (!result.ok) {
        setError(result.error);
      } else {
        setAck({ server, enabled, cap: nextCap, inFlight: nextInFlight, retained: nextRetained });
        patchAutoStart?.(
          provider.id,
          source.criterion,
          enabled ? { cap: nextCap, in_flight: nextInFlight, retained: nextRetained } : null,
        );
        setConfirming(false);
        await onChanged();
      }
      setBusy(false);
    };
    const promise = run();
    pendingSaves.set(key, promise);
    try {
      await promise;
    } finally {
      if (pendingSaves.get(key) === promise) pendingSaves.delete(key);
    }
  };

  return (
    <section aria-label="Auto start" className="border-t border-surface-700/40 pt-3">
      <div className="flex items-center justify-between gap-4">
        <div className="min-w-0">
          <div className="text-sm text-text-primary">Auto start</div>
          <div className="mt-0.5 text-meta text-text-secondary">
            Start new {source.label.toLowerCase()} suggestions without asking, in every Start project this kind resolves
            to. Off by default.
          </div>
        </div>
        <SuggestionSwitch
          checked={!!current || confirming}
          disabled={off}
          label="Auto start"
          onChange={(on) =>
            on
              ? setConfirming(true)
              : current
                ? void save({ enabled: false, retained: false })
                : setConfirming(false)
          }
        />
      </div>
      {error && (
        <p role="alert" className="mt-2 text-xs md:text-meta text-status-error">
          {error}
        </p>
      )}
      {current && !confirming && (
        <div className="mt-2 text-xs md:text-meta text-text-secondary">
          <label className="flex flex-wrap items-center gap-2">
            At most
            <select
              aria-label="Auto start limit per refresh"
              value={current.cap}
              disabled={off}
              onChange={(e) => void save({ cap: Number(e.target.value) })}
              className="h-8 rounded-md border border-surface-700 bg-surface-800 px-2 text-xs md:text-meta text-text-primary disabled:opacity-50"
            >
              {CAPS.map((n) => (
                <option key={n} value={n}>
                  {n}
                </option>
              ))}
            </select>
            per refresh, and
            <select
              aria-label="Auto start in-flight limit per Project"
              value={current.in_flight}
              disabled={off}
              onChange={(e) => void save({ inFlight: Number(e.target.value) })}
              className="h-8 rounded-md border border-surface-700 bg-surface-800 px-2 text-xs md:text-meta text-text-primary disabled:opacity-50"
            >
              {CAPS.map((n) => (
                <option key={n} value={n}>
                  {n}
                </option>
              ))}
            </select>
            in flight in any one Project.
          </label>
          <label className="mt-2 flex items-center gap-2">
            <input
              type="checkbox"
              checked={current.retained ?? false}
              disabled={off}
              onChange={(e) => void save({ retained: e.target.checked })}
            />
            Count finished Sessions until archived or trashed
          </label>
          <p className="mt-1 text-meta">
            Only the Sessions auto start started count; ones you start by hand never take a slot. Turn this option on
            for a kind that keeps history, so its finished Sessions keep the slot until you archive or trash them. Each
            suggestion starts once, even if you dismiss or stop its Session.
          </p>
        </div>
      )}
      {confirming && (
        <div
          role="alertdialog"
          aria-label="Turn on auto start"
          className="mt-2 rounded-md border border-status-warning/40 bg-status-warning/10 p-3 text-xs md:text-meta text-text-primary"
        >
          <p className="font-medium">
            Auto start launches an agent on text written by others (issue and PR content) with no human check.
          </p>
          {yolo && <p className="mt-1">This kind runs in YOLO mode, so its suggestions are never auto started.</p>}
          <p className="mt-1 text-text-secondary">
            It starts right away and from each refresh, with this kind&apos;s preset. A suggestion that resolves to no
            single Start project, or whose project&apos;s hooks need a review, stays a normal suggestion with a note.
            Both limits are for this kind alone, and only its auto-started Sessions hold a slot.
          </p>
          <label className="mt-2 flex items-center gap-2">
            At most
            <select
              aria-label="Auto start limit per refresh"
              value={cap}
              disabled={off}
              onChange={(e) => setCap(Number(e.target.value))}
              className="h-8 rounded-md border border-surface-700 bg-surface-800 px-2 text-xs md:text-meta text-text-primary disabled:opacity-50"
            >
              {CAPS.map((n) => (
                <option key={n} value={n}>
                  {n}
                </option>
              ))}
            </select>
            per refresh
          </label>
          <label className="mt-2 flex items-center gap-2">
            At most
            <select
              aria-label="Auto start in-flight limit per Project"
              value={inFlight}
              disabled={off}
              onChange={(e) => setInFlight(Number(e.target.value))}
              className="h-8 rounded-md border border-surface-700 bg-surface-800 px-2 text-xs md:text-meta text-text-primary disabled:opacity-50"
            >
              {CAPS.map((n) => (
                <option key={n} value={n}>
                  {n}
                </option>
              ))}
            </select>
            in flight in any one Project
          </label>
          <label className="mt-2 flex items-center gap-2">
            <input type="checkbox" checked={retained} disabled={off} onChange={(e) => setRetained(e.target.checked)} />
            Count finished Sessions until archived or trashed
          </label>
          <div className="mt-3 flex gap-2">
            <button
              type="button"
              className={BUTTON}
              disabled={off}
              onClick={() => void save({ enabled: true, cap, inFlight, retained })}
            >
              Turn on auto start
            </button>
            <button type="button" className={GHOST} disabled={busy} onClick={() => setConfirming(false)}>
              Cancel
            </button>
          </div>
        </div>
      )}
    </section>
  );
}