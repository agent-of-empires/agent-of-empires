import type { AgentExtensionOffer } from "../../lib/types";
import { ConfirmCreateDialog } from "./ConfirmCreateDialog";

interface Props {
  offer: AgentExtensionOffer;
  /** Shown when the last decision needs another step, such as confirming the passphrase. */
  notice?: string | null;
  onInstall: () => Promise<boolean | void> | boolean | void;
  /** Also the cancel path: dismissing the offer is the same answer as Skip. */
  onSkip: () => Promise<boolean | void> | boolean | void;
}

/** Offers the agent's companion extension, the same offer the TUI shows. */
export function AgentExtensionDialog({ offer, notice, onInstall, onSkip }: Props) {
  return (
    <ConfirmCreateDialog
      id="agent-extension"
      title={`${offer.display_name} companion extension`}
      confirmLabel={offer.is_update ? "Update" : "Install"}
      busyLabel={offer.is_update ? "Updating..." : "Installing..."}
      cancelLabel="Skip"
      cancelBusyLabel="Skipping..."
      deliberate
      onConfirm={onInstall}
      onCancel={onSkip}
    >
      <p className="text-[13px] md:text-body text-text-secondary">
        {offer.is_update
          ? `The plugin for ${offer.display_name} ships a new version of its companion extension. Update it for this machine?`
          : `The plugin for ${offer.display_name} ships an extension that runs inside the agent. Install it for this machine?`}
      </p>

      <div>
        <p id="agent-extension-files" className="text-[13px] md:text-body text-text-primary mb-1">
          Files AoE writes:
        </p>
        {/* A Tab stop, so the arrow keys can scroll to the last file. */}
        <ul
          tabIndex={0}
          aria-labelledby="agent-extension-files"
          className="space-y-1 max-h-40 overflow-y-auto"
          data-testid="agent-extension-targets"
        >
          {offer.targets.map((target) => (
            <li key={target} className="text-[13px] md:text-body font-mono text-text-primary wrap-anywhere">
              {target}
            </li>
          ))}
        </ul>
      </div>

      <p className="text-meta text-text-secondary">
        AoE records these files and replaces or removes only those it wrote. A file it did not install stays exactly as
        it is.
      </p>
      <p className="text-meta text-text-secondary">
        The extension runs inside the agent, so it can read what the agent sees, including prompts.{" "}
        {offer.is_update
          ? "Skipping it keeps the installed files, and AoE asks again when a later version changes them."
          : "Skipping it changes nothing else, and AoE does not ask again for this agent."}
      </p>
      {notice && (
        <p role="alert" data-testid="agent-extension-notice" className="text-meta text-status-warning-text">
          {notice}
        </p>
      )}
    </ConfirmCreateDialog>
  );
}
