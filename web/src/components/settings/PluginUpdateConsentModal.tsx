import type { PluginUpdateChangelog, PluginUpdateConsent } from "../../lib/api";
import { agentIntegrationDetails, displayAgentText } from "./agentIntegrationDetails";
import { BuildSteps, CapabilityList, ModalActions, ModalSection, PluginModal, PluginUiDisclosure } from "./PluginModal";

interface Props {
  /** The access disclosure, or null for a safe version bump (changelog only). */
  consent: PluginUpdateConsent | null;
  name: string;
  fromVersion: string;
  toVersion: string;
  changelog: PluginUpdateChangelog;
  busy: boolean;
  error: string | null;
  onApprove: () => void;
  /** Consent mode only: records the dismissal. */
  onDecline?: () => void;
  onClose: () => void;
}

/** Update review: always the changelog, plus the access diff when the update expands access. */
export function PluginUpdateConsentModal({
  consent,
  name,
  fromVersion,
  toVersion,
  changelog,
  busy,
  error,
  onApprove,
  onDecline,
  onClose,
}: Props) {
  const needsConsent = consent !== null;
  // Closing mid-request would re-expose Update and allow a concurrent flow.
  const closeIfIdle = () => {
    if (!busy) onClose();
  };

  return (
    <PluginModal
      testId="plugin-update-consent-modal"
      ariaLabel={`${needsConsent ? "Approve update for" : "Update"} ${name}`}
      closeTestId="plugin-update-consent-close"
      busy={busy}
      onClose={onClose}
      actions={
        <ModalActions
          busy={busy}
          cancelLabel={needsConsent ? "Decline" : "Cancel"}
          cancelTestId="plugin-update-decline"
          onCancel={() => (needsConsent ? onDecline?.() : closeIfIdle())}
          confirmLabel={busy ? "Updating…" : needsConsent ? "Approve and update" : "Update"}
          confirmTestId="plugin-update-approve"
          onConfirm={onApprove}
        />
      }
      header={
        <div>
          <h2 className="text-[16px] md:text-[15px] font-semibold text-text-primary">Update {name}?</h2>
          <p className="text-xs md:text-meta text-text-dim">
            v{fromVersion} → v{toVersion}
          </p>
        </div>
      }
    >
      <ChangelogSection changelog={changelog} />

      {needsConsent && (
        <p className="mb-3 text-meta text-text-secondary">
          {consent.replaced_files.length > 0
            ? "Files this plugin runs were changed on disk. Updating replaces them from the source."
            : "This update changes plugin access or agent declarations. Review the changes before approving."}
        </p>
      )}
      {consent && consent.replaced_files.length > 0 && (
        <ModalSection label="Changed files to replace" warn testId="plugin-update-replaced-files">
          {consent.replaced_files.join(", ")}
        </ModalSection>
      )}
      {consent && (
        <CapabilityList
          label="New capabilities"
          capabilities={consent.added_capabilities}
          testId="plugin-update-added-caps"
        />
      )}

      {consent && consent.removed_capabilities.length > 0 && (
        <ModalSection label="Removed capabilities">{consent.removed_capabilities.join(", ")}</ModalSection>
      )}

      {consent?.runtime_change && (
        <p className="mb-3 text-xs md:text-meta text-status-warning-text" data-testid="plugin-update-runtime-change">
          Runtime change: {consent.runtime_change}
        </p>
      )}

      {consent?.trust_downgrade && (
        <p className="mb-3 text-xs md:text-meta text-status-warning-text" data-testid="plugin-update-trust-downgrade">
          This version is no longer a verified featured plugin (community trust).
        </p>
      )}

      {consent && <BuildSteps steps={consent.build_steps} testId="plugin-update-build-steps" />}
      {consent && consent.agent_integrations.length > 0 && (
        <ModalSection label="Agent declarations" warn testId="plugin-update-agent-integrations">
          <ul className="space-y-0.5">
            {consent.agent_integrations.map((agent) => (
              <li key={agent.tool} className="font-mono text-[11px] md:text-meta text-text-secondary">
                <div className="whitespace-pre-wrap break-words">
                  {displayAgentText(agent.tool)}: {displayAgentText(agent.command ?? "No launch command declared")}
                </div>
                {agentIntegrationDetails(
                  agent,
                  consent.sandbox_report_dir,
                  consent.inherited_env_tools?.includes(agent.tool),
                  Object.hasOwn(consent.agent_notes ?? {}, agent.tool) ? consent.agent_notes?.[agent.tool] : undefined,
                ).map((detail, index) => (
                  <div key={index} className="pl-4 whitespace-pre-wrap break-words">
                    {detail}
                  </div>
                ))}
              </li>
            ))}
          </ul>
        </ModalSection>
      )}

      {consent && <PluginUiDisclosure ui={consent.ui} />}

      {needsConsent && (
        <p className="mb-3 text-meta text-text-secondary">
          Approving trusts this plugin. Its declared agent commands run as your user when launched; a plugin worker (and
          any build step) runs without OS-level sandboxing, so a malicious plugin is not contained. Only approve updates
          from sources you trust.
        </p>
      )}

      {error && (
        <p className="mb-3 text-xs md:text-meta text-status-error" data-testid="plugin-update-consent-error">
          {error}
        </p>
      )}
    </PluginModal>
  );
}

/** Release notes render as escaped text; an unavailable changelog must not read as "no changes". */
function ChangelogSection({ changelog }: { changelog: PluginUpdateChangelog }) {
  if (changelog.unavailable_reason) {
    return (
      <p className="mb-3 text-meta text-text-secondary" data-testid="plugin-update-changelog-unavailable">
        {changelog.unavailable_reason}
      </p>
    );
  }
  if (changelog.entries.length === 0) {
    return (
      <p className="mb-3 text-meta text-text-secondary" data-testid="plugin-update-changelog-empty">
        No changelog available.
      </p>
    );
  }
  return (
    <ModalSection label="What's new" testId="plugin-update-changelog">
      <ul className="space-y-2">
        {changelog.entries.map((entry, i) =>
          entry.kind === "release" ? (
            <li key={`r-${entry.tag}-${i}`} className="text-meta">
              <p className="font-medium text-text">{entry.tag}</p>
              {entry.body && <p className="whitespace-pre-wrap text-text-secondary">{entry.body}</p>}
            </li>
          ) : (
            <li key={`c-${entry.sha}-${i}`} className="flex items-baseline gap-2 text-meta">
              <span className="font-mono text-xs md:text-meta text-text-dim">{entry.sha.slice(0, 7)}</span>
              <span className="text-text-secondary">{entry.subject}</span>
            </li>
          ),
        )}
      </ul>
      {changelog.truncated && (
        <p className="mt-1 text-meta text-text-secondary" data-testid="plugin-update-changelog-truncated">
          Showing the most recent entries.{" "}
          {changelog.more_url && (
            <a
              href={changelog.more_url}
              target="_blank"
              rel="noreferrer"
              className="text-brand-400 underline hover:text-brand-300"
              data-testid="plugin-update-changelog-more"
            >
              View the full changelog on GitHub
            </a>
          )}
        </p>
      )}
    </ModalSection>
  );
}
