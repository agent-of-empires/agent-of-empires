import { useLayoutEffect, useState } from "react";
import type { SessionResponse } from "../lib/types";
import { useReportFeatureOnce } from "../hooks/useReportFeatureOnce";
import { liveSession } from "../lib/suggestionPlan";
import { suggestionCards } from "../lib/suggestionFilter";
import { isPluginProvider } from "../lib/suggestionProviders";
import { SuggestionsAgentGuide } from "./SuggestionsAgentGuide";
import { StartedPromptNote } from "./PromptBlockedNote";
import { useAgentNames } from "../hooks/useAgentNames";
import { useSuggestionPresets } from "../hooks/useSuggestionPresets";
import { SuggestionItemActions } from "./SuggestionItemActions";
import { SuggestionHooksReview } from "./SuggestionHooksReview";
import { suggestionKey, useDismissUndo, useSuggestions } from "../hooks/useSuggestions";
import { useIsWideViewport } from "../hooks/useIsWideViewport";
import {
  SUGGESTION_NOTE_CLASS,
  SuggestionRow,
  SuggestionStatusNotes,
  SuggestionsOffNote,
  UndoBar,
} from "./SuggestionRow";
import type { WizardPrefill } from "./session-wizard/SessionWizard";
import { BUTTON_INLINE } from "../lib/surfaces";

interface Props {
  readOnly?: boolean;
  /** Read-only because of CityHall mode, which the copy says. */
  cityhall?: boolean;
  onPrepare: (prefill: WizardPrefill) => void;
  onEditPreset?: (providerId: string, criterion: string) => void;
  canLink?: boolean;
  onViewAll: () => void;
  onOpenSession: (sessionId: string) => void;
  /** Live sessions, so a started row follows its Session's state. */
  sessions?: SessionResponse[];
  /** The setup sheet just finished and removed the control that had focus; the heading takes it. */
  focusHeading?: boolean;
  /** Told whether the section shows at least one suggestion; null until the first load answers. */
  onShowsItems?: (showsItems: boolean | null) => void;
}

const focusOnMount = (el: HTMLElement | null) => el?.focus();

