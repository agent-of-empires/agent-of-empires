import { useEffect, useState } from "react";

import { fetchSettings } from "../lib/api";

/** Whether `sandbox.required` is on, read while `needed`. The dashboard can't change it, so it is read again when the
 *  window regains focus, as after an edit to the config file. */
export function useSandboxRequired(needed: boolean): boolean {
  const [required, setRequired] = useState(false);
  useEffect(() => {
    if (!needed) return;
    let current = true;
    const read = async () => {
      const settings = await fetchSettings();
      if (current && settings) setRequired(settings.sandbox?.required === true);
    };
    void read();
    const onFocus = () => void read();
    window.addEventListener("focus", onFocus);
    return () => {
      current = false;
      window.removeEventListener("focus", onFocus);
    };
  }, [needed]);
  return needed && required;
}
