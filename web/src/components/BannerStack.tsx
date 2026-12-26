import { useLayoutEffect, type ReactNode } from "react";
import { useConnectionBanner } from "../hooks/useConnectionBanner";
import type { AboutWatch } from "../hooks/useAboutWatch";
import { useAuthLockout } from "../lib/connectionState";
import { useErrorLog } from "../lib/errorLog";
import { useSandboxImage } from "../hooks/useSandboxImage";
import { usePluginUpdateNotice } from "../hooks/usePluginUpdateNotice";
import { useUpdateBanner } from "../hooks/useUpdateBanner";
import { DashboardUpdateBanner } from "./DashboardUpdateBanner";
import { AuthLockoutBanner, DisconnectBanner } from "./DisconnectBanner";
import { ErrorLine, ErrorList } from "./ErrorBar";
import { InstallBanner } from "./InstallBanner";
import { PushHealthBanner } from "./PushHealthBanner";
import { ReplacedBinaryBanner } from "./ReplacedBinaryBanner";
import { SandboxImageBanner } from "./SandboxImageBanner";
import { ServerSettingsBanner } from "./ServerSettingsBanner";
import { PluginUpdateBanner } from "./PluginUpdateBanner";
import { UpdateBanner } from "./UpdateBanner";
import { UsageCountsBanner } from "./UsageCountsBanner";

/**
 * The auth-lockout, connection, error and update banners, one at a time, most urgent first: Auth lockout,
 * Disconnected, the Reconnected flash, the error line, server settings unavailable, Out of date, Dashboard updated,
 * Update available, then the sandbox image. Below that one the push banner, the phone install banner and the
 * usage-counts question may all show, except while locked out, Disconnected or under an error line. The question
 * shows only where `askUsageCounts` says the viewer may answer it. `onRetryServerSettings` is set while /api/about
 * has no answer. `onRetryConnection` is the Disconnected banner's Try again. `about` comes from the page, since the
 * layout moves this stack between slots and a remount would lose a restart in progress. The sandbox banner comes
 * from `SandboxImageProvider`, which also learns whether a higher banner is covering it. `covered` says the phone's
 * session drawer hides this slot, so the error line shows over it.
 */
export function BannerStack({
  about,
  onRetryConnection,
  onRetryServerSettings,
  askUsageCounts = false,
  covered = false,
}: {
  about: AboutWatch;
  onRetryConnection: () => void;
  onRetryServerSettings?: () => void;
  askUsageCounts?: boolean;
  covered?: boolean;
}) {
  const connection = useConnectionBanner();
  const { restartRequested } = about;
  const authLockout = useAuthLockout();
  const errorShown = useErrorLog().line && connection === null && authLockout === null;
  const update = useUpdateBanner();
  const plugins = usePluginUpdateNotice();
  const sandbox = useSandboxImage();
  const sandboxImage = sandbox?.banner.view ?? null;

  let top: ReactNode = null;
  if (authLockout) top = <AuthLockoutBanner lockout={authLockout} />;
  else if (connection === "down")
    top = <DisconnectBanner state="down" onRetry={onRetryConnection} restarting={restartRequested} />;
  else if (connection === "reconnected") top = <DisconnectBanner state="reconnected" />;
  else if (errorShown) top = <ErrorLine covered={covered} />;
  else if (onRetryServerSettings) top = <ServerSettingsBanner onRetry={onRetryServerSettings} />;
  else if (about.replaced)
    top = (
      <ReplacedBinaryBanner
        replaced={about.replaced}
        restartRequested={restartRequested}
        onRestartAccepted={about.restartAccepted}
        onRefresh={about.refresh}
      />
    );
  else if (about.dashboardVersion !== null) top = <DashboardUpdateBanner version={about.dashboardVersion} />;
  else if (update) top = <UpdateBanner status={update.status} onDismiss={update.dismiss} />;
  else if (plugins) top = <PluginUpdateBanner updates={plugins.updates} onDismiss={plugins.dismiss} />;
  const higherShown = top !== null;
  if (!higherShown && sandboxImage) top = <SandboxImageBanner view={sandboxImage} />;

  const setHigherBannerShown = sandbox?.setHigherBannerShown;
  // Before paint, so the chip and the banner never disagree on screen.
  useLayoutEffect(() => {
    setHigherBannerShown?.(higherShown);
  }, [higherShown, setHigherBannerShown]);

  const quiet = connection === "down" || authLockout !== null || errorShown;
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
