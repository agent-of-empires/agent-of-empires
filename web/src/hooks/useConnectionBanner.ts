import { useEffect, useState } from "react";
import { isServerDown, onServerDownChange } from "../lib/connectionState";

const RECONNECTED_FLASH_MS = 3000;

export type ConnectionBannerState = "down" | "reconnected";

/** `down` while the Daemon is unreachable, then `reconnected` for a brief flash once it returns. */
export function useConnectionBanner(): ConnectionBannerState | null {
  const [state, setState] = useState<ConnectionBannerState | null>(() => (isServerDown() ? "down" : null));

  useEffect(() => {
    let flash: ReturnType<typeof setTimeout> | undefined;
    const unsubscribe = onServerDownChange((down) => {
      clearTimeout(flash);
      if (down) {
        setState("down");
        return;
      }
      setState("reconnected");
      flash = setTimeout(() => setState(null), RECONNECTED_FLASH_MS);
    });
    return () => {
      unsubscribe();
      clearTimeout(flash);
    };
  }, []);

  return state;
}

/** Hide the terminal's reconnect notice for short background-resume redials. */
const RECONNECTING_GRACE_MS = 2000;

export type TerminalBanner = "exited" | "reconnecting" | "lost" | null;

interface TerminalConnection {
  connected: boolean;
  reconnecting: boolean;
  retryCount: number;
  paneDead?: boolean;
}

export function useTerminalConnectionBanner(
  { connected, reconnecting, retryCount, paneDead }: TerminalConnection,
  maxRetries: number,
): TerminalBanner {
  const daemon = useConnectionBanner();
  const [slow, setSlow] = useState(false);
  useEffect(() => {
    if (!reconnecting) return;
    const timer = setTimeout(() => setSlow(true), RECONNECTING_GRACE_MS);
    return () => {
      clearTimeout(timer);
      setSlow(false);
    };
  }, [reconnecting]);
  if (connected) return null;
  if (paneDead) return "exited";
  if (reconnecting) return slow && daemon !== "down" ? "reconnecting" : null;
  return retryCount >= maxRetries ? "lost" : null;
}
