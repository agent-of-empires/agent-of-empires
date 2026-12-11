// First-run policy: when the dashboard opens the New Session form by itself.
import type { SetupStatus } from "./api";

interface Viewer {
  status: SetupStatus | null;
  readOnly: boolean;
  cityhall: boolean;
  automated: boolean;
  pathname: string;
}

/**
 * Only the dashboard root, so deep links keep working. With no Agent the form can't start anything, so first run
 * waits until one is installed.
 */
export function shouldOpenFirstSession(v: Viewer): v is Viewer & { status: SetupStatus } {
  return (
    v.pathname === "/" &&
    !!v.status &&
    !v.readOnly &&
    !v.cityhall &&
    !v.automated &&
    !v.status.finished &&
    !v.status.deferred &&
    v.status.agent_installed
  );
}
