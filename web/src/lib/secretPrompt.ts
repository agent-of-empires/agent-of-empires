// The prompt must end the row: nothing typed is echoed after a non-echoing prompt, so text after the colon means
// the row is something else (a shell command, a config line).
const SECRET_PROMPT =
  /(?:^|[\s[(])(?:password|passphrase|passcode|pin|verification code|one-time code|otp)\b[^:\n]{0,60}:$/i;

/** Whether a terminal row, ANSI stripped, ends in a prompt that reads a secret without echo (sudo, ssh, passwd). */
export function isSecretPrompt(row: string): boolean {
  return SECRET_PROMPT.test(row.trimEnd());
}
