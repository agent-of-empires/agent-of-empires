import { describe, expect, it } from "vitest";
import { isAcpEligible } from "../acpCapableTools";

describe("isAcpEligible", () => {
  it("denies only on an explicit acp_allowed: false", () => {
    const cases: [
      string,
      { acp_capable?: boolean; acp_allowed?: boolean; acp_create_ready?: boolean } | undefined,
      boolean,
    ][] = [
      ["claude", { acp_capable: true, acp_allowed: true }, true],
      ["claude", { acp_capable: true, acp_allowed: false }, false],
      ["claude", { acp_capable: false, acp_allowed: true }, false],
      ["claude", { acp_capable: false, acp_allowed: false }, false],
      ["claude", { acp_capable: true }, true],
      ["claude", { acp_capable: false }, false],
      ["claude", undefined, false],
      ["claude", { acp_allowed: false }, false],
      ["claude", { acp_allowed: true }, false],
      // A repository alias can make a Terminal-only agent create-ready.
      ["aider", { acp_capable: false, acp_create_ready: true }, true],
      ["aider", { acp_capable: false, acp_create_ready: true, acp_allowed: false }, false],
      ["aider", { acp_capable: false, acp_create_ready: false }, false],
    ];
    for (const [tool, agent, expected] of cases) {
      expect(isAcpEligible(agent), `${tool} ${JSON.stringify(agent)}`).toBe(expected);
    }
  });
});
