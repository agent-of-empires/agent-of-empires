import { usePushSubscription } from "../hooks/usePushSubscription";
import { CARD } from "../lib/surfaces";
import { SettingsGroup } from "./settings/SettingsGroup";

import { installHint, isNativeApp } from "../lib/platform";
import { inPhoneApp } from "../lib/pushDevice";
import { deniedGuidance, type PushHealth } from "../lib/pushHealth";
import { INSTALL_STEPS } from "../lib/installSteps";

// Push-notifications settings section.

export function NotificationSettings() {
  const { state, health, enable, disable, sendTest } = usePushSubscription();
  const hint = installHint();
  const browser = isNativeApp() ? undefined : "Push notifications in this browser.";
  const description = inPhoneApp()
    ? "Push notifications on this device. Expo and Apple deliver them. They can see that your device gets a notification, but not what it says."
    : browser;

  const isBusy =
    state.kind === "asking" ||
    state.kind === "subscribing" ||
    state.kind === "sending-test" ||
    state.kind === "disabling" ||
    state.kind === "loading";

  return (
    <SettingsGroup title="This device" description={description}>
      <div className={`${CARD} py-4`}>
        <StatusRow state={state} />
        <HealthRow health={health} />

        <div className="mt-4 flex flex-wrap gap-2">
          {(state.kind === "off" || state.kind === "denied" || state.kind === "error") && (
            <button
              onClick={enable}
              disabled={isBusy}
              className="px-3 py-2 rounded-md bg-brand-600 hover:bg-brand-hover disabled:opacity-50 disabled:cursor-not-allowed text-sm font-medium text-text-on-brand transition-colors"
            >
              {isBusy ? "Working..." : "Enable notifications"}
            </button>
          )}
          {state.kind === "enabled" && (
            <>
              <button
                onClick={sendTest}
                className="px-3 py-2 rounded-md bg-surface-700 hover:bg-surface-700/70 text-sm font-medium text-text-primary transition-colors"
              >
                Send test notification
              </button>
              <button
                onClick={enable}
                title="Re-register this device. Use after changing the server port or hostname so notifications open the right URL."
                className="px-3 py-2 rounded-md border border-surface-700 hover:bg-surface-700/40 text-sm font-medium text-text-secondary transition-colors"
              >
                Re-subscribe
              </button>
              <button
                onClick={disable}
                className="px-3 py-2 rounded-md border border-surface-700 hover:bg-surface-700/40 text-sm font-medium text-text-secondary transition-colors"
              >
                Turn off
              </button>
            </>
          )}
        </div>

        {/* The install banner's × promises these steps here, so the platform decides them, not the push state. */}
        {(hint === "ios" || hint === "other") && <InstallHelp hint={hint} />}
      </div>
    </SettingsGroup>
  );
}

function StatusRow({ state }: { state: ReturnType<typeof usePushSubscription>["state"] }) {
  switch (state.kind) {
    case "loading":
      return <p className="text-sm text-text-secondary">Checking...</p>;
    case "off":
      return (
        <p className="text-sm text-text-secondary">
          Off. Enable to receive a {inPhoneApp() ? "" : "browser "}notification when an agent is waiting for your input.
        </p>
      );
    case "asking":
      return (
        <p className="text-sm text-text-secondary">
          Asking your {inPhoneApp() ? "device" : "browser"} for permission...
        </p>
      );
    case "subscribing":
      return <p className="text-sm text-text-secondary">Registering device...</p>;
    case "enabled":
      if (state.problem !== undefined) {
        return (
          <div className="text-sm text-status-error">
            <p>
              Notifications could not be turned off, so this device may still get them. Press Turn off to try again.
            </p>
            {state.problem && <p className="mt-1 text-text-dim">{state.problem}</p>}
          </div>
        );
      }
      return (
        <p className="text-sm text-status-running">
          Enabled. This device will get a lock-screen notification when an agent is waiting.
        </p>
      );
    case "sending-test":
      return (
        <p className="text-sm text-text-secondary">
          Sending test notification in a few seconds. On a phone, lock the screen now to see it land on the Lock Screen.
          {inPhoneApp() && " The app can't tell whether your device shows it."}
        </p>
      );
    case "disabling":
      return <p className="text-sm text-text-secondary">Turning off...</p>;
    case "denied":
      return (
        <p className="text-sm text-status-error">
          {inPhoneApp()
            ? "Permission was denied. Allow notifications for aoe in your device's settings, then enable them here."
            : "Permission was denied. Re-enable in your browser's site settings before turning this back on."}
        </p>
      );
    case "disabled-by-server":
      return (
        <p className="text-sm text-text-secondary">
          Push notifications are turned off by the server. Contact the operator, or enable `web.notifications_enabled`
          in TUI settings.
        </p>
      );
    case "unsupported":
      if (state.reason === "native-app") {
        return (
          <p className="text-sm text-text-secondary">
            This version of the app has no notifications. Update the app to get them.
          </p>
        );
      }
      if (state.reason === "insecure-origin") {
        return (
          <p className="text-sm text-text-secondary">
            Push notifications require HTTPS. On mobile, access this dashboard through a Cloudflare tunnel by running{" "}
            <code className="font-mono text-text-primary">aoe serve --remote</code> on your host, then open the printed
            URL on your phone.
          </p>
        );
      }
      if (state.reason === "ios-not-standalone") {
        return (
          <p className="text-sm text-text-secondary">
            Push notifications on iPhone and iPad require the app to be installed from Safari via Share, then Add to
            Home Screen. Open the installed app to enable.
          </p>
        );
      }
      if (installHint() === "other") {
        return (
          <p className="text-sm text-text-secondary">
            Push notifications in this browser need AoE installed. Install it, then turn them on from the installed app.
          </p>
        );
      }
      return <p className="text-sm text-text-secondary">Your browser does not support Web Push.</p>;
    case "error":
      return <p className="text-sm text-status-error">{state.message}</p>;
  }
}

/** Why a device that asked for notifications is not getting them. */
function HealthRow({ health }: { health: PushHealth }) {
  const message = {
    revoked: "Notifications stopped: this device dropped its subscription. Enable notifications again.",
    "server-forgot":
      "Notifications stopped: this device is not registered with the server. Enable notifications again.",
    "key-mismatch":
      "Notifications stopped: this device is registered with an old server key. Enable notifications again.",
    "delivery-failed": "The push service refused the last notification for this device. Enable notifications again.",
    "permission-denied": deniedGuidance(),
  }[health as string];
  if (!message) return null;
  return <p className="mt-2 text-sm text-status-warning-text">{message}</p>;
}

function InstallHelp({ hint }: { hint: "ios" | "other" }) {
  return (
    <details className="mt-3 text-sm text-text-secondary">
      <summary className="cursor-pointer select-none">
        {hint === "ios" ? "How to install on iPhone or iPad" : "How to install"}
      </summary>
      <ol className="mt-2 ml-5 list-decimal space-y-1">
        {INSTALL_STEPS[hint].settings.map((step) => (
          <li key={step}>{step}</li>
        ))}
      </ol>
    </details>
  );
}
