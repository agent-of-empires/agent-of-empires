import { useEffect, useSyncExternalStore } from "react";
import { useServerDown } from "./connectionState";
import { isNativeApp } from "./platform";

/** What this page shows, for the app's list of servers. `connected` also while its first read is under way. */
export type PageState = "signed-out" | "unreachable" | "connected";

/** A recording by the app itself. */
export interface AppSound {
  /** Samples a second. */
  rate: number;
  /** What was recorded since the last call, once there is some; null when the recording is over. */
  read: () => Promise<Float32Array | null>;
  close: () => void;
}

/** What the phone app gives a page it shows. It has its own list of servers, one for all the pages. */
interface PhoneApp {
  /** This server's name in the app's list. */
  serverName: string;
  openServers: () => void;
  /** Until a page says that it has a button for the list, the app shows one above it. */
  hasSwitcher: () => void;
  /** Missing in the first apps, which guess it from this page's requests. */
  pageIs?: (state: PageState) => void;
  /** Only where a page gets no microphone from its web view, as on a Mac. Rejects with a sentence for the user. */
  openMicrophone?: () => Promise<AppSound>;
}

declare global {
  interface Window {
    aoeApp?: PhoneApp;
  }
}

export const phoneApp = () => (isNativeApp() ? window.aoeApp : undefined);

function onRename(listener: () => void) {
  window.addEventListener("aoe-app-renamed", listener);
  return () => window.removeEventListener("aoe-app-renamed", listener);
}

/** Tells the app what this page shows, once it does. */
export function usePhoneAppPageState(signedOut: boolean): void {
  const down = useServerDown();
  const state: PageState = signedOut ? "signed-out" : down ? "unreachable" : "connected";
  useEffect(() => phoneApp()?.pageIs?.(state), [state]);
}

/** Undefined in a browser. */
export const usePhoneAppServerName = () => useSyncExternalStore(onRename, () => phoneApp()?.serverName);
