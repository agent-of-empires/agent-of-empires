import type { ReplacedBinaryStatus } from "../lib/api";

export function ReplacedBinaryBanner(_props: {
  replaced: { status: ReplacedBinaryStatus; daemonVersion: string; restartable: boolean };
  onRestartAccepted: () => void;
  onRefresh: () => Promise<void>;
}) {
  return null;
}
