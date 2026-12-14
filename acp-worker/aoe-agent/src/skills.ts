/**
 * Agent Skills discovery for the bundled adapter.
 *
 * `Read` reaches the session worktree only, because AoE scopes its ACP `fs/*`
 * requests there, and skills live under `~/.agents/skills`. So the adapter
 * reads them itself from disk and hands the model a catalog plus a `Skill`
 * tool. Kept free of ACP so the logic is testable on its own.
 */

import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";

/** Reject a `SKILL.md` larger than this before parsing, as AoE does. */
export const MAX_SKILL_MD_BYTES = 1024 * 1024;

/** One discoverable skill: its frontmatter identity and its `SKILL.md`. */
export interface SkillEntry {
  name: string;
  description: string;
  /** Absolute path of the `SKILL.md` file. */
  path: string;
}

/** The roots to scan: `$AOE_AGENT_SKILLS_DIR` split on `:`, else `~/.agents/skills`. */
export function skillRoots(env: NodeJS.ProcessEnv): string[] {
  const configured = env.AOE_AGENT_SKILLS_DIR;
  if (configured !== undefined) {
    const roots = configured
      .split(":")
      .map((root) => root.trim())
      .filter((root) => root.length > 0);
    if (roots.length > 0) return roots;
  }
  return [path.join(os.homedir(), ".agents", "skills")];
}

/**
 * Find the skills in `roots`: each child directory's `SKILL.md`, listed under
 * its frontmatter `name` rather than its directory name. A missing root, an
 * unreadable or oversized file, or a file without a usable frontmatter `name`
 * is skipped, never thrown.
 */
export function discoverSkills(roots: string[]): SkillEntry[] {
  const found: SkillEntry[] = [];
  for (const root of roots) {
    let children: fs.Dirent[];
    try {
      children = fs.readdirSync(root, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const child of children) {
      if (child.name.startsWith(".") || !child.isDirectory()) continue;
      const file = path.join(root, child.name, "SKILL.md");
      const content = readCapped(file);
      if (content === null) continue;
      const parsed = parseFrontmatter(content);
      if (!parsed || parsed.name.length === 0) continue;
      found.push({
        name: parsed.name,
        description: parsed.description,
        path: file,
      });
    }
  }
  return found;
}

/**
 * The skill's instructions: the document body, without the frontmatter block.
 * The raw file is returned when the frontmatter cannot be split.
 */
export function readSkill(entry: SkillEntry): string {
  const content = readCapped(entry.path);
  if (content === null) return "";
  return splitFrontmatter(content)?.body ?? content;
}

interface Frontmatter {
  name: string;
  description: string;
}

/**
 * Split `SKILL.md` into its frontmatter and its body. The opening `---` must be
 * on line 1 and a closing `---` line must follow; a byte order mark and CRLF
 * endings are tolerated.
 */
function splitFrontmatter(
  content: string,
): { frontmatter: string; body: string } | null {
  const text = content.startsWith("\uFEFF") ? content.slice(1) : content;
  const lines = text.split("\n");
  if (lines.length === 0 || lines[0].trimEnd() !== "---") return null;
  for (let i = 1; i < lines.length; i += 1) {
    if (lines[i].trimEnd() !== "---") continue;
    return {
      frontmatter: lines.slice(1, i).join("\n"),
      body: lines.slice(i + 1).join("\n"),
    };
  }
  return null;
}

/**
 * Read the top-level `name` and `description` scalars without a YAML parser.
 * Quoted values lose their quotes, a plain or folded value takes its first
 * non-empty line, and unknown keys are ignored.
 */
function parseFrontmatter(content: string): Frontmatter | null {
  const split = splitFrontmatter(content);
  if (!split) return null;
  const lines = split.frontmatter.split("\n");
  const values = new Map<string, string>();
  for (let i = 0; i < lines.length; i += 1) {
    const match = /^([A-Za-z0-9_-]+)[ \t]*:(.*)$/.exec(lines[i]);
    if (!match) continue;
    const key = match[1];
    // Only the two scalars the catalog needs; a nested block is not a value.
    if (key !== "name" && key !== "description") continue;
    const raw: string[] = [match[2]];
    while (i + 1 < lines.length && /^[ \t]+\S/.test(lines[i + 1])) {
      raw.push(lines[(i += 1)]);
    }
    const value = parseScalar(raw);
    if (value !== null && !values.has(key)) values.set(key, value);
  }
  const name = values.get("name") ?? "";
  return { name, description: values.get("description") ?? "" };
}

/**
 * One scalar from a `key:` remainder plus its indented continuation lines.
 * Returns `null` when the value is absent.
 */
function parseScalar(raw: string[]): string | null {
  const first = raw[0].trim();
  if (first.startsWith('"') || first.startsWith("'")) {
    const quote = first[0];
    const joined = [first.slice(1), ...raw.slice(1).map((line) => line.trim())].join(
      " ",
    );
    const inner = unquote(joined, quote);
    return quote === '"' ? unescapeDouble(inner) : inner.replaceAll("''", "'");
  }
  // A block scalar (`>` or `|`, optionally chomped) or a plain value: its first
  // non-empty line is the value this catalog shows.
  const body = first.startsWith(">") || first.startsWith("|") ? raw.slice(1) : raw;
  for (const line of body) {
    const value = line.trim();
    if (value.length === 0) continue;
    if (first.startsWith(">") || first.startsWith("|")) return value;
    return value.startsWith("#") ? null : value;
  }
  return null;
}

/** The text before the closing quote, honoring backslash escapes when `"`. */
function unquote(value: string, quote: string): string {
  for (let i = 0; i < value.length; i += 1) {
    if (quote === '"' && value[i] === "\\") {
      i += 1;
      continue;
    }
    if (value[i] === quote) {
      // A doubled single quote is an escaped quote, not the closing one.
      if (quote === "'" && value[i + 1] === "'") {
        i += 1;
        continue;
      }
      return value.slice(0, i);
    }
  }
  return value.trimEnd();
}

function unescapeDouble(value: string): string {
  return value
    .replaceAll("\\n", "\n")
    .replaceAll("\\t", "\t")
    .replaceAll('\\"', '"')
    .replaceAll("\\\\", "\\");
}

/** Read a UTF-8 file, or `null` when it is unreadable or over the byte cap. */
function readCapped(file: string): string | null {
  try {
    if (fs.statSync(file).size > MAX_SKILL_MD_BYTES) return null;
    return fs.readFileSync(file, "utf8");
  } catch {
    return null;
  }
}
