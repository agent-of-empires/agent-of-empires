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
import { PLUGIN_UPDATES_CHANGED } from "../../hooks/usePluginUpdateNotice";
import { updateFor, type CheckedUpdate } from "./installedPlugins";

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
    if (read !== latest.current) return next;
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

  const commit = useCallback((next: PluginListResponse) => {
    latest.current += 1;
    setData(next);
  }, []);

  return { data, setData: commit, error, setError, reload };
}

export type PluginList = ReturnType<typeof usePluginList>;

/** Stamps each status with the installed revision, so a later reinstall or update retires it. */
const checkedAgainst = (statuses: PluginUpdateStatus[], plugins: PluginView[]) => {
  const installed = new Map(plugins.map((p) => [p.id, p.revision]));
  return Object.fromEntries(
    statuses.flatMap((s) => {
      const revision = installed.get(s.id);
      return revision === undefined ? [] : [[s.id, { ...s, installed: revision }] as const];
    }),
  );
};

const announceChange = () => window.dispatchEvent(new Event(PLUGIN_UPDATES_CHANGED));

const installedKeyOf = (plugins: PluginView[] | undefined) => plugins?.map((p) => `${p.id}:${p.revision}`).join();

/** On-demand update checks and the preview, review and apply flow. */
export function usePluginUpdates(
  plugins: PluginView[] | undefined,
  setError: (e: string | null) => void,
  startJob: (job: PluginJobRef) => void,
) {
  const [lastCheck, setLastCheck] = useState<{ at: number | null; updates: Record<string, CheckedUpdate> } | null>(
    null,
  );
  const updates = lastCheck?.updates ?? {};
  const [checking, setChecking] = useState(false);
  const [updatingId, setUpdatingId] = useState<string | null>(null);
  const [review, setReview] = useState<UpdateReview | null>(null);
  const [busy, setBusy] = useState(false);
  const [reviewError, setReviewError] = useState<string | null>(null);

  // The Daemon's check, read again whenever what is installed or the Daemon changes. A check made here is newer.
  const manualChecks = useRef(0);
  // Moved on by a new installation and by a lost or changed Daemon: older answers no longer apply.
  const subject = useRef(0);
  const [rereads, setRereads] = useState(0);
  const installedKey = installedKeyOf(plugins);
  useLayoutEffect(() => {
    subject.current += 1;
  }, [installedKey]);
  useEffect(() => {
    const forget = () => {
      subject.current += 1;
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
      offDown();
      offChanged();
    };
  }, []);
  useEffect(() => {
    if (!plugins) return;
    let cancelled = false;
    const generation = manualChecks.current;
    const asked = subject.current;
    void fetchCachedPluginUpdates().then((res) => {
      if (cancelled || generation !== manualChecks.current || asked !== subject.current) return;
      announceChange();
      const at = res?.checked_at ? Date.parse(res.checked_at) : null;
      setLastCheck(res ? { at, updates: checkedAgainst(res.updates, plugins) } : null);
    });
    return () => {
      cancelled = true;
    };
    // `installedKey` is what `plugins` changes that matters here.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [installedKey, rereads]);

  const clearBadge = (id: string) =>
    setLastCheck((last) => {
      if (!last?.updates[id]) return last;
      const next = { ...last, updates: { ...last.updates } };
      delete next.updates[id];
      return next;
    });

  /** `plugins` is the list the check ran against. */
  const check = async (plugins: PluginView[]) => {
    const asked = subject.current;
    setChecking(true);
    setError(null);
    try {
      const res = await fetchPluginUpdates();
      // The last check that worked still stands.
      if (res.kind !== "ok") return setError(res.message);
      // Another tab's later check may already be in the shared cache.
      const shared = res.saved && asked === subject.current ? await fetchCachedPluginUpdates() : null;
      if (asked !== subject.current) {
        // Too late to show as it is: read what the Daemon holds now.
        setRereads((n) => n + 1);
        if (!res.saved || res.updates.some((u) => u.error)) {
          setError("Plugins or the Daemon changed during the check. Check again.");
        }
        return;
      }
      const byId = new Map(shared?.updates.map((u) => [u.id, u]));
      const at = Date.now();
      manualChecks.current += 1;
      setLastCheck((last) => {
        // A failed attempt keeps the known badge, saved or only on screen, and still says it failed.
        const merged = res.updates.map((u) => {
          const saved = byId.get(u.id);
          if (!u.error) return saved ?? u;
          const plugin = plugins.find((p) => p.id === u.id);
          const known = saved ?? (plugin && updateFor(plugin, last?.updates[u.id]));
          return known ? { ...known, error: u.error } : u;
        });
        return { at, updates: checkedAgainst(merged, plugins) };
      });
      announceChange();
    } finally {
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
      announceChange();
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
