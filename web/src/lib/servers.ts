import { fetchSettings, updateSettings, type SettingsResponse } from "./api";

/** Another Daemon's own dashboard. */
export interface SavedServer {
  name: string;
  /** Its origin, such as `https://work.example.com`. */
  address: string;
}

/** Reads the stored `Name=https://host` entries, leaving out any a hand edit broke: a link must never run a script. */
export function readServers(value: unknown): SavedServer[] {
  if (!Array.isArray(value)) return [];
  return value.flatMap((entry) => {
    const at = String(entry).lastIndexOf("=");
    const address = originOf(String(entry).slice(at + 1));
    return at > 0 && address ? [{ name: String(entry).slice(0, at), address }] : [];
  });
}

export const parseServers = (settings: SettingsResponse | null | undefined) => readServers(settings?.web?.servers);

export const storeServers = (servers: SavedServer[]) => servers.map((s) => `${s.name}=${s.address}`);

/** Adds to the list as the Daemon has it now, which another tab may have changed. */
export async function saveServer(server: SavedServer): Promise<boolean> {
  const settings = await fetchSettings();
  if (!settings) return false;
  const servers = storeServers([...parseServers(settings), server]);
  return (await updateSettings({ web: { servers } })) === "committed";
}

function originOf(address: string): string | null {
  try {
    const url = new URL(address);
    return url.protocol === "https:" || url.protocol === "http:" ? url.origin : null;
  } catch {
    return null;
  }
}

/** The origin of a typed or pasted address; a pasted access link loses its token. */
export function typedAddress(typed: string): string | null {
  const text = typed.trim();
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(text)) return originOf(text);
  return originOf(`${/^(localhost|127\.|\[::1\])/i.test(text) ? "http" : "https"}://${text}`);
}

export const hostOf = (address: string) => new URL(address).host;

/** Why `address` can't join `servers`, or null. Cookies ignore the port, so a second Daemon on one host name would
 *  replace the first one's sign-in. */
export function addressProblem(address: string, servers: SavedServer[], here: string): string | null {
  const known = servers.find((s) => s.address === address);
  if (known) return `This address is already in the list, as ${known.name}.`;
  if (address === here) return null;
  const { hostname } = new URL(address);
  const clash = [...servers, { name: "This server", address: here }].find(
    (s) => new URL(s.address).hostname === hostname,
  );
  if (!clash) return null;
  return `${clash.name} already uses the host name ${hostname}. Ports of one host name share their sign-ins, so opening one can sign you out of the other. Give the new server its own host name, such as its Tailscale name.`;
}
