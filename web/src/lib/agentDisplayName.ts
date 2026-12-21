import { useSyncExternalStore } from "react";
import { fetchAgents } from "./api";
import type { AgentInfo, AgentProviderInfo } from "./types";

const NONE: ReadonlyMap<string, string> = new Map();
let names = NONE;
const NO_PROVIDERS: AgentProviderInfo[] = [];
let providers: ReadonlyMap<string, AgentProviderInfo[]> = new Map();
let requested = false;
const listeners = new Set<() => void>();

/** Replaces the names with the server's `display_name`s; an empty list is ignored. Providers are
 *  left alone: a project-scoped list may route a custom agent differently from existing Sessions. */
export function setAgentNames(agents: AgentInfo[]) {
  if (agents.length === 0) return;
  // A Map, so custom registry keys such as `constructor` never hit Object.prototype.
  names = new Map(agents.map((a) => [a.name, a.display_name]));
  listeners.forEach((l) => l());
}

function setAgents(agents: AgentInfo[]) {
  // A plugin agent's Sessions run under its ACP names; an agent's own name wins.
  providers = new Map([
    ...agents.flatMap((a) => (a.acp_names ?? []).map((n) => [n, a.providers ?? NO_PROVIDERS] as const)),
    ...agents.map((a) => [a.name, a.providers ?? NO_PROVIDERS] as const),
  ]);
  setAgentNames(agents);
}

let latest = 0;

function fetchInto() {
  const seq = ++latest;
  void fetchAgents().then((agents) => {
    if (seq !== latest) return;
    if (agents?.length) setAgents(agents);
    requested = !!agents?.length;
  });
}

function load() {
  if (requested) return;
  requested = true;
  fetchInto();
}

/** Refetches the agents after a change that can alter them, such as a plugin toggle. */
export function refreshAgents() {
  requested = true;
  fetchInto();
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  load();
  return () => void listeners.delete(listener);
}

// A failed first load is retried once connectivity returns, while a component still waits on a name.
if (typeof window !== "undefined") {
  window.addEventListener("online", () => listeners.size > 0 && load());
}

/** How copy names an Agent: the server's name, else the registry id. */
export function resolveAgentDisplayName(agent: string | null | undefined, known: ReadonlyMap<string, string>): string {
  if (!agent) return "the Agent";
  return known.get(agent) ?? agent;
}

/** A resolver that re-renders its component once the server's names arrive. */
export function useAgentDisplayNames(): (agent: string | null | undefined) => string {
  const known = useSyncExternalStore(subscribe, () => names);
  return (agent) => resolveAgentDisplayName(agent, known);
}

/** The providers `agent` declares; a legacy `claude-code` Session runs the `claude` row's. */
export function resolveAgentProviders(
  agent: string | null | undefined,
  known: ReadonlyMap<string, AgentProviderInfo[]>,
): AgentProviderInfo[] {
  const key = agent === "claude-code" ? "claude" : agent;
  return (key && known.get(key)) || NO_PROVIDERS;
}

/** The providers `agent` declares, re-rendering once the server's list arrives. */
export function useAgentProviders(agent: string | null | undefined): AgentProviderInfo[] {
  const known = useSyncExternalStore(subscribe, () => providers);
  return resolveAgentProviders(agent, known);
}
