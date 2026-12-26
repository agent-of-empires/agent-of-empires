import type { SpeechFix } from "./api";

/** What dictation wrote into a text, followed through the user's edits, and the words they fixed in it. */
export interface Dictated {
  /** `spoken`: written by the Speech server and not fixed yet. */
  tokens: { word: string; spoken: boolean }[];
  fixes: SpeechFix[];
}
export const NOTHING_DICTATED: Dictated = { tokens: [], fixes: [] };

const MOST_WORDS = 3;
/** How many words on each side of a change tell a fix from a rewritten sentence. */
const NEAR = 4;
/** Two long texts that differ everywhere are not compared: a pasted log is no fix. */
const MOST_COMPARED = 1_000_000;

const EDGE = /^[^\p{L}\p{N}]+|[^\p{L}\p{N}]+$/gu;
const wordsOf = (text: string) =>
  text
    .split(/\s+/)
    .map((word) => word.replace(EDGE, ""))
    .filter(Boolean);
const bare = (text: string) => text.toLowerCase().replace(/[^\p{L}\p{N}]/gu, "");

function distance(a: string, b: string): number {
  let last = Array.from({ length: b.length + 1 }, (_, i) => i);
  for (let i = 1; i <= a.length; i++) {
    const row = [i];
    for (let j = 1; j <= b.length; j++)
      row[j] = Math.min(last[j]! + 1, row[j - 1]! + 1, last[j - 1]! + (a[i - 1] === b[j - 1] ? 0 : 1));
    last = row;
  }
  return last[b.length]!;
}

/** The consonants, roughly as they sound in English. */
const sound = (word: string) =>
  word
    .replace(/ph/g, "f")
    .replace(/ck|[cq]/g, "k")
    .replace(/z/g, "s")
    .replace(/^[aeiou]/, "a")
    .replace(/(?!^)[aeiouyhw]/g, "")
    .replace(/(.)\1+/g, "$1");

const ENDING = /^(s|es|d|ed|ing|ly|r|er|n|al)$/;
const START = /^(re|un|in|non|pre|de|dis)$/;
const stem = (word: string) => word.replace(/(ing|ed|es|s|e)$/, "");
/** Without spaces between words, a whole sentence would count as one. */
const UNSPACED = /[\p{sc=Han}\p{sc=Hiragana}\p{sc=Katakana}\p{sc=Thai}\p{sc=Lao}\p{sc=Myanmar}\p{sc=Khmer}]/u;

