import { useEffect, useState } from "react";

import { fetchDockerStatus } from "../../lib/api";
import type { DockerStatusResponse } from "../../lib/types";

export type RuntimeState = "running" | "stopped" | "missing" | "unknown";

/** What to do, ending in a command shown as code when there is one. */
export interface RuntimeHint {
  text: string;
  command?: string;
}

/** How each runtime is started once installed. */
const START: Record<string, RuntimeHint> = {
  docker: { text: "Start Docker Desktop or the Docker service." },
  podman: { text: "Start Podman. On a Mac, run", command: "podman machine start" },
  apple_container: { text: "Run", command: "container system start" },
};

/** The runtime's state and what to do about it; `null` until the Daemon has answered. */
export function runtimeStatusView(
  status: DockerStatusResponse | null,
): { state: RuntimeState; label: string; hint: RuntimeHint | null } | null {
  if (!status || status.installed === undefined) return null;
  const name = status.runtime_name ?? "the container runtime";
  if (status.available) return { state: "running", label: "Running", hint: null };
  if (status.installed === null) return { state: "unknown", label: "Couldn't check", hint: null };
  if (status.installed) {
    return { state: "stopped", label: "Not running", hint: START[status.runtime ?? ""] ?? { text: `Start ${name}.` } };
  }
  return { state: "missing", label: "Not installed", hint: { text: `Install ${name} to run Sessions in a sandbox.` } };
}

/** The configured runtime's status while `enabled`, read again whenever `reloadKey` changes. Until the new read
 *  answers there is none, so a status never shows beside a runtime it does not describe. */
export function useRuntimeStatus(enabled: boolean, reloadKey: number): DockerStatusResponse | null {
  const [read, setRead] = useState<{ key: number; status: DockerStatusResponse } | null>(null);
  useEffect(() => {
    if (!enabled) return;
    let live = true;
    void fetchDockerStatus().then((status) => {
      if (live) setRead({ key: reloadKey, status });
    });
    return () => {
      live = false;
    };
  }, [enabled, reloadKey]);
  return read?.key === reloadKey ? read.status : null;
}
