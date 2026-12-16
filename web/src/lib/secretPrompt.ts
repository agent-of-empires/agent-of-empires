import { stripAnsi } from "./ansi";

// The prompt must end the row: nothing typed is echoed after a non-echoing prompt, so text after a ": " means the
// row is something else (a shell command, a config line). A colon with no space after it can be part of the prompt
// (git's "Password for 'https://...':").
const SECRET_PROMPT =
  /(?:^|[\s[(])(?:password|pass ?phrase|passcode|pin|verification code|one-time code|otp)\b(?:[^:\n]|:(?!\s)){0,200}:$/i;

/** Whether a terminal row, ANSI stripped, ends in a prompt that reads a secret without echo (sudo, ssh, passwd). */
export function isSecretPrompt(row: string): boolean {
  return SECRET_PROMPT.test(row.trimEnd());
}

/** Whether the line ending at row `at` is a secret prompt, joining the soft-wrapped rows before it. Nothing typed is
 *  cut from its end, so a command echoed at the cursor that ends like a prompt (`echo password:`) counts as one until
 *  the line changes. */
export function isSecretPromptAt(rows: readonly string[], wrapped: readonly number[] | undefined, at: number): boolean {
  let first = at;
  while (first > 0 && wrapped?.includes(first - 1)) first--;
  return isSecretPrompt(
    rows
      .slice(first, at + 1)
      .map(stripAnsi)
      .join(""),
  );
}
