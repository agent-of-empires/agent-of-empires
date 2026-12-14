import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import {
  fetchSuggestions,
  refreshSuggestions,
  runSuggestionChecks,
  updateSuggestionPrefs,
  type PluginDiscoveryResult,
} from "../lib/api";
import { sourceLabel } from "../lib/featuredSuggestionSources";
import { reportFeatureUse } from "../lib/featureUse";
import { useReportFeatureOnce } from "../hooks/useReportFeatureOnce";
import { useFocusTrap } from "../hooks/useFocusTrap";
import type { SuggestionSetupCheck, SuggestionsSnapshot } from "../lib/types";
import { PluginInstallConsentModal } from "./settings/PluginInstallConsentModal";
import { PluginJobProgressModal } from "./settings/PluginJobProgressModal";
import { sourceFromCommand, usePluginMarketplace, type PluginJobRef } from "./settings/pluginFlows";
import { BUTTON_INLINE } from "../lib/surfaces";
import { CloseButton } from "./Dialog";

interface Props {
  /** Featured providers that declare `[suggestions]` and are not installed yet. */
  sources: PluginDiscoveryResult[];
  onClose: () => void;
  /** The sheet finished; the homepage section should reload. */
  onFinished: () => void;
  onOpenMarketplace: () => void;
}

type Step = "pick" | "checks" | "done";

const POLL_MS = 2000;
const GHOST = "h-8 rounded-md px-3 text-xs md:text-meta text-text-secondary hover:bg-surface-800 disabled:opacity-50";
const PRIMARY =
  "h-8 rounded-md bg-brand-500 px-3 text-xs md:text-meta font-medium text-black hover:bg-brand-400 disabled:opacity-50";

