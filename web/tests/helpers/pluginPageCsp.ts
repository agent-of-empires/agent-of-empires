import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const source = resolve(dirname(fileURLToPath(import.meta.url)), "../../../src/server/api/plugins.rs");
const literal = /const PLUGIN_PAGE_CSP: &str = "([^"]*)";/.exec(readFileSync(source, "utf8"))?.[1];
if (!literal) throw new Error(`no PLUGIN_PAGE_CSP in ${source}`);

/** The policy the daemon serves a plugin page with; a Rust `\` at a line's end joins it to the next. */
export const PLUGIN_PAGE_CSP = literal.replace(/\\\n\s*/g, "");
