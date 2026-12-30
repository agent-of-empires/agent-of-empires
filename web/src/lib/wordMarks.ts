/** Characters, a Korean syllable written as separate letters being one. */
const CHARS = /[\u1100-\u1112][\u1161-\u1175][\u11a8-\u11c2]?|./gsu;

/** One character without its case and accents, both forms of the Greek s as one. A Korean syllable stays whole. It can
 *  become none, so positions need `fold`'s map. */
const plain = (char: string) =>
  char < "\x80"
    ? char.toLowerCase()
    : char.toLowerCase().normalize("NFD").replace(/\p{M}/gu, "").normalize("NFC").replace("ς", "σ");

/** `text` folded, and for each position in it the position in `text` it came from. */
export function fold(text: string): { folded: string; from: number[] } {
  let folded = "";
  const from: number[] = [];
  let at = 0;
  for (const char of text.match(CHARS) ?? []) {
    const part = plain(char);
    for (let i = 0; i < part.length; i++) from.push(at);
    folded += part;
    at += char.length;
  }
  from.push(text.length);
  return { folded, from };
}

/** Finds the typed words of two letters or more in folded text. */
export function wordPattern(query: string): RegExp | null {
  const words = (query.match(CHARS) ?? [])
    .map(plain)
    .join("")
    .split(/\s+/)
    .filter((word) => word.length > 1)
    // The longest first, so "caches" is not marked as "cache" alone.
    .sort((a, b) => b.length - a.length)
    .map((word) => word.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  return words.length > 0 ? new RegExp(words.join("|"), "g") : null;
}
