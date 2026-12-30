import type { AgentInfo } from "../../../lib/types";
import type { AgentLifecycleInfo } from "../../../lib/types";
import { isSelectableAgent, type WizardData } from "../wizardReducer";
import { hasFinePointer } from "../../../lib/platform";
import { CHOICE, CHOICE_SELECTED } from "../../../lib/surfaces";

interface Props {
  data: WizardData;
  onChange: (field: string, value: unknown) => void;
  agents: AgentInfo[];
}

/** One-line deprecation warning; `since` and `note` are required on the deprecated arm. */
function lifecycleWarningText(name: string, lifecycle: Extract<AgentLifecycleInfo, { state: "deprecated" }>): string {
  const replacement = lifecycle.replacement ? `; consider switching to ${lifecycle.replacement}` : "";
  return `${name} is deprecated (since ${lifecycle.since}): ${lifecycle.note}${replacement}`;
}

/** The always-visible agent picker grid; the structured-view choice lives in `AgentOptions`. */
export function AgentPickerEssentials({ data, onChange, agents }: Props) {
  const selectableAgents = agents.filter(isSelectableAgent);
  const missingPlugins = agents.filter((agent) => agent.unavailable);
  const selected = agents.find((agent) => agent.name === data.tool);
  const selectedLifecycle = selected?.lifecycle;
  const selectedDeprecated =
    selected && selectedLifecycle?.state === "deprecated"
      ? lifecycleWarningText(selected.name, selectedLifecycle)
      : null;

  return (
    <div>
      {/* No agents installed */}
      {selectableAgents.length === 0 && agents.length > 0 && (
        <div className="mb-5 p-4 rounded-xl border border-status-warning/30 bg-status-warning/5">
          <p className="text-sm font-semibold text-status-warning-text mb-2">No agents installed</p>
          <p className="text-sm text-text-muted mb-3">Install at least one AI coding agent to create a session.</p>
          <div className="space-y-1.5">
            {agents
              .filter((a) => !a.unavailable && a.install_hint)
              .map((agent) => (
                <div key={agent.name} className="flex items-baseline gap-2">
                  <span className="text-sm font-medium text-text-primary w-20">{agent.name}</span>
                  <code className="text-xs md:text-meta text-text-secondary font-mono">{agent.install_hint}</code>
                </div>
              ))}
          </div>
        </div>
      )}

      {/* Agent picker */}
      <div className="grid grid-cols-2 gap-2">
        {selectableAgents.map((agent) => (
          <button
            type="button"
            key={agent.name}
            autoFocus={data.tool === agent.name && hasFinePointer()}
            onClick={() => onChange("tool", agent.name)}
            className={`${data.tool === agent.name ? CHOICE_SELECTED : CHOICE} cursor-pointer`}
          >
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-[15px] md:text-sm font-semibold text-text-primary">{agent.name}</span>
              {agent.kind === "custom" && (
                <span className="rounded px-1.5 py-px text-meta bg-surface-700 text-text-primary">Custom</span>
              )}
              {agent.lifecycle?.state === "deprecated" && (
                <span
                  className="rounded-full px-1.5 py-px text-[10px] md:text-meta uppercase tracking-wide bg-[color-mix(in_srgb,var(--color-status-warning)_10%,var(--color-surface-900))] text-status-warning-text"
                  data-testid={`wizard-agent-deprecated-badge-${agent.name}`}
                >
                  Deprecated
                </span>
              )}
            </div>
          </button>
        ))}
        {missingPlugins.map((agent) => (
          <div
            key={agent.name}
            aria-disabled="true"
            data-testid={`wizard-agent-unavailable-${agent.name}`}
            className={`${CHOICE} cursor-not-allowed opacity-50`}
          >
            <span className="text-[15px] md:text-sm font-semibold text-text-primary">{agent.name}</span>
            <p className="text-xs md:text-meta text-text-secondary">
              Install the {agent.unavailable?.plugin_id} plugin
            </p>
            <code className="text-xs md:text-meta text-text-secondary font-mono">
              {agent.unavailable?.install_hint}
            </code>
          </div>
        ))}
      </div>

      {/* Selected agent is deprecated: non-blocking notice under the grid. */}
      {selectedDeprecated && (
        <p className="mt-2 text-xs md:text-meta text-status-warning-text" data-testid="wizard-agent-deprecated-warning">
          {selectedDeprecated}
        </p>
      )}
    </div>
  );
}
