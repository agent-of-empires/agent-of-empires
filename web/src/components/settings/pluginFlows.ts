import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";

import {
  applyPluginUpdate,
  discoverPlugins,
  dismissPluginUpdate,
  fetchCachedPluginUpdates,
  fetchPluginUpdates,
  fetchPlugins,
  previewPluginInstall,
  previewPluginUpdate,
  startPluginInstall,
  type CachedPluginUpdates,
  type PluginDiscoveryResult,
  type PluginInstallConsent,
  type PluginListResponse,
  type PluginUpdateChangelog,
  type PluginUpdateConsent,
  type PluginUpdateStatus,
  type PluginView,
} from "../../lib/api";
import { onDaemonChanged, onServerDownChange } from "../../lib/connectionState";
import { reportInfo } from "../../lib/toastBus";
import { PLUGIN_UPDATES_CHANGED, PLUGIN_UPDATES_POLL_MS } from "../../hooks/usePluginUpdateNotice";
import { updateFor } from "./installedPlugins";

export interface PluginJobRef {
  id: string;
  title: string;
}

interface UpdateReview {
  plugin: PluginView;
  fromVersion: string;
  toVersion: string;
  changelog: PluginUpdateChangelog;
  /** Non-null only when the update expands access. */
  consent: PluginUpdateConsent | null;
  fingerprint: string;
}

/** The installed plugins; `data` is null until they load. Read once at mount, and again each time `shown` turns true. */
export function usePluginList(shown = true) {
  const [data, setData] = useState<PluginListResponse | null>(null);
  const [error, setError] = useState<string | null>(null);
  const asked = useRef(false);
  // Moved on by each read and each write, so an answer older than either is dropped.
  const latest = useRef(0);

  const reload = useCallback(async () => {
    const read = ++latest.current;
    const next = await fetchPlugins();
    if (read !== latest.current) return null;
    if (next) setData(next);
    setError(next ? null : "Failed to load plugins.");
    return next;
  }, []);

  useEffect(() => {
    if (asked.current && !shown) return;
    // Deferred so the effect body does not set state synchronously.
    const timer = setTimeout(() => {
      asked.current = true;
      void reload();
    }, 0);
    return () => clearTimeout(timer);
  }, [reload, shown]);

  // A lost Daemon's reads are dropped, but the rows stay so an open page keeps what was typed into it.
  useEffect(() => {
    const offDown = onServerDownChange((down) => {
      if (down) latest.current += 1;
    });
    const offChanged = onDaemonChanged(() => void reload());
    return () => {
      latest.current += 1;
      offDown();
      offChanged();
    };
  }, [reload]);

  const commit = useCallback((next: PluginListResponse) => {
    latest.current += 1;
    setData(next);
  }, []);

  return { data, setData: commit, error, setError, reload };
}

export type PluginList = ReturnType<typeof usePluginList>;

/** Keep only statuses the Daemon checked against the listed installation, without relabeling them. */
const updatesFor = (statuses: PluginUpdateStatus[], plugins: PluginView[]) => {
  const installed = new Map(plugins.map((p) => [p.id, p]));
  return Object.fromEntries(
    statuses.flatMap((status) => {
      const plugin = installed.get(status.id);
      return plugin && updateFor(plugin, status) ? [[status.id, status] as const] : [];
    }),
  );
};

/** `origin` lets the sender skip its own announcement. */
const announceChange = (origin: object) =>
  window.dispatchEvent(new CustomEvent(PLUGIN_UPDATES_CHANGED, { detail: origin }));

const installedKeyOf = (plugins: PluginView[] | undefined) =>
  plugins && JSON.stringify(plugins.map((p) => [p.id, p.source, p.installation_id]));

// A later failure can annotate a successful verdict without becoming evidence itself.
type UpdateVerdict = { status: PluginUpdateStatus; succeeded: boolean };
type UpdateVerdicts = Record<string, UpdateVerdict>;

