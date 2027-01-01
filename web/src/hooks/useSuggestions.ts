import { useCallback, useEffect, useRef, useState } from "react";
import {
  dismissSuggestion,
  fetchSuggestions,
  prepareSuggestion,
  refreshSuggestions,
  restoreSuggestion,
  START_BATCH_MAX,
  startSuggestion,
  startSuggestions,
  trashSession,
  updateSuggestionSource,
  type StartHooksReview,
  type StartOptions,
  type StartResult,
  type SuggestionResult,
} from "../lib/api";
import { useServerDown } from "../lib/connectionState";
import { onSuggestionsChanged } from "../lib/suggestionEvents";
import { memberArgs, withMemberGroups } from "../lib/suggestionFilter";
import { reportError, toastBus } from "../lib/toastBus";
import { STALE_NOTICE, toWizardPrefill } from "../lib/suggestionPrefill";
import type { SuggestionItem, SuggestionsSnapshot } from "../lib/types";
import type { WizardPrefill } from "../components/session-wizard/SessionWizard";

/** A start that failed, kept on its row: what went wrong, what to do, and how to retry. */
export interface StartFailure {
  reason: string;
  hint?: string;
  /** Try again would not help, so only Start with changes is offered. */
  retryable: boolean;
}

type StartKind = Awaited<ReturnType<typeof startSuggestion>>["kind"];

/** A Start paused on the repo's hooks, until the user approves or cancels. */
export interface HooksReview {
  item: SuggestionItem;
  review: StartHooksReview;
  options: StartOptions;
}

const REFRESH_POLL_MS = 2000;
// ponytail: no push channel for suggestions, so an idle view polls; replace with a Daemon event if one lands.
const IDLE_POLL_MS = 60_000;
const UNDO_MS = 10_000;
// Do not retarget an open menu, a pending hook review, or a late result to a replacement draft.
export const suggestionKey = (item: SuggestionItem) =>
  JSON.stringify([item.memberProfile, item.provider_id, item.id, item.memberGroup ? item.trigger : null]);

/**
 * Snapshot plus the mutations both suggestion views share. Every mutation reloads the snapshot.
 * `start` runs the kind's preset on the server and toasts the Session; `startWithChanges` opens
 * the prefilled wizard instead.
 */
