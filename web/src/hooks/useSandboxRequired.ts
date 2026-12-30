import { useEffect, useState } from "react";

import { fetchSettings } from "../lib/api";

/** Whether `sandbox.required` is on, read while `needed`. The dashboard can't change it, so it is read again when the
 *  window regains focus, as after an edit to the config file. */
export function useSandboxRequired(needed: boolean): boolean {
  const [required, setRequired] = useState(false);
  useEffect(() => {
    if (!needed) return;
    let latest = 0;
    const read = async () => {
      const mine = ++latest;
      const settings = await fetchSettings();
      // A slow earlier answer must not replace a newer one.
      if (mine === latest && settings) setRequired(settings.sandbox?.required === true);
    };
    void read();
    const onFocus = () => void read();
    window.addEventListener("focus", onFocus);
    return () => {
      latest = -1;
      window.removeEventListener("focus", onFocus);
    };
  }, [needed]);
  return needed && required;
}
