import { createContext, useContext } from "react";
import { useAgentDisplayNames } from "./agentDisplayName";

/** The Session's recorded Agent and its immutable launch identity and name. */
export const SessionAgentNameContext = createContext<{ agent: string | null; worker?: string; name?: string }>({
  agent: null,
});

/** Resolve the recorded Agent to the worker's launch identity, without consulting destination rows. */
export function useRunningAgent() {
  const own = useContext(SessionAgentNameContext);
  return (agent: string | null) => own.worker ?? (own.name !== undefined ? own.agent : null) ?? agent;
}

/** The captured launch name for the running Agent, not its current configured name. */
export function useOwnAgentName() {
  const own = useContext(SessionAgentNameContext);
  return (agent: string | null | undefined) => (agent && agent === (own.worker ?? own.agent) ? own.name : undefined);
}

/** `useAgentDisplayNames`, preferring the Session's own name. */
export function useSessionAgentNames() {
  const ownName = useOwnAgentName();
  const agentName = useAgentDisplayNames();
  return (agent: string | null | undefined) => ownName(agent) ?? agentName(agent);
}
