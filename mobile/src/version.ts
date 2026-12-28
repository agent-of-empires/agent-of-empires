/**
 * First number: the same as runtimeVersion in app.json, the builds an update over the air fits.
 * Second number: an update for them, or a new build they can still share updates with.
 */
export const VERSION = "0.1";

/** What this version brings, for the window after an update. */
export const NEWS = ["The first version."];

export interface News {
  version: string;
  news: string[];
}

/** What a loaded update says about itself (app.config.ts), or null when it says nothing. */
export function readNews(manifest: unknown): News | null {
  const { extra } = (manifest ?? {}) as { extra?: { expoClient?: { extra?: { update?: Partial<News> } } } };
  const update = extra?.expoClient?.extra?.update;
  if (typeof update?.version !== "string" || !Array.isArray(update.news)) return null;
  return { version: update.version, news: update.news.filter((text) => typeof text === "string") };
}
