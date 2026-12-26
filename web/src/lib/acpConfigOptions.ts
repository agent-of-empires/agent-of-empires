// Pure helpers over an agent's advertised ACP config options, shared by the desktop pickers and phone sheets.

import type { ConfigOptionChoice, ConfigOptionDescriptor } from "./acpTypes";
import type { AgentProviderInfo } from "./types";

/** Synthetic id; aoe owns the provider pick, so it is not an agent config option. */
export const PROVIDER_OPTION_ID = "aoe-provider";

export function truncateLabel(s: string, max: number): string {
  if (s.length <= max) return s;
  return s.slice(0, Math.max(0, max - 1)) + "…";
}

export function findByCategory(
  options: ConfigOptionDescriptor[],
  category: "model" | "thought_level",
): ConfigOptionDescriptor | undefined {
  return options.find((o) => o.category === category);
}

/** Fast mode and Ultracode arrive as `model_config` selects with exactly on/off choices. */
export function isModelConfigToggle(option: ConfigOptionDescriptor): boolean {
  const values = option.options.map((o) => o.value).sort();
  return option.category === "model_config" && values.length === 2 && values[0] === "off" && values[1] === "on";
}

/** Reuses the config-option dropdown shape so the provider pick gets placement,
 *  keyboard handling and pending state for free. While unpinned, or pinned to an id
 *  the agent no longer declares (the Daemon then routes as the host does), the list
 *  leads with a non-selectable entry naming that state. */
export function providerDescriptor(
  provider: string | null | undefined,
  providers: AgentProviderInfo[],
): ConfigOptionDescriptor {
  const choices: ConfigOptionChoice[] = providers.map((p) => ({
    value: p.id,
    name: p.label,
    description: p.description,
  }));
  const current = providers.some((p) => p.id === provider) ? provider : null;
  return {
    id: PROVIDER_OPTION_ID,
    name: "Provider",
    category: "provider",
    current_value: current ?? "",
    options: current
      ? choices
      : [{ value: "", name: "Host default", description: "Set by the host environment" }, ...choices],
  };
}
