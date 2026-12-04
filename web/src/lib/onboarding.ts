// Automated-session guard shared by first run, the usage-counts banner and the tips auto-pop.

/** Onboarding overlays would intercept clicks in automated browser sessions. */
export function isAutomatedSession(): boolean {
  return typeof navigator !== "undefined" && navigator.webdriver === true;
}
