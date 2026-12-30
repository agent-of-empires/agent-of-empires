import { useCallback, useEffect, useRef, useState } from "react";
import { fetchAbout, fetchProjects } from "../lib/api";
import { onDaemonChanged } from "../lib/connectionState";
import type { ProjectInfo } from "../lib/types";

const LOAD_DEADLINE_MS = 15000;
const RETRY_MS = 5000;

interface ProjectRegistry {
  profile: string | null;
  projects: ProjectInfo[];
  ready: boolean;
}

interface ActiveRead {
  controller: AbortController;
  deadline: ReturnType<typeof setTimeout>;
  finish: () => void;
}

// Rows retain their read profile; unresolved or stale reads never admit mutations.
export function useProjects(): ProjectRegistry & { refresh: () => Promise<void> } {
  const [registry, setRegistry] = useState<ProjectRegistry>({ profile: null, projects: [], ready: false });
  const generation = useRef(0);
  const active = useRef<ActiveRead | null>(null);
  const load = useCallback((): Promise<void> => {
    const request = ++generation.current;
    if (active.current) {
      clearTimeout(active.current.deadline);
      active.current.controller.abort();
      active.current.finish();
    }
    const controller = new AbortController();
    return new Promise<void>((finish) => {
      const deadline = setTimeout(() => {
        if (request !== generation.current) return;
        generation.current++;
        controller.abort();
        active.current = null;
        finish();
      }, LOAD_DEADLINE_MS);
      active.current = { controller, deadline, finish };
      void (async () => {
        try {
          const profile = (await fetchAbout(controller.signal))?.profile;
          if (request !== generation.current || !profile) return;
          setRegistry((current) => (current.profile === profile ? current : { profile, projects: [], ready: false }));
          const projects = await fetchProjects({ profile }, controller.signal);
          if (request !== generation.current || projects === null) return;
          setRegistry({ profile, projects, ready: true });
        } finally {
          clearTimeout(deadline);
          if (request === generation.current) active.current = null;
          finish();
        }
      })();
    });
  }, []);

  useEffect(() => {
    const requests = generation;
    const reads = active;
    void load();
    const onFocus = () => {
      if (document.visibilityState === "visible") void load();
    };
    window.addEventListener("focus", onFocus);
    document.addEventListener("visibilitychange", onFocus);
    // A restarted Daemon may serve another profile, so no write starts until the registry is read again.
    const offDaemonChanged = onDaemonChanged(() => {
      setRegistry((current) => ({ ...current, ready: false }));
      void load();
    });
    return () => {
      offDaemonChanged();
      requests.current++;
      if (reads.current) {
        clearTimeout(reads.current.deadline);
        reads.current.controller.abort();
        reads.current.finish();
        reads.current = null;
      }
      window.removeEventListener("focus", onFocus);
      document.removeEventListener("visibilitychange", onFocus);
    };
  }, [load]);

  // Writes stay blocked until a read succeeds, so a failed one is tried again rather than left to the next focus.
  useEffect(() => {
    if (registry.ready) return;
    const retry = setInterval(() => {
      if (!active.current) void load();
    }, RETRY_MS);
    return () => clearInterval(retry);
  }, [registry.ready, load]);

  return { ...registry, refresh: load };
}