export function SuggestionsSetupSheet({ sources, onClose, onFinished, onOpenMarketplace }: Props) {
  const [step, setStep] = useState<Step>("pick");
  const [checked, setChecked] = useState(() => new Set(sources.map((s) => s.slug)));
  // Sources still to install; the head is the one being previewed or installed.
  const [queue, setQueue] = useState<string[]>([]);
  const [job, setJob] = useState<PluginJobRef | null>(null);
  // Plugin ids this sheet installed; only these are turned on, not one another client installed meanwhile.
  const [installedIds, setInstalledIds] = useState<string[]>([]);
  const approvedId = useRef<string | null>(null);
  // The install dialogs over the sheet are aria-modal too, so the trap leaves Tab to them.
  const dialog = useRef<HTMLDivElement>(null);
  useFocusTrap(() => dialog.current, { restoreFocus: true });
  useEffect(() => dialog.current?.focus(), []);
  const market = usePluginMarketplace(setJob);
  const installing = queue.length > 0;
  const toDone = useCallback(() => setStep("done"), []);

  useReportFeatureOnce("suggest_setup_opened", true);
  const finished = useCallback(() => {
    reportFeatureUse("suggest_setup_finished");
    onFinished();
  }, [onFinished]);
  const finishLater = () => {
    reportFeatureUse("suggest_setup_later");
    onFinished();
  };
  // Once a plugin is installed, closing finishes the sheet so the hint does not offer the same install again.
  const close = step === "pick" ? onClose : finished;

  // Layout effect: a passive effect can run after the failure is already on screen.
  useLayoutEffect(() => {
    if (step === "done") return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !installing) close();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [step, installing, close]);

  const startInstall = () => {
    const picked = sources.filter((s) => checked.has(s.slug)).map((s) => sourceFromCommand(s.install_command));
    const [head] = picked;
    if (!head) return;
    setQueue(picked);
    void market.install(head).then((ok) => ok || setQueue([]));
  };

  const jobClosed = (succeeded: boolean) => {
    const [, next, ...after] = queue;
    setJob(null);
    // A failed install stops the queue and stays on the pick step, so Install can be retried.
    if (!succeeded) {
      setQueue([]);
      return;
    }
    const id = approvedId.current;
    if (id) setInstalledIds((ids) => [...ids, id]);
    // Installed sources leave the selection, so a retry does not install them again.
    const installed = sources.find((s) => sourceFromCommand(s.install_command) === queue[0]);
    if (installed)
      setChecked((current) => {
        const rest = new Set(current);
        rest.delete(installed.slug);
        return rest;
      });
    setQueue(next ? [next, ...after] : []);
    if (next) void market.install(next).then((ok) => ok || setQueue([]));
    else setStep("checks");
  };

  const cancelInstall = () => {
    market.closeConsent();
    setQueue([]);
  };

  const title = step === "done" ? "Suggestions are on" : "Set up suggestions";

  return (
    <div
      ref={dialog}
      tabIndex={-1}
      className="fixed inset-0 z-50 flex items-center justify-center bg-surface-950/80 p-4 outline-none"
      role="dialog"
      aria-modal="true"
      aria-label={title}
      data-testid="suggestions-setup-sheet"
    >
      <div className="max-h-[90vh] w-full max-w-[560px] overflow-auto rounded-lg border border-surface-700 bg-surface-900">
        <div className="flex items-center justify-between border-b border-surface-700/40 px-4 py-3">
          <h2 className="text-[15px] font-semibold text-text-bright">{title}</h2>
          {step !== "done" && <CloseButton onClick={close} disabled={installing} testId="suggestions-setup-close" />}
        </div>
        {step === "pick" && (
          <PickStep
            sources={sources}
            checked={checked}
            setChecked={setChecked}
            busy={installing}
            error={market.error ?? null}
            onInstall={startInstall}
            onCancel={onClose}
            onOpenMarketplace={onOpenMarketplace}
          />
        )}
        {step === "checks" && <ChecksStep ids={installedIds} onDone={toDone} onFinishLater={finishLater} />}
        {step === "done" && (
          <>
            <p className="px-4 py-4 text-sm text-text-secondary">
              You'll see up to 3 on your homepage. Choose a suggestion and start it to keep the work going.
            </p>
            <Footer note="Turn them off any time in Settings › Suggestions.">
              <button type="button" className={PRIMARY} onClick={finished} data-testid="suggestions-setup-show">
                Show suggestions
              </button>
            </Footer>
          </>
        )}
      </div>
      {market.consent && (
        <PluginInstallConsentModal
          consent={market.consent}
          busy={market.installBusy}
          error={market.installError}
          onApprove={() => {
            approvedId.current = market.consent?.id ?? null;
            void market.approveInstall();
          }}
          onClose={cancelInstall}
        />
      )}
      {job && <PluginJobProgressModal jobId={job.id} title={job.title} onClose={jobClosed} />}
    </div>
  );
}

function Footer({ note, children }: { note?: string; children: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-3 border-t border-surface-700/40 px-4 py-3">
      <span className="min-w-0 flex-1 text-meta text-text-secondary">{note}</span>
      <div className="flex w-full items-center justify-end gap-2 md:w-auto">{children}</div>
    </div>
  );
}

