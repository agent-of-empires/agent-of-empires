import { describe, expect, it } from "vitest";

import type { SessionSurfaces } from "./api";
import { defaultSurface, hasStructuredSurface, resolveSurface } from "./sessionSurface";

const pane = (transcript: SessionSurfaces["structured"]["transcript"]): SessionSurfaces => ({
  runtime: "pane",
  terminal: { keys: true, live_send: "single", attachment: "many" },
  structured: { transcript, prompt: "none", plan: "none", approvals: "none", keys: false },
});

const worker: SessionSurfaces = {
  runtime: "worker",
  terminal: null,
  structured: {
    transcript: "worker",
    prompt: "worker",
    plan: "worker",
    approvals: "control",
    keys: false,
  },
};

describe("resolveSurface", () => {
  it("keeps the dashboard's own rule until the document arrives", () => {
    for (const view of ["terminal", "structured"] as const) {
      expect(resolveSurface(null, "auto", view)).toEqual({
        surface: defaultSurface(view),
        wanted: defaultSurface(view),
        fallback: null,
      });
    }
  });

  it("holds this device's chosen surface while the read is in flight", () => {
    // Falling back to the runtime default here would swap the panel and remount a terminal for a frame.
    expect(resolveSurface(null, "structured", "terminal").surface).toBe("structured");
    expect(resolveSurface(null, "terminal", "structured").surface).toBe("terminal");
  });

  it("draws the surface this device asked for when the runtime serves it", () => {
    expect(resolveSurface(worker, "structured", "terminal")).toEqual({
      surface: "structured",
      wanted: "structured",
      fallback: null,
    });
    expect(resolveSurface(pane("plugin"), "structured", "terminal")).toEqual({
      surface: "structured",
      wanted: "structured",
      fallback: null,
    });
    expect(resolveSurface(pane("plugin"), "terminal", "structured")).toEqual({
      surface: "terminal",
      wanted: "terminal",
      fallback: null,
    });
  });

  it("falls back to the terminal where nothing feeds a structured surface", () => {
    // A pane whose plugin declares no feed has no cards, so its terminal is what it serves.
    expect(resolveSurface(pane("none"), "structured", "terminal")).toEqual({
      surface: "terminal",
      wanted: "structured",
      fallback: "no_transcript",
    });
  });

  it("falls back to cards on a runtime with no terminal", () => {
    // A worker's agent is a piped adapter, so asking for its terminal cannot be honoured.
    expect(resolveSurface(worker, "terminal", "structured")).toEqual({
      surface: "structured",
      wanted: "terminal",
      fallback: "no_terminal",
    });
  });

  it("lets auto follow the session and an explicit choice override it", () => {
    expect(resolveSurface(worker, "auto", "structured").surface).toBe("structured");
    expect(resolveSurface(pane("plugin"), "auto", "terminal").surface).toBe("terminal");
    expect(resolveSurface(worker, "structured", "structured")).toEqual({
      surface: "structured",
      wanted: "structured",
      fallback: null,
    });
    expect(resolveSurface(pane("plugin"), "structured", "terminal").surface).toBe("structured");
  });

  it("reads a fed transcript as a structured surface either way", () => {
    expect(hasStructuredSurface(worker)).toBe(true);
    expect(hasStructuredSurface(pane("plugin"))).toBe(true);
    expect(hasStructuredSurface(pane("none"))).toBe(false);
  });
});
