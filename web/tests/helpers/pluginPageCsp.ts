import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const source = resolve(dirname(fileURLToPath(import.meta.url)), "../../../src/server/api/plugins.rs");
const text = readFileSync(source, "utf8");
const literal = /const PLUGIN_PAGE_CSP: &str = "([^"]*)";/.exec(text)?.[1];
if (!literal) throw new Error(`no PLUGIN_PAGE_CSP in ${source}`);

/** The policy the daemon serves a plugin page with; a Rust `\` at a line's end joins it to the next. */
export const PLUGIN_PAGE_CSP = literal.replace(/\\\n\s*/g, "");

const tokens = /const PLUGIN_PAGE_LINK_TOKENS: &str = "([^"]*)";/.exec(text)?.[1];
if (!tokens) throw new Error(`no PLUGIN_PAGE_LINK_TOKENS in ${source}`);

/** The policy of a page whose plugin holds `browser_open`. */
export const PLUGIN_LINK_PAGE_CSP = PLUGIN_PAGE_CSP.replace(";", ` ${tokens};`);

/** The policy of a featured plugin's page. */
export const PLUGIN_IMAGE_PAGE_CSP = PLUGIN_PAGE_CSP.replace("img-src ", "img-src https: ");
