// Which surface this device draws for a Session.
//
// The Daemon owns the runtime and publishes what each surface can carry
// (`GET /api/sessions/{id}/surfaces`); a Client owns only which surface it opens by
// default. This is that decision, kept pure so the fallbacks are testable without a
// rendered dashboard.

import type { SessionSurfaces } from "./api";
import type { SessionResponse } from "./types";

export type Surface = "terminal" | "structured";

/** A device's default, `auto` keeping the rule the dashboard used before surfaces. */
export type SurfacePreference = "auto" | Surface;

/** Why the preferred surface was not drawn, for the Client to say instead of failing silently. */
export type SurfaceFallback = "no_terminal" | "no_transcript";

/** How far the read for one Session has got: pending until it answers or fails. */
export type SurfaceRead = "pending" | "ready" | "failed";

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
 * Resolve what to draw. Without a document this device's own preference stands while the
 * read is in flight, which keeps a pending read from swapping the panel for a frame and
 * remounting a terminal. A read that failed is not a read in flight: the preference may
 * name a surface this Session does not serve, and the runtime's own rule is the one that
 * always draws something.
 */
export function resolveSurface(
  surfaces: SessionSurfaces | null,
  preference: SurfacePreference,
  view: "terminal" | "structured",
  read: SurfaceRead = surfaces ? "ready" : "pending",
): ResolvedSurface {
  if (!surfaces) {
    const surface =
      read === "failed" ? defaultSurface(view) : preference === "auto" ? defaultSurface(view) : preference;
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

/**
 * The Sessions the structured stack keeps: every worker's, plus the pane Sessions this
 * device has drawn as cards. A pane's cards are this device's choice, so they stay
 * eligible for the stack's keep-alive after another Session becomes active; without them
 * the stack unmounts that feed the moment the selection moves.
 */
export function structuredCandidates(
  sessions: readonly SessionResponse[],
  cardSessions: ReadonlySet<string>,
): SessionResponse[] {
  return sessions.filter((session) => session.view === "structured" || cardSessions.has(session.id));
}

/** The same set as ids, for the device state that remembers which panes drew cards. */
export function cardSessionIds(
  previous: ReadonlySet<string>,
  session: SessionResponse | null,
  surface: Surface,
): ReadonlySet<string> {
  if (!session || session.view === "structured" || surface !== "structured" || previous.has(session.id))
    return previous;
  return new Set(previous).add(session.id);
}
