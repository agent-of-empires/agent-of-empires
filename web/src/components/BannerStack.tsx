import { useLayoutEffect, type ReactNode } from "react";
import { useConnectionBanner } from "../hooks/useConnectionBanner";
import type { AboutWatch } from "../hooks/useAboutWatch";
import { useSandboxImage } from "../hooks/useSandboxImage";
import { useUpdateBanner } from "../hooks/useUpdateBanner";
import { DashboardUpdateBanner } from "./DashboardUpdateBanner";
import { DisconnectBanner } from "./DisconnectBanner";
import { InstallBanner } from "./InstallBanner";
import { PushHealthBanner } from "./PushHealthBanner";
import { ReplacedBinaryBanner } from "./ReplacedBinaryBanner";
import { SandboxImageBanner } from "./SandboxImageBanner";
import { ServerSettingsBanner } from "./ServerSettingsBanner";
import { UpdateBanner } from "./UpdateBanner";
import { UsageCountsBanner } from "./UsageCountsBanner";

/**
 * The connection and update banners, one at a time, most urgent first: Disconnected, server settings
 * unavailable, Out of date, Dashboard updated, the Reconnected flash, Update available, then the sandbox image.
 * The push banner may sit below that one, then the phone install banner, both except while Disconnected. The
 * usage-counts question comes last, only where `askUsageCounts` says the viewer may answer it.
 * `onRetryServerSettings` is set while /api/about has no answer. `onRetryConnection` is the Disconnected
 * banner's Try again. `about` comes from the page, since the layout moves this stack between slots and a remount
 * would lose a restart in progress. The sandbox banner comes from `SandboxImageProvider`, which also learns
 * whether a higher banner is covering it.
 */
export function BannerStack({
  about,
  onRetryConnection,
  onRetryServerSettings,
  askUsageCounts = false,
}: {
  about: AboutWatch;
  onRetryConnection: () => void;
  onRetryServerSettings?: () => void;
  askUsageCounts?: boolean;
}) {
  const connection = useConnectionBanner();
  const { restartRequested } = about;
  const update = useUpdateBanner();
  const sandbox = useSandboxImage();
  const sandboxImage = sandbox?.banner.view ?? null;

  let top: ReactNode = null;
  if (connection === "down")
    top = <DisconnectBanner state="down" onRetry={onRetryConnection} restarting={restartRequested} />;
  else if (onRetryServerSettings) top = <ServerSettingsBanner onRetry={onRetryServerSettings} />;
  else if (about.replaced)
    top = (
      <ReplacedBinaryBanner
        key={about.replaced.status.report_id}
        replaced={about.replaced}
        restartRequested={restartRequested}
        onRestartAccepted={about.restartAccepted}
        onRefresh={about.refresh}
      />
    );
  else if (about.dashboardVersion !== null) top = <DashboardUpdateBanner version={about.dashboardVersion} />;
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
      <InstallBanner hidden={connection === "down"} />
      {askUsageCounts && <UsageCountsBanner hidden={connection === "down"} />}
    </>
  );
}