export function useSuggestions(
  onPrepare: (prefill: WizardPrefill) => void,
  onOpenSession?: (sessionId: string) => void,
  // A view that renders nothing for a snapshot has no reason to follow a refreshing provider.
  idleFor?: (snapshot: SuggestionsSnapshot) => boolean,
) {
  const offline = useServerDown();
  const [snapshot, setSnapshot] = useState<SuggestionsSnapshot | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadFailed, setLoadFailed] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  // A failed refresh's error, so Try again can tell it from any later notice.
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const [failures, setFailures] = useState<Record<string, StartFailure>>({});
  // Rows being started; the others stay usable meanwhile.
  const [starting, setStarting] = useState<string[]>([]);
  // One review at a time; another row's review waits its turn.
  const [reviews, setReviews] = useState<HooksReview[]>([]);
  // Bumped after every load, success or not, so the refresh poll re-arms itself.
  const [loadTick, setLoadTick] = useState(0);
  const mounted = useRef(true);
  const loadSeq = useRef(0);
  const failed = useRef(false);

  const apply = useCallback((data: SuggestionsSnapshot | null, seq: number) => {
    if (!mounted.current || seq !== loadSeq.current) return;
    if (data) setSnapshot(withMemberGroups(data));
    failed.current = !data;
    setLoadFailed(!data);
    setLoading(false);
  }, []);

  const load = useCallback(async () => {
    const seq = ++loadSeq.current;
    apply(await fetchSuggestions(), seq);
    if (mounted.current) setLoadTick((t) => t + 1);
  }, [apply]);

  // Re-read so later provider results show; while a provider refreshes, follow it closely.
  const following = !!snapshot && !offline && !idleFor?.(snapshot);
  const delay = snapshot?.providers.some((p) => p.refreshing) ? REFRESH_POLL_MS : IDLE_POLL_MS;
  useEffect(() => {
    if (!following) return;
    const timer = setTimeout(() => void load(), delay);
    return () => clearTimeout(timer);
  }, [following, delay, loadTick, load]);

  useEffect(() => {
    mounted.current = true;
    void load();
    return () => {
      mounted.current = false;
    };
  }, [load]);

  useEffect(() => onSuggestionsChanged(() => void load()), [load]);

  // A fetch that failed while disconnected is retried on reconnect.
  useEffect(() => {
    if (!offline && failed.current) void load();
  }, [offline, load]);

  // Runs a mutation, then reloads; a stale item gets a notice instead of a raw error.
  const act = async (key: string, run: () => Promise<SuggestionResult<unknown>>): Promise<boolean> => {
    setBusy(key);
    setNotice(null);
    const result = await run();
    if (!mounted.current) return false;
    if (!result.ok) setNotice(result.stale ? STALE_NOTICE : result.error);
    await load();
    if (mounted.current) setBusy(null);
    return result.ok;
  };

  const refresh = async () => {
    setRefreshing(true);
    setNotice(null);
    const result = await refreshSuggestions();
    if (!mounted.current) return;
    if (!result.ok) setNotice(result.error);
    setRefreshError(result.ok ? null : result.error);
    await load();
    if (mounted.current) setRefreshing(false);
  };

  const clearFailure = (key: string) => setFailures(({ [key]: _gone, ...rest }) => rest);
  const dropReview = (key: string) => setReviews((q) => q.filter((r) => suggestionKey(r.item) !== key));

  // One-click start with the kind's preset. A paused hooks review resumes through `approveHooks`.
  // `batch` keeps a start that needs a choice on its row instead of opening the wizard, and
  // leaves the reload to the caller.
  const start = async (item: SuggestionItem, options: StartOptions = {}, batch = false): Promise<StartKind> => {
    const key = suggestionKey(item);
    setStarting((s) => (s.includes(key) ? s : [...s, key]));
    setNotice(null);
    const result = await startSuggestion(
      item.provider_id,
      item.id,
      item.memberGroup ? { ...options, trigger: item.trigger, expected_profile: item.memberProfile } : options,
    );
    return settle(item, result, options, batch);
  };

  // Shows what the daemon answered for `item`; `start` and `startMany` both end here.
  const settle = async (
    item: SuggestionItem,
    result: StartResult,
    options: StartOptions,
    batch: boolean,
  ): Promise<StartKind> => {
    const key = suggestionKey(item);
    setStarting((s) => s.filter((k) => k !== key));
    if (!mounted.current) {
      // No row to show the reason on any more.
      if (result.kind === "failed") reportError(result.reason);
      else if (result.kind === "error") reportError(result.error);
      if (result.kind !== "started") return result.kind;
    }
    switch (result.kind) {
      case "started": {
        if (mounted.current) {
          clearFailure(key);
          dropReview(key);
        }
        const name = result.title || item.title;
        // Show the row as started now; a second Start before the reload would only get a 409.
        if (mounted.current)
          setSnapshot(
            (snap) =>
              snap && {
                ...snap,
                items: snap.items.map((it) =>
                  suggestionKey(it) === key
                    ? {
                        ...it,
                        started_session: {
                          id: result.sessionId,
                          title: name,
                          status: "Starting",
                          archived: false,
                          created_at: new Date().toISOString(),
                          started_via: "start",
                        },
                      }
                    : it,
                ),
              },
          );
        if (onOpenSession && toastBus.handler?.infoAction)
          toastBus.handler.infoAction(`Started \u201c${name}\u201d`, "Open", () => onOpenSession(result.sessionId));
        else toastBus.handler?.info(`Started \u201c${name}\u201d`);
        break;
      }
      case "hooks_need_trust": {
        const next = { item, review: result.review, options };
        setReviews((q) =>
          q.some((r) => suggestionKey(r.item) === key)
            ? q.map((r) => (suggestionKey(r.item) === key ? next : r))
            : [...q, next],
        );
        return result.kind;
      }
      case "trust_changed":
        // Repeating without approval returns a fresh review.
        dropReview(key);
        return start(item, { ...options, approve_hooks: undefined, review_fingerprint: undefined }, batch);
      case "failed":
        dropReview(key);
        setFailures((f) => ({
          ...f,
          [key]: { reason: result.reason, hint: result.hint, retryable: result.retryable },
        }));
        break;
      case "no_project":
        if (batch) {
          setFailures((f) => ({
            ...f,
            [key]: {
              reason: "Its repo is not linked to a Project yet.",
              hint: "Use Start in\u2026 or Start with changes.",
              retryable: true,
            },
          }));
          break;
        }
        // Nothing to link to without a choice, so the wizard's project picker takes over.
        await startWithChanges(item);
        return result.kind;
      case "stale":
        dropReview(key);
        setNotice(STALE_NOTICE);
        break;
      case "error":
        dropReview(key);
        setNotice(result.error);
        break;
      // Another start won the link: the reload turns the row into Open.
      case "already_started":
        dropReview(key);
        break;
    }
    if (!batch) await load();
    return result.kind;
  };

  // Starts the items through the daemon's batch start. A failure does not stop the rest;
  // a hooks review waits in the queue for its turn.
  const startMany = async (items: SuggestionItem[]) => {
    const keys = items.map(suggestionKey);
    setStarting((s) => [...s, ...keys.filter((k) => !s.includes(k))]);
    setNotice(null);
    const results: StartResult[] = [];
    const profile = items.find((item) => item.memberGroup)?.memberProfile;
    for (let i = 0; i < items.length; i += START_BATCH_MAX) {
      const chunk = items
        .slice(i, i + START_BATCH_MAX)
        .map(({ provider_id, id, memberGroup, trigger }) =>
          memberGroup ? { provider_id, id, trigger } : { provider_id, id },
        );
      results.push(...(await (profile ? startSuggestions(chunk, profile) : startSuggestions(chunk))));
    }
    const tally = { started: 0, review: 0, attention: 0 };
    for (const [i, item] of items.entries()) {
      const kind = await settle(item, results[i]!, {}, true);
      if (kind === "started" || kind === "already_started") tally.started++;
      else if (kind === "hooks_need_trust") tally.review++;
      else tally.attention++;
    }
    if (mounted.current) await load();
    const parts = [
      tally.started && `started ${tally.started}`,
      tally.review && `${tally.review} waiting for a hooks review`,
      tally.attention && `${tally.attention} could not start (see the rows)`,
    ].filter(Boolean);
    toastBus.handler?.info(`${parts.join(", ").replace(/^./, (c) => c.toUpperCase())}.`);
    return tally;
  };

  // The suggestion stays linked to a live Session, so the blocked one goes to Trash before a fresh Start.
  const retryBlocked = async (item: SuggestionItem) => {
    if (item.started_session && !(await trashSession(item.started_session.id))) {
      setNotice("Couldn't move that Session to Trash.");
      return;
    }
    await start(item);
  };

  const hooksReview = reviews[0] ?? null;
  const approveHooks = async () => {
    if (!hooksReview) return;
    const { item, review, options } = hooksReview;
    dropReview(suggestionKey(item));
    await start(item, { ...options, approve_hooks: true, review_fingerprint: review.review_fingerprint });
  };

  // Opens the New session dialog with the kind's preset filled in. `another` starts a further
  // Session without claiming the suggestion's link.
  const startWithChanges = async (item: SuggestionItem, another = false) => {
    const key = suggestionKey(item);
    setBusy(key);
    setNotice(null);
    const result = await prepareSuggestion(...memberArgs(item));
    if (!mounted.current) return;
    if (result.ok) {
      const failure = failures[key];
      clearFailure(key);
      const provider = snapshot?.providers.find((p) => p.id === item.provider_id);
      const label = provider?.name ?? item.provider_id;
      const kindLabel = provider?.sources.find((src) => src.criterion === item.criterion)?.label;
      const link = another ? undefined : { provider_id: item.provider_id, id: item.id, profile: item.memberProfile };
      setBusy(null);
      onPrepare(
        toWizardPrefill(
          result.data,
          {
            label,
            title: item.title,
            url: item.source_url,
            kindLabel,
            text: item.preview || undefined,
            failure: failure && { reason: failure.reason, hint: failure.hint },
          },
          { providerId: item.provider_id, criterion: item.criterion },
          link,
          link && item.memberGroup ? item.trigger : undefined,
        ),
      );
      return;
    }
    // A stale item is explained by the reload; any other failure stays on its row.
    if (result.stale) setNotice(STALE_NOTICE);
    else setFailures((f) => ({ ...f, [key]: { reason: result.error, retryable: false } }));
    await load();
    if (mounted.current) setBusy(null);
  };

  return {
    snapshot,
    loading,
    loadFailed,
    refreshing,
    busy,
    starting,
    notice,
    refreshFailed: notice !== null && notice === refreshError,
    failures,
    offline,
    hooksReview,
    load,
    act,
    refresh,
    start,
    startMany,
    startWithChanges,
    approveHooks,
    retryBlocked,
    cancelHooks: () => setReviews((q) => q.slice(1)),
  };
}

