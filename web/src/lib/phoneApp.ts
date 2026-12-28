import { useSyncExternalStore } from "react";
import { isNativeApp } from "./platform";

/** What the phone app gives a page it shows. It has its own list of servers, one for all the pages. */
interface PhoneApp {
  /** This server's name in the app's list. */
  serverName: string;
  openServers: () => void;
  /** Until a page says that it has a button for the list, the app shows one above it. */
  hasSwitcher: () => void;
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

/** Undefined in a browser. */
export const usePhoneAppServerName = () => useSyncExternalStore(onRename, () => phoneApp()?.serverName);
