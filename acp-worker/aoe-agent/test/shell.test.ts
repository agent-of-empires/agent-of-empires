import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { shellInvocation } from "../src/shell.ts";

test("omitted args run the command as a shell line", () => {
  assert.deepEqual(shellInvocation("pwd && ls -la"), {
    command: "/bin/sh",
    args: ["-c", "pwd && ls -la"],
  });
});

test("present args run the program with its argv, unchanged", () => {
  assert.deepEqual(shellInvocation("ls", ["-la"]), {
    command: "ls",
    args: ["-la"],
  });
  // An empty array is still program mode: the path must not be split by a shell.
  assert.deepEqual(shellInvocation("/tmp/my tools/it's", []), {
    command: "/tmp/my tools/it's",
    args: [],
  });
  assert.deepEqual(shellInvocation("/tmp/my tools/it's", ["a b"]), {
    command: "/tmp/my tools/it's",
    args: ["a b"],
  });
});

test("the produced invocation actually runs the intended command", () => {
  const dir = mkdtempSync(join(tmpdir(), "aoe-shell-"));
  try {
    const file = join(dir, "a word's file.txt");
    writeFileSync(file, "hello");
    const program = join(dir, "my tool's");
    writeFileSync(program, '#!/bin/sh\nprintf "%s" "$1"\n');
    chmodSync(program, 0o755);

    // An empty PATH keeps command lookup off the host, so only shell
    // builtins run and a missing name cannot resolve to an installed program.
    const run = (command: string, args?: string[]) => {
      const inv = shellInvocation(command, args);
      return execFileSync(inv.command, inv.args, {
        cwd: dir,
        encoding: "utf8",
        env: { PATH: "" },
      });
    };

    // Shell mode: a pipeline is shell syntax, not an executable.
    assert.equal(run("printf 'a' && printf 'b'"), "ab");
    // Shell mode: read the file through builtins to skip PATH lookup.
    assert.equal(
      run("IFS= read -r line < \"a word's file.txt\"; printf '%s' \"$line\""),
      "hello",
    );
    // Program mode: a path with a space and an apostrophe runs without and
    // with explicit argv.
    assert.equal(run(program, []), "");
    assert.equal(run(program, ["a b"]), "a b");
    // A missing program inside the shell is an exit status, not a spawn error.
    assert.throws(() => run("definitely-not-a-program"), { status: 127 });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
