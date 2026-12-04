import type { ReactNode } from "react";
import { usePushSubscription } from "../../../hooks/usePushSubscription";
import type { ServerAbout, SetupStatus } from "../../../lib/api";
import type { SettingsFieldDescriptor } from "../../../lib/types";
import { SchemaSection } from "../../settings/SchemaSection";
import { GhostButton, PANEL, Section } from "../ui";

interface Props {
  status: SetupStatus;
  about: ServerAbout | null;
  schema: SettingsFieldDescriptor[];
  values: Record<string, unknown>;
  onSaveField: (section: string, field: string, value: unknown) => Promise<boolean>;
}

function PushRow() {
  const { state, enable } = usePushSubscription();
  let detail: ReactNode = "Not allowed yet. Your browser will ask once.";
  let action: ReactNode = <GhostButton onClick={() => void enable()}>Allow notifications</GhostButton>;
  if (state.kind === "enabled" || state.kind === "sending-test") {
    detail = "Allowed on this browser.";
    action = null;
  } else if (state.kind === "denied") {
    detail = "Blocked in this browser's site settings.";
    action = null;
  } else if (state.kind === "unsupported") {
    detail =
      state.reason === "insecure-origin"
        ? "Unavailable over plain HTTP. Browsers only allow push on HTTPS or localhost."
        : state.reason === "ios-not-standalone"
          ? "Add this dashboard to your Home Screen first; iOS only allows push for installed apps."
          : "This browser does not support push.";
    action = null;
  } else if (state.kind === "disabled-by-server") {
    detail = "Turned off on the Daemon.";
    action = null;
  }
  return (
    <div className="px-4 py-3 flex items-center justify-between gap-3">
      <div>
        <div className="text-sm text-text-primary">Push notifications on this browser</div>
        <div className="text-xs text-text-dim">{detail}</div>
      </div>
      {action}
    </div>
  );
}

function signIn(about: ServerAbout | null): string {
  if (!about) return "";
  if (about.passphrase_enabled) return ", behind a passphrase";
  return about.auth_required ? ", signed in by the token in its URL" : ", with no sign-in";
}

export function AccessStep({ status, about, schema, values, onSaveField }: Props) {
  const origin = window.location.origin;
  const tunnel = status.access.tunnel_url;
  return (
    <>
      <Section title="Notifications">
        <div className={PANEL}>
          <PushRow />
          <div className="p-4">
            <SchemaSection
              section="web"
              schema={schema}
              values={values}
              onSaveField={onSaveField}
              onlyFields={["notify_on_waiting", "notify_on_idle", "notify_on_error"]}
              compact
            />
          </div>
        </div>
      </Section>
      <Section title="Access">
        <p className="text-sm text-text-secondary">
          You're on <span className="font-mono text-text-primary">{origin}</span>
          {signIn(about)}.{" "}
          {tunnel && tunnel !== origin && (
            <>
              Remotely it's at <span className="font-mono text-text-primary">{tunnel}</span>.{" "}
            </>
          )}
          <a
            href="https://www.agent-of-empires.com/guides/web-dashboard/"
            target="_blank"
            rel="noreferrer"
            className="text-brand-500 underline"
          >
            Open it from your phone
          </a>
        </p>
      </Section>
    </>
  );
}
