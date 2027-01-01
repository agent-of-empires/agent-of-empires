import type { AcpAgentInfo } from "./api";

/** An entry's own id wins over another entry's alias. */
export function entryFor(agents: AcpAgentInfo[], agent: string | null) {
  if (!agent) return undefined;
  return agents.find((a) => a.name === agent) ?? agents.find((a) => a.aliases?.includes(agent));
}

/** Prefer the Session's live provenance; older daemons fall back to the known id. */
export function currentEntryFor(agents: AcpAgentInfo[], agent: string | null) {
  return agents.some((a) => a.current !== undefined) ? agents.find((a) => a.current) : entryFor(agents, agent);
}