const verdictOf = (status: PluginUpdateStatus): UpdateVerdict => ({ status, succeeded: !status.error });

const verdictFor = (plugin: PluginView, verdict: UpdateVerdict | undefined) =>
  updateFor(plugin, verdict?.status) ? verdict : undefined;

// The Daemon sends UTC timestamps with optional fractional seconds. Pad to preserve sub-millisecond order.
const evidenceOf = (status: PluginUpdateStatus) =>
  status.checked_at?.replace(/(?:\.(\d+))?Z$/, (_, fraction: string = "") => `.${fraction.padEnd(9, "0")}Z`);

const compareEvidence = (a: PluginUpdateStatus, b?: PluginUpdateStatus) => {
  if (!b) return null;
  const first = evidenceOf(a);
  const second = evidenceOf(b);
  if (!first && !second) return null;
  if (!first) return -1;
  if (!second) return 1;
  return first === second ? 0 : first > second ? 1 : -1;
};

const omittedBy = (status: PluginUpdateStatus, cache: CachedPluginUpdates | null) =>
  cache != null &&
  status.installation_id != null &&
  !cache.updates.some(
    (u) => u.id === status.id && u.installation_id === status.installation_id && u.source === status.source,
  );

/** On-demand update checks and the preview, review and apply flow. */
export function usePluginUpdates(
  plugins: PluginView[] | undefined,
  setError: (e: string | null) => void,
  startJob: (job: PluginJobRef) => void,
  reloadPlugins: PluginList["reload"],
) {
  const [verdicts, setVerdicts] = useState<UpdateVerdicts>({});
  const latestVerdicts = useRef(verdicts);
  const publishVerdicts = useCallback((next: UpdateVerdicts) => {
    latestVerdicts.current = next;
    setVerdicts(next);
  }, []);
  const [checking, setChecking] = useState(false);
  const [updatingId, setUpdatingId] = useState<string | null>(null);
  const [review, setReview] = useState<UpdateReview | null>(null);
  const [busy, setBusy] = useState(false);
  const [reviewError, setReviewError] = useState<string | null>(null);

  const manualChecks = useRef(0);
  const mounted = useRef(true);
  // Daemon loss invalidates all work, but a list refresh may legitimately reconcile a manual result.
  const daemon = useRef(0);
  const installed = useRef(plugins);
  // The shared verdict last read for each plugin, and the plugins answered here since without being saved.
  const applied = useRef<Record<string, PluginUpdateStatus | undefined>>({});
  const unsaved = useRef(new Set<string>());
  // A mismatch already explained by a successful unsaved check: the shared cache is just older.
  const outdatedShared = useRef<string | null>(null);
  const announced = useRef<string | undefined>(undefined);
  const refreshedMismatch = useRef<string | null>(null);
  // An omission can recur after a later reinstall, but a reload's own list render must not refresh again.
  const refreshedOmission = useRef<number | null>(null);
  const reconciling = useRef(false);
  const [rereads, setRereads] = useState(0);
  const installedKey = installedKeyOf(plugins);
  useLayoutEffect(() => {
    installed.current = plugins;
  }, [plugins]);
  useEffect(() => {
    const forget = () => {
      daemon.current += 1;
      applied.current = {};
      unsaved.current.clear();
      outdatedShared.current = null;
      refreshedMismatch.current = null;
      refreshedOmission.current = null;
      reconciling.current = false;
      publishVerdicts({});
    };
    mounted.current = true;
    const offDown = onServerDownChange((down) => {
      if (down) forget();
    });
    const offChanged = onDaemonChanged(() => {
      forget();
      setRereads((n) => n + 1);
    });
    return () => {
      mounted.current = false;
      daemon.current += 1;
      offDown();
      offChanged();
    };
  }, [publishVerdicts]);

  useEffect(() => {
    const refresh = (event?: Event) => {
      // A completed manual check has already reconciled its own result; other mounted readers still hear it.
      if (event instanceof CustomEvent && event.detail === manualChecks) return;
      setRereads((n) => n + 1);
    };
    const onVisibility = () => {
      if (document.visibilityState === "visible") refresh();
    };
    const timer = setInterval(refresh, PLUGIN_UPDATES_POLL_MS);
    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener(PLUGIN_UPDATES_CHANGED, refresh);
    return () => {
      clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener(PLUGIN_UPDATES_CHANGED, refresh);
    };
  }, []);

  const omittedUnsaved = (cache: CachedPluginUpdates | null, rows: PluginView[]) =>
    cache != null &&
    rows.some((p) => {
      const status = updateFor(p, latestVerdicts.current[p.id]?.status);
      return unsaved.current.has(p.id) && status != null && omittedBy(status, cache);
    });

  /** Shared and local verdicts are comparable only for the same installation. An absent shared status cannot
   *  contradict an unsaved one, and an older one cannot replace it, even without a shared baseline. */
  const observeShared = (res: CachedPluginUpdates | null, rows: PluginView[], keepOmitted = true) => {
    const before = latestVerdicts.current;
    const next = updatesFor(res?.updates ?? [], rows);
    const merged: UpdateVerdicts = {};
    for (const id of unsaved.current) {
      if (before[id] && !rows.some((p) => p.id === id && verdictFor(p, before[id]))) unsaved.current.delete(id);
    }
    for (const plugin of rows) {
      const { id } = plugin;
      const prior = verdictFor(plugin, before[id]);
      const local = unsaved.current.has(id);
      const status = next[id];
      if (!status) {
        if (local && prior) {
          if (keepOmitted) merged[id] = prior;
          else unsaved.current.delete(id);
        }
        if (!unsaved.current.has(id)) delete applied.current[id];
      } else {
        const order = compareEvidence(status, prior?.status);
        const accept =
          order === null
            ? (!prior && !local) || JSON.stringify(applied.current[id]) !== JSON.stringify(status)
            : order > 0;
        applied.current[id] = status;
        if (accept) {
          merged[id] = verdictOf(status);
          unsaved.current.delete(id);
        } else if (prior) {
          merged[id] = prior;
        }
      }
    }
    return merged;
  };

  const mismatchOf = (statuses: PluginUpdateStatus[], rows: PluginView[]) => {
    // An unloadable plugin has no row; an edited, unapproved row may have no identity.
    const mismatches = statuses.filter(
      (u) =>
        u.installation_id != null && rows.some((p) => p.id === u.id && p.installation_id != null && !updateFor(p, u)),
    );
    return mismatches.length ? JSON.stringify(mismatches.map((u) => [u.id, u.source, u.installation_id])) : null;
  };
  const unboundErrors = (statuses: PluginUpdateStatus[], rows: PluginView[]) =>
    statuses
      .filter((u) => u.installation_id == null && rows.some((p) => p.id === u.id && p.source === u.source))
      .map(
        (u) => `${u.id}: ${u.error ?? "The installed lock identity is unavailable."} Refresh plugins and check again.`,
      );
  const refreshMessage = "Update results no longer match the installed plugins. Refresh plugins and check again.";

  useEffect(() => {
    if (!plugins || reconciling.current) return;
    let cancelled = false;
    const generation = manualChecks.current;
    const asked = daemon.current;
    const stale = () => cancelled || generation !== manualChecks.current || asked !== daemon.current;
    void (async () => {
      let rows = plugins;
      let res = await fetchCachedPluginUpdates();
      if (stale() || installedKeyOf(installed.current) !== installedKey) return;
      const mismatch = mismatchOf(res?.updates ?? [], rows);
      const refreshMismatch = mismatch && mismatch !== outdatedShared.current && refreshedMismatch.current !== mismatch;
      const refreshOmission = refreshedOmission.current !== rereads && omittedUnsaved(res, rows);
      let verified = true;
      if (refreshMismatch || refreshOmission) {
        // One refresh per mismatch, and one per omission read, including the list render they trigger.
        if (refreshMismatch) refreshedMismatch.current = mismatch;
        refreshedOmission.current = rereads;
        const next = await reloadPlugins();
        if (stale()) return;
        if (next) {
          rows = next.plugins;
          res = await fetchCachedPluginUpdates();
          if (stale()) return;
        } else {
          verified = !omittedUnsaved(res, rows);
        }
      }
      const currentKey = installedKeyOf(installed.current);
      if (currentKey !== installedKey && currentKey !== installedKeyOf(rows)) return;
      const errors = unboundErrors(res?.updates ?? [], rows);
      const remaining = mismatchOf(res?.updates ?? [], rows);
      if (!verified || (remaining && remaining !== outdatedShared.current)) errors.push(refreshMessage);
      if (errors.length) setError(errors.join(" "));
      // Only an installation change is news to other readers; announcing refreshes would echo between them.
      if (announced.current !== installedKey) {
        announced.current = installedKey;
        announceChange(manualChecks);
      }
      publishVerdicts(observeShared(res, rows, verified));
    })();
    return () => {
      cancelled = true;
    };
    // Installation changes, Daemon changes and shared-cache refresh signals require another read.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [installedKey, rereads, reloadPlugins]);

  const clearBadge = (id: string) => {
    unsaved.current.add(id);
    const last = latestVerdicts.current;
    if (!last[id]) return;
    const next = { ...last };
    delete next[id];
    publishVerdicts(next);
  };

  /** `plugins` is the list the check ran against. */
  const check = async (plugins: PluginView[]) => {
    const asked = daemon.current;
    const generation = ++manualChecks.current;
    const originalKey = installedKeyOf(plugins);
    refreshedMismatch.current = null;
    setChecking(true);
    setError(null);
    try {
      const res = await fetchPluginUpdates();
      const stale = () => asked !== daemon.current || generation !== manualChecks.current;
      const changed = () => {
        // A closed page has nothing to report, but one opened since should read what the check saved.
        if (!mounted.current) {
          announceChange(manualChecks);
          return;
        }
        setRereads((n) => n + 1);
        setError("Plugins or the Daemon changed during the check. Check again.");
      };
      if (stale() || installedKeyOf(installed.current) !== originalKey) return changed();
      if (res.kind !== "ok") {
        setRereads((n) => n + 1);
        return setError(res.message);
      }
      let rows = plugins;
      let refreshed = false;
      let verified = true;
      const refresh = async () => {
        refreshed = true;
        reconciling.current = true;
        refreshedOmission.current = rereads;
        const next = await reloadPlugins();
        if (next) rows = next.plugins;
        verified = next != null;
        return verified;
      };
      const errors: string[] = [];
      if (mismatchOf(res.updates, rows)) {
        refreshedMismatch.current = mismatchOf(res.updates, rows);
        if (!(await refresh())) errors.push(refreshMessage);
      }
      if (stale()) return changed();
      // Compare with the cache even when the successful local result could not be saved.
      let baseline = await fetchCachedPluginUpdates();
      if (stale()) return changed();
      // Failed checks must recover known verdicts even when they overtook the initial shared read.
      const useShared = res.saved || res.updates.some((u) => u.error);
      let shared = useShared ? baseline : null;
      const sharedMismatch = mismatchOf(shared?.updates ?? [], rows);
      // A failed first check leaves no cache entry, so only an answered verdict can be missing from one.
      const omitted =
        Object.values(updatesFor(res.updates, rows)).some((u) => !u.error && omittedBy(u, baseline)) ||
        omittedUnsaved(baseline, rows);
      if (!refreshed && (sharedMismatch || omitted)) {
        refreshedMismatch.current = sharedMismatch;
        if (await refresh()) {
          baseline = (await fetchCachedPluginUpdates()) ?? baseline;
          shared = useShared ? baseline : null;
        } else {
          errors.push(refreshMessage);
        }
      }
      if (stale()) return changed();
      const currentKey = installedKeyOf(installed.current);
      const targetKey = installedKeyOf(rows);
      if (currentKey !== originalKey && currentKey !== targetKey) return changed();
      const fresh = updatesFor(res.updates, rows);
      const sharedUpdates = updatesFor(shared?.updates ?? [], rows);
      const authoritative = res.saved && shared != null;
      const known = baseline
        ? observeShared(baseline, rows, verified)
        : Object.fromEntries(
            rows.flatMap((p) => {
              const verdict = verdictFor(p, latestVerdicts.current[p.id]);
              return verdict ? [[p.id, verdict] as const] : [];
            }),
          );
      errors.push(...unboundErrors(res.updates, rows), ...unboundErrors(shared?.updates ?? [], rows));
      if (
        mismatchOf(res.updates, rows) ||
        mismatchOf(shared?.updates ?? [], rows) ||
        (res.saved && Object.values(fresh).some((u) => !u.error && omittedBy(u, shared)))
      ) {
        errors.push(refreshMessage);
      }
      outdatedShared.current = shared ? null : mismatchOf(baseline?.updates ?? [], rows);
      // A saved check's cache holds its answers or newer ones.
      const merged: UpdateVerdicts = Object.fromEntries(
        Object.entries(authoritative ? sharedUpdates : fresh).map(([id, status]) => [id, verdictOf(status)]),
      );
      for (const u of Object.values(fresh)) {
        const { id } = u;
        if (!verified && omittedBy(u, baseline)) {
          // Report the failure even when its installation could not be revalidated.
          if (u.error) errors.push(`${id}: ${u.error}`);
          delete merged[id];
          continue;
        }
        const prior = known[id];
        const verdict = u.error ? (prior ?? (authoritative ? merged[id] : undefined)) : undefined;
        if (u.error && authoritative && !verdict) errors.push(`${id}: ${u.error}`);
        if (verdict) {
          // Report the failure without assigning its time to the last verdict that actually answered.
          merged[id] = { ...verdict, status: { ...verdict.status, error: u.error } };
        } else if (!authoritative) {
          if (u.error) {
            // With no verdict to keep, a failure is no evidence against a later cached one.
            if (u.checked_at) merged[id] = verdictOf({ ...u, checked_at: null });
          } else if (prior && compareEvidence(u, prior.status) === -1) {
            merged[id] = prior;
            continue;
          }
        }
        if (!res.saved) unsaved.current.add(id);
        else if (!u.error) unsaved.current.delete(id);
      }
      if (errors.length) setError([...new Set(errors)].join(" "));
      manualChecks.current += 1;
      publishVerdicts(merged);
      announceChange(manualChecks);
    } finally {
      reconciling.current = false;
      setChecking(false);
    }
  };

  const preview = async (plugin: PluginView) => {
    setUpdatingId(plugin.id);
    setError(null);
    try {
      const res = await previewPluginUpdate(plugin.id);
      if (res.kind !== "ok") {
        setError(res.message);
        return;
      }
      const p = res.preview;
      setReviewError(null);
      if (p.kind === "no_update") {
        reportInfo(`${plugin.name} is already up to date.`);
        clearBadge(plugin.id);
      } else if (p.kind === "safe_update") {
        setReview({
          plugin,
          fromVersion: plugin.version,
          toVersion: p.to_version,
          changelog: p.changelog,
          consent: null,
          fingerprint: p.fingerprint,
        });
      } else {
        setReview({
          plugin,
          fromVersion: p.consent.from_version,
          toVersion: p.consent.to_version,
          changelog: p.consent.changelog,
          consent: p.consent,
          fingerprint: p.consent.fingerprint,
        });
      }
    } finally {
      setUpdatingId(null);
    }
  };

  const withBusy = async (fn: () => Promise<void>) => {
    setBusy(true);
    setReviewError(null);
    try {
      await fn();
    } finally {
      setBusy(false);
    }
  };

  const approve = () =>
    review &&
    withBusy(async () => {
      const res = await applyPluginUpdate(review.plugin.id, review.fingerprint);
      if (res.kind !== "ok") return setReviewError(res.message);
      clearBadge(review.plugin.id);
      setReview(null);
      startJob({ id: res.jobId, title: `Updating ${review.plugin.name}` });
    });

  // Local state clears only once the backend recorded the dismissal.
  const decline = () =>
    review?.consent &&
    withBusy(async () => {
      const res = await dismissPluginUpdate(
        review.plugin.id,
        review.consent!.fingerprint,
        review.consent!.notice_version,
        review.consent!.notice_source,
      );
      if (res.kind !== "ok") return setReviewError(res.message);
      clearBadge(review.plugin.id);
      announceChange(manualChecks);
      setReview(null);
    });

  const updates: Record<string, PluginUpdateStatus> = {};
  let checkedAt: number | null = null;
  for (const plugin of plugins ?? []) {
    const verdict = verdictFor(plugin, verdicts[plugin.id]);
    if (!verdict) continue;
    const { status, succeeded } = verdict;
    updates[plugin.id] = status;
    if (!succeeded || !status.checked_at) continue;
    const at = Date.parse(status.checked_at);
    if (Number.isFinite(at) && (checkedAt === null || at < checkedAt)) checkedAt = at;
  }

  return {
    updates,
    checkedAt,
    checking,
    updatingId,
    review,
    busy,
    reviewError,
    check,
    preview,
    approve,
    decline,
    closeReview: () => setReview(null),
  };
}

/** The `gh:owner/repo` source taken from a discovery row's install command. */
export const sourceFromCommand = (command: string) => command.replace(/^.*\binstall\s+/, "").trim();

/** GitHub discovery and the preview, consent and install flow. */
export function usePluginMarketplace(startJob: (job: PluginJobRef) => void, initialSuggestionsOnly = false) {
  const [query, setQuery] = useState("");
  const [suggestionsOnly, setSuggestionsOnly] = useState(initialSuggestionsOnly);
  const [results, setResults] = useState<PluginDiscoveryResult[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [discovering, setDiscovering] = useState(false);
  const [previewingSource, setPreviewingSource] = useState<string | null>(null);
  const [consent, setConsent] = useState<PluginInstallConsent | null>(null);
  const [installBusy, setInstallBusy] = useState(false);
  const [installError, setInstallError] = useState<string | null>(null);

  const latestDiscover = useRef(0);
  const discover = async () => {
    const id = ++latestDiscover.current;
    setDiscovering(true);
    setError(null);
    const res = await discoverPlugins(query);
    if (id !== latestDiscover.current) return;
    if (res.kind === "ok") {
      setResults(res.results);
    } else {
      setResults(null);
      setError(res.message);
    }
    setDiscovering(false);
  };

  /** Resolves `true` when the preview opened a consent. */
  const install = async (source: string): Promise<boolean> => {
    setPreviewingSource(source);
    setError(null);
    setInstallError(null);
    try {
      const res = await previewPluginInstall(source);
      if (res.kind === "ok") setConsent(res.consent);
      else setError(res.message);
      return res.kind === "ok";
    } finally {
      setPreviewingSource(null);
    }
  };

  const approveInstall = async () => {
    if (!consent) return;
    setInstallBusy(true);
    setInstallError(null);
    try {
      const res = await startPluginInstall(consent.source, consent.fingerprint);
      if (res.kind === "ok") {
        setConsent(null);
        startJob({ id: res.jobId, title: `Installing ${consent.id}` });
      } else {
        setInstallError(res.message);
      }
    } finally {
      setInstallBusy(false);
    }
  };

  return {
    query,
    setQuery,
    suggestionsOnly,
    setSuggestionsOnly,
    results,
    error,
    discovering,
    previewingSource,
    consent,
    installBusy,
    installError,
    discover,
    install,
    approveInstall,
    closeConsent: () => setConsent(null),
  };
}

export type PluginMarketplaceState = ReturnType<typeof usePluginMarketplace>;
