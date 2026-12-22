import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { usePushSubscription } from "../hooks/usePushSubscription";
import { deniedGuidance, needsAttention, type PushHealth } from "../lib/pushHealth";
import { safeGetItem, safeRemoveItem, safeSetItem } from "../lib/safeStorage";
import { BUTTON_INLINE } from "../lib/surfaces";

const DISMISSED_KEY = "aoe.push.bannerDismissed";

function writeDismissed(health: PushHealth | null): void {
  if (health) safeSetItem(DISMISSED_KEY, health);
  else safeRemoveItem(DISMISSED_KEY);
}

/** Keep keyboard focus on a surviving control when recovery or dismissal removes the notice. */
function useFocusHandOff(shown: boolean) {
  const removed = useRef<{ hadFocus: boolean; target: HTMLElement | null } | null>(null);
  const rootRef = useCallback((el: HTMLDivElement) => {
    removed.current = null;
    return () => {
      const controlsWithin = (scope: ParentNode) =>
        [...scope.querySelectorAll<HTMLElement>("button:not([disabled]), a[href]")].filter(
          (candidate) =>
            !el.contains(candidate) &&
            candidate.getClientRects().length > 0 &&
            getComputedStyle(candidate).visibility !== "hidden" &&
            !candidate.closest("[inert]"),
        );
      const nearby = el.parentElement ? controlsWithin(el.parentElement) : [];
      const controls = nearby.length > 0 ? nearby : controlsWithin(el.ownerDocument);
      const next = controls.find(
        (candidate) => el.compareDocumentPosition(candidate) & Node.DOCUMENT_POSITION_FOLLOWING,
      );
      removed.current = {
        hadFocus: el.contains(document.activeElement),
        target: next ?? controls.at(-1) ?? null,
      };
    };
  }, []);
  useLayoutEffect(() => {
    if (shown || !removed.current?.hadFocus) return;
    const target = removed.current.target;
    removed.current = null;
    if (target?.isConnected) target.focus();
  }, [shown]);
  return rootRef;
}

/**
 * Alerts a device that asked for push notifications and has stopped receiving them. `hidden` removes it without
 * unmounting the subscription state behind it.
 */
export function PushHealthBanner({ hidden = false }: { hidden?: boolean }) {
  const { state, health, enable } = usePushSubscription();
  // Dismissal is per health state, so a different failure shows again.
  const [dismissed, setDismissed] = useState(() => safeGetItem(DISMISSED_KEY));

  // A recovery re-arms the banner for the next failure.
  useEffect(() => {
    if (health === "healthy") writeDismissed(null);
  }, [health]);
  if (health === "healthy" && dismissed !== null) setDismissed(null);

  const shown = !hidden && needsAttention(health) && dismissed !== health;
  const rootRef = useFocusHandOff(shown);
  if (!shown) return null;
  const busy = state.kind === "asking" || state.kind === "subscribing";

  return (
    <div
      ref={rootRef}
      role="alert"
      aria-label="Notifications stopped"
      className="bg-status-waiting/10 border-b border-status-waiting/30 px-4 py-2 flex items-center justify-center gap-3 text-meta text-text-primary animate-fade-in"
    >
      <span className="w-1.5 h-1.5 rounded-full bg-status-waiting shrink-0" />
      {health === "permission-denied" ? (
        <span>{deniedGuidance()}</span>
      ) : (
        <>
          <span>Notifications stopped on this device.</span>
          {/* enable() must start inside this click: iOS needs the gesture to re-prompt. */}
          <button type="button" onClick={() => void enable()} disabled={busy} className={BUTTON_INLINE}>
            {busy ? "Enabling..." : "Re-enable"}
          </button>
        </>
      )}
      <button
        type="button"
        onClick={() => {
          writeDismissed(health);
          setDismissed(health);
        }}
        aria-label="Dismiss notifications notice"
        className="ml-2 text-text-subtle hover:text-text-primary cursor-pointer text-base leading-none px-1"
      >
        &times;
      </button>
    </div>
  );
}
