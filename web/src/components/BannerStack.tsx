import { useLayoutEffect, type ReactNode } from "react";
import { useConnectionBanner } from "../hooks/useConnectionBanner";
import { useErrorLog } from "../lib/errorLog";
import { useDashboardUpdate } from "../hooks/useDashboardUpdate";
import { useSandboxImage } from "../hooks/useSandboxImage";
import { useUpdateBanner } from "../hooks/useUpdateBanner";
import { DashboardUpdateBanner } from "./DashboardUpdateBanner";
import { DisconnectBanner } from "./DisconnectBanner";
import { ErrorLine, ErrorList } from "./ErrorBar";
import { InstallBanner } from "./InstallBanner";
import { PushHealthBanner } from "./PushHealthBanner";
import { SandboxImageBanner } from "./SandboxImageBanner";
import { ServerSettingsBanner } from "./ServerSettingsBanner";
import { UpdateBanner } from "./UpdateBanner";
import { UsageCountsBanner } from "./UsageCountsBanner";

/**
 * The connection, error and update banners, one at a time, most urgent first: Disconnected, the Reconnected flash,
 * the error line, server settings unavailable, Dashboard updated, Update available, then the sandbox image. During
 * the flash Dashboard updated and server settings show in its place. The push banner may sit below that one, then
 * the phone install banner, both except while Disconnected or under an error line. The usage-counts
 * question comes last, only where `askUsageCounts` says the viewer may answer it. `onRetryServerSettings` is set
 * while /api/about has no answer. `onRetryConnection` is the Disconnected banner's Try again. The sandbox banner
 * comes from `SandboxImageProvider`, which also learns whether a higher banner is covering it. `covered` says the
 * phone's session drawer hides this slot, so the error line shows over it.
 */
export function BannerStack({
  onRetryConnection,
  onRetryServerSettings,
  askUsageCounts = false,
  covered = false,
}: {
  onRetryConnection: () => void;
  onRetryServerSettings?: () => void;
  askUsageCounts?: boolean;
  covered?: boolean;
}) {
  const connection = useConnectionBanner();
  const errorShown = useErrorLog().line && connection === null;
  const dashboardVersion = useDashboardUpdate();
  const update = useUpdateBanner();
  const sandbox = useSandboxImage();
  const sandboxImage = sandbox?.banner.view ?? null;

  let top: ReactNode = null;
  if (connection === "down") top = <DisconnectBanner state="down" onRetry={onRetryConnection} />;
  else if (errorShown) top = <ErrorLine covered={covered} />;
  else if (onRetryServerSettings) top = <ServerSettingsBanner onRetry={onRetryServerSettings} />;
  else if (dashboardVersion !== null) top = <DashboardUpdateBanner version={dashboardVersion} />;
  else if (connection === "reconnected") top = <DisconnectBanner state="reconnected" />;
  else if (update) top = <UpdateBanner status={update.status} onDismiss={update.dismiss} />;
  const higherShown = top !== null;
  if (!higherShown && sandboxImage) top = <SandboxImageBanner view={sandboxImage} />;

  const setHigherBannerShown = sandbox?.setHigherBannerShown;
  // Before paint, so the chip and the banner never disagree on screen.
  useLayoutEffect(() => {
    setHigherBannerShown?.(higherShown);
  }, [higherShown, setHigherBannerShown]);

  const quiet = connection === "down" || errorShown;
  return (
    <>
      {top}
      <ErrorList />
      <PushHealthBanner hidden={quiet} />
      <InstallBanner hidden={quiet} />
      {askUsageCounts && <UsageCountsBanner hidden={quiet} />}
    </>
  );
}
