import { cleanName, isOrigin, parseServer, sameName, type Server } from "./servers.ts";

const START = "aoe://servers#";
export const MOST = 20;
/** An address of this device itself means another one there. */
const ITSELF = /(^|\.)localhost\.?$|^127\.[\d.]+$|^\[::1\]$/;
export const staysHere = (server: Server) => ITSELF.test(new URL(server.origin).hostname);

export type SentList =
  | {
      ok: true;
      add: Server[];
      /** Already in the list. */
      known: Server[];
      refused: { address: string; why: string }[];
    }
  | { ok: false; error: string };

/** The list for another device of the same person: names and addresses, and nothing that signs in. */
export function listLink(servers: readonly Server[]): { ok: true; link: string } | { ok: false; error: string } {
  const sent = servers.filter((s) => !staysHere(s)).map((s) => [s.origin, s.name]);
  if (sent.length === 0) return { ok: false, error: "These addresses only work on this device." };
  if (sent.length > MOST) return { ok: false, error: `A list can have ${MOST} servers. This one has ${sent.length}.` };
  return { ok: true, link: START + encodeURIComponent(JSON.stringify(sent)) };
}

/** Null for anything but a sent list. It may come from anybody, so nothing is added before its addresses were shown. */
export function readList(text: string, servers: readonly Server[]): SentList | null {
  const link = text.trim();
  if (!link.startsWith(START)) return null;
  const damaged = { ok: false, error: "This list is damaged. Send it again." } as const;
  let sent: unknown;
  try {
    sent = JSON.parse(decodeURIComponent(link.slice(START.length)));
  } catch {
    return damaged;
  }
  if (!Array.isArray(sent) || sent.length === 0 || sent.length > MOST) return damaged;
  const entries: Server[] = [];
  for (const entry of sent) {
    const [origin, name] = Array.isArray(entry) ? (entry as unknown[]) : [];
    if (typeof origin !== "string" || typeof name !== "string" || !isOrigin(origin) || !origin.startsWith("https://"))
      return damaged;
    entries.push({ origin, name });
  }
  const read: SentList = { ok: true, add: [], known: [], refused: [] };
  for (const { origin, name } of entries) {
    const known = servers.find((s) => s.origin === origin);
    if (known && !read.known.includes(known)) read.known.push(known);
    if (known || read.add.some((s) => s.origin === origin)) continue;
    const { host } = new URL(origin);
    const parsed = parseServer(origin, "", [...servers, ...read.add]);
    if (!parsed.ok) {
      read.refused.push({ address: host, why: parsed.error });
      continue;
    }
    // Later the app shows the name alone, so it can't be one that belongs to another server, nor another's address.
    const label = [...cleanName(name)].slice(0, 60).join("").trim();
    const taken = [
      ...[...servers, ...read.add].map((s) => s.name),
      ...[...servers, ...entries]
        .filter((s) => s.origin !== origin)
        .flatMap((s) => {
          const url = new URL(s.origin);
          return [url.host, url.hostname];
        }),
    ];
    const free = (name: string) => !taken.some((other) => sameName(other, name));
    let unique = label && free(label) ? label : host;
    for (let n = 2; !free(unique); n++) unique = `${host} (${n})`;
    read.add.push({ origin, name: unique });
  }
  return read;
}
