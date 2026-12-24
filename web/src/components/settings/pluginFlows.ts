import { useCallback, useEffect, useRef, useState } from "react";

import {
  applyPluginUpdate,
  discoverPlugins,
  dismissPluginUpdate,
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
  type PluginView,
} from "../../lib/api";
import { reportInfo } from "../../lib/toastBus";
import { loadUpdateCheck, saveUpdateCheck, startUpdateCheck } from "./installedPlugins";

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

/** On-demand update checks and the preview, review and apply flow. */
export function usePluginUpdates(setError: (e: string | null) => void, startJob: (job: PluginJobRef) => void) {
  const [lastCheck, setLastCheck] = useState(loadUpdateCheck);
  const updates = lastCheck?.updates ?? {};
  const [checking, setChecking] = useState(false);
  const [updatingId, setUpdatingId] = useState<string | null>(null);
  const [review, setReview] = useState<UpdateReview | null>(null);
  const [busy, setBusy] = useState(false);
  const [reviewError, setReviewError] = useState<string | null>(null);

  const clearBadge = (id: string) =>
    setLastCheck((last) => {
      if (!last?.updates[id]) return last;
      const next = { ...last, updates: { ...last.updates } };
      delete next.updates[id];
      saveUpdateCheck(next);
      return next;
    });

  /** `plugins` is the list the check ran against, so a later reinstall or update retires its result. */
  const check = async (plugins: PluginView[]) => {
    const seq = startUpdateCheck();
    setChecking(true);
    setError(null);
    try {
      const res = await fetchPluginUpdates();
      if (res.kind === "ok") {
        // A check started later, in this tab or another, has already saved its result; keep it.
        const stored = loadUpdateCheck();
        if (stored && (stored.seq ?? 0) > seq) {
          setLastCheck(stored);
          return;
        }
        const installed = new Map(plugins.map((p) => [p.id, p.revision]));
        const updates = res.updates.flatMap((s) => {
          const revision = installed.get(s.id);
          return revision === undefined ? [] : [[s.id, { ...s, installed: revision }] as const];
        });
        const next = { at: Date.now(), seq, updates: Object.fromEntries(updates) };
        setLastCheck(next);
        saveUpdateCheck(next);
      } else {
        // The last check that worked still stands.
        setError(res.message);
      }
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
      const res = await dismissPluginUpdate(review.plugin.id, review.consent!.fingerprint);
      if (res.kind !== "ok") return setReviewError(res.message);
      clearBadge(review.plugin.id);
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
