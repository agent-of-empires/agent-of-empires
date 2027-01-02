import type { PluginInstallConsent } from "../../lib/api";
import { agentIntegrationDetails, displayAgentText } from "./agentIntegrationDetails";
import { BuildSteps, CapabilityList, ModalActions, ModalSection, PluginModal, PluginUiDisclosure } from "./PluginModal";

interface Props {
  consent: PluginInstallConsent;
  busy: boolean;
  error: string | null;
  onApprove: () => void;
  onClose: () => void;
}

/** Capability consent for a web install, matching the CLI prompt's disclosure. */
export function PluginInstallConsentModal({ consent, busy, error, onApprove, onClose }: Props) {
  return (
    <PluginModal
      testId="plugin-install-consent-modal"
      ariaLabel={`Install ${consent.id}`}
      closeTestId="plugin-install-consent-close"
      busy={busy}
      onClose={onClose}
      actions={
        <ModalActions
          busy={busy}
          cancelLabel="Cancel"
          cancelTestId="plugin-install-cancel"
          onCancel={onClose}
          confirmLabel={busy ? "Starting…" : "Approve and install"}
          confirmTestId="plugin-install-approve"
          onConfirm={onApprove}
        />
      }
      header={
        <div>
          <h2 className="text-[16px] md:text-[15px] font-semibold text-text-primary">Install {consent.id}?</h2>
          <p className="text-meta text-text-secondary">
            v{consent.version} ·{" "}
            <span className={consent.validation === "featured" ? "font-medium text-accent-500" : undefined}>
              {consent.validation}
            </span>{" "}
            · {consent.source}
          </p>
        </div>
      }
    >
      <p className="mb-3 text-meta text-text-secondary">{consent.notice}</p>

      {consent.unverified && (
        <p className="mb-3 text-xs md:text-meta text-status-warning-text" data-testid="plugin-install-unverified">
          This is unverified, un-audited code from an explicit ref or the default branch. Only a version marked featured
          matches a release pinned in this version of AoE, and a pin is not a code review. Install it only if you trust
          the source.
        </p>
      )}

      <CapabilityList label="Capabilities" capabilities={consent.capabilities} testId="plugin-install-caps" />
      {consent.agent_integrations.length > 0 && (
        <ModalSection label="Agent declarations" warn testId="plugin-install-agent-integrations">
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

      <BuildSteps steps={consent.build_steps} testId="plugin-install-build-steps" />

      <PluginUiDisclosure ui={consent.ui} />

      <p className="mb-3 text-meta text-text-secondary">
        Installing trusts this plugin. In particular, its declared agent commands run as your user when launched.
        Workers and build steps run without OS-level sandboxing, so a malicious plugin is not contained. Only install
        plugins you trust.
      </p>

      {error && (
        <p className="mb-3 text-xs md:text-meta text-status-error" data-testid="plugin-install-consent-error">
          {error}
        </p>
      )}
    </PluginModal>
  );
}
