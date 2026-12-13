/** Local Tab completion for a paired shell's Compose draft. Nothing here reads or writes the shell. */

export interface ShellCandidate {
  /** Replaces the word before the caret. */
  insert: string;
  kind: "command" | "git" | "path";
}

export interface ShellCompletion {
  /** Where the word before the caret starts; the text after the caret is kept. */
  start: number;
  candidates: ShellCandidate[];
}

const COMMANDS = [
  "cargo",
  "cat",
  "cd",
  "cp",
  "echo",
  "find",
  "git",
  "grep",
  "head",
  "less",
  "ls",
  "make",
  "mkdir",
  "mv",
  "npm",
  "npx",
  "pwd",
  "rg",
  "rm",
  "tail",
  "touch",
];

const GIT_SUBCOMMANDS = [
  "add",
  "branch",
  "checkout",
  "commit",
  "diff",
  "fetch",
  "log",
  "merge",
  "pull",
  "push",
  "rebase",
  "restore",
  "show",
  "stash",
  "status",
  "switch",
];

/** Paths are inserted unquoted, so only names no shell reads specially qualify; a leading `-` would be an option. */
const SAFE_PATH = /^(?!-)[A-Za-z0-9._@%+=:,-]+(\/(?!-)[A-Za-z0-9._@%+=:,-]+)*\/?$/;
/** A command or git subcommand prefix; anything else is left alone rather than completed. */
const SAFE_COMMAND = /^[A-Za-z0-9._-]*$/;
const MAX_CANDIDATES = 8;

/** The next path segment under `word` for each workspace file, directories ending in `/`. */
function pathCandidates(word: string, files: string[]): ShellCandidate[] {
  if (word && !SAFE_PATH.test(word)) return [];
  const seen = new Set<string>();
  for (const file of files) {
    if (!file.startsWith(word) || !SAFE_PATH.test(file)) continue;
    const slash = file.indexOf("/", word.length);
    seen.add(slash === -1 ? file : file.slice(0, slash + 1));
    if (seen.size >= MAX_CANDIDATES) break;
  }
  return [...seen].sort().map((insert) => ({ insert, kind: "path" }));
}

/** Candidates for the word ending at `caret`, or null when there is nothing to complete. */
export function shellCompletions(value: string, caret: number, files: string[]): ShellCompletion | null {
  const before = value.slice(0, caret);
  // A backward scan, since an anchored regex search retries every offset and is quadratic on long words.
  let start = before.length;
  while (start > 0 && !/\s/.test(before.charAt(start - 1))) start--;
  const word = before.slice(start);
  // Words earlier on this command, after the last line break or separator.
  const prior = before
    .slice(0, start)
    .split(/[\n;&|]/)
    .at(-1)!
    .trim()
    .split(/\s+/)
    .filter(Boolean);
  let candidates: ShellCandidate[];
  if (prior.length === 0) {
    if (!word || !SAFE_COMMAND.test(word)) return null;
    candidates = COMMANDS.filter((c) => c.startsWith(word)).map((insert) => ({ insert, kind: "command" }));
  } else if (prior.length === 1 && prior[0] === "git") {
    if (!SAFE_COMMAND.test(word)) return null;
    candidates = GIT_SUBCOMMANDS.filter((c) => c.startsWith(word)).map((insert) => ({ insert, kind: "git" }));
  } else {
    candidates = pathCandidates(word, files);
  }
  candidates = candidates.filter((c) => c.insert !== word);
  return candidates.length ? { start, candidates: candidates.slice(0, MAX_CANDIDATES) } : null;
}

/** The draft with `candidate` in place of the word before the caret, and the caret after it. */
export function applyShellCompletion(
  value: string,
  caret: number,
  start: number,
  candidate: ShellCandidate,
): { value: string; caret: number } {
  const after = value.slice(caret);
  // A finished word gets a separating space; a directory stays open for its next segment.
  const space = !candidate.insert.endsWith("/") && !/^\s/.test(after) ? " " : "";
  const inserted = candidate.insert + space;
  return { value: value.slice(0, start) + inserted + after, caret: start + inserted.length };
}
