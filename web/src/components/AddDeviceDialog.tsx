// Signs in a new device from this one: a one-time code to scan or type, then a number to compare before Allow. The code
// lives in component state only, and closing the dialog before Allow ends it.

import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { useFocusTrap } from "../hooks/useFocusTrap";
import {
  allowDevice,
  closeDeviceCode,
  createDeviceCode,
  fetchDeviceCodeStatus,
  type DeviceCodeStatus,
  type NewDeviceCode,
} from "../lib/api";
import { ELEVATION_CONFIRMED_EVENT } from "../lib/fetchInterceptor";
import { writeClipboard } from "../lib/clipboard";
import { BUTTON_SECONDARY, NOTE_TEXT } from "../lib/surfaces";
import { parseUserAgent } from "../lib/userAgent";
import { CancelButton, CloseButton, ConfirmButton, Dialog, Spinner } from "./Dialog";

const POLL_MS = 1000;
/** A longer gap between two answers may hide a restarted Daemon: the page slept, or `fetch` tried again after a pause. */
const MISSED_MS = 2_500;

type Claimed = Extract<DeviceCodeStatus, { state: "claimed" }>;

type Phase =
  | { kind: "starting" }
  /** The passphrase prompt is open, or was dismissed. */
  | { kind: "confirm" }
  | { kind: "code"; made: NewDeviceCode; secsLeft: number }
  /** `confirm` waits for the passphrase after Allow was chosen; `lost` had no answer to it, so it may have worked. */
  | {
      kind: "claimed";
      id: string;
      device: Claimed;
      busy: boolean;
      confirm: boolean;
      lost: boolean;
    }
  | { kind: "signing_in"; id: string; device: Claimed }
  | { kind: "signed_in"; device: Claimed }
  | { kind: "refused"; code: string | null; message: string };

const TEXT = "text-[15px] md:text-body leading-normal text-text-primary";
/** For what a step shows first, when the button that had the focus is gone or disabled. */
const takeFocus = (el: HTMLElement | null) => {
  if (!document.activeElement || document.activeElement === document.body) el?.focus();
};
const clock = (secs: number) => `${Math.floor(secs / 60)}:${String(secs % 60).padStart(2, "0")}`;

interface Props {
  onClose: () => void;
  /** Element to restore focus to on close, captured before this view was lazy-loaded. */
  opener?: HTMLElement | null;
}

