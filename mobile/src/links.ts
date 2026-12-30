import type { Server } from "./servers.ts";

/**
 * Where a navigation inside a server's page goes. Another site must never load in the page that holds the sign-in.
 * Only the page in front may lead anywhere else.
 * `switch`: to another server of the list, as the switcher of a dashboard that does not know the app does.
 */
export function linkTarget(
  url: string,
  origin: string,
  isTopFrame: boolean,
  servers: readonly Server[],
  inFront: boolean,
): "page" | "switch" | "browser" | "nowhere" {
  // Frames are the plugin pages; the dashboard's own policy decides what they may load.
  if (!isTopFrame) return "page";
  let target: URL;
  try {
    target = new URL(url);
  } catch {
    return "nowhere";
  }
  // Either would replace the dashboard: an empty tab or a file it made. For those see windowTarget.
  if (["about:", "blob:"].includes(target.protocol)) return "nowhere";
  if (target.origin === origin) return "page";
  if (!inFront) return "nowhere";
  if (target.href === `${target.origin}/` && servers.some((s) => s.origin === target.origin)) return "switch";
  return ["https:", "http:", "mailto:"].includes(target.protocol) ? "browser" : "nowhere";
}

/**
 * The same for a new window, which the app does not have.
 * `save`: a file the page has made.
 * `page`: another address of this server, which loads its page again.
 * `wait`: the empty tab of web/src/lib/openInNewTab.ts. It opens the file itself once it sees that it got no tab.
 */
export function windowTarget(url: string, origin: string, servers: readonly Server[], inFront: boolean) {
  if (url === "about:blank") return "wait";
  if (!inFront) return "nowhere";
  if (url.startsWith(`blob:${origin}/`)) return "save";
  return linkTarget(url, origin, true, servers, inFront);
}

/** The other site to which a page's own address leads, as with a sign-in in front of a server. Null when it does not. */
export function leadsTo(url: string, origin: string): string | null {
  try {
    const to = new URL(url);
    return /^https?:$/.test(to.protocol) && to.origin !== origin ? to.host : null;
  } catch {
    return null;
  }
}
