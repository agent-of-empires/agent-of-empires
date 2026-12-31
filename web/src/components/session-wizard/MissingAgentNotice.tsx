import type { AgentInfo } from "../../lib/types";
import { CommandBlock } from "../acp/RecoveryActionRow";
import { BUTTON_INLINE } from "../../lib/surfaces";
import { isSelectableAgent } from "./wizardReducer";

/** Under the Agent row, before Launch: the chosen Agent isn't installed, and how to install it. */
export function MissingAgentNotice({
  agent,
  agents,
  onPickAgent,
}: {
  agent: AgentInfo;
  agents: AgentInfo[];
  onPickAgent: () => void;
}) {
  const noneInstalled = !agents.some(isSelectableAgent);
  return (
    <div
      role="status"
      data-testid="wizard-agent-missing"
      className="px-4 md:px-3 pt-2 pb-3 text-[13px] md:text-meta text-text-secondary"
    >
      <p className="text-status-warning-text">
        {noneInstalled
          ? `No Agent is installed where aoe runs. Install one first, such as ${agent.display_name}:`
          : `${agent.display_name} isn't installed where aoe runs. Install it first, or pick another Agent.`}
      </p>
      <InstallHint hint={agent.install_hint} />
      <div className="mt-2 flex flex-wrap items-center gap-x-3 gap-y-2">
        <span>Then open this form again.</span>
        <button type="button" className={BUTTON_INLINE} onClick={onPickAgent}>
          {noneInstalled ? "Show other Agents" : "Pick another Agent"}
        </button>
      </div>
    </div>
  );
}

/** A hint is a command, `see <url>`, or a sentence from a plugin. */
function InstallHint({ hint }: { hint: string }) {
  const url = /^see (https:\S+)$/.exec(hint)?.[1];
  if (url)
    return (
      <a href={url} target="_blank" rel="noreferrer" className="mt-1 block break-all underline hover:text-text-primary">
        {url} <span className="sr-only">(opens in a new tab)</span>
      </a>
    );
  if (!hint) return null;
  if (/^[A-Z][a-z]/.test(hint)) return <p className="mt-1">{hint}</p>;
  return <CommandBlock command={hint} testId="wizard-agent-install-command" />;
}
