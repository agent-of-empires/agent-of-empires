// The phone's compact run-options model: which rows a Session offers, and which differ from the first value seen in this page load.

import type { ConfigOptionChoice, ConfigOptionDescriptor } from "../../lib/acpTypes";
import type { AgentProviderInfo } from "../../lib/types";
import {
  findByCategory,
  isModelConfigToggle,
  providerDescriptor,
  PROVIDER_OPTION_ID,
} from "../../lib/acpConfigOptions";

export interface MobileChoiceRow {
  kind: "choice";
  id: string;
  name: string;
  current: string;
  options: ConfigOptionChoice[];
  /** Null for AoE's provider pick, which uses its own setter. */
  configId: string | null;
  lockedReason?: string | null;
  isModel?: boolean;
}

export interface MobileToggleRow {
  kind: "toggle";
  id: string;
  name: string;
  current: string;
  description?: string | null;
}

export type MobileOptionRow = MobileChoiceRow | MobileToggleRow;

export interface MobileOptionsBaseline {
  values: Record<string, string>;
}

export interface BuildMobileOptionRowsArgs {
  configOptions: ConfigOptionDescriptor[];
  /** The providers the session's agent declares. */
  providers?: AgentProviderInfo[];
  provider: string | null;
  includeProvider: boolean;
  providerLockedReason?: string | null;
}

function choiceRow(option: ConfigOptionDescriptor, lockedReason?: string | null): MobileChoiceRow {
  return {
    kind: "choice",
    id: option.id,
    name: option.name,
    current: option.current_value,
    options: option.options,
    configId: option.id,
    lockedReason: lockedReason ?? null,
  };
}

export function buildMobileOptionRows({
  configOptions,
  providers = [],
  provider,
  includeProvider,
  providerLockedReason,
}: BuildMobileOptionRowsArgs): MobileOptionRow[] {
  const rows: MobileOptionRow[] = [];
  const model = findByCategory(configOptions, "model");
  if (model) rows.push({ ...choiceRow(model), isModel: true });
  const effort = findByCategory(configOptions, "thought_level");
  if (effort) rows.push(choiceRow(effort));
  for (const option of configOptions) {
    if (!isModelConfigToggle(option)) continue;
    rows.push({
      kind: "toggle",
      id: option.id,
      name: option.name,
      current: option.current_value,
      description: option.description,
    });
  }
  if (includeProvider) {
    const descriptor = providerDescriptor(provider, providers);
    rows.push({
      ...choiceRow(descriptor, providerLockedReason),
      id: PROVIDER_OPTION_ID,
      configId: null,
    });
  }
  return rows;
}

/** Seeds only the values not seen before, so a later option keeps its own first value. */
export function seedOptionsBaseline(
  baseline: MobileOptionsBaseline,
  rows: readonly MobileOptionRow[],
): MobileOptionsBaseline {
  let next: Record<string, string> | null = null;
  const values = baseline.values;
  for (const row of rows) {
    if (row.id in values) continue;
    next ??= { ...values };
    next[row.id] = row.current;
  }
  return next ? { values: next } : baseline;
}

export function isMobileOptionChanged(row: MobileOptionRow, baseline: MobileOptionsBaseline): boolean {
  return row.id in baseline.values && baseline.values[row.id] !== row.current;
}

export function hasChangedMobileOption(rows: readonly MobileOptionRow[], baseline: MobileOptionsBaseline): boolean {
  return rows.some((row) => isMobileOptionChanged(row, baseline));
}

const baselines = new Map<string, MobileOptionsBaseline>();

/** Seeds the first reported values seen in this page load; later renders read the same baseline. */
export function sessionOptionBaseline(sessionId: string, rows: readonly MobileOptionRow[]): MobileOptionsBaseline {
  const existing = baselines.get(sessionId) ?? { values: {} };
  const next = seedOptionsBaseline(existing, rows);
  if (next !== existing) baselines.set(sessionId, next);
  return next;
}

/** Drops a Session's baseline only after the Daemon confirms permanent deletion. */
export function clearMobileOptionBaseline(sessionId: string): void {
  baselines.delete(sessionId);
}
