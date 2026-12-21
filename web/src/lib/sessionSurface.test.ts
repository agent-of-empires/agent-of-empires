import { describe, expect, it } from "vitest";

import type { SessionSurfaces } from "./api";
import {
  cardSessionIds,
  defaultSurface,
  hasStructuredSurface,
  resolveSurface,
  selectionRaisesKeyboard,
  structuredCandidates,
  surfaceSwitchIsDeviceLocal,
  switchOffer,
  unopenedSurface,
} from "./sessionSurface";
import type { SessionResponse } from "./types";

const pane = (transcript: SessionSurfaces["structured"]["transcript"]): SessionSurfaces => ({
  runtime: "pane",
  terminal: { keys: true, live_send: "single", attachment: "many" },
  structured: {
    transcript,
    prompt: "none",
    plan: "none",
    approvals: "none",
    keys: false,
  },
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
      expect(resolveSurface(null, "auto", view)).toBe(defaultSurface(view));
    }
  });

  it("draws the runtime's own surface while the read is in flight", () => {
    // A preference is not knowledge: until the document answers, a pinned "cards" must not put
    // feed-only cards on a pane that may serve no transcript.
    expect(resolveSurface(null, "structured", "terminal")).toBe("terminal");
    expect(resolveSurface(null, "terminal", "structured")).toBe("structured");
  });

  it("keeps the surface this device already drew while a re-read is in flight", () => {
    // Re-reading after a plugin change must not swap the panel for a frame.
    expect(resolveSurface(null, "structured", "terminal", "pending", "structured")).toBe("structured");
    expect(resolveSurface(null, "terminal", "terminal", "pending", "terminal")).toBe("terminal");
    // A failed read is not a read in flight, so the runtime's rule stands even then.
    expect(resolveSurface(null, "structured", "terminal", "failed", "structured")).toBe("terminal");
  });

  it("predicts cards for an unopened pane only while this device keeps its id", () => {
    // The tap prediction and the keyboard decision read the same set the stack keeps. A
    // device that has chosen the terminal for its panes keeps no ids, so tapping one of
    // them opens the terminal it will draw, with the keyboard a terminal needs.
    const drawn = { id: "pane-1", view: "terminal" as const };
    expect(unopenedSurface(drawn, new Set([drawn.id]))).toBe("structured");
    expect(selectionRaisesKeyboard(drawn, "structured")).toBe(false);

    expect(unopenedSurface(drawn, new Set())).toBe("terminal");
    expect(selectionRaisesKeyboard(drawn, "terminal")).toBe(true);
  });

  it("draws the surface this device asked for when the runtime serves it", () => {
    expect(resolveSurface(worker, "structured", "terminal")).toBe("structured");
    expect(resolveSurface(pane("plugin"), "structured", "terminal")).toBe("structured");
    expect(resolveSurface(pane("plugin"), "terminal", "structured")).toBe("terminal");
  });

  it("falls back to the terminal where nothing feeds a structured surface", () => {
    // A pane whose plugin declares no feed has no cards, so its terminal is what it serves.
    expect(resolveSurface(pane("none"), "structured", "terminal")).toBe("terminal");
  });

  it("falls back to cards on a runtime with no terminal", () => {
    // A worker's agent is a piped adapter, so asking for its terminal cannot be honoured.
    expect(resolveSurface(worker, "terminal", "structured")).toBe("structured");
  });

  it("lets auto follow the session and an explicit choice override it", () => {
    expect(resolveSurface(worker, "auto", "structured")).toBe("structured");
    expect(resolveSurface(pane("plugin"), "auto", "terminal")).toBe("terminal");
    expect(resolveSurface(worker, "structured", "structured")).toBe("structured");
    expect(resolveSurface(pane("plugin"), "structured", "terminal")).toBe("structured");
  });

  it("returns to the runtime's own surface when the read failed", () => {
    // A failed read cannot say the Session has cards, and a terminal exists on every pane, so
    // the panel must not stay on a surface nothing serves.
    expect(resolveSurface(null, "structured", "terminal", "failed")).toBe("terminal");
    expect(resolveSurface(null, "terminal", "structured", "failed")).toBe("structured");
  });

  it("reads a fed transcript as a structured surface either way", () => {
    expect(hasStructuredSurface(worker)).toBe(true);
    expect(hasStructuredSurface(pane("plugin"))).toBe(true);
    expect(hasStructuredSurface(pane("none"))).toBe(false);
  });
});

