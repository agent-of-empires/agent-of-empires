import { useEffect, useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

import {
  cancelMcpLoginAttempt,
  completeMcpLogin,
  deleteMcpLogin,
  fetchMcpLoginAttempt,
  startMcpLogin,
  type McpLoginAttemptResult,
  type McpLoginRefusal,
  type McpLoginSummary,
  type McpServerView,
} from "../lib/api";
import { writeClipboard } from "../lib/clipboard";
import { BUTTON_INLINE, BUTTON_PRIMARY, BUTTON_SECONDARY_SM, INPUT } from "../lib/surfaces";
import { supportReasonText } from "../lib/mcpLogin";
import { useFocusTrap } from "../hooks/useFocusTrap";
import { CancelButton, Dialog, Spinner } from "./Dialog";
import { useDialogFocus } from "./dialogHooks";
import { reportError } from "../lib/toastBus";
import { ProvenanceBadge } from "./ProvenanceBadge";
import { PanelMessage } from "./panelParts";

const DIALOG_ID = "mcp-login-dialog";
const POLL_MS = 1000;
const WAIT_MS = 11 * 60 * 1000;

const REFUSALS: Record<string, string> = {
  elevation_required: "Confirm your passphrase, then try again.",
  read_only: "This daemon is read-only, so it cannot log in.",
  mcp_server_not_found: "No MCP server of that name can log in here. Refresh the list.",
  mcp_server_unsupported: "This server has no login: only an http server without an Authorization header can log in.",
  mcp_server_not_owned: "This server comes from the agent's own config. aoe only logs in to servers it owns.",
  mcp_server_no_login_needed: "This server does not require login.",
  mcp_project_required: "This server comes from a project's .mcp.json and cannot log in from here.",
  project_not_found: "That project is not registered.",
  profile_not_found: "That profile does not exist.",
  mcp_login_not_found: "That login is unknown or already finished. Start again.",
  mcp_login_expired: "The login attempt expired. Start again.",
  mcp_login_invalid:
    "That is not the address this login redirected to. Paste the full address the browser ended up on.",
  mcp_login_rate_limited: "Too many logins were started. Wait a minute and try again.",
  mcp_auth_failed: "The login failed: the server or its authorization server refused it.",
};

function refusalText(refusal: McpLoginRefusal): string {
  if (refusal.code && REFUSALS[refusal.code]) return REFUSALS[refusal.code]!;
  return refusal.status === 0
    ? "Could not reach the daemon."
    : `The daemon refused the request (HTTP ${refusal.status}).`;
}

const COMPLETE_WAIT_MS = 30_000;
const STATUS_WAIT_MS = 10_000;
const RECONCILE_MS = 30_000;
const UNREACHED: McpLoginRefusal = { ok: false, status: 0, code: null };

function within<T>(work: Promise<T>, ms: number, onTimeout: T): Promise<T> {
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(onTimeout), ms);
    void work.then((value) => {
      clearTimeout(timer);
      resolve(value);
    });
  });
}

function isAmbiguous(refusal: McpLoginRefusal): boolean {
  return refusal.status === 0 || (!refusal.code && [502, 503, 504].includes(refusal.status));
}

const isWebUrl = (url: string) => /^https?:\/\//i.test(url);

type Phase =
  | { kind: "starting" }
  | {
      kind: "ready";
      attemptId: string;
      url: string;
      mode: "daemon" | "paste";
      submitting: boolean;
      notice: string | null;
    }
  | { kind: "done"; verified: boolean }
  | { kind: "failed"; message: string; retry: "Try again" | "Start again" };

const RESTARTS = new Set(["mcp_login_not_found", "mcp_login_expired", "mcp_auth_failed"]);
const KEEPS_INPUT = new Set(["elevation_required"]);

function LoginLink({ url, copied, onCopy }: { url: string; copied: boolean; onCopy: () => void }) {
  return (
    <div className="mt-3 flex items-center gap-2">
      {isWebUrl(url) && (
        <a href={url} target="_blank" rel="noopener noreferrer" className={BUTTON_INLINE}>
          Open login page
        </a>
      )}
      <button type="button" onClick={onCopy} className={BUTTON_SECONDARY_SM}>
        Copy link
      </button>
      {copied && <span className="text-xs md:text-meta text-text-muted">Copied</span>}
    </div>
  );
}

