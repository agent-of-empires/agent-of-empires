import type { TelemetryStatus } from "./api";

/** Fired after a consent save lands, so every surface that asks or shows it agrees. */
const TELEMETRY_CONSENT_EVENT = "aoe:telemetry-consent";

export function notifyTelemetryConsent(status: TelemetryStatus): void {
  window.dispatchEvent(new CustomEvent<TelemetryStatus>(TELEMETRY_CONSENT_EVENT, { detail: status }));
}

export function onTelemetryConsent(listener: (status: TelemetryStatus) => void): () => void {
  const handler = (event: Event) => listener((event as CustomEvent<TelemetryStatus>).detail);
  window.addEventListener(TELEMETRY_CONSENT_EVENT, handler);
  return () => window.removeEventListener(TELEMETRY_CONSENT_EVENT, handler);
}