/** Whether `wanted` can be what was said when the server wrote `heard`, and not a rewording. */
function soundsLike(heard: string, wanted: string): boolean {
  if (UNSPACED.test(heard + wanted) || /['’]/.test(heard + wanted)) return false;
  const parts = (text: string) =>
    text
      .toLowerCase()
      .split(/[\s-]+/)
      .map(stem);
  const [heardParts, wantedParts] = [parts(heard), parts(wanted)];
  // The same words in another order, or with one more or less.
  if (heardParts.length > 1 || wantedParts.length > 1) {
    const [few, many] = heardParts.length < wantedParts.length ? [heardParts, wantedParts] : [wantedParts, heardParts];
    if (few.every((part) => many.includes(part))) return false;
  }
  const [a, b] = [bare(heard), bare(wanted)];
  if (/^\d*$/.test(a) || /^\d*$/.test(b) || b.length < 2) return false;
  // A key or an id, never a word.
  if (b.length > 24 || (/\d/.test(b) && b.length > 12)) return false;
  if (a === b) {
    if (heard.toLowerCase() !== wanted.toLowerCase()) return true;
    // Only the case changed: GitHub or README is a spelling, a first capital is the start of a sentence.
    return wanted.slice(1) !== wanted.slice(1).toLowerCase();
  }
  // Two short words look alike by chance: "on" and "in", "them" and "the".
  if (Math.min(a.length, b.length) < 4) return false;
  // The same word in another form.
  if (stem(a) === stem(b)) return false;
  const [short, long] = a.length < b.length ? [a, b] : [b, a];
  if (long.startsWith(short) && ENDING.test(long.slice(short.length))) return false;
  if (long.endsWith(short) && START.test(long.slice(0, -short.length)) && !heard.includes(" ")) return false;
  return distance(a, b) / long.length <= 0.5 || (sound(a).length > 1 && sound(a) === sound(b));
}

/** Words `from` to `to` of the old text became `words`. */
interface Run {
  from: number;
  to: number;
  words: string[];
}

/** What changed, and for each word of `now` the one of `old` it still is, or -1. */
function compare(old: string[], now: string[]): { runs: Run[]; kept: number[] } {
  let start = 0;
  while (start < old.length && old[start] === now[start]) start++;
  let end = 0;
  const most = Math.min(old.length, now.length) - start;
  while (end < most && old[old.length - 1 - end] === now[now.length - 1 - end]) end++;
  const kept = now.map((_, i) => (i < start ? i : i >= now.length - end ? i - now.length + old.length : -1));
  const [a, b] = [old.slice(start, old.length - end), now.slice(start, now.length - end)];
  if (a.length * b.length > MOST_COMPARED) return { runs: [{ from: start, to: start + a.length, words: b }], kept };

  const same = Array.from({ length: a.length + 1 }, () => new Array<number>(b.length + 1).fill(0));
  for (let i = a.length - 1; i >= 0; i--)
    for (let j = b.length - 1; j >= 0; j--)
      same[i]![j] = a[i] === b[j] ? same[i + 1]![j + 1]! + 1 : Math.max(same[i + 1]![j]!, same[i]![j + 1]!);
  const runs: Run[] = [];
  let run: Run | null = null;
  let [i, j] = [0, 0];
  while (i < a.length || j < b.length) {
    if (i < a.length && j < b.length && a[i] === b[j]) {
      run = null;
      kept[start + j++] = start + i++;
      continue;
    }
    if (!run) runs.push((run = { from: start + i, to: start + i, words: [] }));
    if (j >= b.length || (i < a.length && same[i + 1]![j]! >= same[i]![j + 1]!)) run.to = start + ++i;
    else run.words.push(b[j++]!);
  }
  return { runs, kept };
}

function fixIn(heard: string[], wanted: string[]): SpeechFix | null {
  if (!heard.length || heard.length > MOST_WORDS || !wanted.length) return null;
  const from = heard.join(" ");
  const tries = [wanted];
  // More was typed right before or after the fixed word.
  for (let n = Math.min(MOST_WORDS, wanted.length - 1); n > 0; n--) tries.push(wanted.slice(0, n), wanted.slice(-n));
  const far = (words: string[]) => distance(bare(from), bare(words.join("")));
  const to = tries
    .filter((words) => words.length <= MOST_WORDS && soundsLike(from, words.join(" ")))
    .sort((a, b) => far(a) - far(b))[0];
  return to ? { heard: from, wanted: to.join(" ") } : null;
}

/** Follows the text to `now`, and adds the fixes of words the server wrote. */
function follow(state: Dictated, now: string): Dictated {
  const words = wordsOf(now);
  const old = state.tokens.map((token) => token.word);
  const { runs, kept } = compare(old, words);
  const survives = new Set(kept);
  const fixes = [...state.fixes];
  for (const { from, to, words: typed } of runs) {
    if (!state.tokens.slice(from, to).every((token) => token.spoken)) continue;
    const near = [];
    for (let i = Math.max(0, from - NEAR); i < Math.min(old.length, to + NEAR); i++)
      if (i < from || i >= to) near.push(survives.has(i));
    // The words around it changed too: a rewritten sentence.
    if (near.filter(Boolean).length < near.length / 2) continue;
    const fix = fixIn(old.slice(from, to), typed);
    if (fix) fixes.push(fix);
  }
  return {
    tokens: words.map((word, i) => ({ word, spoken: state.tokens[kept[i]!]?.spoken ?? false })),
    fixes,
  };
}

/** Call it when the final text of a dictation is in the box: `spoken` between `before` and `after`. */
export function dictate(state: Dictated, before: string, spoken: string, after: string): Dictated {
  const { tokens, fixes } = follow(state, before + spoken + after);
  const from = wordsOf(before).length;
  const to = from + wordsOf(spoken).length;
  return { tokens: tokens.map((token, i) => (i >= from && i < to ? { ...token, spoken: true } : token)), fixes };
}

/** "pool" fixed in "pool request": the known phrase "pull request" is what was meant. */
function asPhrase(fix: SpeechFix, text: string, phrases: string[]): SpeechFix {
  const wanted = wordsOf(fix.wanted);
  for (const phrase of phrases) {
    const all = wordsOf(phrase);
    const at = all.findIndex((_, i) => wanted.every((word, k) => all[i + k]?.toLowerCase() === word.toLowerCase()));
    if (at < 0 || all.length <= wanted.length || !text.toLowerCase().includes(` ${all.join(" ").toLowerCase()} `))
      continue;
    return { heard: [...all.slice(0, at), fix.heard, ...all.slice(at + wanted.length)].join(" "), wanted: phrase };
  }
  return fix;
}

/** The fixes in the message as it is sent, each once. `phrases` are known words of more than one word. */
export function fixesIn(state: Dictated, sent: string, phrases: string[]): SpeechFix[] {
  const text = ` ${wordsOf(sent).join(" ")} `;
  const fixes = follow(state, sent)
    .fixes.filter(({ wanted }) => text.includes(` ${wanted} `))
    .map((fix) => asPhrase(fix, text, phrases));
  return [...new Map(fixes.map((fix) => [`${fix.heard}\n${fix.wanted}`.toLowerCase(), fix])).values()];
}
