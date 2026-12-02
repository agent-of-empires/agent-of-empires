import { describe, expect, it } from "vitest";
import { isSecretPrompt } from "../secretPrompt";

describe("isSecretPrompt", () => {
  it("knows the prompts that read a secret without echo, and only when the prompt ends the row", () => {
    const cases: [string, boolean][] = [
      ["[sudo] password for kate:", true],
      ["kate@build-01's password:", true],
      ["Enter passphrase for key '/home/kate/.ssh/id_ed25519':", true],
      ["New password:", true],
      ["Retype new password:", true],
      ["Password:", true],
      ["Current password: ", true],
      ["Enter PIN for 'Kate <k@x>':", true],
      ["Passphrase:", true],
      ["Verification code:", true],
      ["(kate@host) Password:", true],
      ["$ grep password config.yml", false],
      ["$ echo password: hunter2", false],
      ["password: hunter2", false],
      ["> Type your message", false],
      ["│ > ", false],
      ["Change your password? [y/N]", false],
      ["spinning: passwords.rs", false],
      ["typing_pin:", false],
      ["$ ", false],
      ["", false],
    ];
    for (const [row, secret] of cases) expect(isSecretPrompt(row), JSON.stringify(row)).toBe(secret);
  });
});
