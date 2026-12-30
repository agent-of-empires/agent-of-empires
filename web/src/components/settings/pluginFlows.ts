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

  useEffect(() => {
    const offDown = onServerDownChange((down) => {
      if (down) {
        latest.current += 1;
        setData(null);
      }
    });
    const offChanged = onDaemonChanged(() => {
      latest.current += 1;
      setData(null);
      void reload();
    });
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

/** On-demand update checks and the preview, review and apply flow. */
export function usePluginUpdates(
  plugins: PluginView[] | undefined,
  setError: (e: string | null) => void,
  startJob: (job: PluginJobRef) => void,
  reloadPlugins: PluginList["reload"],
) {
  const [lastCheck, setLastCheck] = useState<{ at: number | null; updates: Record<string, PluginUpdateStatus> } | null>(
    null,
  );
  const updates = lastCheck?.updates ?? {};
  const [checking, setChecking] = useState(false);
  const [updatingId, setUpdatingId] = useState<string | null>(null);
  const [review, setReview] = useState<UpdateReview | null>(null);
  const [busy, setBusy] = useState(false);
  const [reviewError, setReviewError] = useState<string | null>(null);

  const manualChecks = useRef(0);
  // Daemon loss invalidates all work, but a list refresh may legitimately reconcile a manual result.
  const daemon = useRef(0);
  const installed = useRef(plugins);
  // The shared verdict last read for each plugin, and the plugins answered here since without being saved.
  const applied = useRef<Record<string, string | undefined>>({});
  const unsaved = useRef(new Set<string>());
  // A mismatch already explained by a successful unsaved check: the shared cache is just older.
  const outdatedShared = useRef<string | null>(null);
  const announced = useRef<string | undefined>(undefined);
  const refreshedMismatch = useRef<string | null>(null);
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
      reconciling.current = false;
      setLastCheck(null);
    };
    const offDown = onServerDownChange((down) => {
      if (down) forget();
    });
    const offChanged = onDaemonChanged(() => {
      forget();
      setRereads((n) => n + 1);
    });
    return () => {
      daemon.current += 1;
      offDown();
      offChanged();
    };
  }, []);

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

  /** Records a read of the shared cache. `apply` replaces only the verdicts that changed since the last read, so an
   *  unchanged cache never overrides what was answered here since. An unreadable cache drops the shared ones. */
  const observeShared = (res: CachedPluginUpdates | null, rows: PluginView[]) => {
    const next = updatesFor(res?.updates ?? [], rows);
    const changed: string[] = [];
    for (const { id } of rows) {
      if (!res && unsaved.current.has(id)) continue;
      const verdict = next[id] && JSON.stringify([res?.checked_at, next[id]]);
      if (applied.current[id] === verdict) continue;
      applied.current[id] = verdict;
      unsaved.current.delete(id);
      changed.push(id);
    }
    const apply = (updates: Record<string, PluginUpdateStatus>) => {
      const merged = { ...updates };
      for (const id of changed) {
        if (next[id]) merged[id] = next[id];
        else delete merged[id];
      }
      return merged;
    };
    return { apply, changed: changed.length > 0 };
  };

  const mismatchOf = (statuses: PluginUpdateStatus[], rows: PluginView[]) => {
    const mismatches = statuses.filter(
      (u) => u.installation_id != null && !rows.some((p) => p.id === u.id && updateFor(p, u)),
    );
    return mismatches.length ? JSON.stringify(mismatches.map((u) => [u.id, u.source, u.installation_id])) : null;
  };
  const unboundErrors = (statuses: PluginUpdateStatus[]) =>
    statuses
      .filter((u) => u.installation_id == null)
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
      if (stale()) return;
      const mismatch = mismatchOf(res?.updates ?? [], rows);
      if (mismatch && mismatch !== outdatedShared.current && refreshedMismatch.current !== mismatch) {
        // One refresh per mismatching server snapshot, including across the list render it triggers.
        refreshedMismatch.current = mismatch;
        const next = await reloadPlugins();
        if (stale()) return;
        if (next) {
          rows = next.plugins;
          res = await fetchCachedPluginUpdates();
          if (stale()) return;
        }
      }
      const errors = unboundErrors(res?.updates ?? []);
      const remaining = mismatchOf(res?.updates ?? [], rows);
      if (remaining && remaining !== outdatedShared.current) errors.push(refreshMessage);
      if (errors.length) setError(errors.join(" "));
      // Only an installation change is news to other readers; announcing refreshes would echo between them.
      if (announced.current !== installedKey) {
        announced.current = installedKey;
        announceChange(manualChecks);
      }
      const { apply, changed } = observeShared(res, rows);
      setLastCheck((last) => {
        const updates = updatesFor(Object.values(apply(last?.updates ?? {})), rows);
        if (!res && Object.keys(updates).length === 0) return null;
        const at = res?.checked_at ? Date.parse(res.checked_at) : null;
        return { at: last && !changed ? last.at : at, updates };
      });
    })();
    return () => {
      cancelled = true;
    };
    // Installation changes, Daemon changes and shared-cache refresh signals require another read.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [installedKey, rereads, reloadPlugins]);

  const clearBadge = (id: string) => {
    unsaved.current.add(id);
    setLastCheck((last) => {
      if (!last?.updates[id]) return last;
      const next = { ...last, updates: { ...last.updates } };
      delete next.updates[id];
      return next;
    });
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
      const refresh = async () => {
        refreshed = true;
        reconciling.current = true;
        const next = await reloadPlugins();
        if (next) rows = next.plugins;
        return next != null;
      };
      const errors = unboundErrors(res.updates);
      if (mismatchOf(res.updates, rows)) {
        refreshedMismatch.current = mismatchOf(res.updates, rows);
        if (!(await refresh())) errors.push(refreshMessage);
      }
      if (stale()) return changed();
      // Read even after an unsaved success: it is the baseline that tells a later shared change from this cache.
      const baseline = await fetchCachedPluginUpdates();
      // Failed checks must recover known verdicts even when they overtook the initial shared read.
      let shared = res.saved || res.updates.some((u) => u.error) ? baseline : null;
      if (stale()) return changed();
      const omitted = () => {
        const statuses = shared?.updates;
        return (
          res.saved &&
          statuses != null &&
          res.updates.some(
            (u) =>
              u.installation_id != null &&
              !statuses.some((s) => s.id === u.id && s.installation_id === u.installation_id && s.source === u.source),
          )
        );
      };
      if (!refreshed && (mismatchOf(shared?.updates ?? [], rows) || omitted())) {
        refreshedMismatch.current = mismatchOf(shared?.updates ?? [], rows);
        if (await refresh()) shared = (await fetchCachedPluginUpdates()) ?? shared;
        else errors.push(refreshMessage);
      }
      if (stale()) return changed();
      const currentKey = installedKeyOf(installed.current);
      const targetKey = installedKeyOf(rows);
      if (currentKey !== originalKey && currentKey !== targetKey) return changed();
      const fresh = updatesFor(res.updates, rows);
      const sharedUpdates = updatesFor(shared?.updates ?? [], rows);
      const authoritative = res.saved && shared != null;
      errors.push(...unboundErrors(shared?.updates ?? []));
      for (const u of res.updates) {
        if (u.error && u.installation_id != null && (!fresh[u.id] || (authoritative && !sharedUpdates[u.id]))) {
          errors.push(`${u.id}: ${u.error}`);
        }
      }
      if (mismatchOf(res.updates, rows) || mismatchOf(shared?.updates ?? [], rows) || omitted())
        errors.push(refreshMessage);
      if (errors.length) setError([...new Set(errors)].join(" "));
      outdatedShared.current = shared ? null : mismatchOf(baseline?.updates ?? [], rows);
      const read = shared ?? baseline;
      const observed = read && observeShared(read, rows);
      for (const id of Object.keys(fresh)) {
        if (res.saved) unsaved.current.delete(id);
        else unsaved.current.add(id);
      }
      manualChecks.current += 1;
      setLastCheck((last) => {
        const before = last?.updates ?? {};
        const known = updatesFor(Object.values(observed ? observed.apply(before) : before), rows);
        const merged = authoritative ? { ...sharedUpdates } : { ...fresh };
        for (const u of Object.values(fresh)) {
          if (!u.error) continue;
          const verdict = authoritative ? sharedUpdates[u.id] : known[u.id];
          if (verdict) merged[u.id] = { ...verdict, error: u.error };
          else if (authoritative) delete merged[u.id];
        }
        return { at: Date.now(), updates: merged };
      });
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

  return {
    updates,
    checkedAt: lastCheck?.at ?? null,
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
