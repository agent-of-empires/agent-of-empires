import { useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { fetchAcpAgents, fetchContextPrimer, switchAcpAgent, type AcpAgentInfo } from "../../lib/api";
import { useAgentDisplayNames } from "../../lib/agentDisplayName";
import { reportError } from "../../lib/toastBus";
import { CancelButton, ConfirmButton, Dialog } from "../Dialog";
import { CHOICE, CHOICE_SELECTED } from "../../lib/surfaces";

/** Hands the session to another ACP agent, then prefills (never sends) a handoff
 *  message with a recap from before the switch and any prompt the old agent never
 *  processed. The rate-limit trigger frames the recap as a handoff. */
type SwitchTrigger = "rate_limit" | "manual";
const PRIMER_REQUEST_TIMEOUT_MS = 15_000;

// The successful switch can remount its own dialog before the recap arrives.
// Keep its POST and primer one exclusive operation per Session across that remount.
const inFlightHandoffs = new Map<string, "switching" | "recap">();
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
  const [loading, setLoading] = useState(false);
  const handoff = useSyncExternalStore(
    subscribeHandoffs,
    () => inFlightHandoffs.get(sessionId),
    () => undefined,
  );
  const submitting = handoff !== undefined;
  const switching = handoff === "switching";
  const [error, setError] = useState<string | null>(null);
  const confirmRef = useRef<HTMLButtonElement>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);

  const rateLimited = trigger === "rate_limit";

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

  // No dismissal mid-switch, so a half-done handoff can finish.
  useLayoutEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !switching) onClose();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [open, switching, onClose]);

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
    if (!selected || inFlightHandoffs.has(sessionId)) return;
    const sessionName = sessionTitle || sessionId;
    const targetName = agentName(selected);
    inFlightHandoffs.set(sessionId, "switching");
    publishHandoffs();
    setError(null);
    try {
      const result = await switchAcpAgent(sessionId, selected, null, rateLimited ? "rate_limited" : "manual");
      if (!result) {
        setError("Switch failed: server returned no response.");
        return;
      }
      onClose();
      inFlightHandoffs.set(sessionId, "recap");
      publishHandoffs();
      // Bound only the recap GET, not the mutating POST.
      const controller = new AbortController();
      const timer = setTimeout(() => controller.abort(), PRIMER_REQUEST_TIMEOUT_MS);
      const response = await fetchContextPrimer(sessionId, result.before_seq, controller.signal).finally(() =>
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
      setError(e instanceof Error ? e.message : "Switch failed.");
    } finally {
      inFlightHandoffs.delete(sessionId);
      publishHandoffs();
    }
  };

  const currentName = agentName(currentAgent);
  const title = rateLimited ? "Continue in another Agent" : "Switch agent?";
  const hasAlternatives = agents.some((a) => a.name !== currentAgent);

  return (
    <Dialog
      id="switch-agent"
      testId="switch-agent-modal"
      title={title}
      describedBy={false}
      panelClassName="md:w-[32rem] md:max-h-[90vh]"
      onDismiss={switching ? undefined : onClose}
      footer={
        <>
          <CancelButton onClick={() => !switching && onClose()} disabled={switching} />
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
                      isCurrent ? "cursor-not-allowed" : "cursor-pointer"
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
                      className={`mt-0.5 disabled:cursor-not-allowed ${isCurrent ? "opacity-60" : ""}`}
                      disabled={submitting || isCurrent}
                    />
                    <span className="flex-1">
                      <span className="block text-[15px] md:text-sm">
                        <span className={isCurrent ? "opacity-60" : undefined}>{agentName(a.name)}</span>
                        {isCurrent && (
                          <span className="ml-2 text-xs md:text-meta text-text-muted opacity-60">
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
                        <span className={`block text-meta text-text-secondary ${isCurrent ? "opacity-60" : ""}`}>
                          {a.description}
                        </span>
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