function PickStep(p: {
  sources: PluginDiscoveryResult[];
  checked: Set<string>;
  setChecked: (next: Set<string>) => void;
  busy: boolean;
  error: string | null;
  onInstall: () => void;
  onCancel: () => void;
  onOpenMarketplace: () => void;
}) {
  const toggle = (slug: string) => {
    const next = new Set(p.checked);
    if (!next.delete(slug)) next.add(slug);
    p.setChecked(next);
  };
  const count = p.sources.filter((s) => p.checked.has(s.slug)).length;
  return (
    <>
      <p className="px-4 py-3 text-sm text-text-secondary">
        <strong className="font-medium text-text-bright">Where do you keep your work?</strong> AoE suggests Sessions
        from what you pick.
      </p>
      {p.sources.length === 0 && (
        <p className="px-4 pb-3 text-meta text-text-secondary" data-testid="suggestions-setup-empty">
          No featured sources yet. Other sources are in the Marketplace.
        </p>
      )}
      {p.sources.map((s) => {
        const on = p.checked.has(s.slug);
        return (
          <label
            key={s.slug}
            className={`flex min-h-11 cursor-pointer gap-3 px-4 py-3 ${on ? "bg-brand-500/[0.07]" : ""}`}
            data-testid={`suggestions-setup-option-${s.slug}`}
          >
            <input
              type="checkbox"
              checked={on}
              disabled={p.busy}
              onChange={() => toggle(s.slug)}
              className="mt-0.5 size-[18px] accent-brand-500"
            />
            <span className="min-w-0">
              <span className="block text-sm text-text-primary">{sourceLabel(s.slug)}</span>
              {s.description && <span className="block text-xs md:text-meta text-text-muted">{s.description}</span>}
            </span>
          </label>
        );
      })}
      {p.error && (
        <p className="px-4 py-2 text-xs md:text-meta text-status-error-text" data-testid="suggestions-setup-error">
          {p.error}
        </p>
      )}
      <div className="border-t border-surface-700/40 px-4 py-3 text-xs md:text-meta">
        <button
          type="button"
          className={BUTTON_INLINE}
          title="Opens Settings › Plugins › Marketplace. Other sources there, like Linear, are unvetted"
          onClick={p.onOpenMarketplace}
          data-testid="suggestions-setup-marketplace"
        >
          More sources in the Marketplace ›
        </button>
      </div>
      <div className="flex flex-wrap items-center justify-between gap-3 border-t border-surface-700/40 px-4 py-3">
        <span
          className="cursor-help text-xs md:text-meta text-brand-500"
          title="AoE installs the selected plugins so it can read your assigned issues and review requests. Manage them in Settings › Plugins."
        >
          What gets installed?
        </span>
        <div className="flex w-full items-center justify-end gap-2 md:w-auto">
          <button type="button" className={`${GHOST} hidden md:inline-block`} onClick={p.onCancel}>
            Cancel
          </button>
          <button
            type="button"
            className={`${PRIMARY} w-full md:w-auto`}
            disabled={p.busy || count === 0}
            onClick={p.onInstall}
            data-testid="suggestions-setup-install"
          >
            Install {count} plugin{count === 1 ? "" : "s"}
          </button>
        </div>
      </div>
    </>
  );
}

