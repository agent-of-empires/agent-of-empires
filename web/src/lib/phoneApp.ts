import { useEffect, useEffectEvent, useSyncExternalStore } from "react";
import { useServerDown } from "./connectionState";
import { hasOtherUnsavedChanges } from "./fileEditGuard";
import { isNativeApp } from "./platform";
import { isAllowedHref, isInternalHref, toInternalPath } from "./pluginHref";
import { currentPath } from "./sessionRoute";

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
  /** Missing in older apps, whose settings open only from their list. */
  openSettings?: () => void;
  /** Until a page says that its Settings lead to the app's, the app keeps a row for them in its list. */
  hasSettings?: (has: boolean) => void;
  /** Missing in the first apps, which guess it from this page's requests. */
  pageIs?: (state: PageState) => void;
  /** Only where a page gets no microphone from its web view, as on a Mac. Rejects with a sentence for the user. */
  openMicrophone?: () => Promise<AppSound>;
  /** What needs the user on this server, and when that changed last by its clock. Missing in the first apps. */
  setCount?: (badge: number, badgeAt: number) => void;
}

declare global {
  interface Window {
    aoeApp?: PhoneApp;
  }
}

export const phoneApp = () => (isNativeApp() ? window.aoeApp : undefined);

let told: { count: number; at: number } | undefined;

/** Passes the server's number on for the app's icon when it has changed. */
export function tellAppCount(needsYou: { count: number; at: number }): void {
  if (needsYou.at === told?.at) return;
  told = needsYou;
  phoneApp()?.setCount?.(told.count, told.at);
}

/** The app keeps a number only while its notifications are on, so it needs it once more after that. */
export function tellAppCountAgain(): void {
  if (told) phoneApp()?.setCount?.(told.count, told.at);
}

function onRename(listener: () => void) {
  window.addEventListener("aoe-app-renamed", listener);
  return () => window.removeEventListener("aoe-app-renamed", listener);
}

let settingsFailed = false;

/** Tells the app whether this page's Settings lead to its own. Once their view failed to load, only a reload helps. */
export function tellAppOfSettings({ failed = false } = {}): void {
  settingsFailed ||= failed;
  phoneApp()?.hasSettings?.(!settingsFailed);
}

/** Tells the app what this page shows, once it does. */
export function usePhoneAppPageState(signedOut: boolean): void {
  const down = useServerDown();
  const state: PageState = signedOut ? "signed-out" : down ? "unreachable" : "connected";
  useEffect(() => phoneApp()?.pageIs?.(state), [state]);
}

/** Something under way adds a promise to its `detail`: whether the page may go, once it is done. */
export const BEFORE_GOING = "aoe-before-going";

/** Has `open` show the address of a tapped notification. The app loads one that the page does not take. */
export function usePhoneAppLinks(open: (path: string) => void): void {
  const show = useEffectEvent(open);
  useEffect(() => {
    const onOpen = (event: Event) => {
      const href: unknown = (event as CustomEvent).detail;
      if (!isAllowedHref(href) || !isInternalHref(href)) return;
      const path = toInternalPath(href);
      if (path !== currentPath() && hasOtherUnsavedChanges()) return;
      event.preventDefault();
      // The app gets its answer first: a question about a file edit would hold it up.
      const go = async () => {
        const ends: Promise<boolean>[] = [];
        window.dispatchEvent(new CustomEvent(BEFORE_GOING, { detail: ends }));
        if (!ends.length) show(path);
        // Asks again, as something else may have begun meanwhile.
        else if ((await Promise.all(ends)).every(Boolean)) void go();
      };
      setTimeout(go);
    };
    window.addEventListener("aoe-app-open", onOpen);
    return () => window.removeEventListener("aoe-app-open", onOpen);
  }, []);
}

/** Undefined in a browser. */
export const usePhoneAppServerName = () => useSyncExternalStore(onRename, () => phoneApp()?.serverName);