export function AddDeviceDialog({ onClose, opener }: Props) {
  const [phase, setPhase] = useState<Phase>({ kind: "starting" });
  const rootRef = useRef<HTMLDivElement>(null);
  const closeRef = useRef<HTMLButtonElement>(null);
  /** The code to end on close: set until the new device is allowed. */
  const openCode = useRef<string | null>(null);
  const mounted = useRef(false);
  useFocusTrap(() => rootRef.current, { restoreFocus: true, opener });
  useEffect(() => takeFocus(closeRef.current), [phase.kind]);

  const start = useCallback(async () => {
    setPhase({ kind: "starting" });
    const made = await createDeviceCode();
    if (!mounted.current) {
      if (made.ok) void closeDeviceCode(made.value.id);
      return;
    }
    if (made.ok) {
      openCode.current = made.value.id;
      setPhase({
        kind: "code",
        made: made.value,
        secsLeft: made.value.expires_in_secs,
      });
    } else if (made.code === "elevation_required") setPhase({ kind: "confirm" });
    else setPhase({ kind: "refused", code: made.code, message: made.error });
  }, []);

  useEffect(() => {
    mounted.current = true;
    closeRef.current?.focus();
    // Deferred, so StrictMode's simulated unmount makes one code and not two.
    const first = setTimeout(() => void start(), 0);
    return () => {
      mounted.current = false;
      clearTimeout(first);
      if (openCode.current) void closeDeviceCode(openCode.current);
      openCode.current = null;
    };
  }, [start]);

  const allow = useCallback(async (asked: Extract<Phase, { kind: "claimed" }>) => {
    const { id, device } = asked;
    const claimed = { ...asked, busy: false, confirm: false };
    setPhase({ ...claimed, busy: true });
    const result = await allowDevice(id);
    if (!mounted.current) return;
    // The answer may come so late that a new code has taken over.
    if (result.ok && openCode.current === id) openCode.current = null;
    let after: Phase;
    if (result.ok) after = { kind: "signing_in", id, device };
    else if (result.code === "elevation_required") after = { ...claimed, confirm: true };
    else if (result.code === null) after = { ...claimed, lost: true };
    else if (result.code === "device_code_ended") after = ended(asked.lost);
    else after = { kind: "refused", code: result.code, message: result.error };
    // A poll may have seen the outcome first. But only this answer can tell that no Allow reached the code in time.
    const unused = !result.ok && result.code === "device_code_ended" && !asked.lost && openCode.current === id;
    setPhase((now) => {
      if (now.kind === "refused" && now.code === "device_code_ended") return unused ? after : now;
      return now.kind === "claimed" && now.id === id ? after : now;
    });
  }, []);

  useEffect(() => {
    const goOn = () => {
      if (phase.kind === "confirm") void start();
      else if (phase.kind === "claimed" && phase.confirm) void allow(phase);
    };
    window.addEventListener(ELEVATION_CONFIRMED_EVENT, goOn);
    return () => window.removeEventListener(ELEVATION_CONFIRMED_EVENT, goOn);
  }, [phase, start, allow]);

  const watched = phase.kind === "code" ? phase.made.id : "id" in phase ? phase.id : null;
  useEffect(() => {
    if (!watched) return;
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    /** When the last answer that knew the code as claimed or allowed was asked for, unless one was missed since. */
    let unusedAt = -Infinity;
    const poll = async () => {
      const sent = Date.now();
      const seen = await fetchDeviceCodeStatus(watched);
      if (!live) return;
      if (seen.ok && (seen.value.state === "allowed" || seen.value.state === "signed_in")) openCode.current = null;
      const unused = Date.now() - unusedAt < MISSED_MS;
      unusedAt = seen.ok && (seen.value.state === "claimed" || seen.value.state === "allowed") ? sent : -Infinity;
      setPhase((now) => next(now, seen, unused));
      timer = setTimeout(() => void poll(), POLL_MS);
    };
    timer = setTimeout(() => void poll(), POLL_MS);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [watched]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      // The passphrase prompt above this dialog owns its own Escape.
      const modal = document.activeElement?.closest('[aria-modal="true"]');
      if (e.key === "Escape" && (!modal || modal === rootRef.current)) onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  // Null leaves the footer's strip out.
  let footer: ReactNode = null;
  if (phase.kind === "claimed")
    footer = (
      <>
        {/* Closing ends the code, which refuses the device. */}
        <CancelButton onClick={onClose} label="Not mine" />
        <ConfirmButton busy={phase.busy} onClick={() => void allow(phase)}>
          Allow
        </ConfirmButton>
      </>
    );
  else if (phase.kind === "confirm" || (phase.kind === "refused" && phase.code === "device_code_ended"))
    footer = (
      <>
        <CancelButton onClick={onClose} />
        <ConfirmButton onClick={() => void start()}>
          {phase.kind === "confirm" ? "Get a code" : "Get a new code"}
        </ConfirmButton>
      </>
    );
  else if (phase.kind === "signed_in")
    footer = (
      <ConfirmButton buttonRef={takeFocus} onClick={onClose}>
        Done
      </ConfirmButton>
    );

  return (
    <Dialog
      id="add-device"
      rootRef={rootRef}
      title={phase.kind === "claimed" ? "Allow this device?" : "Add a device"}
      panelClassName="md:w-[420px]"
      headerEnd={<CloseButton buttonRef={closeRef} onClick={onClose} />}
      noBareShortcuts
      answersEscape
      onDismiss={phase.kind === "claimed" ? undefined : onClose}
      footer={footer}
    >
      <div aria-live="polite">
        <Body phase={phase} />
      </div>
    </Dialog>
  );
}

const ended = (maybeSignedIn: boolean): Phase => ({
  kind: "refused",
  code: "device_code_ended",
  message: maybeSignedIn
    ? "That device may be signed in. Look in Settings, Devices & passkeys."
    : "This code has ended.",
});

/** What a poll changes. A failed poll changes nothing unless the Daemon says the code has ended. `unused` says that the
 *  code was claimed or allowed a moment ago: the Daemon shows a sign-in for minutes, so none happened. */
function next(now: Phase, seen: Awaited<ReturnType<typeof fetchDeviceCodeStatus>>, unused: boolean): Phase {
  if (!seen.ok && seen.code !== "device_code_ended") return now;
  if (!seen.ok)
    return ended(!unused && (now.kind === "signing_in" || (now.kind === "claimed" && (now.busy || now.lost))));
  const status = seen.value;
  if (status.state === "open") return now.kind === "code" ? { ...now, secsLeft: status.expires_in_secs } : now;
  if (status.state === "claimed")
    return now.kind === "code"
      ? {
          kind: "claimed",
          id: now.made.id,
          device: status,
          busy: false,
          confirm: false,
          lost: false,
        }
      : now;
  if (status.state === "too_many_guesses")
    return {
      kind: "refused",
      code: "device_code_ended",
      message: "Too many wrong codes were tried, so this code has ended.",
    };
  if (now.kind !== "claimed" && now.kind !== "signing_in") return now;
  return status.state === "signed_in"
    ? { kind: "signed_in", device: now.device }
    : { kind: "signing_in", id: now.id, device: now.device };
}

function Body({ phase }: { phase: Phase }) {
  switch (phase.kind) {
    case "starting":
      return (
        <p className={`${TEXT} flex items-center gap-2`}>
          <Spinner /> Getting a code…
        </p>
      );
    case "confirm":
      return <p className={TEXT}>Confirm your passphrase to get a code.</p>;
    case "code": {
      const { made, secsLeft } = phase;
      return (
        <div className="text-center">
          {made.qr_svg && (
            <>
              <p className={`${TEXT} mb-4`}>Scan this with the new device's camera.</p>
              <img
                src={`data:image/svg+xml;utf8,${encodeURIComponent(made.qr_svg)}`}
                alt="QR code that signs in a new device"
                className="mx-auto h-56 w-56 rounded-xl bg-white phone-landscape:h-40 phone-landscape:w-40"
              />
            </>
          )}
          <p className={`${NOTE_TEXT} mt-4`}>
            {made.qr_svg ? "Or open" : "Open"}{" "}
            <span className="font-mono text-text-primary break-all">{made.address.replace(/^https:\/\//, "")}</span> on
            it and type
          </p>
          <p className="mt-1 font-mono text-[22px] tracking-[0.12em] text-text-primary">{made.code}</p>
          <CopyLink key={made.link} link={made.link} />
          <p className={`${NOTE_TEXT} mt-4`}>
            Works once{" "}
            <span aria-live="off">
              {/* Counting down out loud would drown everything else. */}
              for {clock(secsLeft)} more
            </span>
            . Don't send it to anyone.
          </p>
          {/\.trycloudflare\.com$/.test(made.address) && (
            <p className={`${NOTE_TEXT} mt-2`}>
              This address changes when the Daemon restarts. Add the device again then.
            </p>
          )}
        </div>
      );
    }
    case "claimed":
      return (
        <>
          <p className={TEXT}>
            <strong className="font-semibold">{parseUserAgent(phase.device.user_agent)}</strong> used your code, from{" "}
            {phase.device.ip}.
          </p>
          <p
            className="my-5 text-center text-[44px] leading-none tabular-nums text-text-primary"
            data-testid="add-device-number"
          >
            {phase.device.number}
          </p>
          <p className={TEXT}>
            Allow it only if your new device shows the same number. It can then type into your sessions.
          </p>
          {phase.confirm && <p className={`${NOTE_TEXT} mt-3`}>Confirm your passphrase, then choose Allow.</p>}
          {phase.lost && !phase.busy && !phase.confirm && (
            <p ref={takeFocus} tabIndex={-1} className={`${NOTE_TEXT} mt-3 outline-none`}>
              No answer from the Daemon. If nothing changes here, choose Allow again. The device may be signed in
              already; look in Settings, Devices &amp; passkeys.
            </p>
          )}
        </>
      );
    case "signing_in":
      return (
        <p ref={takeFocus} tabIndex={-1} className={`${TEXT} flex items-center gap-2 outline-none`}>
          <Spinner /> Signing in {parseUserAgent(phase.device.user_agent)}…
        </p>
      );
    case "signed_in":
      return (
        // A key, so this is not the paragraph above that holds the focus.
        <p key="signed-in" className={TEXT}>
          <strong className="font-semibold">{parseUserAgent(phase.device.user_agent)}</strong> is signed in. You can
          sign it out in Settings, Devices &amp; passkeys.
        </p>
      );
    case "refused":
      return phase.code === "device_code_unreachable" ? (
        <Unreachable />
      ) : (
        <p ref={takeFocus} tabIndex={-1} className={`${TEXT} outline-none`}>
          {phase.message}
        </p>
      );
  }
}

/** For a new device without a camera: the app and a browser take the link in place of the QR code. */
function CopyLink({ link }: { link: string }) {
  const [copied, setCopied] = useState<boolean | null>(null);
  return (
    <>
      <button
        type="button"
        className={`${BUTTON_SECONDARY} mt-4 w-full`}
        onClick={() => void writeClipboard(link).then(setCopied)}
      >
        {copied ? "Copied" : "Copy link"}
      </button>
      {copied === false && (
        <p className={`${NOTE_TEXT} mt-2`}>Couldn't copy the link. Type the address and the code instead.</p>
      )}
    </>
  );
}

function Unreachable() {
  return (
    <div className={TEXT}>
      <p>Other devices can't open this dashboard yet. Its address only works on this computer.</p>
      <p className="mt-3">To change that, in the terminal app:</p>
      <ol className="mt-1 list-decimal space-y-1 pl-5">
        <li>Open Connections, then Web dashboard.</li>
        <li>Stop it, then choose Internet (HTTPS).</li>
        <li>Scan the QR code it shows.</li>
      </ol>
      <p className={`${NOTE_TEXT} mt-3`}>This page disconnects then. Open the dashboard again from there.</p>
    </div>
  );
}
