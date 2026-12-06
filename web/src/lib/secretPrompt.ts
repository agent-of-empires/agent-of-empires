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

/** Whether the line ending at row `at` is a secret prompt. Text the bar shows as typed is cut from its end only when
 *  the line is `base` (the line as typing began) plus that text, so it was echoed; a prompt never echoes it. */
export function isSecretPromptAt(
  rows: readonly string[],
  wrapped: readonly number[] | undefined,
  at: number,
  typed: { text: string; composing: string },
  base: string | null,
): boolean {
  const line = cursorLine(rows, wrapped, at).trimEnd();
  const tail = typed.text.slice(typed.text.lastIndexOf("\n") + 1);
  for (const echoed of [tail + typed.composing, tail].map((s) => s.trimEnd())) {
    if (echoed && base !== null && line === (base + echoed).trimEnd()) {
      return isSecretPrompt(line.slice(0, -echoed.length));
    }
  }
  return isSecretPrompt(line);
}
