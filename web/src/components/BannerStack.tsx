import { useLayoutEffect, type ReactNode } from "react";
import { useConnectionBanner } from "../hooks/useConnectionBanner";
import { useDashboardUpdate } from "../hooks/useDashboardUpdate";
import { useSandboxImage } from "../hooks/useSandboxImage";
import { useUpdateBanner } from "../hooks/useUpdateBanner";
import { DashboardUpdateBanner } from "./DashboardUpdateBanner";
import { DisconnectBanner } from "./DisconnectBanner";
import { InstallBanner } from "./InstallBanner";
import { PushHealthBanner } from "./PushHealthBanner";
import { SandboxImageBanner } from "./SandboxImageBanner";
import { ServerSettingsBanner } from "./ServerSettingsBanner";
import { UpdateBanner } from "./UpdateBanner";
import { UsageCountsBanner } from "./UsageCountsBanner";

/**
 * The connection and update banners, one at a time, most urgent first: Disconnected, server settings
 * unavailable, Dashboard updated, the Reconnected flash, Update available, then the sandbox image. The push
 * banner may sit below that one, then the phone install banner, both except while Disconnected; the install
 * banner also waits out the tour, whose last step says the same. The usage-counts question comes last, only where
 * `askUsageCounts` says the viewer may answer it, and also waits out the tour. `onRetryServerSettings` is set while
 * /api/about has no answer. `onRetryConnection` is the Disconnected banner's Try again. The sandbox banner
 * comes from `SandboxImageProvider`, which also learns whether a higher banner is covering it.
 */
export function BannerStack({
  onRetryConnection,
  onRetryServerSettings,
  tourActive = false,
  askUsageCounts = false,
}: {
  onRetryConnection: () => void;
  onRetryServerSettings?: () => void;
  tourActive?: boolean;
  askUsageCounts?: boolean;
}) {
  const connection = useConnectionBanner();
  const dashboardVersion = useDashboardUpdate();
  const update = useUpdateBanner();
  const sandbox = useSandboxImage();
  const sandboxImage = sandbox?.banner.view ?? null;

  let top: ReactNode = null;
  if (connection === "down") top = <DisconnectBanner state="down" onRetry={onRetryConnection} />;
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

  return (
    <>
      {top}
      <PushHealthBanner hidden={connection === "down"} />
      <InstallBanner hidden={connection === "down" || tourActive} />
      {askUsageCounts && <UsageCountsBanner hidden={connection === "down" || tourActive} />}
    </>
  );
}
