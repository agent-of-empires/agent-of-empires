import { useCallback, useEffect, useState } from "react";
import { fetchTips, markTipSeen, setShowTips, type TipDto } from "../lib/api";
import { isNativeApp } from "../lib/platform";

/** Sessions a user must have created before a tip opens on its own, so early visits stay uninterrupted. */
const TIPS_AUTO_POP_MIN_SESSIONS = 5;

/** The tip in `src/tips.rs` that says to install the dashboard from a browser, which the native app can't do. */
const INSTALL_TIP_ID = "install-dashboard-pwa";

export interface TipsAutoPopGate {
  loaded: boolean;
  hasUnseen: boolean;
  /** Sessions ever created, as the Daemon counted them when the tips loaded. */
  sessionsCreated: number;
  dashboardSettled: boolean;
  automated: boolean;
}

export function shouldAutoPopTips(g: TipsAutoPopGate): boolean {
  return (
    g.loaded && g.hasUnseen && g.sessionsCreated >= TIPS_AUTO_POP_MIN_SESSIONS && g.dashboardSettled && !g.automated
  );
}

export interface UseTipsResult {
  enabled: boolean;
  tips: TipDto[];
  loaded: boolean;
  hasUnseen: boolean;
  sessionsCreated: number;
  isOpen: boolean;
  startIndex: number;
  open: () => void;
  close: () => void;
  markSeen: (id: string) => void;
  setEnabled: (enabled: boolean) => void;
}

export function useTips(): UseTipsResult {
  const [enabled, setEnabledState] = useState(false);
  const [tips, setTips] = useState<TipDto[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [sessionsCreated, setSessionsCreated] = useState(0);
  const [isOpen, setIsOpen] = useState(false);
  const [startIndex, setStartIndex] = useState(0);

  useEffect(() => {
    let active = true;
    fetchTips().then((resp) => {
      if (!active) return;
      if (resp) {
        setEnabledState(resp.enabled);
        setTips(isNativeApp() ? resp.tips.filter((t) => t.id !== INSTALL_TIP_ID) : resp.tips);
        setSessionsCreated(resp.sessions_created);
      }
      setLoaded(true);
    });
    return () => {
      active = false;
    };
  }, []);

  const markSeen = useCallback((id: string) => {
    setTips((prev) => prev.map((t) => (t.id === id ? { ...t, seen: true } : t)));
    void markTipSeen(id);
  }, []);

  const setEnabled = useCallback((next: boolean) => {
    setEnabledState(next);
    void setShowTips(next);
  }, []);

  const firstUnseen = tips.findIndex((t) => !t.seen);

  // Capture the index before marking seen, which shifts firstUnseen.
  const open = useCallback(() => {
    const idx = firstUnseen === -1 ? 0 : firstUnseen;
    setStartIndex(idx);
    setIsOpen(true);
    const tip = tips[idx];
    if (tip && !tip.seen) markSeen(tip.id);
  }, [tips, firstUnseen, markSeen]);

  const close = useCallback(() => setIsOpen(false), []);

  return {
    enabled,
    tips,
    loaded,
    hasUnseen: enabled && firstUnseen !== -1,
    sessionsCreated,
    isOpen,
    startIndex,
    open,
    close,
    markSeen,
    setEnabled,
  };
}
