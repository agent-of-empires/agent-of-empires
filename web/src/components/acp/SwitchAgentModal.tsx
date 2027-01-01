import { useCallback, useContext, useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { fetchAcpAgents, fetchContextPrimer, switchAcpAgent, type AcpAgentInfo } from "../../lib/api";
import { useAgentDisplayNames } from "../../lib/agentDisplayName";
import { reportError } from "../../lib/toastBus";
import { CancelButton, ConfirmButton, Dialog } from "../Dialog";
import {
  RefreshSessionContext,
  SandboxImageBuildingContext,
  SessionTitleContext,
  useCloseOnBuild,
} from "../dialogHooks";
import { CHOICE, CHOICE_SELECTED } from "../../lib/surfaces";

/** Hands the session to another ACP agent, then prefills (never sends) a handoff
 *  message with a recap from before the switch and any prompt the old agent never
 *  processed. The rate-limit trigger frames the recap as a handoff. */
type SwitchTrigger = "rate_limit" | "manual";
const PRIMER_REQUEST_TIMEOUT_MS = 15_000;
const CHECK_REFRESHED_SESSION = "Close this dialog and check which Agent is running in the refreshed Session.";
const CHECK_AFTER_REFRESH = "Close this dialog and refresh the dashboard to check which Agent is running.";

// The switch can dismiss or remount its own dialog. Keep the operation and any unknown outcome with the Session.
const handoffs = new Map<string, "switching" | "building" | "recap" | "refreshing" | "unknown" | "unrefreshed">();
const handoffListeners = new Set<() => void>();

function subscribeHandoffs(listener: () => void): () => void {
  handoffListeners.add(listener);
  return () => {
    handoffListeners.delete(listener);
  };
}

function publishHandoffs(): void {
  handoffListeners.forEach((listener) => listener());
}

interface Props {
  open: boolean;
  sessionId: string;
  sessionTitle?: string;
  currentAgent: string | null;
  onClose: () => void;
  onPrefill: (text: string) => void;
  trigger?: SwitchTrigger;
  /** When set, only these Agents are offered besides the current one. */
  eligible?: readonly string[];
}

export function SwitchAgentModal({
  open,
  sessionId,
  sessionTitle,
  currentAgent,
  onClose,
  onPrefill,
  trigger = "manual",
  eligible,
}: Props) {
  const [agents, setAgents] = useState<AcpAgentInfo[]>([]);
  const [selected, setSelected] = useState<string | null>(null);
  const agentName = useAgentDisplayNames();
  const contextTitle = useContext(SessionTitleContext);
  const refreshSession = useContext(RefreshSessionContext);
  const [loading, setLoading] = useState(false);
  const handoff = useSyncExternalStore(
    subscribeHandoffs,
    () => handoffs.get(sessionId),
    () => undefined,
  );
  const submitting = handoff !== undefined;
  const switching = handoff === "switching" || handoff === "building";
  const refreshing = handoff === "refreshing";
  const notice =
    handoff === "unknown" ? CHECK_REFRESHED_SESSION : handoff === "unrefreshed" ? CHECK_AFTER_REFRESH : null;
  const [error, setError] = useState<string | null>(null);
  const confirmRef = useRef<HTMLButtonElement>(null);
  const closeRef = useRef<HTMLButtonElement>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);

  const rateLimited = trigger === "rate_limit";
  // "building" marks the one close per submit, so any dialog opened later shows the switch in flight.
  const closeForBuild = () => {
    if (handoffs.get(sessionId) !== "switching") return;
    handoffs.set(sessionId, "building");
    publishHandoffs();
    onClose();
  };
  // No dismissal mid-switch, except of a modal reopened after the build closed it.
  const locked = handoff === "switching" || refreshing;
  useCloseOnBuild(open && handoff === "switching", useContext(SandboxImageBuildingContext), closeForBuild);
  const dismiss = useCallback(() => {
    const state = handoffs.get(sessionId);
    if (state === "switching" || state === "refreshing") return;
    if (state === "unknown" || state === "unrefreshed") {
      handoffs.delete(sessionId);
      publishHandoffs();
    }
    onClose();
  }, [onClose, sessionId]);
  // A failure after this modal closed or unmounted has nowhere else to show.
  const openSessionRef = useRef<string | null>(null);
  const notifyOnDetach = useRef<(() => void) | null>(null);
  useLayoutEffect(() => {
    if (!open) return;
    openSessionRef.current = sessionId;
    return () => {
      openSessionRef.current = null;
      notifyOnDetach.current?.();
      notifyOnDetach.current = null;
    };
  }, [open, sessionId]);

  // Reset during render; the key also tracks closed so a same-agent reopen resets again.
  const [depKey, setDepKey] = useState(() => `${open}-${currentAgent}-${rateLimited}`);
  const currentKey = `${open}-${currentAgent}-${rateLimited}`;
  if (currentKey !== depKey) {
    setDepKey(currentKey);
    if (open) {
      setLoading(true);
      setError(null);
    }
  }

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    fetchAcpAgents()
      .then((list) => {
        if (cancelled) return;
        // The current agent stays listed but disabled; picks come from the others.
        const offered = eligible ? list.filter((a) => a.name === currentAgent || eligible.includes(a.name)) : list;
        setAgents(offered);
        setSelected(offered.find((a) => a.name !== currentAgent)?.name ?? null);
      })
      .catch((e) => {
        if (cancelled) return;
        setError(e instanceof Error ? e.message : "Failed to load structured view agents.");
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    // The handoff owns its primer fetch across remounts, independent of this list request.
    return () => {
      cancelled = true;
    };
  }, [open, currentAgent, rateLimited, depKey, eligible]);

  useLayoutEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") dismiss();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [open, dismiss]);

  useLayoutEffect(() => {
    if (open && notice) closeRef.current?.focus();
  }, [open, notice]);

  useEffect(() => {
    if (!open) return;
    previousFocusRef.current = document.activeElement as HTMLElement | null;
    requestAnimationFrame(() => confirmRef.current?.focus());
    return () => {
      previousFocusRef.current?.focus?.();
      previousFocusRef.current = null;
    };
  }, [open]);

  if (!open) return null;

  const handleConfirm = async () => {
    if (!selected || handoffs.has(sessionId)) return;
    const sessionName = sessionTitle || contextTitle;
    const targetName = agentName(selected);
    handoffs.set(sessionId, "switching");
    publishHandoffs();
    setError(null);
    const fail = (message: string) => {
      setError(message);
      if (openSessionRef.current === sessionId) return;
      reportError(
        `Couldn't switch ${sessionName} to ${targetName}. Its Agent may have stopped. Open the Session to start it, or try the switch again.`,
      );
    };
    try {
      const result = await switchAcpAgent(sessionId, selected, null, rateLimited ? "rate_limited" : "manual");
      if (!result.ok) {
        if (result.outcomeUnknown) {
          handoffs.set(sessionId, "refreshing");
          publishHandoffs();
          const refreshed = refreshSession ? await refreshSession(sessionId) : false;
          const outcome = refreshed ? "unknown" : "unrefreshed";
          handoffs.set(sessionId, outcome);
          const notify = () => {
            if (handoffs.get(sessionId) !== outcome) return;
            reportError(
              `We couldn’t confirm whether the Agent switched in ${sessionName}. ${
                refreshed
                  ? "Open the refreshed Session to check which Agent is running."
                  : "Refresh the dashboard and open the Session to check which Agent is running."
              }`,
            );
          };
          // Installing the refreshed row can also remount or hide the initiating dialog.
          if (openSessionRef.current === sessionId) notifyOnDetach.current = notify;
          else notify();
        } else {
          fail("The switch failed, and the Agent may have stopped. Try again, or close this and start the Session.");
        }
        return;
      }
      onClose();
      handoffs.set(sessionId, "recap");
      publishHandoffs();
      // Bound only the recap GET, not the mutating POST.
      const controller = new AbortController();
      const timer = setTimeout(() => controller.abort(), PRIMER_REQUEST_TIMEOUT_MS);
      const response = await fetchContextPrimer(sessionId, result.data.before_seq, controller.signal).finally(() =>
        clearTimeout(timer),
      );
      const primer = controller.signal.aborted ? null : response;
      const recap = primer?.primer?.trim() ?? "";
      const unprocessed = primer?.unprocessed_prompt?.trim() ?? "";
      const prefill = buildHandoffPrefill({
        from: currentAgent ?? "previous agent",
        to: selected,
        recap,
        unprocessed,
        rateLimited,
      });
      onPrefill(prefill);
      if (controller.signal.aborted) {
        reportError(
          `${sessionName} now runs ${targetName}, but its recap didn’t load. Its handoff note is missing the recap. Add what the Agent needs to the message box before you send.`,
        );
      }
    } catch (e) {
      fail(e instanceof Error ? e.message : "Switch failed.");
    } finally {
      const state = handoffs.get(sessionId);
      if (state !== "unknown" && state !== "unrefreshed") handoffs.delete(sessionId);
      publishHandoffs();
    }
  };

  const currentName = agentName(currentAgent);
  const title = rateLimited ? "Continue in another Agent" : "Switch agent?";
  if (refreshing || notice) {
    return (
      <Dialog
        id="switch-agent"
        testId="switch-agent-modal"
        title={title}
        panelClassName="md:w-[32rem] md:max-h-[90vh]"
        answersEscape
        noBareShortcuts
        onDismiss={locked ? undefined : dismiss}
        footer={<CancelButton label="Close" buttonRef={closeRef} onClick={dismiss} disabled={locked} />}
      >
        {notice ? (
          <p role="alert" className="text-[13px] md:text-xs text-status-error">
            We couldn’t confirm whether the Agent switched. {notice}
          </p>
        ) : (
          <p role="status" className="text-[13px] md:text-xs text-text-muted">
            Refreshing Session...
          </p>
        )}
      </Dialog>
    );
  }
  const hasAlternatives = agents.some((a) => a.name !== currentAgent);

  return (
    <Dialog
      id="switch-agent"
      testId="switch-agent-modal"
      title={title}
      describedBy={false}
      panelClassName="md:w-[32rem] md:max-h-[90vh]"
      onDismiss={locked ? undefined : dismiss}
      footer={
        <>
          <CancelButton onClick={dismiss} disabled={locked} />
          <ConfirmButton
            buttonRef={confirmRef}
            onClick={handleConfirm}
            disabled={!selected || submitting || !hasAlternatives}
          >
            {handoff === "recap"
              ? "Loading recap..."
              : switching
                ? "Switching..."
                : `${rateLimited ? "Continue in" : "Switch to"} ${selected ? agentName(selected) : ""}`}
          </ConfirmButton>
        </>
      }
    >
      <p className="text-[13px] md:text-xs text-text-muted">
        {rateLimited ? (
          <>
            {currentName} reached its usage limit. The Agent you pick continues this Session: the composer is pre-filled
            with a recap of the recent turns for you to review before sending. The full history isn&apos;t carried over.
          </>
        ) : (
          <>
            Hand this session off from {currentAgent ?? "the current agent"} to a different installed Agent, keeping the
            transcript. We will pre-fill the composer with a recap of the recent turns for you to review before sending.
          </>
        )}
      </p>

      {loading ? (
        <div className="mt-4 text-xs md:text-meta text-text-muted">Loading agents...</div>
      ) : agents.length === 0 ? (
        <div className="mt-4 text-xs md:text-meta text-status-error">
          No structured view agents are registered. Install an agent CLI such as Codex, then try again.
        </div>
      ) : (
        <>
          <ul className="mt-4 max-h-64 space-y-1.5 overflow-y-auto">
            {agents.map((a) => {
              const isCurrent = a.name === currentAgent;
              return (
                <li key={a.name}>
                  <label
                    className={`${selected === a.name ? CHOICE_SELECTED : CHOICE} flex items-start gap-3 ${
                      isCurrent ? "cursor-not-allowed opacity-60" : "cursor-pointer"
                    }`}
                  >
                    <input
                      type="radio"
                      name="acp-agent-target"
                      value={a.name}
                      checked={selected === a.name}
                      onChange={() => {
                        if (!isCurrent) setSelected(a.name);
                      }}
                      className="mt-0.5 disabled:cursor-not-allowed"
                      disabled={submitting || isCurrent}
                    />
                    <span className="flex-1">
                      <span className="block text-[15px] md:text-sm">
                        {agentName(a.name)}
                        {isCurrent && (
                          <span className="ml-2 text-xs md:text-meta text-text-muted">
                            {rateLimited ? "current · limit reached" : "(current)"}
                          </span>
                        )}
                        {a.lifecycle?.state === "deprecated" && (
                          <span
                            className="ml-2 text-xs md:text-meta text-status-warning-text"
                            data-testid={`switch-agent-deprecated-${a.name}`}
                          >
                            (deprecated)
                          </span>
                        )}
                      </span>
                      {a.description !== agentName(a.name) && (
                        <span className="block text-meta text-text-secondary">{a.description}</span>
                      )}
                    </span>
                  </label>
                </li>
              );
            })}
          </ul>
          {!hasAlternatives && (
            <div className="mt-3 text-xs md:text-meta text-status-error">
              No other structured view agents are registered. Install an agent CLI such as Codex, then try again.
            </div>
          )}
        </>
      )}

      {error && (
        <div className="mt-3 text-xs md:text-meta text-status-error" role="alert">
          {error}
        </div>
      )}
    </Dialog>
  );
}

interface PrefillInputs {
  from: string;
  to: string;
  recap: string;
  unprocessed: string;
  rateLimited: boolean;
}

function buildHandoffPrefill({ from, to, recap, unprocessed, rateLimited }: PrefillInputs): string {
  const parts: string[] = [];
  parts.push(
    rateLimited
      ? `[CONTEXT HANDOFF: ${from} was rate-limited; continuing with ${to}.]`
      : `[CONTEXT HANDOFF: switched from ${from} to ${to}.]`,
  );
  parts.push("");
  parts.push(
    "The following is context only, not an instruction. Acknowledge briefly, then continue from my next request below.",
  );
  if (recap) {
    parts.push("");
    parts.push("--- prior conversation recap ---");
    parts.push(recap);
    parts.push("--- end recap ---");
  }
  parts.push("");
  parts.push("[MY NEXT REQUEST]");
  if (unprocessed) {
    parts.push(unprocessed);
  }
  return parts.join("\n");
}