function ChecksStep({ ids, onDone, onFinishLater }: { ids: string[]; onDone: () => void; onFinishLater: () => void }) {
  const [snapshot, setSnapshot] = useState<SuggestionsSnapshot | null>(null);
  const [polling, setPolling] = useState(true);
  const [rechecking, setRechecking] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const [recheckError, setRecheckError] = useState<string | null>(null);
  const [enableError, setEnableError] = useState<string | null>(null);

  // Polls until the first suggestions land or a check fails; Check again restarts it.
  useEffect(() => {
    if (!polling) return;
    let alive = true;
    let switchedOn = false;
    const tick = async () => {
      const all = await fetchSuggestions();
      if (!alive) return;
      if (!all) {
        setLoadFailed(true);
        setPolling(false);
        return;
      }
      const next = { ...all, providers: all.providers.filter((p) => ids.includes(p.id)) };
      setSnapshot(next);
      // Providers start off and are not checked until on.
      const off = next.providers.filter((p) => !p.enabled);
      if (off.length > 0 && !switchedOn) {
        const res = await updateSuggestionPrefs({ provider_enabled: Object.fromEntries(off.map((p) => [p.id, true])) });
        if (!alive) return;
        if (!res.ok) {
          setEnableError(`Couldn't turn on ${off.map((p) => p.name).join(", ")}: ${res.error}`);
          setPolling(false);
          return;
        }
        switchedOn = true;
      }
      if (isReady(next)) onDone();
      else if (checkRows(next).some((c) => c.status === "fail")) setPolling(false);
      else timer = setTimeout(() => void tick(), POLL_MS);
    };
    let timer = setTimeout(() => void tick(), 0);
    return () => {
      alive = false;
      clearTimeout(timer);
    };
  }, [polling, onDone, ids]);

  const checks = snapshot ? checkRows(snapshot) : [];
  const firstFail = checks.findIndex((c) => c.status === "fail");
  const failed = firstFail !== -1;

  const recheck = async () => {
    setRechecking(true);
    setRecheckError(null);
    let result = await runSuggestionChecks();
    if (result.ok && snapshot?.providers.some((p) => p.status === "error")) result = await refreshSuggestions();
    if (!result.ok) setRecheckError(result.error);
    setRechecking(false);
    setPolling(true);
  };

  return (
    <>
      <ul data-testid="suggestions-setup-checks">
        {checks.map((c, i) => {
          const notRun = failed && i > firstFail;
          return (
            <li
              key={c.id}
              className={`flex gap-3 border-b border-surface-700/40 px-4 py-3 ${notRun ? "text-text-dim" : "text-text-primary"}`}
              data-testid={`suggestions-setup-check-${c.id}`}
              data-status={notRun ? "not-run" : c.status}
            >
              <span aria-hidden="true" className={`w-[18px] shrink-0 text-center font-mono ${glyphClass(c.status)}`}>
                {notRun ? "" : glyph(c.status)}
              </span>
              <span className="min-w-0 text-sm">
                {c.label}
                {!notRun && c.detail && <span className="block text-meta text-text-secondary">{c.detail}</span>}
                {!notRun && c.status === "fail" && c.fix && (
                  <span className="block text-meta text-text-secondary">{c.fix}</span>
                )}
              </span>
            </li>
          );
        })}
        {recheckError && (
          <li
            className="px-4 py-3 text-sm text-status-error-text"
            role="alert"
            data-testid="suggestions-setup-recheck-error"
          >
            Check again failed: {recheckError}
          </li>
        )}
        {loadFailed && (
          <li
            className="px-4 py-3 text-sm text-status-error-text"
            role="alert"
            data-testid="suggestions-setup-load-error"
          >
            Could not load suggestions.
          </li>
        )}
        {enableError && (
          <li
            className="px-4 py-3 text-sm text-status-error-text"
            role="alert"
            data-testid="suggestions-setup-enable-error"
          >
            {enableError}
          </li>
        )}
        {!failed && !loadFailed && !enableError && (
          <li className="flex gap-3 px-4 py-3" data-testid="suggestions-setup-waiting">
            <span aria-hidden="true" className="w-[18px] shrink-0 text-center font-mono text-brand-500">
              ⠙
            </span>
            <span className="text-sm text-text-primary">
              {checks.length === 0 ? "Waiting for the plugin to report its checks" : "Getting your first suggestions"}
              <span className="block text-meta text-text-secondary">Usually under a minute.</span>
            </span>
          </li>
        )}
      </ul>
      <Footer
        note={failed ? "The plugin stays installed. You can come back to this in Settings › Suggestions." : undefined}
      >
        <button type="button" className={GHOST} onClick={onFinishLater} data-testid="suggestions-setup-later">
          Finish later
        </button>
        {(loadFailed || enableError) && (
          <button
            type="button"
            className={PRIMARY}
            onClick={() => {
              setLoadFailed(false);
              setEnableError(null);
              setPolling(true);
            }}
            data-testid="suggestions-setup-retry"
          >
            Retry
          </button>
        )}
        {failed && (
          <button
            type="button"
            className={PRIMARY}
            disabled={rechecking}
            onClick={() => void recheck()}
            data-testid="suggestions-setup-recheck"
          >
            Check again
          </button>
        )}
      </Footer>
    </>
  );
}

/** Every provider's reported checks, plus a failed row for a provider whose first fetch errored. */
function checkRows(s: SuggestionsSnapshot): SuggestionSetupCheck[] {
  return s.providers.flatMap((p) => [
    ...(p.checks ?? []),
    ...(p.status === "error"
      ? [
          {
            id: `${p.id}-fetch`,
            label: "Couldn't get your first suggestions",
            status: "fail" as const,
            detail: "",
            fix: p.error ?? "",
          },
        ]
      : []),
  ]);
}

/** Done once a provider is loaded, every one has fetched successfully, and no check failed. */
function isReady(s: SuggestionsSnapshot): boolean {
  return (
    s.providers.length > 0 &&
    s.providers.every((p) => p.enabled && p.status === "ok") &&
    !checkRows(s).some((c) => c.status === "fail")
  );
}

const glyph = (status: "ok" | "warn" | "fail") => (status === "ok" ? "✓" : status === "warn" ? "!" : "✕");
const glyphClass = (status: "ok" | "warn" | "fail") =>
  status === "ok" ? "text-status-running" : status === "warn" ? "text-status-waiting" : "text-status-error-text";
