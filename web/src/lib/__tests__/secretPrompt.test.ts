import { describe, expect, it } from "vitest";
import { isSecretPrompt, isSecretPromptAt } from "../secretPrompt";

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
      ["Password for 'https://kate@github.com':", true],
      ["Enter passphrase for key '/Users/firstname.lastname/.ssh/id_ed25519_github_work':", true],
      ["Enter passphrase for /home/kate/.ssh/id_ed25519:", true],
      ["Enter new passphrase (empty for no passphrase):", true],
      ["Enter same passphrase again:", true],
      ["Enter PIN for authenticator:", true],
      ["Enter host password for user 'kate':", true],
      ["Enter PEM pass phrase:", true],
      ["Verifying - Enter PEM pass phrase:", true],
      ["Enter Import Password:", true],
      ["Re-enter new password:", true],
      ["Retype new UNIX password:", true],
      ["[sudo] password for kate.lastname@corp.example.com:", true],
      ["$ grep password config.yml", false],
      ["$ echo password: hunter2", false],
      ["password: hunter2", false],
      ["Password: hunter2:", false],
      ["Username for 'https://github.com':", false],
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

describe("isSecretPromptAt", () => {
  it("joins the wrapped rows that end at the cursor and cuts nothing typed, so an echoed command ending like a prompt counts", () => {
    // (case, rows, wrapped, at, secret)
    const cases: [string, string[], number[], number, boolean][] = [
      ["a prompt on one row", ["$ sudo ls", "[sudo] password for dev:"], [], 1, true],
      [
        "a prompt wrapped over two rows",
        ["$ ssh-add", "Enter passphrase for key '/home/dev/.s", "sh/id_ed25519':"],
        [1],
        2,
        true,
      ],
      [
        "a prompt drawn inside a hyperlink",
        ["\x1b]8;;https://example.com\x1b\\[sudo] password for dev:\x1b]8;;\x1b\\"],
        [],
        0,
        true,
      ],
      ["a row above the cursor line", ["Password:", "$ "], [], 1, false],
      ["a command echoed at the cursor ending in password:", ["$ echo password:"], [], 0, true],
      ["the same command once more is typed", ["$ echo password: x"], [], 0, false],
    ];
    for (const [name, rows, wrapped, at, secret] of cases)
      expect(isSecretPromptAt(rows, wrapped, at), name).toBe(secret);
  });
});
