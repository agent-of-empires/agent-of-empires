export interface Server {
  /** Scheme, host and port: the key, and all that is stored besides the name. */
  origin: string;
  name: string;
}

export type ParsedServer =
  | { ok: true; server: Server; /** May carry a token; load it once and never store it. */ firstUrl: string }
  | { ok: false; error: string };

/** An address as people type it. */
export function withScheme(address: string): string {
  const text = address.trim();
  return /^[a-z][a-z0-9+.-]*:\/\//i.test(text) ? text : `https://${text}`;
}

/** What a text can hold without showing it. The URL parser drops most of them. */
const HIDDEN =
  /[\s\u0000-\u001f\u007f-\u009f\u00ad\u034f\u061c\u115f\u1160\u17b4\u17b5\u180b-\u180f\u200b-\u200f\u202a-\u202e\u2060-\u206f\u2800\u3164\ufe00-\ufe0f\ufeff\uffa0\ufff0-\ufffb\u{e0000}-\u{e0fff}]/u;

/** A name as it shows, without what a text can hide. */
export function cleanName(name: string): string {
  return name
    .replace(new RegExp(HIDDEN, "gu"), (hidden) => (/\s/.test(hidden) ? " " : ""))
    .replace(/\s+/g, " ")
    .trim();
}

/** Whether two names look the same to a person. */
export function sameName(one: string, other: string): boolean {
  const seen = (name: string) => cleanName(name.normalize("NFKC")).toLowerCase();
  return seen(one) === seen(other);
}

/** Refuses an address that looks like another server's than the one it leads to. */
export function readAddress(address: string): { ok: true; url: URL } | { ok: false; error: string } {
  const text = withScheme(address);
  if (HIDDEN.test(text))
    return { ok: false, error: "This address has a space or a hidden character in it. Type it again." };
  let url: URL;
  try {
    url = new URL(text);
  } catch {
    return { ok: false, error: "That is not a web address." };
  }
  if (url.username || url.password)
    return {
      ok: false,
      error: `This address has a user name in it and leads to ${url.host}. Enter the address alone.`,
    };
  return { ok: true, url };
}

export function parseServer(address: string, name: string, existing: readonly Server[]): ParsedServer {
  const read = readAddress(address);
  if (!read.ok) return read;
  const { url } = read;
  if (url.protocol !== "https:" && !(url.protocol === "http:" && url.hostname === "localhost")) {
    return { ok: false, error: "The address must start with https://." };
  }
  if (existing.some((s) => s.origin === url.origin)) return { ok: false, error: "This server is already in the list." };
  // Cookies ignore the port, so the second server's sign-in would replace the first one's.
  if (existing.some((s) => new URL(s.origin).hostname === url.hostname)) {
    return { ok: false, error: "Another server in the list uses this host name. They would sign each other out." };
  }
  // The first part of a name says enough, that of an address of numbers does not.
  const isNumbers = /^[\d.]+$|^\[/.test(url.hostname);
  const short = isNumbers ? url.host : url.hostname.split(".")[0] || url.hostname;
  const taken = existing.some((s) => sameName(s.name, short));
  const label = name.trim() || (taken ? url.host : short);
  return { ok: true, server: { origin: url.origin, name: label }, firstUrl: url.href };
}

export function isOrigin(text: string): boolean {
  try {
    return new URL(text).origin === text;
  } catch {
    return false;
  }
}

/** Null for a list that is damaged as a whole. A single broken server is left out. */
export function readStoredServers(json: string | null): Server[] | null {
  if (json === null) return [];
  try {
    const data: unknown = JSON.parse(json);
    if (!Array.isArray(data)) return null;
    const servers = data.flatMap((s: Partial<Server> | null) =>
      typeof s?.origin === "string" && typeof s.name === "string" && isOrigin(s.origin)
        ? [{ origin: s.origin, name: s.name }]
        : [],
    );
    return servers.length === 0 && data.length > 0 ? null : servers;
  } catch {
    return null;
  }
}

/**
 * The list the user keeps. Each change works on the newest list, also after a question or a wait, and there is none
 * before the stored list was read: it would be written over.
 */
export function serverList(show: (servers: Server[]) => void, store: (json: string) => void) {
  let servers: Server[] | null = null;
  return {
    now: (): readonly Server[] => servers ?? [],
    /** False for a damaged list, which stays as it is. */
    read(json: string | null): boolean {
      servers = readStoredServers(json);
      if (servers) show(servers);
      return !!servers;
    },
    change(edit: (servers: readonly Server[]) => Server[]) {
      if (!servers) return;
      servers = edit(servers);
      show(servers);
      store(JSON.stringify(servers));
    },
  };
}
