// Pure helpers over an agent's advertised ACP config options, shared by the desktop pickers and phone sheets.

import type { ConfigOptionChoice, ConfigOptionDescriptor } from "./acpTypes";

/** Synthetic id; aoe owns the provider pick, so it is not an agent config option. */
export const PROVIDER_OPTION_ID = "aoe-provider";

export const PROVIDERS: ConfigOptionChoice[] = [
  { value: "api", name: "Anthropic API", description: "Direct api.anthropic.com" },
  { value: "bedrock", name: "Bedrock", description: "AWS credentials from the host" },
  { value: "vertex", name: "Vertex AI", description: "GCP credentials from the host" },
];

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

/** Whether an agent that isn't running keeps a pick of this option for its next start. */
export function keptForNextStart(options: ConfigOptionDescriptor[], configId: string): boolean {
  const kept = [findByCategory(options, "model"), findByCategory(options, "thought_level")];
  return kept.some((option) => option?.id === configId);
}

/** Fast mode and Ultracode arrive as `model_config` selects with exactly on/off choices. */
export function isModelConfigToggle(option: ConfigOptionDescriptor): boolean {
  const values = option.options.map((o) => o.value).sort();
  return option.category === "model_config" && values.length === 2 && values[0] === "off" && values[1] === "on";
}

/** Reuses the config-option dropdown shape so the provider pick gets placement,
 *  keyboard handling and pending state for free. While unpinned the list leads
 *  with a non-selectable entry naming that state. */
export function providerDescriptor(provider: string | null | undefined): ConfigOptionDescriptor {
  return {
    id: PROVIDER_OPTION_ID,
    name: "Provider",
    category: "provider",
    current_value: provider ?? "",
    options: provider
      ? PROVIDERS
      : [{ value: "", name: "Host default", description: "Set by the host environment" }, ...PROVIDERS],
  };
}
