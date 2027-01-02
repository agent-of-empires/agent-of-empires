import { useCallback, useEffect, useState } from "react";
import {
  fetchMcpToggles,
  setMcpToggle,
  type McpToggleList,
  type McpToggleSwitch,
  type McpToggleTarget,
} from "../lib/api";

export type McpToggleScope =
  | { layer: "global" }
  | { layer: "profile"; profile: string }
  | { layer: "project"; project: string; profile?: string }
  | { layer: "session"; session: string; running?: boolean };

export interface McpTogglesState {
  list: McpToggleList | null;
  failed: boolean;
  busy: boolean;
  notice: string | null;
  pick: (key: string, enabled: boolean | null, which?: McpToggleSwitch) => Promise<void>;
  reload: () => void;
}

const switchListeners = new Set<() => void>();

export function onMcpSwitchesChanged(listener: () => void): () => void {
  switchListeners.add(listener);
  return () => {
    switchListeners.delete(listener);
  };
}

export function mcpSwitchesChanged() {
  switchListeners.forEach((listener) => listener());
}

const serverListeners = new Set<() => void>();

/** A server's definition changed, so its tools may have too. */
export function onMcpServersChanged(listener: () => void): () => void {
  serverListeners.add(listener);
  return () => {
    serverListeners.delete(listener);
  };
}

export function mcpServersChanged() {
  serverListeners.forEach((listener) => listener());
}

export function targetOf(scope: McpToggleScope): McpToggleTarget {
  switch (scope.layer) {
    case "global":
      return {};
    case "profile":
      return { profile: scope.profile };
    case "project":
      return { project: scope.project, profile: scope.profile };
    case "session":
      return { session: scope.session };
  }
}

export function useMcpToggles(scope: McpToggleScope, view: McpToggleScope = scope, skip = false): McpTogglesState {
  const [list, setList] = useState<McpToggleList | null>(null);
  const [failed, setFailed] = useState(false);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [generation, setGeneration] = useState(0);
  const target = targetOf(scope);
  const { profile, project, session } = targetOf(view);

  useEffect(() => {
    if (skip) return;
    let live = true;
    void fetchMcpToggles({ profile, project, session }).then((result) => {
      if (!live) return;
      setFailed(result === null);
      setList(result);
    });
    return () => {
      live = false;
    };
  }, [profile, project, session, generation, skip]);

  const reload = useCallback(() => setGeneration((n) => n + 1), []);

  const pick = async (key: string, enabled: boolean | null, which?: McpToggleSwitch) => {
    setBusy(true);
    const result = await setMcpToggle(scope.layer, key, enabled, target, which);
    setBusy(false);
    if (result.ok) {
      setNotice(null);
    } else {
      setNotice(result.code === "elevation_required" ? "Confirm your passphrase, then pick again." : result.message);
    }
    reload();
    mcpSwitchesChanged();
  };

  return { list, failed, busy, notice, pick, reload };
}
