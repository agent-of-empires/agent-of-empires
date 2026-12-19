import type { ReplacedBinaryStatus } from "../lib/api";

interface AboutWatch {
  dashboardVersion: string | null;
  replaced: {
    status: ReplacedBinaryStatus;
    daemonVersion: string;
    restartable: boolean;
  } | null;
  restartRequested: boolean;
  restartAccepted(): void;
  refresh(): Promise<void>;
}

export function useAboutWatch(): AboutWatch {
  return {
    dashboardVersion: null,
    replaced: null,
    restartRequested: false,
    restartAccepted: () => {},
    refresh: () => Promise.resolve(),
  };
}
