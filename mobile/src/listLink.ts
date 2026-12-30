import { isOrigin, parseServer, type Server } from "./servers.ts";

const START = "aoe://servers#";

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
export const listLink = (servers: readonly Server[]): string =>
  START +
  encodeURIComponent(
    // An address of this device itself means another one there.
    JSON.stringify(servers.filter((s) => s.origin.startsWith("https://")).map((s) => [s.origin, s.name])),
  );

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
  if (!Array.isArray(sent) || sent.length === 0 || sent.length > 100) return damaged;
  const read: SentList = { ok: true, add: [], known: [], refused: [] };
  for (const entry of sent) {
    const [origin, name] = Array.isArray(entry) ? (entry as unknown[]) : [];
    if (typeof origin !== "string" || typeof name !== "string" || !isOrigin(origin) || !origin.startsWith("https://"))
      return damaged;
    const known = servers.find((s) => s.origin === origin);
    if (known) read.known.push(known);
    if (known || read.add.some((s) => s.origin === origin)) continue;
    const parsed = parseServer(origin, name.replace(/\s+/g, " ").slice(0, 60), [...servers, ...read.add]);
    if (parsed.ok) read.add.push(parsed.server);
    else read.refused.push({ address: new URL(origin).host, why: parsed.error });
  }
  return read;
}
