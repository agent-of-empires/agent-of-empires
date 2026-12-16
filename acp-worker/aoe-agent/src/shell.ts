/**
 * ACP `terminal/create` takes a program plus argv and runs it without a shell,
 * so a model-written script such as `pwd && ls -la` needs an explicit shell.
 *
 * Its own module so it is testable: `index.ts` calls `main()` at module scope.
 */

const SHELL = "/bin/sh";

/** The `terminal/create` payload: a program and the argv it runs with. */
export interface ShellInvocation {
  command: string;
  args: string[];
}

/**
 * With no `args`, `command` is a shell line: it runs verbatim under `sh -c`,
 * so the shell syntax the model wrote survives.
 *
 * With `args`, even an empty array, `command` is the program: program and argv
 * go to ACP unchanged, so a path with spaces or quotes stays one executable and
 * no shell can reinterpret it as a builtin or alias.
 */
export function shellInvocation(
  command: string,
  args?: readonly string[],
): ShellInvocation {
  if (args === undefined) {
    return { command: SHELL, args: ["-c", command] };
  }
  return { command, args: [...args] };
}