export function DashboardSuggestions({
  readOnly = false,
  cityhall = false,
  onPrepare,
  onEditPreset,
  canLink = true,
  onViewAll,
  onOpenSession,
  sessions,
  focusHeading = false,
  onShowsItems,
}: Props) {
  const wide = useIsWideViewport();
  const [shown, setShown] = useState(false);
  // Nothing to show: no provider installed, or the homepage section is off, so a
  // hidden dashboard tab has no reason to keep re-reading the snapshot.
  const ctrl = useSuggestions(onPrepare, onOpenSession, (s) => s.providers.length === 0 || !s.prefs.homepage);
  const { snapshot, loading, loadFailed, busy, refreshing, notice, refreshFailed, failures, offline, act, refresh } =
    ctrl;
  const agentName = useAgentNames();
  const presetOf = useSuggestionPresets();
  const { undo, dismiss, dismissForever, stop } = useDismissUndo(act);
  useReportFeatureOnce(
    "suggest_from_home",
    Boolean(snapshot?.prefs.homepage && snapshot.items.some((item) => !item.dismissed)),
  );

  // Offline, the disconnect banner already explains a missing snapshot.
  const loadError = !snapshot && loadFailed && !offline;
  const listed = !!snapshot && snapshot.providers.length > 0 && snapshot.prefs.homepage;
  const failing =
    !!notice || loadFailed || refreshFailed || !!snapshot?.providers.some((p) => p.enabled && p.status === "error");
  // A new install has nothing to suggest yet, so the section waits for its first item, unless setup just finished
  // and its heading takes the focus, or a failure explains why the list is empty. Once shown it stays, so an
  // emptied list never pulls focus out from under View all or Refresh.
  const qualifies = loadError || (listed && (snapshot.items.length > 0 || focusHeading || failing));
  if (qualifies && !shown) setShown(true);
  // A listed snapshot with an item always qualifies, so the section is rendering it.
  const showsItems = loading ? null : listed && snapshot.items.some((item) => !item.dismissed);
  useLayoutEffect(() => {
    onShowsItems?.(showsItems);
    return () => onShowsItems?.(false);
  }, [onShowsItems, showsItems]);

  if (loadError) {
    return (
      <section className="mb-4 mt-3 w-full max-w-2xl" aria-label="Suggested sessions">
        <p role="alert" className="px-1 text-xs md:text-meta text-status-error">
          Could not load suggestions.{" "}
          <button type="button" onClick={() => void ctrl.load()} className={BUTTON_INLINE}>
            Try again
          </button>
        </p>
      </section>
    );
  }
  if (!listed || !(qualifies || shown)) return null;

  const active = suggestionCards(snapshot.items.filter((item) => !item.dismissed));
  const rows = active.slice(0, wide ? 3 : 2);
  // A provider that is off is never asked, so it stays "pending" forever.
  const on = snapshot.providers.filter((p) => p.enabled);
  const pending = on.filter((p) => p.status === "pending");
  const errored = on.filter((p) => p.status === "error");
  const kindOf = (item: { provider_id: string; criterion: string }) =>
    snapshot.providers
      .find((p) => p.id === item.provider_id)
      ?.sources.find((src) => src.criterion === item.criterion)
      ?.label.toLowerCase();
  const alert = notice ?? (loadFailed ? "Could not load suggestions." : null);

  return (
    <section className="mb-4 mt-3 w-full max-w-2xl" aria-labelledby="suggested-sessions-heading">
      <div className="mb-2 flex items-center justify-between px-1">
        <h2
          id="suggested-sessions-heading"
          tabIndex={-1}
          ref={focusHeading ? focusOnMount : undefined}
          className="text-[11px] md:text-meta font-mono uppercase tracking-[0.16em] text-text-muted outline-none"
        >
          Suggested sessions
        </h2>
        <a
          href="/suggestions"
          onClick={(e) => {
            if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
            e.preventDefault();
            onViewAll();
          }}
          className={BUTTON_INLINE}
        >
          {active.length > 0 ? `View all (${active.length})` : "View all"}
        </a>
      </div>
      <ul className="rounded-lg border border-surface-700/40 bg-surface-900">
        {rows.map(({ anchor: item, others }) => (
          <SuggestionRow
            key={suggestionKey(item)}
            title={item.title}
            sourceRef={snapshot.prefs.show_source_ref ? item.source_ref : undefined}
            sourceUrl={item.source_url}
            providerName={snapshot.providers.find((p) => p.id === item.provider_id)?.name ?? item.provider_id}
            reason={item.reason}
            author={item.author}
            project={item.resolved_project?.name ?? item.project}
            session={liveSession(item.started_session, sessions)}
            stale={item.stale}
            failure={failures[suggestionKey(item)]}
            note={
              <>
                {item.memberGroup && (
                  <button type="button" onClick={onViewAll} className={BUTTON_INLINE}>
                    {others.length ? "View " + (others.length + 1) + " related" : "View suggestions"} · Manual start
                  </button>
                )}
                <StartedPromptNote
                  session={liveSession(item.started_session, sessions)}
                  onTryAgain={() => ctrl.retryBlocked(item)}
                  disabled={readOnly || offline}
                />
              </>
            }
            actions={
              <SuggestionItemActions
                item={item}
                snapshot={snapshot}
                ctrl={ctrl}
                readOnly={readOnly}
                cityhall={cityhall}
                agentName={agentName}
                presetOf={presetOf}
                onOpenSession={onOpenSession}
                onToggleDismiss={() => void dismiss(item, true)}
                onEditPreset={onEditPreset}
                canLink={canLink}
              />
            }
          />
        ))}
        {rows.length === 0 && pending.length > 0 && (
          <li className={SUGGESTION_NOTE_CLASS}>
            <span aria-hidden="true" className="font-mono text-brand-500">
              ⠙
            </span>{" "}
            Getting your first suggestions from {pending.map((p) => p.name).join(", ")}…
          </li>
        )}
        {errored.map((p) => (
          <li key={p.id} className={`${SUGGESTION_NOTE_CLASS} text-status-error`}>
            {p.name} · couldn&apos;t refresh, {p.error ?? "provider error"}
          </li>
        ))}
        {on.length === 0 && (
          <SuggestionsOffNote
            providers={snapshot.providers}
            readOnly={readOnly}
            disabled={busy !== null || offline}
            act={act}
          />
        )}
        {rows.length === 0 && !snapshot.providers.some(isPluginProvider) && (
          <li className={SUGGESTION_NOTE_CLASS}>
            <SuggestionsAgentGuide />
          </li>
        )}
        {rows.length === 0 && pending.length === 0 && on.some(isPluginProvider) && (
          <li className={SUGGESTION_NOTE_CLASS}>
            {errored.length === 0 && "Nothing to suggest right now. "}
            {!readOnly && !offline && (
              <button
                type="button"
                onClick={() => void refresh()}
                disabled={busy !== null || refreshing}
                className={BUTTON_INLINE}
              >
                Refresh
              </button>
            )}
          </li>
        )}
        <SuggestionStatusNotes readOnly={readOnly} offline={offline} cityhall={cityhall} homepage />
      </ul>
      {alert && (
        <p role="alert" className="mt-2 px-1 text-xs md:text-meta text-status-error">
          {alert}
          {(loadFailed || refreshFailed) && !readOnly && !offline && (
            <>
              {" "}
              <button
                type="button"
                onClick={() => void (loadFailed ? ctrl.load() : refresh())}
                disabled={busy !== null || refreshing}
                className={BUTTON_INLINE}
              >
                Try again
              </button>
            </>
          )}
        </p>
      )}
      <SuggestionHooksReview ctrl={ctrl} />
      {undo && (
        <UndoBar
          // A new dismissal gets a fresh bar, not the last one's Stop state.
          key={suggestionKey(undo)}
          title={undo.title}
          disabled={busy !== null || readOnly || offline}
          onUndo={() => void dismiss(undo, false)}
          onDismissForever={() => void dismissForever(undo)}
          permanent={undo.dismissal === "item"}
          stopLabel={kindOf(undo)}
          onStop={() => stop(undo)}
          onResume={() => stop(undo, true)}
        />
      )}
    </section>
  );
}
