import { describe, expect, it } from "vitest";

import type { IncompatibleAgentDetail } from "../../lib/acpTypes";
import { adapterFix } from "./adapterProtocol";

const npm = { install_command: "npm install -g @agentclientprotocol/claude-agent-acp", auto_install: true };

describe("adapterFix", () => {
  it("names the side that needs updating for every refusal", () => {
    const rows: Array<[IncompatibleAgentDetail, string]> = [
      [
        {
          kind: "incompatible_agent_version",
          package_name: "claude-agent-acp",
          installed: "0.5.0",
          required: "0.8.0",
          ...npm,
        },
        "Update the adapter",
      ],
      [{ kind: "missing_agent_info", expected_package: "claude-agent-acp", ...npm }, "Update the adapter"],
      [
        {
          kind: "unparseable_agent_version",
          package_name: "claude-agent-acp",
          raw_version: "dev",
          required: "0.8.0",
          ...npm,
        },
        "Update the adapter",
      ],
      [
        { kind: "mismatched_agent_name", expected: "claude-agent-acp", received: "acp-wrapper", ...npm },
        "Install the expected adapter",
      ],
      [
        { kind: "unsupported_protocol_version", expected: "ProtocolVersion(2)", received: "ProtocolVersion(1)" },
        "Update the adapter",
      ],
      [
        { kind: "unsupported_protocol_version", expected: "ProtocolVersion(1)", received: "ProtocolVersion(2)" },
        "Update AoE",
      ],
      // Versions it can't read: the adapter is the side AoE can update.
      [{ kind: "unsupported_protocol_version", expected: "v1", received: "v2" }, "Update the adapter"],
      [{ kind: "invalid_proxy_hello", reason: "unknown hello version 3" }, "Update the agent plugin or aoe"],
    ];
    for (const [detail, fix] of rows) expect(adapterFix(detail), JSON.stringify(detail)).toBe(fix);
  });
});
