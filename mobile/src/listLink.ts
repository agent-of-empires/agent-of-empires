import { isOrigin, parseServer, type Server } from "./servers.ts";

const START = "aoe://servers#";
const MOST = 100;
/** An address of this device itself means another one there. */
const ITSELF = /(^|\.)localhost\.?$|^127\.[\d.]+$|^\[::1\]$/;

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
  const sent = servers.filter((s) => !ITSELF.test(new URL(s.origin).hostname)).map((s) => [s.origin, s.name]);
  if (sent.length === 0) return { ok: false, error: "These addresses only work on this device." };
  if (sent.length > MOST) return { ok: false, error: `A list can have ${MOST} servers. This one has ${sent.length}.` };
  return { ok: true, link: START + encodeURIComponent(JSON.stringify(sent)) };
}

/** The links that open the app. The one it was started with can come after a newer one, and is old then. */
export function hearLinks(
  from: {
    getInitialURL: () => Promise<string | null | undefined>;
    addEventListener: (type: "url", heard: (event: { url: string }) => void) => { remove: () => void };
  },
  onLink: (link: string) => void,
): () => void {
  let newer = false;
  const heard = from.addEventListener("url", ({ url }) => {
    newer = true;
    onLink(url);
  });
  from.getInitialURL().then(
    (url) => {
      if (url && !newer) onLink(url);
    },
    () => {},
  );
  return () => {
    newer = true;
    heard.remove();
  };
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
