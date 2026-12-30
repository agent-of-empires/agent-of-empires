const PATH = "/api/login/status";
const LIMIT_MS = 6000;
/** A path that speaks of a sign-in, such as `/login`, `/users/sign_in` or `/oauth2/start`, but not `/lessons` or `/authors`. */
const SIGN_IN = /(^|[^a-z])(login|(log[-_]in|sign[-_]?in|sso)(?![a-z])|(o|go)?auth(?!ors?(?![a-z])))/i;

interface Answer {
  status: number;
  /** Where it came from in the end. */
  url: string;
  /** aoe's own name for a refusal. */
  code: string | null;
  body: string;
}

/** Whether aoe itself has answered `GET` of `PATH`, which it does for everybody. */
function isAoe({ code, body }: Answer): boolean {
  if (code) return true;
  try {
    const said = JSON.parse(body) as { required?: unknown; error?: unknown } | null;
    return (
      typeof said?.required === "boolean" ||
      ["unauthorized", "login_required", "rate_limited"].includes(String(said?.error))
    );
  } catch {
    return false;
  }
}

/** A sign-in may stand in front of aoe, and a computer that is asleep says nothing: neither speaks against it. */
function whatSpeaksAgainst(answer: Answer, origin: string): string | null {
  const { status, url, code, body } = answer;
  const from = new URL(url || origin);
  // Its page would be sent there too, and the app shows no other site.
  if (from.origin !== origin)
    return `This address leads on to ${from.host}, and the app can't follow it there. If aoe runs at that address, add that one.`;
  if (code === "access_policy_denied")
    return `aoe is there, but it does not accept this address. Start it with --allowed-host ${from.hostname} as well.`;
  if (isAoe(answer) || status >= 500 || status === 401) return null;
  if (SIGN_IN.test(from.pathname.replace(PATH, ""))) return null;
  if (/type=["']?password|\/oauth2\//i.test(body)) return null;
  return "There is no aoe at this address. Check it, or open it in Safari.";
}

/** Why an address does not go into the list of servers, in words, or null. Asks without the token it may carry, and
 *  without cookies. */
export async function lookAt(origin: string, left: AbortSignal, limit = LIMIT_MS): Promise<string | null> {
  const stop = new AbortController();
  const end = () => stop.abort();
  const timer = setTimeout(end, limit);
  left.addEventListener("abort", end);
  try {
    const res = await fetch(origin + PATH, {
      headers: { Accept: "application/json" },
      credentials: "omit",
      signal: stop.signal,
    });
    const code = res.headers.get("AoE-Error-Code");
    return whatSpeaksAgainst({ status: res.status, url: res.url, code, body: await res.text() }, origin);
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
    left.removeEventListener("abort", end);
  }
}
