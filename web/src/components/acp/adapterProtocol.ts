import type { IncompatibleAgentDetail } from "../../lib/acpTypes";

/** An ACP protocol version as the Daemon sends it: `ProtocolVersion(2)`, its Debug form, or a bare `2`. */
function protocolNumber(version: string): number | null {
  const m = /^(?:ProtocolVersion\()?(\d+)\)?$/.exec(version.trim());
  return m ? Number(m[1]) : null;
}

export type ProtocolSide = "adapter_newer" | "adapter_older" | null;

/** Which side a protocol mismatch needs updated; null when either version can't be read. */
export function protocolSide(detail: IncompatibleAgentDetail): ProtocolSide {
  if (detail.kind !== "unsupported_protocol_version") return null;
  const expected = protocolNumber(detail.expected);
  const received = protocolNumber(detail.received);
  if (expected === null || received === null || expected === received) return null;
  return received > expected ? "adapter_newer" : "adapter_older";
}

export const protocolLabel = (version: string) => String(protocolNumber(version) ?? version);

/** What fixes the refusal, as the card's first step and the composer's line both name it. */
export function adapterFix(detail: IncompatibleAgentDetail): string {
  switch (detail.kind) {
    case "invalid_proxy_hello":
      return "Update the agent plugin or aoe";
    case "mismatched_agent_name":
      return "Install the expected connector";
    case "unsupported_protocol_version":
      return protocolSide(detail) === "adapter_newer" ? "Update AoE" : "Update the connector";
    default:
      return "Update the connector";
  }
}
