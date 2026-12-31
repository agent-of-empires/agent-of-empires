import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

/** A string constant of the Daemon's source; a Rust `\` at a line's end joins it to the next. */
function rustString(file: string, name: string) {
  const source = resolve(dirname(fileURLToPath(import.meta.url)), "../../../src/server", file);
  const literal = new RegExp(`const ${name}: &str = "([^"]*)";`).exec(readFileSync(source, "utf8"))?.[1];
  if (!literal) throw new Error(`no ${name} in ${source}`);
  return literal.replace(/\\\n\s*/g, "");
}

/** The policy the daemon serves the dashboard with. */
export const DASHBOARD_CSP = rustString("access.rs", "CSP");

/** The policy the daemon serves a plugin page with. */
export const PLUGIN_PAGE_CSP = rustString("api/plugins.rs", "PLUGIN_PAGE_CSP");

const tokens = rustString("api/plugins.rs", "PLUGIN_PAGE_LINK_TOKENS");

/** The policy of a page whose plugin holds `browser_open`. */
export const PLUGIN_LINK_PAGE_CSP = PLUGIN_PAGE_CSP.replace(";", ` ${tokens};`);

/** The policy of a featured plugin's page. */
export const PLUGIN_IMAGE_PAGE_CSP = PLUGIN_PAGE_CSP.replace("img-src ", "img-src https: ");