/** Dismiss that can be undone for 10 s; `act` is the one from {@link useSuggestions}. */
export function useDismissUndo(act: (key: string, run: () => Promise<SuggestionResult<unknown>>) => Promise<boolean>) {
  const [undo, setUndo] = useState<SuggestionItem | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);
  useEffect(() => () => clearTimeout(timer.current), []);

  /** Hides only the occurrence published now, so the item returns on its next trigger. */
  const dismiss = async (item: SuggestionItem, dismissed: boolean, scope: "item" | "trigger" = "trigger") => {
    const ok = await act(suggestionKey(item), () =>
      dismissed
        ? dismissSuggestion(
            item.provider_id,
            item.id,
            scope,
            scope === "trigger" || item.memberGroup ? item.trigger : undefined,
            ...(item.memberGroup ? [item.memberProfile] : []),
          )
        : restoreSuggestion(...memberArgs(item)),
    );
    if (!ok) return;
    clearTimeout(timer.current);
    if (dismissed) {
      setUndo(scope === "item" ? { ...item, dismissal: "item" } : item);
      timer.current = setTimeout(() => setUndo(null), UNDO_MS);
    } else {
      setUndo(null);
    }
  };
  const dismissForever = (item: SuggestionItem) => dismiss(item, true, "item");
  // Turns the item's kind off, or back on for the bar's Undo.
  const stop = (item: SuggestionItem, enabled = false) =>
    act(`stop:${suggestionKey(item)}`, () => updateSuggestionSource(item.provider_id, item.criterion, enabled));
  return { undo, dismiss, dismissForever, stop };
}