export function McpLoginDialog({
  server,
  provenance,
  onClose,
  onLoggedIn,
}: {
  server: string;
  provenance?: string;
  onClose: () => void;
  onLoggedIn: () => void;
}) {
  const [phase, setPhase] = useState<Phase>({ kind: "starting" });
  const [redirect, setRedirect] = useState("");
  const [copied, setCopied] = useState(false);
  const [pasting, setPasting] = useState(false);
  const mounted = useRef(true);
  const provenanceRef = useRef<string | undefined>(provenance);
  const inputRef = useRef<HTMLInputElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const completing = useRef(false);
  const doneRef = useRef(false);
  useDialogFocus(cancelRef);
  useFocusTrap(() => document.querySelector<HTMLElement>(`[data-testid="${DIALOG_ID}"]`));

  const start = async (provenance?: string) => {
    provenanceRef.current = provenance;
    doneRef.current = false;
    setRedirect("");
    setCopied(false);
    setPhase({ kind: "starting" });
    const result = await startMcpLogin(server, provenance);
    if (!mounted.current) {
      if (result.ok) void cancelMcpLoginAttempt(result.attemptId);
      return;
    }
    if (result.ok) {
      setPasting(result.redirectMode === "paste");
      setPhase({
        kind: "ready",
        attemptId: result.attemptId,
        url: result.authorizationUrl,
        mode: result.redirectMode,
        submitting: false,
        notice: null,
      });
    } else {
      setPhase({ kind: "failed", message: refusalText(result), retry: "Try again" });
    }
  };

  const startRef = useRef(start);
  const startedRef = useRef(false);
  useEffect(() => {
    mounted.current = true;
    if (!startedRef.current) {
      startedRef.current = true;
      void startRef.current(provenanceRef.current);
    }
    return () => {
      mounted.current = false;
    };
  }, []);

  const close = () => {
    setRedirect("");
    if (phase.kind === "ready") void cancelMcpLoginAttempt(phase.attemptId);
    onClose();
  };

  const submitting = phase.kind === "ready" && phase.submitting;
  const dismiss = () => {
    if (!submitting) close();
  };

  useLayoutEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      const modal = document.activeElement?.closest('[role="dialog"]');
      if (modal && !modal.matches(`[data-testid="${DIALOG_ID}"]`)) return;
      dismiss();
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  });

  const submit = async () => {
    if (phase.kind !== "ready" || completing.current) return;
    const value = redirect.trim();
    if (!value) return;
    const ready = phase;
    const { attemptId } = ready;
    completing.current = true;
    setPhase({ ...ready, submitting: true, notice: null });
    let result: McpLoginRefusal | { ok: true; verified: boolean } = await within(
      completeMcpLogin(attemptId, value),
      COMPLETE_WAIT_MS,
      UNREACHED,
    );
    if (!result.ok && (isAmbiguous(result) || result.code === "mcp_login_not_found")) {
      const refusal = result;
      const reconcileDeadline = Date.now() + RECONCILE_MS;
      let status = await within(fetchMcpLoginAttempt(attemptId), STATUS_WAIT_MS, UNREACHED);
      while (
        isAmbiguous(refusal) &&
        status.ok &&
        status.status === "pending" &&
        mounted.current &&
        Date.now() < reconcileDeadline
      ) {
        await new Promise((resolve) => setTimeout(resolve, POLL_MS));
        status = await within(fetchMcpLoginAttempt(attemptId), STATUS_WAIT_MS, UNREACHED);
      }
      if (status.ok && status.status === "logged_in") result = { ok: true, verified: status.verified };
      else if (isAmbiguous(refusal) && status.ok && status.status !== "pending") {
        result = {
          ok: false,
          status: 200,
          code: status.status === "expired" ? "mcp_login_expired" : "mcp_auth_failed",
        };
      }
    }
    completing.current = false;
    if (!mounted.current) {
      if (!result.ok)
        reportError(`Couldn't confirm the login to ${server}. Check its status and log in again if needed.`);
      return;
    }
    if (doneRef.current) return;
    if (result.ok) {
      doneRef.current = true;
      setRedirect("");
      setPhase({ kind: "done", verified: result.verified });
      onLoggedIn();
      return;
    }
    if (result.code && RESTARTS.has(result.code)) {
      setRedirect("");
      setPhase({ kind: "failed", message: refusalText(result), retry: "Start again" });
      return;
    }
    if (!(result.code && KEEPS_INPUT.has(result.code)) && !isAmbiguous(result)) setRedirect("");
    setPhase({ ...ready, submitting: false, notice: refusalText(result) });
    inputRef.current?.focus();
  };

  const onPolled = useEffectEvent((result: McpLoginAttemptResult, expired: boolean) => {
    if (doneRef.current) return true;
    if (result.ok && result.status === "logged_in") {
      doneRef.current = true;
      setPhase({ kind: "done", verified: result.verified });
      onLoggedIn();
      return true;
    }
    if (result.ok && result.status === "pending" && !expired) return false;
    const transient = !result.ok && (result.status === 0 || result.status >= 500);
    if (transient && !expired) return false;
    const message = expired
      ? "The browser did not come back in time. Start again."
      : result.ok
        ? result.status === "cancelled"
          ? "The login was cancelled. Start again."
          : refusalText({
              ok: false,
              status: 200,
              code: result.status === "expired" ? "mcp_login_expired" : "mcp_auth_failed",
            })
        : refusalText(result);
    setPhase({ kind: "failed", message, retry: "Start again" });
    return true;
  });

  const waitingFor = phase.kind === "ready" && phase.mode === "daemon" ? phase.attemptId : null;
  useEffect(() => {
    if (!waitingFor) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const deadline = Date.now() + WAIT_MS;
    const poll = async () => {
      const result = await fetchMcpLoginAttempt(waitingFor);
      if (stopped || !mounted.current) return;
      if (!onPolled(result, Date.now() > deadline)) timer = setTimeout(() => void poll(), POLL_MS);
    };
    void poll();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [waitingFor]);

  let body: React.ReactNode;
  let footer: React.ReactNode;
  if (phase.kind === "starting") {
    body = (
      <div className="flex items-center gap-2 text-xs md:text-meta text-text-muted">
        <Spinner /> Starting the login...
      </div>
    );
    footer = <CancelButton onClick={close} buttonRef={cancelRef} />;
  } else if (phase.kind === "ready" && !pasting) {
    body = (
      <div>
        <p className="text-meta text-text-secondary">
          Sign in on the login page. This dialog finishes on its own once the browser is back at aoe.
        </p>
        <LoginLink url={phase.url} copied={copied} onCopy={() => void writeClipboard(phase.url).then(setCopied)} />
        <p role="status" className="mt-4 flex items-center gap-2 text-xs md:text-meta text-text-muted">
          <Spinner /> Waiting for the browser...
        </p>
        <button type="button" onClick={() => setPasting(true)} className={`mt-3 ${BUTTON_SECONDARY_SM}`}>
          Having trouble? Paste the address instead
        </button>
      </div>
    );
    footer = <CancelButton onClick={close} buttonRef={cancelRef} />;
  } else if (phase.kind === "ready") {
    body = (
      <form
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        <p className="text-meta text-text-secondary">
          {phase.mode === "daemon"
            ? "Sign in on the login page, then copy the full address the browser ends up on and paste it here."
            : "Sign in on the login page. The browser then lands on an address that does not load; copy that full address and paste it here."}
        </p>
        <LoginLink url={phase.url} copied={copied} onCopy={() => void writeClipboard(phase.url).then(setCopied)} />
        <label htmlFor="mcp-login-redirect" className="mt-4 block text-xs md:text-meta text-text-secondary">
          Address the browser ended up on
        </label>
        <input
          id="mcp-login-redirect"
          name="mcp-login-redirect"
          ref={inputRef}
          autoFocus
          type="text"
          autoComplete="off"
          autoCorrect="off"
          autoCapitalize="off"
          spellCheck={false}
          data-1p-ignore
          data-lpignore="true"
          data-form-type="other"
          value={redirect}
          onChange={(e) => setRedirect(e.target.value)}
          readOnly={phase.submitting}
          className={`mt-1 ${INPUT} [-webkit-text-security:disc] read-only:opacity-50`}
        />
        {phase.notice && (
          <p role="alert" className="mt-3 text-xs md:text-meta text-status-error">
            {phase.notice}
          </p>
        )}
      </form>
    );
    footer = (
      <>
        <CancelButton onClick={close} disabled={phase.submitting} buttonRef={cancelRef} />
        <button
          type="button"
          onClick={() => void submit()}
          disabled={phase.submitting || !redirect.trim()}
          className={BUTTON_PRIMARY}
        >
          {phase.submitting ? "Completing..." : "Complete login"}
        </button>
      </>
    );
  } else if (phase.kind === "done") {
    body = (
      <div className="space-y-2 text-xs md:text-meta">
        <p role="status" className="text-text-primary">
          Logged in. Structured sessions restart once idle.
        </p>
        {!phase.verified && (
          <p className="text-status-warning-text">
            The server could not be reached to confirm the login; it was saved anyway.
          </p>
        )}
      </div>
    );
    footer = (
      <button type="button" autoFocus onClick={close} className={BUTTON_PRIMARY}>
        Close
      </button>
    );
  } else {
    body = (
      <p role="alert" className="text-xs md:text-meta text-status-error">
        {phase.message}
      </p>
    );
    footer = (
      <>
        <CancelButton onClick={close} buttonRef={cancelRef} />
        <button type="button" onClick={() => void start(provenanceRef.current)} className={BUTTON_PRIMARY}>
          {phase.retry}
        </button>
      </>
    );
  }

  return createPortal(
    <Dialog id={DIALOG_ID} title={`Log in to ${server}`} describedBy={false} onDismiss={dismiss} footer={footer}>
      {body}
    </Dialog>,
    document.body,
  );
}

