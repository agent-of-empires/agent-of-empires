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

/** A Session's runtime, as the two surfaces name it. */
export function sessionRuntime(session: { view?: "terminal" | "structured" }): "terminal" | "structured" {
  return session.view === "structured" ? "structured" : "terminal";
}

/** The surface a device's preference names, `auto` following the runtime. */
export function preferredSurface(preference: SurfacePreference, view: "terminal" | "structured"): Surface {
  return preference === "auto" ? defaultSurface(view) : preference;
}

/**
 * The surface a Session this device has not opened will draw. A preference is not knowledge:
 * nothing here has read that Session's document, and a pane's cards come from a plugin feed a
 * pane may not have, so only a Session this device already drew as cards is known to serve
 * them. Every other one draws the surface its runtime serves, which is the rule
 * `resolveSurface` applies while it has no document.
 */
export function unopenedSurface(
  session: { id: string; view?: "terminal" | "structured" },
  cardSessions: ReadonlySet<string>,
): Surface {
  return sessionRuntime(session) === "structured" || cardSessions.has(session.id) ? "structured" : "terminal";
}

/**
 * Whether selecting a Session raises a phone's keyboard, given the surface this device draws
 * for it. A terminal has an input, and a worker's cards have a composer; a pane's plugin-fed
 * cards have neither, so keys buffered for one would only reach the agent once this device
 * opens the terminal.
 */
export function selectionRaisesKeyboard(session: { view?: "terminal" | "structured" }, surface: Surface): boolean {
  return sessionRuntime(session) === "structured" || surface === "terminal";
}

/**
 * Resolve what to draw. A preference is not knowledge: without a document this device draws
 * the surface it last drew for this Session, and the runtime's own rule for one it has not
 * drawn yet, so a pending or failed read cannot put cards on a pane that serves none.
 */
export function resolveSurface(
  surfaces: SessionSurfaces | null,
  preference: SurfacePreference,
  view: "terminal" | "structured",
  read: SurfaceRead = surfaces ? "ready" : "pending",
  lastDrawn: Surface | null = null,
): ResolvedSurface {
  if (!surfaces) {
    const surface = read === "pending" && lastDrawn ? lastDrawn : defaultSurface(view);
    return { surface, wanted: surface, fallback: null };
  }
  const wanted = preferredSurface(preference, view);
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

/**
 * The same set as ids, for the device state that remembers which panes drew cards. Only a
 * document that answered counts: a preference drawn while the read is in flight is a guess.
 */
export function cardSessionIds(
  previous: ReadonlySet<string>,
  session: SessionResponse | null,
  surface: Surface,
  ready: boolean,
): ReadonlySet<string> {
  if (!ready || !session || session.view === "structured" || surface !== "structured" || previous.has(session.id))
    return previous;
  return new Set(previous).add(session.id);
}
