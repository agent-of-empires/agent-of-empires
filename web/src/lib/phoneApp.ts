import { useEffect, useSyncExternalStore } from "react";
import { useServerDown } from "./connectionState";
import { isNativeApp } from "./platform";

/** What this page shows, for the app's list of servers. `connected` also while its first read is under way. */
export type PageState = "signed-out" | "unreachable" | "connected";

/** What the phone app gives a page it shows. It has its own list of servers, one for all the pages. */
interface PhoneApp {
  /** This server's name in the app's list. */
  serverName: string;
  openServers: () => void;
  /** Until a page says that it has a button for the list, the app shows one above it. */
  hasSwitcher: () => void;
  /** Missing in the first apps, which guess it from this page's requests. */
  pageIs?: (state: PageState) => void;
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
