/**
 * ACP `terminal/create` takes a program plus argv and runs it without a shell
 * (the daemon spawns `command` directly), so a model-written script such as
 * `pwd && ls -la` has to be handed to a shell explicitly (#6632).
 *
 * Its own module so it is testable: `index.ts` calls `main()` at module scope.
 */

const SHELL = "/bin/sh";

export interface ShellInvocation {
  command: string;
  args: string[];
}

/** POSIX-quote one word so `sh -c` sees it as a single literal argument. */
export function shellQuote(word: string): string {
  return `'${word.replaceAll("'", "'\\''")}'`;
}

/**
 * With no `args`, `command` is the script verbatim, so shell syntax the model
 * wrote survives. With `args`, `command` is the program: it and each argument
 * are quoted, so a word with spaces or quotes stays one word instead of being
 * re-split by the shell.
 */
export function shellInvocation(
  command: string,
  args: readonly string[] = [],
): ShellInvocation {
  const script =
    args.length === 0
      ? command
      : [shellQuote(command), ...args.map(shellQuote)].join(" ");
  return { command: SHELL, args: ["-c", script] };
}
