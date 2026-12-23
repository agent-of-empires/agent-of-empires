import { describe, expect, it } from "vitest";

import { runtimeStatusView } from "../sandboxRuntimeStatus";

describe("runtimeStatusView", () => {
  const status = (installed: boolean | null | undefined, available: boolean) => ({
    installed,
    available,
    runtime: "docker",
    runtime_name: "Docker",
  });
  it.each([
    ["the Daemon hasn't answered", null, null],
    ["an older Daemon without installed", status(undefined, false), null],
    ["running", status(true, true), "Running"],
    ["installed but stopped", status(true, false), "Not running"],
    ["not installed", status(false, false), "Not installed"],
    ["a check that could not tell", status(null, false), "Couldn't check"],
  ])("%s", (_, input, label) => {
    expect(runtimeStatusView(input)?.label ?? null).toBe(label);
  });
});
