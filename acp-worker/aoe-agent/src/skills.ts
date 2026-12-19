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

/** The `Skill` tool returns at most this much of a skill's body. */
export const MAX_INSTRUCTIONS_BYTES = 64 * 1024;

/** One discoverable skill: its frontmatter identity and its `SKILL.md`. */
export interface SkillEntry {
  name: string;
  description: string;
  /** Absolute path of the `SKILL.md` file. */
  path: string;
  /** The root this skill was discovered under, for containment checks. */
  root: string;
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
      const content = readContained(file, root);
      if (content === null) continue;
      const parsed = parseFrontmatter(content);
      if (!parsed || parsed.name.length === 0) continue;
      found.push({
        name: parsed.name,
        description: parsed.description,
        path: file,
        root: path.resolve(root),
      });
    }
  }
  return found;
}

/**
 * The skill's instructions: the document body, without the frontmatter block.
 * The raw file is returned when the frontmatter cannot be split, a long body is
 * cut at `MAX_INSTRUCTIONS_BYTES` with a trailing note, and `null` means the
 * file could not be read.
 */
export function readSkill(entry: SkillEntry): string | null {
  const content = readContained(entry.path, entry.root);
  if (content === null) return null;
  const body = splitFrontmatter(content)?.body ?? content;
  if (Buffer.byteLength(body, "utf8") <= MAX_INSTRUCTIONS_BYTES) return body;
  const bytes = Buffer.from(body, "utf8");
  // Back up over a continuation byte so no character is cut in half.
  let end = MAX_INSTRUCTIONS_BYTES;
  while (end > 0 && (bytes[end] & 0xc0) === 0x80) end -= 1;
  const kept = bytes.subarray(0, end).toString("utf8");
  return `${kept}\n\n[instructions truncated at ${MAX_INSTRUCTIONS_BYTES} bytes]`;
}

/** A slash command naming a discovered skill, with its trailing arguments. */
export interface SkillCommand {
  entry: SkillEntry;
  args: string;
}

/**
 * Match a prompt that starts with `/<skill-name>` or `/skill:<skill-name>`
 * (optional arguments after whitespace) against discovered skills. Unknown
 * commands return `null`, so they reach the model as ordinary prompts.
 */
export function resolveSkillCommand(
  text: string,
  skills: Map<string, SkillEntry>,
): SkillCommand | null {
  const match = /^\/(?:skill:)?([^\s]+)(?:[\t\r\n ]+([\s\S]*))?$/.exec(
    text.trimEnd(),
  );
  if (!match) return null;
  const entry = skills.get(match[1]);
  if (!entry) return null;
  return { entry, args: (match[2] ?? "").trim() };
}

/** The user message sent to the model when a skill is invoked directly. */
export function skillInvocationPrompt(
  entry: SkillEntry,
  body: string,
  args: string,
): string {
  return [
    `The user invoked the skill "${entry.name}".`,
    `Skill directory: ${path.dirname(entry.path)}`,
    `User arguments: ${args.length > 0 ? args : "(none)"}`,
    "",
    body.trimEnd(),
  ].join("\n");
}

/**
 * Read a file that lives under one of `roots`, or `null` when it is outside
 * them or unreadable. The ACP `fs/*` requests are scoped to the session
 * worktree, so a skill's own `references/` files are reachable only this way.
 */
export function readUnderRoots(roots: string[], file: string): string | null {
  const target = path.resolve(file);
  let realTarget: string;
  try {
    realTarget = fs.realpathSync(target);
  } catch {
    return null;
  }
  for (const root of roots) {
    let realRoot: string;
    try {
      realRoot = fs.realpathSync(path.resolve(root));
    } catch {
      continue;
    }
    const relative = path.relative(realRoot, realTarget);
    if (
      relative.length > 0 &&
      !relative.startsWith("..") &&
      !path.isAbsolute(relative)
    ) {
      return readCapped(realTarget);
    }
  }
  return null;
}

/** Read `file` only when its resolved target is inside `root`. */
function readContained(file: string, root: string): string | null {
  return readUnderRoots([root], file);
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
  // CRLF files otherwise leave a `\r` on every value.
  const lines = text.replaceAll("\r\n", "\n").split("\n");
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
 * Quoted values lose their quotes, a plain value joins its continuation lines
 * with spaces, block scalars keep their lines, and unknown keys are ignored.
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
    const blockScalar = /^[>|]/.test(match[2].trim());
    while (i + 1 < lines.length) {
      const next = lines[i + 1];
      const indented = /^[ \t]+\S/.test(next);
      if (indented || (blockScalar && next.trim().length === 0)) {
        raw.push(lines[(i += 1)]);
        continue;
      }
      break;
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
  // A block scalar (`>` folded, `|` literal, optionally chomped) keeps every
  // line: a description written over several lines is one value.
  if (first.startsWith(">") || first.startsWith("|")) {
    const folded = first.startsWith(">");
    const lines = raw.slice(1).map((line) => line.trim());
    let start = 0;
    let end = lines.length;
    while (start < end && lines[start].length === 0) start += 1;
    while (end > start && lines[end - 1].length === 0) end -= 1;
    const trimmed = lines.slice(start, end);
    const text = folded
      ? trimmed
          .reduce<string[]>((kept, line) => {
            if (line.length > 0) kept.push(line);
            else if (kept.length > 0) kept[kept.length - 1] += "\n";
            return kept;
          }, [])
          .join(" ")
      : trimmed.join("\n");
    return text.trim().length === 0 ? null : text.trim();
  }
  // A plain value joins its continuation lines with spaces.
  const parts: string[] = [];
  for (const line of raw) {
    const text = line.trim();
    if (text.length === 0 || text.startsWith("#")) continue;
    const value = stripComment(text);
    if (value.length > 0) parts.push(value);
  }
  return parts.length === 0 ? null : parts.join(" ");
}

/** Drop a trailing ` # comment` from a plain YAML value; a quoted one keeps it. */
function stripComment(value: string): string {
  const index = value.search(/[ \t]#/);
  return index === -1 ? value : value.slice(0, index).trimEnd();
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

/** Decode `\\n`, `\\t`, `\\"` and `\\\\` in one pass, so `\\\\n` stays a
 * backslash and an `n`. */
function unescapeDouble(value: string): string {
  return value.replace(/\\([\\"nt])/g, (_match, char: string) => {
    if (char === "n") return "\n";
    if (char === "t") return "\t";
    return char;
  });
}

/**
 * Read a regular UTF-8 file, or `null` when it is missing, not a plain file
 * (a symlink to a device or pipe must not be read) or over the byte cap. The
 * read is bounded, so a file that grows cannot exceed the cap.
 */
function readCapped(file: string): string | null {
  let fd: number;
  try {
    // Non-blocking, so opening a FIFO cannot stall discovery.
    fd = fs.openSync(file, fs.constants.O_RDONLY | fs.constants.O_NONBLOCK);
  } catch {
    return null;
  }
  try {
    const stat = fs.fstatSync(fd);
    if (!stat.isFile() || stat.size > MAX_SKILL_MD_BYTES) return null;
    const buffer = Buffer.alloc(MAX_SKILL_MD_BYTES + 1);
    let read = 0;
    while (read < buffer.length) {
      const chunk = fs.readSync(fd, buffer, read, buffer.length - read, null);
      if (chunk === 0) break;
      read += chunk;
    }
    if (read > MAX_SKILL_MD_BYTES) return null;
    return buffer.toString("utf8", 0, read);
  } catch {
    return null;
  } finally {
    fs.closeSync(fd);
  }
}
