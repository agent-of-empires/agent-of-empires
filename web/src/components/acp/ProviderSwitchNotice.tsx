import type { ProviderSwitchOutcome } from "../../lib/acpTypes";
import { Notice } from "../panelParts";

/** Observes the daemon's outcome; never creates a prompt or gates the composer. */
export function ProviderSwitchNotice({
  outcome,
  unavailable,
  resetShown = false,
}: {
  outcome?: ProviderSwitchOutcome | null;
  unavailable?: boolean | null;
  resetShown?: boolean;
}) {
  let text = unavailable ? "Provider switch status is unavailable. Conversation access is unconfirmed." : null;
  let warning = !!unavailable;
  if (!text && outcome) {
    switch (outcome.state) {
      case "switching":
        text = "Provider switch is starting. Conversation access is not yet confirmed.";
        break;
      case "pending":
        text = "Waiting for a message to confirm conversation access. You can keep messaging normally.";
        break;
      case "validated":
        break;
      case "reset":
        // The transcript reset and its recap action remain the primary warning.
        if (!resetShown) text = "Agent lost its prior model context after the provider switch.";
        warning = true;
        break;
      case "refused":
        text = outcome.committed
          ? "The new provider refused this conversation. Switch back to the previous provider to recover."
          : "The new provider refused this conversation. The session stays on its previous provider.";
        warning = true;
        break;
      case "interrupted":
        text = "Provider switch observation ended. Conversation access is unconfirmed.";
        warning = true;
        break;
      case "superseded":
        text = "Another switch replaced this one. Conversation access is unconfirmed.";
        warning = true;
        break;
      case "failed":
        text = "Provider switch failed. Conversation access is unconfirmed; the previous provider may not be running.";
        warning = true;
        break;
    }
  }
  // Keep the live region mounted, including after validation. No focus or busy state changes.
  return (
    <div role="status" aria-atomic="true" data-testid="provider-switch-status">
      {text && (
        <Notice tone={warning ? "warning" : "info"}>
          <p className="text-meta">{text}</p>
        </Notice>
      )}
    </div>
  );
}
