import { fold } from "../../lib/wordMarks";

/** `text` with the words of `wordPattern` marked, whatever their case and accents. */
export function Marked({ text, words }: { text: string; words: RegExp | null }) {
  if (!words) return text;
  const { folded, from } = fold(text);
  const parts = [];
  let done = 0;
  for (const match of folded.matchAll(words)) {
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