describe("surface switch decision", () => {
  it("is device-local only when the matching runtime serves the target surface", () => {
    expect(surfaceSwitchIsDeviceLocal({ view: "terminal" }, pane("plugin"), "structured")).toBe(true);
    expect(surfaceSwitchIsDeviceLocal({ view: "terminal" }, pane("plugin"), "terminal")).toBe(true);
    expect(surfaceSwitchIsDeviceLocal({ view: "terminal" }, pane("none"), "structured")).toBe(false);
    expect(surfaceSwitchIsDeviceLocal({ view: "terminal" }, worker, "structured")).toBe(false);
    expect(surfaceSwitchIsDeviceLocal({ view: "structured" }, worker, "terminal")).toBe(false);
    expect(surfaceSwitchIsDeviceLocal({ view: "terminal" }, null, "structured")).toBe(false);
  });

  it("offers the surface the Session is not drawing, including a feedless pane drawn as terminal", () => {
    expect(switchOffer(resolveSurface(pane("none"), "structured", "terminal"))).toBe("structured");
    expect(switchOffer(resolveSurface(pane("plugin"), "structured", "terminal"))).toBe("terminal");
    expect(switchOffer(resolveSurface(worker, "auto", "structured"))).toBe("terminal");
  });
});

describe("selectionRaisesKeyboard", () => {
  it.each<[string, "terminal" | "structured", "terminal" | "structured", boolean]>([
    // A terminal always has an input, including a pane drawn as a terminal while this device
    // prefers cards, which is what a pane with no feed is.
    ["pane on its terminal", "terminal", "terminal", true],
    ["worker on its terminal", "structured", "terminal", true],
    // A worker's cards carry a composer.
    ["worker on cards", "structured", "structured", true],
    // A pane's plugin-fed cards carry none, so keys would wait for a terminal that is not drawn.
    ["pane on cards", "terminal", "structured", false],
  ])("%s", (_name, view, surface, expected) => {
    expect(selectionRaisesKeyboard({ view }, surface)).toBe(expected);
  });
});

describe("unopenedSurface", () => {
  const paneSession = { id: "p", view: "terminal" } as SessionResponse;
  const worker = { id: "w", view: "structured" } as SessionResponse;

  it("draws the runtime's own surface for a Session this device has not read", () => {
    expect(unopenedSurface(paneSession, new Set())).toBe("terminal");
    expect(unopenedSurface(worker, new Set())).toBe("structured");
  });

  it("keeps the cards a pane is known to serve, from what this device already drew", () => {
    expect(unopenedSurface(paneSession, new Set(["p"]))).toBe("structured");
  });

  it("raises the keyboard for the terminal a pane will draw with cards preferred", () => {
    // The prediction spends the tap's gesture: a pane's cards need a feed this device has not
    // read, and iOS cannot raise the keyboard once the terminal has been drawn instead.
    expect(selectionRaisesKeyboard(paneSession, unopenedSurface(paneSession, new Set()))).toBe(true);
  });
});

describe("structuredCandidates", () => {
  const session = (id: string, view: "terminal" | "structured") => ({ id, view }) as SessionResponse;

  it("keeps every worker and the panes this device drew as cards", () => {
    const sessions = [session("worker", "structured"), session("cards", "terminal"), session("terminal", "terminal")];
    expect(structuredCandidates(sessions, new Set(["cards"])).map((s) => s.id)).toEqual(["worker", "cards"]);
  });

  it("drops a pane the device never drew as cards", () => {
    expect(structuredCandidates([session("terminal", "terminal")], new Set()).map((s) => s.id)).toEqual([]);
  });
});

describe("cardSessionIds", () => {
  const paneSession = { id: "p", view: "terminal" } as SessionResponse;
  const worker = { id: "w", view: "structured" } as SessionResponse;

  it("remembers a pane drawn as cards from an answered document, once", () => {
    const remembered = cardSessionIds(new Set(), paneSession, "structured", true);
    expect([...remembered]).toEqual(["p"]);
    expect(cardSessionIds(remembered, paneSession, "structured", true)).toBe(remembered);
  });

  it("forgets nothing for a pane drawn as a terminal or a worker", () => {
    expect(cardSessionIds(new Set(), paneSession, "terminal", true).size).toBe(0);
    expect(cardSessionIds(new Set(), worker, "structured", true).size).toBe(0);
    expect(cardSessionIds(new Set(), null, "structured", true).size).toBe(0);
  });

  it("does not remember cards a pending read only guessed at", () => {
    expect(cardSessionIds(new Set(), paneSession, "structured", false).size).toBe(0);
  });

  it("drops a pane a ready document resolves back to its terminal", () => {
    // Deleting the id keeps it out of the stack, the tap prediction and the keyboard decision
    // once this device defaults to the terminal again.
    const remembered = cardSessionIds(new Set(), paneSession, "structured", true);
    expect([...cardSessionIds(remembered, paneSession, "terminal", true)]).toEqual([]);
    // A pending read cannot take the cards away.
    expect([...cardSessionIds(remembered, paneSession, "terminal", false)]).toEqual(["p"]);
  });
});
