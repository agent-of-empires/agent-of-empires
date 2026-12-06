import { stripAnsi } from "./ansi";
import { textBeforeColumn } from "./liveTermLines";

// The prompt must end the row: nothing typed is echoed after a non-echoing prompt, so text after a ": " means the
// row is something else (a shell command, a config line). A colon with no space after it can be part of the prompt
// (git's "Password for 'https://...':").
const SECRET_PROMPT =
  /(?:^|[\s[(])(?:password|pass ?phrase|passcode|pin|verification code|one-time code|otp)\b(?:[^:\n]|:(?!\s)){0,200}:$/i;

/** Whether a terminal row, ANSI stripped, ends in a prompt that reads a secret without echo (sudo, ssh, passwd). */
export function isSecretPrompt(row: string): boolean {
  return SECRET_PROMPT.test(row.trimEnd());
}

/** The logical line ending at row `at`: soft-wrapped rows before it join it. With `column`, a cell column as tmux
 *  reports the cursor, only the text before that column of row `at`, padded to it past the row's end. */
export function cursorLine(
  rows: readonly string[],
  wrapped: readonly number[] | undefined,
  at: number,
  column?: number,
): string {
  let first = at;
  while (first > 0 && wrapped?.includes(first - 1)) first--;
  const line = rows.slice(first, at + 1).map(stripAnsi);
  if (column !== undefined) line[line.length - 1] = textBeforeColumn(line.at(-1) ?? "", column);
  return line.join("");
}

/** Whether the lines ending at row `at` show `typed`, one typed line per logical line: the first after `base`, each
 *  later one ending its own line, after whatever continuation prompt the shell draws. */
function echoedAt(
  rows: readonly string[],
  wrapped: readonly number[] | undefined,
  at: number,
  typed: readonly string[],
  base: string,
): boolean {
  let end = at;
  for (let i = typed.length - 1; i >= 0; i--) {
    if (end < 0) return false;
    let first = end;
    while (first > 0 && wrapped?.includes(first - 1)) first--;
    const line = cursorLine(rows, wrapped, end).trimEnd();
    if (i === 0 ? line !== (base + typed[0]).trimEnd() : !line.endsWith(typed[i]!.trimEnd())) return false;
    end = first - 1;
  }
  return true;
}

/** Whether the line ending at row `at` is a secret prompt. Text the bar shows as typed is cut from its end only when
 *  the frame shows it echoed: after `base` (the line as typing began) on this line, or across lines for a hard-newline
 *  paste the shell holds; a prompt never echoes it. */
export function isSecretPromptAt(
  rows: readonly string[],
  wrapped: readonly number[] | undefined,
  at: number,
  typed: { text: string; composing: string },
  base: string | null,
): boolean {
  const line = cursorLine(rows, wrapped, at).trimEnd();
  const lines = typed.text.split("\n");
  const tail = lines.pop()!;
  for (const echoed of [tail + typed.composing, tail].map((s) => s.trimEnd())) {
    if (
      echoed &&
      base !== null &&
      (line === (base + echoed).trimEnd() || echoedAt(rows, wrapped, at, [...lines, echoed], base))
    ) {
      return isSecretPrompt(line.slice(0, -echoed.length));
    }
  }
  return isSecretPrompt(line);
}
