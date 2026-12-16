import { useSyncExternalStore } from "react";
import { listen } from "./domEvents";

const subscribeOnline = (cb: () => void) => listen(cb, [window, "online"], [window, "offline"]);

/** `navigator.onLine`, kept current by the online and offline events. */
export function useOnline(): boolean {
  return useSyncExternalStore(
    subscribeOnline,
    () => navigator.onLine,
    () => true,
  );
}
