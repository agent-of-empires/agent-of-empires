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

/** What the switcher shows: this server's own name, empty until it has one, and the others. */
export interface ServerList {
  ownName: string;
  others: SavedServer[];
}

export const readOwnName = (value: unknown) => (typeof value === "string" ? value : "");

export const parseServers = (settings: SettingsResponse | null | undefined): ServerList => ({
  ownName: readOwnName(settings?.web?.server_name),
  others: readServers(settings?.web?.servers),
});

/** True once saved, the reason when the list refuses the change, false when the save failed. */
export type ServerSave = true | false | string;

const patchServers = async (servers: string[]) => (await updateSettings({ web: { servers } })) === "committed";

let lastEdit: Promise<unknown> = Promise.resolve();

/** Saves `edit` of the list as the Daemon has it now, which another window may have changed. Edits run one at a time,
 *  so a quick second one starts from the first. */
function editServers(
  edit: (now: SavedServer[]) => SavedServer[] | string,
  save: (servers: string[]) => Promise<boolean>,
): Promise<ServerSave> {
  const run = lastEdit.then(async () => {
    const settings = await fetchSettings();
    if (!settings) return false;
    const next = edit(parseServers(settings).others);
    return typeof next === "string" ? next : save(next.map((s) => `${s.name}=${s.address}`));
  });
  lastEdit = run.catch(() => undefined);
  return run;
}

export const addServer = (server: SavedServer, save = patchServers) =>
  editServers((now) => addressProblem(server.address, now, window.location.origin) ?? [...now, server], save);

export const removeServer = ({ name, address }: SavedServer, save = patchServers) =>
  editServers((now) => now.filter((s) => s.name !== name || s.address !== address), save);

function originOf(address: string): string | null {
  try {
    const url = new URL(address);
    return url.protocol === "https:" || url.protocol === "http:" ? url.origin : null;
  } catch {
    return null;
  }
}

/** The origin of a typed or pasted address; a pasted access link loses its token. Without a scheme, `localhost` and
 *  an IP address get http, since neither usually has a certificate. */
export function typedAddress(typed: string): string | null {
  const text = typed.trim();
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(text)) return originOf(text);
  const plain = originOf(`http://${text}`);
  if (plain && /^(localhost|\[.*\]|[\d.]+)$/.test(new URL(plain).hostname)) return plain;
  return originOf(`https://${text}`);
}

export const hostOf = (address: string) => new URL(address).host;

/** The host, with the scheme only where it is http. */
export const addressLabel = (address: string) => (address.startsWith("http://") ? address : hostOf(address));

/** Why `address` can't join `servers`, or null. Cookies ignore the port, so a second Daemon on one host name would
 *  replace the first one's sign-in. */
function addressProblem(address: string, servers: SavedServer[], here: string): string | null {
  const known = servers.find((s) => s.address === address);
  if (known) return `This address is already in the list, as ${known.name}.`;
  if (address === here) return "This is the server you are on.";
  const { hostname } = new URL(address);
  const clash = [...servers, { name: "This server", address: here }].find(
    (s) => new URL(s.address).hostname === hostname,
  );
  if (!clash) return null;
  return `${clash.name} already uses the host name ${hostname}. Ports of one host name share their sign-ins, so opening one can sign you out of the other. Give the new server its own host name, such as its Tailscale name.`;
}
