/** One character without its case and accents. It can become none or several, so positions need `fold`'s map. */
const plain = (char: string) => char.normalize("NFD").replace(/\p{M}/gu, "").toLowerCase();

/** `text` folded, and for each position in it the position in `text` it came from. */
function fold(text: string): { folded: string; from: number[] } {
  let folded = "";
  const from: number[] = [];
  let at = 0;
  for (const char of text) {
    const part = plain(char);
    for (let i = 0; i < part.length; i++) from.push(at);
    folded += part;
    at += char.length;
  }
  from.push(text.length);
  return { folded, from };
}

/** `text` with every typed word of two letters or more marked, whatever its case and accents. */
export function Marked({ text, query }: { text: string; query: string }) {
  const words = plain(query)
    .split(/\s+/)
    .filter((word) => word.length > 1);
  if (words.length === 0) return text;
  // The longest first, so "caches" is not marked as "cache" alone.
  const pattern = words
    .sort((a, b) => b.length - a.length)
    .map((word) => word.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"))
    .join("|");
  const { folded, from } = fold(text);
  const parts = [];
  let done = 0;
  for (const match of folded.matchAll(new RegExp(pattern, "g"))) {
    const start = from[match.index]!;
    const end = from[match.index + match[0].length]!;
    parts.push(
      text.slice(done, start),
      <mark key={start} className="rounded-[3px] bg-accent-500/25 font-semibold text-text-primary">
        {text.slice(start, end)}
      </mark>,
    );
    done = end;
  }
  return [...parts, text.slice(done)];
}
