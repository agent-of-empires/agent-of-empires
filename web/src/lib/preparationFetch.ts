import { newRandomId } from "./randomId";

const PREPARATION_KEY = "AoE-Preparation-Key";
const QUIET_WINDOW_MS = 30 * 60 * 1000;
const responseReleases = new WeakMap<Response, () => void>();

/** Internal caller scope: release fallback cancellation after consuming (or declining) the body. */
export function releasePreparationResponse(response: Response | undefined): void {
  if (!response) return;
  const release = responseReleases.get(response);
  responseReleases.delete(response);
  release?.();
}

/** Only routes that may prepare a sandbox or run repository hooks. */
function isPreparation(path: string, method: string): boolean {
  return (
    method === "POST" &&
    (path === "/api/sessions" ||
      path === "/api/sessions/restart-all" ||
      path === "/api/sessions/import/launch" ||
      path === "/api/sandbox/login" ||
      path === "/api/suggestions/start" ||
      path === "/api/suggestions/start-batch" ||
      path === "/api/acp/quickstart" ||
      /^\/api\/sessions\/[^/]+\/(ensure|start|restart|recreate-container|terminal|container-terminal|projects|tools\/ensure|acp\/spawn|acp\/restart|acp\/switch-agent|acp\/switch-provider|acp\/disable)$/.test(
        path,
      ))
  );
}

interface Progress {
  epoch: string;
  profile: string;
  operation: string;
  revision: number;
}

function progress(value: unknown): value is Progress {
  if (!value || typeof value !== "object") return false;
  const row = value as Partial<Progress>;
  return (
    typeof row.epoch === "string" &&
    typeof row.profile === "string" &&
    typeof row.operation === "string" &&
    typeof row.revision === "number" &&
    Number.isSafeInteger(row.revision) &&
    row.revision >= 0
  );
}

/** Keep one POST pending while its own work is alive, never resending it for progress. */
export function preparationFetch(
  input: RequestInfo | URL,
  init?: RequestInit,
  quietWindow = QUIET_WINDOW_MS,
): Promise<Response> {
  const url = new URL(
    input instanceof Request ? input.url : String(input),
    globalThis.location?.href ?? "http://localhost",
  );
  const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
  if ((globalThis.location && url.origin !== globalThis.location.origin) || !isPreparation(url.pathname, method)) {
    return init === undefined ? globalThis.fetch(input) : globalThis.fetch(input, init);
  }
  return new Promise<Response>((resolve, reject) => {
    const key = newRandomId();
    const headers = new Headers(init?.headers ?? (input instanceof Request ? input.headers : undefined));
    headers.set(PREPARATION_KEY, key);
    const expectedEpoch = headers.get("AoE-Runtime-Epoch");
    const lookupHeaders = new Headers({ Accept: "application/json" });
    for (const name of ["Authorization", "X-Aoe-Device-Binding", "AoE-Runtime-Epoch"]) {
      const value = headers.get(name);
      if (value !== null) lookupHeaders.set(name, value);
    }
    const callerSignal = init?.signal ?? (input instanceof Request ? input.signal : undefined);
    const operation = new AbortController();
    const polling = new AbortController();
    const signal =
      callerSignal && typeof AbortSignal.any === "function"
        ? AbortSignal.any([operation.signal, callerSignal])
        : operation.signal;
    let releaseCaller: (() => void) | undefined;
    if (callerSignal && typeof AbortSignal.any !== "function" && !callerSignal.aborted) {
      // Keep the original body abortable until its consumer's finally releases this scope.
      const forwardAbort = () => operation.abort(callerSignal.reason);
      callerSignal.addEventListener("abort", forwardAbort, { once: true });
      releaseCaller = () => callerSignal.removeEventListener("abort", forwardAbort);
    }
    const interval = Math.max(1, quietWindow / 6);

    let finished = false;
    let previous: Progress | undefined;
    let silenceTimer: ReturnType<typeof setTimeout>;
    let pollTimer: ReturnType<typeof setTimeout> | undefined;
    const cleanup = () => {
      finished = true;
      clearTimeout(silenceTimer);
      clearTimeout(pollTimer);
      polling.abort();
      callerSignal?.removeEventListener("abort", cancelled);
    };
    const fail = (reason: unknown) => {
      if (finished) return;
      cleanup();
      releaseCaller?.();
      operation.abort(reason);
      reject(reason);
    };
    const cancelled = () => fail(callerSignal?.reason);
    const renew = () => {
      clearTimeout(silenceTimer);
      // This timer slides on an operation heartbeat, unlike a fixed fetch deadline.
      silenceTimer = setTimeout(
        () =>
          fail(new DOMException("The server stopped reporting this request. It may still be running.", "TimeoutError")),
        quietWindow,
      );
    };
    const poll = async () => {
      // Forward cancellation without AbortSignal.any (unavailable on Safari 17.0–17.3).
      // Unlike native timeout signals, this timer can also be cleared after a successful poll.
      const request = new AbortController();
      const cancelPoll = () => request.abort(polling.signal.reason);
      polling.signal.addEventListener("abort", cancelPoll, { once: true });
      const timeout = setTimeout(
        () => request.abort(new DOMException("Progress lookup timed out", "TimeoutError")),
        Math.max(1, Math.min(15_000, interval)),
      );
      try {
        const reply = await globalThis.fetch(`/api/preparations/${encodeURIComponent(key)}`, {
          headers: lookupHeaders,
          credentials: init?.credentials ?? (input instanceof Request ? input.credentials : undefined),
          cache: "no-store",
          signal: request.signal,
        });
        if (finished) return;
        if (reply.ok) {
          const value: unknown = await reply.json();
          if (finished) return;
          if (progress(value) && value.operation === url.pathname) {
            if (
              (expectedEpoch && expectedEpoch !== value.epoch) ||
              (previous && (previous.epoch !== value.epoch || previous.profile !== value.profile))
            ) {
              fail(new Error("The server changed while preparing this request. Its outcome is unknown."));
              return;
            }
            if (!previous || value.revision > previous.revision) {
              previous = value;
              renew();
            }
          }
        }
      } catch {
        // Missing or unreachable progress is silence, not proof the POST failed.
      } finally {
        clearTimeout(timeout);
        polling.signal.removeEventListener("abort", cancelPoll);
      }
      if (!finished) pollTimer = setTimeout(() => void poll(), interval);
    };
    renew();
    if (callerSignal?.aborted) {
      cancelled();
      return;
    }
    callerSignal?.addEventListener("abort", cancelled, { once: true });
    try {
      globalThis.fetch(input, { ...init, headers, signal }).then((reply) => {
        if (finished) return;
        cleanup();
        // Do not abort `operation`: callers still need to read the response body.
        if (releaseCaller) responseReleases.set(reply, releaseCaller);
        resolve(reply);
      }, fail);
      pollTimer = setTimeout(() => void poll(), interval);
    } catch (error) {
      fail(error);
    }
  });
}
