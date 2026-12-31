import { useSyncExternalStore } from "react";
import { fetchAgents } from "./api";
import { reportError } from "./logger";
import type { AgentInfo } from "./types";

const NONE: ReadonlyMap<string, string> = new Map();
let names = NONE;
let requested = false;
const listeners = new Set<() => void>();

/** Replaces the names with the server's `display_name`s; an empty list is ignored. */
export function setAgentNames(agents: AgentInfo[]) {
  if (agents.length === 0) return;
  // A Map, so custom registry keys such as `constructor` never hit Object.prototype.
  names = new Map(agents.map((a) => [a.name, a.display_name]));
  listeners.forEach((l) => l());
}

let latest = 0;

function fetchInto() {
  const seq = ++latest;
  void fetchAgents()
    .then((agents) => {
      if (seq !== latest) return;
      if (agents?.length) setAgentNames(agents);
      requested = !!agents?.length;
    })
    .catch((error: unknown) => {
      if (seq === latest) requested = false;
      reportError(error);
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
