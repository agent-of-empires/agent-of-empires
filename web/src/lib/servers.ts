import { WRITE_RECEIPT_DEADLINE_MS, fetchSettings, updateSettings, type SettingsResponse } from "./api";
import { notifySettingsChanged } from "./settingsEvents";
import { UNCERTAIN_ERROR } from "./settingsStore";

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

/** True once saved, the reason when the list refuses the change or the save can't be confirmed, false when it failed. */
export type ServerSave = true | false | string;

const SERVERS_SAVED_EVENT = "aoe:servers-saved";

/** Hands `listener` the other servers as each confirmed edit leaves them, so it needs no read that could fail. */
export function onServersSaved(listener: (others: SavedServer[]) => void): () => void {
  const handle = (e: Event) => listener((e as CustomEvent<SavedServer[]>).detail);
  window.addEventListener(SERVERS_SAVED_EVENT, handle);
  return () => window.removeEventListener(SERVERS_SAVED_EVENT, handle);
}

const announceSaved = (others: SavedServer[]) =>
  window.dispatchEvent(new CustomEvent(SERVERS_SAVED_EVENT, { detail: others }));

const MAX_SENDS = 2;

/** The list after one change, or why it is refused. */
type Edit = (now: SavedServer[]) => SavedServer[] | string;

/** Servers with an unconfirmed edit: its save may still land, until a newer one is committed and the Daemon drops it. */
let inDoubt: SavedServer[] = [];

/** Applies `edit`, a change of `server` alone, to the list as the Daemon has it now, which another window may have
 *  changed. While any server is in doubt only a committed save counts, even when the edit is already there. */
async function saveEdit(server: SavedServer, edit: Edit, signal: AbortSignal): Promise<ServerSave> {
  for (let sends = 0; ; sends++) {
    const settings = await fetchSettings(undefined, signal);
    // Not saved now, but an earlier save of the same server may have landed.
    const notSaved = inDoubt.some(sameServer(server)) && UNCERTAIN_ERROR;
    if (!settings) return notSaved;
    const now = parseServers(settings).others;
    const next = edit(now);
    if (typeof next === "string") return next;
    if (next.length === now.length && inDoubt.length === 0) {
      notifySettingsChanged();
      announceSaved(now);
      return true;
    }
    if (sends === MAX_SENDS) return UNCERTAIN_ERROR;
    const servers = next.map((s) => `${s.name}=${s.address}`);
    const outcome = await updateSettings({ web: { servers } }, undefined, signal);
    if (outcome === "committed") {
      inDoubt = [];
      announceSaved(next);
      return true;
    }
    if (outcome === "rejected") return notSaved;
    inDoubt.push(server);
  }
}

let lastEdit: Promise<unknown> = Promise.resolve();

/** Edits run one at a time, so a quick second one starts from the first. The deadline includes the wait. */
function editServers(server: SavedServer, edit: Edit): Promise<ServerSave> {
  const signal = AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS);
  const run = lastEdit.then(() => saveEdit(server, edit, signal));
  lastEdit = run.catch(() => undefined);
  return run;
}

const sameServer = (a: SavedServer) => (b: SavedServer) => a.name === b.name && a.address === b.address;

export const addServer = (server: SavedServer) =>
  editServers(server, (now) =>
    now.some(sameServer(server))
      ? now
      : (addressProblem(server.address, now, window.location.origin) ?? [...now, server]),
  );

export const removeServer = (server: SavedServer) =>
  editServers(server, (now) => now.filter((s) => !sameServer(server)(s)));

/** An unconfirmed save of this server's name may still land, until a newer one is committed and the Daemon drops it. */
let nameInDoubt = false;

/** Names this server; an empty name removes it. */
export async function nameServer(name: string): Promise<ServerSave> {
  const signal = AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS);
  const outcome = await updateSettings({ web: { server_name: name } }, undefined, signal);
  if (outcome !== "rejected") nameInDoubt = outcome === "uncertain";
  return outcome === "committed" || (nameInDoubt && UNCERTAIN_ERROR);
}

function originOf(address: string): string | null {
  try {
    const url = new URL(address);
    return url.protocol === "https:" || url.protocol === "http:" ? url.origin : null;
  } catch {
    return null;
  }
}

/** The origin of a typed or pasted address; a pasted access link loses its token. Without a scheme, an IP
 *  address, a name without a dot and one with a private ending such as `.local` get http, since they usually have no
 *  certificate, except at port 443. */
export function typedAddress(typed: string): string | null {
  const text = typed.trim();
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(text)) return originOf(text);
  const plain = originOf(`http://${text}`);
  if (plain) {
    const { hostname, port } = new URL(plain);
    const local = /^([^.]+\.?|[\d.]+|.*\.(local|lan|home\.arpa|internal)\.?)$/.test(hostname);
    if (local && port !== "443") return plain;
  }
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
