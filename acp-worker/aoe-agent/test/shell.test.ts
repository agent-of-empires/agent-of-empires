import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { shellInvocation, shellQuote } from "../src/shell.ts";

test("quotes a word so the shell keeps it as one argument", () => {
  const cases: [string, string][] = [
    ["-la", "'-la'"],
    ["hello world", "'hello world'"],
    ["it's", "'it'\\''s'"],
    ["", "''"],
    ["$HOME", "'$HOME'"],
  ];
  for (const [word, expected] of cases) {
    assert.equal(shellQuote(word), expected, word);
  }
});

test("passes the script verbatim when there are no args", () => {
  // Regression for #6632: shell syntax used to reach the daemon as the
  // executable name and fail with ENOENT.
  assert.deepEqual(shellInvocation("pwd && ls -la"), {
    command: "/bin/sh",
    args: ["-c", "pwd && ls -la"],
  });
  assert.deepEqual(shellInvocation("ls", []), {
    command: "/bin/sh",
    args: ["-c", "ls"],
  });
});

test("joins quoted args onto the command when args are given", () => {
  assert.deepEqual(shellInvocation("ls", ["-la"]), {
    command: "/bin/sh",
    args: ["-c", "ls '-la'"],
  });
  assert.deepEqual(shellInvocation("git", ["commit", "-m", "a b"]), {
    command: "/bin/sh",
    args: ["-c", "git 'commit' '-m' 'a b'"],
  });
});

test("the produced argv actually runs the intended command", () => {
  const dir = mkdtempSync(join(tmpdir(), "aoe-shell-"));
  const file = join(dir, "a word's file.txt");
  writeFileSync(file, "hello");

  const run = (command: string, args: string[]) => {
    const inv = shellInvocation(command, args);
    return execFileSync(inv.command, inv.args, { cwd: dir, encoding: "utf8" });
  };

  // A pipeline is shell syntax, not an executable.
  assert.equal(run("printf 'a' && printf 'b'", []), "ab");
  // An argument containing spaces and a quote survives as one word.
  assert.equal(run("cat", ["a word's file.txt"]), "hello");
  // The exit status of a missing program is a normal failure, not ENOENT.
  assert.throws(() => run("definitely-not-a-program", []), {
    status: 127,
  });
});
