import type { IntegrationLostReason } from "../../lib/acpTypes";

/** What went wrong, per reason; the Daemon holds the session's queue meanwhile. */
function integrationLostLine(reason: IntegrationLostReason): string {
  switch (reason.kind) {
    case "contract_violation":
      return `The plugin sent an unexpected response: ${reason.detail}.`;
    case "hold_overflow":
      return "The plugin held back too many messages.";
    case "lease_overflow":
      return "The plugin left too many requests open.";
    case "proxy_exited":
      return "The plugin connection closed.";
  }
}

/** Reports plugin loss separately from the current Agent connection status. */
export function IntegrationLostBanner({ reason }: { reason: IntegrationLostReason }) {
  return (
    <section
      aria-label="Agent plugin disconnected"
      data-testid="integration-lost-banner"
      className="border-b border-status-error/40 bg-status-error/10 px-4 py-3 text-text-primary"
    >
      <div role="alert">
        <h2 className="text-sm font-semibold">Agent plugin disconnected</h2>
        <p data-testid="integration-lost-line" className="mt-1 text-meta text-text-secondary">
          {integrationLostLine(reason)} Messages accepted by the Daemon stay queued.
        </p>
      </div>
    </section>
  );
}
