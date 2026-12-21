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

/** How far the read for one Session has got: pending until it answers or fails. */
export type SurfaceRead = "pending" | "ready" | "failed";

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
 * the surface it already shows for this Session, and the runtime's own rule for one it has not
 * drawn yet, so a pending or failed read cannot put cards on a pane that serves none, nor take
 * the cards away from a pane this device is already drawing them for.
 */
export function resolveSurface(
  surfaces: SessionSurfaces | null,
  preference: SurfacePreference,
  view: "terminal" | "structured",
  read: SurfaceRead = surfaces ? "ready" : "pending",
  drawn: Surface | null = null,
): Surface {
  if (!surfaces) return read === "pending" && drawn ? drawn : defaultSurface(view);
  const wanted = preferredSurface(preference, view);
  // A pane runtime whose plugin feeds no transcript has no cards to draw, and the terminal is
  // the surface it does serve. A worker's agent is a piped adapter, so it has no terminal.
  if (wanted === "structured" && !hasStructuredSurface(surfaces)) return surfaces.terminal ? "terminal" : "structured";
  if (wanted === "terminal" && !surfaces.terminal) return "structured";
  return wanted;
}

/** Whether a runtime's surface document serves `surface`. */
export function servesSurface(surfaces: SessionSurfaces, surface: Surface): boolean {
  return surface === "terminal" ? surfaces.terminal !== null : hasStructuredSurface(surfaces);
}

/**
 * Whether choosing `target` for this Session is a device preference rather than a runtime
 * conversion. Only a document whose runtime matches the row counts: a stale or failed read
 * leaves the existing runtime-conversion flow in charge.
 */
export function surfaceSwitchIsDeviceLocal(
  session: { view?: "terminal" | "structured" },
  surfaces: SessionSurfaces | null,
  target: Surface,
): boolean {
  if (!surfaces) return false;
  const runtime = sessionRuntime(session) === "structured" ? "worker" : "pane";
  return surfaces.runtime === runtime && servesSurface(surfaces, target);
}

/**
 * The surface a Session's switch action offers this device: the other surface from the
 * one it draws now, or the terminal when this device cannot choose between two.
 */
export function switchOffer(session: { view?: "terminal" | "structured" }, preference: SurfacePreference): Surface {
  if (sessionRuntime(session) === "structured") return "terminal";
  return preference === "structured" ? "terminal" : "structured";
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
 * settled read counts: a preference drawn while the read is in flight is a guess, while a
 * failed read resolves to the runtime's own surface. A document or a failed read that
 * resolves the pane back to its terminal drops the id, so the stack, the tap prediction and
 * the keyboard decision stop treating that pane as cards.
 */
export function cardSessionIds(
  previous: ReadonlySet<string>,
  session: SessionResponse | null,
  surface: Surface,
  settled: boolean,
): ReadonlySet<string> {
  if (!settled || !session || session.view === "structured") return previous;
  const had = previous.has(session.id);
  if (surface === "structured") return had ? previous : new Set(previous).add(session.id);
  if (!had) return previous;
  const next = new Set(previous);
  next.delete(session.id);
  return next;
}
