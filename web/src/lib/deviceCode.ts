// The one-time code that signs in this browser from a device that is already signed in. It arrives as `#code=` in the
// scanned link, or typed. It is kept in memory only.

const FORM = /^[BCDFGHJKLMNPQRSTVWXZ]{8}$/;

/** The code in what someone typed, pasted or scanned: the code itself, or a link that carries it. */
export function parseDeviceCode(input: string): string | null {
  const fragment = /#code=([^&]*)$/.exec(input.trim());
  const code = (fragment ? fragment[1]! : input).replace(/[\s-]/g, "").toUpperCase();
  return FORM.test(code) ? code : null;
}

/** Takes a scanned code out of the address bar and the history entry, before anything else can read or keep it. */
function captureFromUrl(): string | null {
  if (typeof window === "undefined" || !window.location.hash.startsWith("#code=")) return null;
  const code = parseDeviceCode(window.location.hash);
  window.history.replaceState(null, "", "/");
  return code;
}

/** The code the link that opened this page carried. */
export const scannedDeviceCode = captureFromUrl();
