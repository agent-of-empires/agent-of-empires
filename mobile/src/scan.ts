import { parseServer, readAddress, withScheme, type Server } from "./servers.ts";

export type Scanned =
  | {
      ok: true;
      server: Server;
      /** Already in the list. */
      known: boolean;
      /** Whether the link signs in with a number to compare; a token link may ask for the passphrase. */
      oneTime: boolean;
      /** Carries the code or the token: load it once, never store or show it. */
      firstUrl: string;
    }
  | { ok: false; error: string };

const NOT_OURS = "This is not a sign-in code from aoe.";

/** Reads a QR code or a pasted link. Only the links aoe makes pass, `/login#code=…` and `/?token=…`, as another page
 *  could ask for the passphrase in a server's name. `mac` lets `localhost` pass, where aoe can run on the device. */
export function readScan(text: string, servers: readonly Server[], mac = false): Scanned {
  const read = readAddress(text);
  if (!read.ok) return { ok: false, error: NOT_OURS };
  const { url } = read;
  const oneTime = url.pathname === "/login" && !url.search && /^#code=[a-z]{4}-?[a-z]{4}$/i.test(url.hash);
  const token = url.pathname === "/" && !url.hash && /^\?token=[\w-]+$/.test(url.search);
  if (!(oneTime || token)) return { ok: false, error: NOT_OURS };
  if (url.protocol !== "https:" && !(mac && url.hostname === "localhost")) {
    return {
      ok: false,
      error: "This server's address is not encrypted (http). In the terminal app, use Internet (HTTPS) or Tailscale.",
    };
  }
  const known = servers.find((s) => s.origin === url.origin);
  if (known) return { ok: true, server: known, known: true, oneTime, firstUrl: url.href };
  const parsed = parseServer(url.href, "", servers);
  return parsed.ok ? { ...parsed, known: false, oneTime } : parsed;
}

/** What was typed or pasted, when it signs in: aoe's own link, or an address with a code. Null for an address alone. */
export function readTyped(address: string, code: string, servers: readonly Server[], mac = false): Scanned | null {
  const letters = code.replace(/\s/g, "");
  if (!letters) return /[#?&](code|token)=/.test(address) ? readScan(withScheme(address), servers, mac) : null;
  if (!/^[a-z]{4}-?[a-z]{4}$/i.test(letters)) return { ok: false, error: "A code has 8 letters, such as BCDF-GHJK." };
  const read = readAddress(address);
  if (!read.ok) return read;
  // The code goes there without another question, so nothing in the address may name a second one.
  const { origin, href } = read.url;
  if (![`${origin}/`, `${origin}/login`].includes(href))
    return { ok: false, error: `With a code, enter only the server's address: ${origin}` };
  return readScan(`${origin}/login#code=${letters}`, servers, mac);
}
