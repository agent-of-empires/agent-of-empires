import { describe, expect, it } from "vitest";

import { runtimeStatusView } from "../sandboxRuntimeStatus";

describe("runtimeStatusView", () => {
  const status = (installed: boolean | undefined, available: boolean) => ({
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
  ])("%s", (_, input, label) => {
    expect(runtimeStatusView(input)?.label ?? null).toBe(label);
  });

  it("says how to start the runtime that is stopped, and what to install when missing", () => {
    expect(runtimeStatusView(status(true, false))?.hint).toEqual({
      text: "Start Docker Desktop or the Docker service.",
    });
    expect(runtimeStatusView(status(false, false))?.hint).toEqual({
      text: "Install Docker to run Sessions in a sandbox.",
    });
  });
});
