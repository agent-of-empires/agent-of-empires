import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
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

test("quotes the program and each argument when args are given", () => {
  assert.deepEqual(shellInvocation("ls", ["-la"]), {
    command: "/bin/sh",
    args: ["-c", "'ls' '-la'"],
  });
  assert.deepEqual(shellInvocation("git", ["commit", "-m", "a b"]), {
    command: "/bin/sh",
    args: ["-c", "'git' 'commit' '-m' 'a b'"],
  });
  // A path with a space or an apostrophe must stay one word, as it did when
  // the daemon spawned the program directly.
  assert.deepEqual(shellInvocation("/tmp/my tools/it's", ["-v"]), {
    command: "/bin/sh",
    args: ["-c", "'/tmp/my tools/it'\\''s' '-v'"],
  });
});

test("the produced argv actually runs the intended command", () => {
  const dir = mkdtempSync(join(tmpdir(), "aoe-shell-"));
  try {
    const file = join(dir, "a word's file.txt");
    writeFileSync(file, "hello");
    const program = join(dir, "my tool's");
    writeFileSync(program, '#!/bin/sh\nprintf "%s" "$1"\n');
    chmodSync(program, 0o755);

    // An empty PATH keeps command lookup off the host, so only shell
    // builtins run and a missing program cannot resolve to something else.
    const run = (command: string, args: string[] = []) => {
      const inv = shellInvocation(command, args);
      return execFileSync(inv.command, inv.args, {
        cwd: dir,
        encoding: "utf8",
        env: { PATH: "" },
      });
    };

    // A pipeline is shell syntax, not an executable.
    assert.equal(run("printf 'a' && printf 'b'"), "ab");
    // Read the file through builtins to skip PATH lookup entirely.
    assert.equal(
      run("IFS= read -r line < \"a word's file.txt\"; printf '%s' \"$line\""),
      "hello",
    );
    // A program whose path has a space and an apostrophe still runs.
    assert.equal(run(program, ["a b"]), "a b");
    // A missing program is a normal exit status, not the ENOENT that #6632
    // reported, because the shell is what failed to be spawned before.
    assert.throws(() => run("definitely-not-a-program"), { status: 127 });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