export function McpLoginState({
  server,
  login,
  readOnly,
  onChanged,
  onRecheck,
}: {
  server: McpServerView;
  login: McpLoginSummary | undefined;
  readOnly: boolean;
  onChanged: () => void;
  onRecheck: () => Promise<void>;
}) {
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const actions = useRef<HTMLDivElement>(null);
  const loggedIn = !!login && !login.needs_login;
  const action = server.loginAction;
  const holdsLogin = action === "log_in_again";

  const recheck = async () => {
    setBusy(true);
    await onRecheck();
    setBusy(false);
  };

  const logOut = async () => {
    if (!login || !window.confirm(`Log out of MCP server "${server.name}"?`)) return;
    setBusy(true);
    const result = await deleteMcpLogin(login.id);
    setBusy(false);
    if (!result.ok) setNotice(refusalText(result));
    else setNotice(result.revocationFailed ? "Logged out here; the server did not confirm revoking the tokens." : null);
    onChanged();
  };

  return (
    <div ref={actions} className="mt-1 flex flex-wrap items-center gap-2">
      {login?.needs_login && (
        <span data-testid="mcp-login-required">
          <ProvenanceBadge label="Login required" tone="primary" />
        </span>
      )}
      {loggedIn && <ProvenanceBadge label="Logged in" />}
      {!readOnly && (action === "log_in" || holdsLogin) && (
        <button
          type="button"
          disabled={busy}
          onClick={() => {
            setNotice(null);
            setOpen(true);
          }}
          aria-label={`log in ${server.name}`}
          className={BUTTON_SECONDARY_SM}
        >
          {holdsLogin ? "Log in again" : "Log in"}
        </button>
      )}
      {action === "check_login" && (
        <span data-testid="mcp-login-unknown" className="text-meta text-text-secondary">
          {supportReasonText(server.loginSupportReason)}
        </span>
      )}
      {!readOnly && action === "check_login" && (
        <button
          type="button"
          disabled={busy}
          onClick={() => void recheck()}
          aria-label={`check login ${server.name}`}
          className={BUTTON_SECONDARY_SM}
        >
          Check login
        </button>
      )}
      {!readOnly && !!login && (
        <button
          type="button"
          disabled={busy}
          onClick={() => void logOut()}
          aria-label={`log out ${server.name}`}
          className={BUTTON_SECONDARY_SM}
        >
          Log out
        </button>
      )}
      {notice && (
        <PanelMessage tone="warning" role="status">
          {notice}
        </PanelMessage>
      )}
      {open && !readOnly && (
        <McpLoginDialog
          server={server.name}
          provenance={server.provenance}
          onClose={() => {
            actions.current?.querySelector<HTMLElement>("button")?.focus();
            setOpen(false);
          }}
          onLoggedIn={onChanged}
        />
      )}
    </div>
  );
}
