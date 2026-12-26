// The one-time code that signs in this browser from a device that is already signed in. It arrives as `#code=` in the
// scanned link, or typed. It is kept in memory only.

const FORM = /^[BCDFGHJKLMNPQRSTVWXZ]{8}$/;

/** The code in what someone typed, pasted or scanned: the code itself, or a link that carries it. */
export function parseDeviceCode(input: string): string | null {
  const fragment = /#code=([^&]*)$/.exec(input.trim());
  const code = (fragment ? fragment[1]! : input).replace(/[\s-]/g, "").toUpperCase();
  return FORM.test(code) ? code : null;
}

export const DEVICE_CODE_HINT = "A code has 8 letters, such as BCDF-GHJK.";

/** The Daemon's tokens have 32 or 64 characters. */
const SHORTEST_TOKEN = 32;

/** Whether something that is no code was meant as one: a broken code link, or typing too short for any token. */
export function isMistypedCode(input: string): boolean {
  if (/[?&]token=/.test(input)) return false;
  const typed = input.replace(/[\s-]/g, "");
  return typed.includes("#code=") || (!typed.includes("/") && typed.length < SHORTEST_TOKEN);
}

/** Takes a scanned code out of the address bar and this tab's history entry. The browser's own history may keep the link. */
function captureFromUrl(): string | null {
  if (typeof window === "undefined" || !window.location.hash.startsWith("#code=")) return null;
  const code = parseDeviceCode(window.location.hash);
  window.history.replaceState(null, "", "/");
  return code;
}

/** The code the link that opened this page carried. */
export const scannedDeviceCode = captureFromUrl();
