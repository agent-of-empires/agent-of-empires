import { describe, expect, it } from "vitest";

import type { ConfigOptionDescriptor } from "../../lib/acpTypes";
import {
  buildMobileOptionRows,
  hasChangedMobileOption,
  isMobileOptionChanged,
  seedOptionsBaseline,
  sessionOptionBaseline,
  storedMobileOptionBaselineSessionIds,
  sweepMobileOptionBaselines,
} from "./mobileComposerOptions";

const option = (
  id: string,
  name: string,
  category: string,
  values: string[],
  current = values[0]!,
): ConfigOptionDescriptor => ({
  id,
  name,
  category,
  current_value: current,
  options: values.map((value) => ({ value, name: value })),
});

const MODEL = option("model", "Model", "model", ["opus", "sonnet"]);
const EFFORT = option("effort", "Effort", "thought_level", ["low", "high"]);
const FAST = option("fast", "Fast mode", "model_config", ["off", "on"]);
const MODE = option("mode", "Mode", "mode", ["code", "plan"]);
const OTHER = option("tier", "Tier", "model_config", ["Standard", "Priority"]);

describe("buildMobileOptionRows", () => {
  it("lists only offered model, effort, toggle and provider rows in that order", () => {
    const rows = buildMobileOptionRows({
      configOptions: [MODE, MODEL, FAST, OTHER, EFFORT],
      provider: "api",
      includeProvider: true,
    });
    expect(rows.map((row) => [row.kind, row.id])).toEqual([
      ["choice", "model"],
      ["choice", "effort"],
      ["toggle", "fast"],
      ["choice", "aoe-provider"],
    ]);
    expect(rows[3]).toMatchObject({ name: "Provider", current: "api", configId: null });
  });

  it("omits rows the agent does not offer, and the provider when AoE does not expose it", () => {
    expect(buildMobileOptionRows({ configOptions: [MODE], provider: null, includeProvider: false })).toEqual([]);
  });

  it("offers Host default as the provider's current value while unpinned", () => {
    const rows = buildMobileOptionRows({ configOptions: [], provider: null, includeProvider: true });
    expect(rows).toHaveLength(1);
    const row = rows[0]!;
    expect(row.kind).toBe("choice");
    if (row.kind === "choice") {
      expect(row.current).toBe("");
      expect(row.options[0]).toMatchObject({ value: "", name: "Host default" });
    }
  });
});

describe("options baseline", () => {
  it("seeds each row's first value, then clears changed when the value returns", () => {
    const rows = buildMobileOptionRows({
      configOptions: [MODEL, EFFORT, FAST],
      provider: null,
      includeProvider: false,
    });
    const seeded = seedOptionsBaseline({ values: {} }, rows);
    expect(seeded.values).toEqual({ model: "opus", effort: "low", fast: "off" });
    expect(hasChangedMobileOption(rows, seeded)).toBe(false);

    const changedRows = buildMobileOptionRows({
      configOptions: [
        { ...MODEL, current_value: "sonnet" },
        { ...EFFORT, current_value: "high" },
        { ...FAST, current_value: "on" },
      ],
      provider: null,
      includeProvider: false,
    });
    expect(hasChangedMobileOption(changedRows, seeded)).toBe(true);
    expect(changedRows.map((row) => isMobileOptionChanged(row, seeded))).toEqual([true, true, true]);
    expect(seedOptionsBaseline(seeded, changedRows)).toBe(seeded);

    expect(hasChangedMobileOption(rows, seeded)).toBe(false);
  });

  it("seeds an option that appears later from its own first report", () => {
    const first = seedOptionsBaseline({ values: {} }, [
      buildMobileOptionRows({ configOptions: [MODEL], provider: null, includeProvider: false })[0]!,
    ]);
    const rows = buildMobileOptionRows({
      configOptions: [MODEL, { ...EFFORT, current_value: "high" }],
      provider: null,
      includeProvider: false,
    });
    const next = seedOptionsBaseline(first, rows);
    expect(next.values).toEqual({ model: "opus", effort: "high" });
    expect(hasChangedMobileOption(rows, next)).toBe(false);
  });

  it("keeps a session baseline until the session is gone and the sweep runs", () => {
    const rows = buildMobileOptionRows({ configOptions: [MODEL], provider: null, includeProvider: false });
    const secondRows = buildMobileOptionRows({
      configOptions: [{ ...MODEL, current_value: "sonnet" }],
      provider: null,
      includeProvider: false,
    });
    const a = sessionOptionBaseline("sweep-a", rows);
    const b = sessionOptionBaseline("sweep-b", rows);
    expect(sessionOptionBaseline("sweep-a", secondRows)).toBe(a);
    expect(storedMobileOptionBaselineSessionIds()).toEqual(expect.arrayContaining(["sweep-a", "sweep-b"]));

    sweepMobileOptionBaselines(new Set(["sweep-b"]));
    expect(storedMobileOptionBaselineSessionIds()).toContain("sweep-b");
    expect(storedMobileOptionBaselineSessionIds()).not.toContain("sweep-a");
    expect(sessionOptionBaseline("sweep-a", secondRows)).not.toBe(a);
    sweepMobileOptionBaselines(new Set());
    expect(b.values).toEqual({ model: "opus" });
  });
});
