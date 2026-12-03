// Setup wizard policy: step copy, progress counts, and when to redirect.
import type { SetupStatus, SetupStep, SetupStepKey } from "./api";

export interface SetupStepInfo {
  title: string;
  lead: string;
}

export const SETUP_STEP_INFO: Record<SetupStepKey, SetupStepInfo> = {
  agents: { title: "Agent", lead: "Pick the coding agent you use most." },
  project: { title: "Folder", lead: "Pick a repo to work in, or skip to start in a scratch folder." },
  first_session: {
    title: "First session",
    lead: "Start a session in that folder. You write its first prompt in the next form.",
  },
};

/** Done for the rail: set up, and for a required step also seen, so a detected agent isn't chosen for you. */
export const stepDone = (step: SetupStep) => step.configured && (!step.required || step.confirmed);

const stepResolved = (step: SetupStep) => stepDone(step) || step.skipped;

export const configuredCount = (steps: SetupStep[]) => steps.filter((s) => s.configured).length;

/** Where the wizard opens: the first open step, else the first step. */
export function firstOpenIndex(steps: SetupStep[]): number {
  return Math.max(
    0,
    steps.findIndex((s) => !stepResolved(s)),
  );
}

/** The first required step that is not configured, which blocks Finish. */
export const openRequiredStep = (steps: SetupStep[]) => steps.find((s) => s.required && !s.configured);

interface Viewer {
  status: SetupStatus | null;
  readOnly: boolean;
  cityhall: boolean;
  automated: boolean;
}

const canSetUp = (v: Viewer): v is Viewer & { status: SetupStatus } =>
  !!v.status && !v.readOnly && !v.cityhall && !v.automated;

/** Only the dashboard root redirects, so deep links keep working. */
export function shouldRedirectToSetup(v: Viewer & { pathname: string }): boolean {
  return v.pathname === "/" && canSetUp(v) && !v.status.finished && !v.status.deferred;
}
