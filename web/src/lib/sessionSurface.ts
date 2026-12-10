// Which surface this device draws for a Session.
//
// The Daemon owns the runtime and publishes what each surface can carry
// (`GET /api/sessions/{id}/surfaces`); a Client owns only which surface it opens by
// default. This is that decision, kept pure so the fallbacks are testable without a
// rendered dashboard.

import type { SessionSurfaces } from "./api";

export type Surface = "terminal" | "structured";

/** A device's default, `auto` keeping the rule the dashboard used before surfaces. */
export type SurfacePreference = "auto" | Surface;

/** Why the preferred surface was not drawn, for the Client to say instead of failing silently. */
export type SurfaceFallback = "no_terminal" | "no_transcript";

export interface ResolvedSurface {
  surface: Surface;
  /** The surface this device preferred before the runtime had a say. */
  wanted: Surface;
  /** Set when `wanted` could not be drawn. */
  fallback: SurfaceFallback | null;
}

/**
 * The structured surface is drawable when something feeds its transcript, which is the
 * Daemon's own log on a worker runtime and the agent's plugin on a pane runtime.
 */
export function hasStructuredSurface(surfaces: SessionSurfaces): boolean {
  return surfaces.structured.transcript !== "none";
}

/** The surface a Session's runtime serves by default for a Client that has no preference. */
export function defaultSurface(view: "terminal" | "structured"): Surface {
  return view === "structured" ? "structured" : "terminal";
}

/**
 * Resolve what to draw. Without a document (a failed or in-flight read) only what this device
 * already knows stands: its own preference, or the dashboard's rule while it has none. That
 * keeps a read in flight from swapping the panel for a frame and remounting a terminal.
 */
export function resolveSurface(
  surfaces: SessionSurfaces | null,
  preference: SurfacePreference,
  view: "terminal" | "structured",
): ResolvedSurface {
  if (!surfaces) {
    const surface = preference === "auto" ? defaultSurface(view) : preference;
    return { surface, wanted: surface, fallback: null };
  }
  const wanted = preference === "auto" ? defaultSurface(view) : preference;
  if (wanted === "structured" && !hasStructuredSurface(surfaces)) {
    // A pane runtime whose plugin feeds no transcript has no cards to draw, and the
    // terminal is the surface it does serve.
    return surfaces.terminal
      ? { surface: "terminal", wanted, fallback: "no_transcript" }
      : { surface: "structured", wanted, fallback: null };
  }
  if (wanted === "terminal" && !surfaces.terminal) {
    // A worker runtime's agent is a piped adapter, so there is no terminal to draw.
    return { surface: "structured", wanted, fallback: "no_terminal" };
  }
  return { surface: wanted, wanted, fallback: null };
}
