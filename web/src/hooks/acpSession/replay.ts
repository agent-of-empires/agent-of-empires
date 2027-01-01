// REST replay of ACP history: recent-first cold open, forward top-up, and older pages.

import { lastUserBoundaryIndex } from "../../lib/acpHistoryWindow";
import { mergePrependedActivity, type AcpFrame, type TranscriptRow } from "../../lib/acpTypes";
import { toActivityRows, type Action } from "./reducer";

// Re-request this many seqs behind lastSeq; the reducer's seq dedupe makes the overlap idempotent.
const REPLAY_OVERLAP = 50;
const REPLAY_PAGE_SIZE = 1000;
// Bounds the cold-open fetch to fit the dial timeout; past it the window opens at its default size.
const MAX_COLD_OPEN_PAGES = 5;
// Above every real seq, so `before=` returns the newest page.
const TAIL_BEFORE = Number.MAX_SAFE_INTEGER;
// The handshake lands in the first few events of a session.
const HANDSHAKE_PREFIX_SIZE = 50;

/** `acp/replay` response; `rows` is set (and `frames` empty) only for `view=rows`. */
type ReplayPageResponse = {
  frames: AcpFrame[];
  rows?: TranscriptRow[] | null;
  lost: boolean;
  highest_seq: number;
  next_cursor?: number | null;
  has_more?: boolean;
};

type Dispatch = (action: Action) => void;

/** The server reported the cursor outside its retained history. */
class CursorLost extends Error {}

const getReplay = (sid: string, params: string, signal?: AbortSignal): Promise<Response> =>
  fetch(`/api/sessions/${encodeURIComponent(sid)}/acp/replay?${params}&handoffs=1`, {
    credentials: "same-origin",
    signal,
  });

// The frames leg feeds control state the daemon doesn't model; `view=rows` feeds the transcript.
const getReplayPair = (sid: string, params: string, signal: AbortSignal): Promise<[Response, Response]> =>
  Promise.all([getReplay(sid, params, signal), getReplay(sid, `${params}&view=rows`, signal)]);

/**
 * Catch up from `lastSeq.current`, updating it on a cold open. A state with a cursor but no loaded history
 * (`oldestSeq` 0) recovers its transcript from the tail, then folds frames forward from its own cursor; the
 * tail is published only once that catch-up succeeds, so a failed one cannot leave a tail the socket snapshot
 * would append older rows after.
 * A cursor the server no longer retains resets the state and reloads the tail once.
 * Other errors are swallowed; a later lagged notice retries.
 * Aborting `signal` cancels the requests and stops every later state write, so a stale snapshot cannot land
 * over newer socket content.
 */
export async function fetchReplay(
  sid: string,
  lastSeq: { current: number },
  oldestSeq: number,
  dispatch: Dispatch,
  setHasMoreOlder: (value: boolean) => void,
  signal: AbortSignal,
): Promise<void> {
  try {
    if (lastSeq.current === 0) await fetchTail(sid, lastSeq, null, dispatch, setHasMoreOlder, signal);
    else if (oldestSeq === 0) {
      // Cached control state is cursor-aware and must see each frame once, from its own cursor. Forward rows
      // from that cursor would append older turns after the recovered tail, so rows resume exactly at the tail's end.
      const from = lastSeq.current;
      const catchUp: CatchUp = async (tailEnd, emit) => {
        const reached = await fetchForward(sid, from, emit, signal, "frames");
        if (reached === null || (await fetchForward(sid, tailEnd, emit, signal, "rows", 0)) === null) return null;
        return reached;
      };
      await fetchTail(sid, lastSeq, catchUp, dispatch, setHasMoreOlder, signal);
    } else await fetchForward(sid, lastSeq.current, dispatch, signal);
  } catch (error) {
    if (error instanceof CursorLost && !signal.aborted) {
      await recoverFromLostCursor(sid, lastSeq, dispatch, setHasMoreOlder, signal);
    }
    // Otherwise best effort.
  }
}

/**
 * Drop state tied to a cursor the server no longer retains, then reload the tail and adopt its head as the
 * cursor. Not recursive: a second lost report ends the attempt. Resolves whether the tail was applied;
 * `onCommitted` fires as soon as it is, with the head and the oldest seq the transcript rows cover, before the optional handshake backfill.
 */
export async function recoverFromLostCursor(
  sid: string,
  lastSeq: { current: number },
  dispatch: Dispatch,
  setHasMoreOlder: (value: boolean) => void,
  signal: AbortSignal,
  onCommitted?: (rowsHead: number, oldestSeq: number) => void,
): Promise<boolean> {
  dispatch({ kind: "reset" });
  lastSeq.current = 0;
  try {
    return await fetchTail(sid, lastSeq, null, dispatch, setHasMoreOlder, signal, onCommitted);
  } catch {
    return false; // Best effort; the next dial opens cold from cursor 0.
  }
}

/**
 * A bounded reset hands over only the newest rows: reload the tail and drop the rows held, which may leave a
 * gap below the snapshot. Control state stays, since the socket's `reduced_state` already set it. Resolves
 * whether the tail was applied.
 */
export async function reloadTailAfterBoundedReset(
  sid: string,
  lastSeq: { current: number },
  dispatch: Dispatch,
  setHasMoreOlder: (value: boolean) => void,
  signal: AbortSignal,
  onCommitted?: (rowsHead: number, oldestSeq: number) => void,
): Promise<boolean> {
  try {
    return await fetchTail(sid, lastSeq, null, dispatch, setHasMoreOlder, signal, onCommitted, true);
  } catch {
    return false;
  }
}

/** Runs after the tail loads and before it publishes. Null withholds the tail; else the seq the controls reached. */
type CatchUp = (tailEnd: number, emit: Dispatch) => Promise<number | null>;

async function fetchTail(
  sid: string,
  lastSeq: { current: number },
  catchUp: CatchUp | null,
  dispatch: Dispatch,
  setHasMoreOlder: (value: boolean) => void,
  signal: AbortSignal,
  onCommitted?: (rowsHead: number, oldestSeq: number) => void,
  dropHeldRows = false,
): Promise<boolean> {
  const applyFrames = catchUp === null;
  const [tailRes, tailRowsRes] = await getReplayPair(sid, `before=${TAIL_BEFORE}&limit=${REPLAY_PAGE_SIZE}`, signal);
  if (!tailRes.ok) return false;
  const tail = (await tailRes.json()) as ReplayPageResponse;
  signal.throwIfAborted();
  if (!tailRowsRes.ok) return false;
  const tailRows = (await tailRowsRes.json()) as ReplayPageResponse;
  let rows = toActivityRows(tailRows.rows ?? [], sid);
  // The frames page can trim at a different prompt, so it only decides the handshake.
  const needsHandshake = applyFrames && (tail.has_more ?? false) && (tail.next_cursor ?? 0) > 1;
  let cursor = tailRows.next_cursor ?? 0;
  let hasMore = tailRows.has_more ?? false;
  // Page back until the last user prompt is loaded, so the first window can open on the whole last turn.
  for (
    let pages = 0;
    pages < MAX_COLD_OPEN_PAGES && hasMore && cursor > 1 && lastUserBoundaryIndex(rows) < 0;
    pages += 1
  ) {
    let page: ReplayPageResponse;
    try {
      const res = await getReplay(sid, `before=${cursor}&limit=${REPLAY_PAGE_SIZE}&view=rows`, signal);
      if (!res.ok) break;
      page = (await res.json()) as ReplayPageResponse;
    } catch {
      break; // An abort is rethrown below; any other failure keeps what is loaded.
    }
    signal.throwIfAborted();
    rows = mergePrependedActivity(toActivityRows(page.rows ?? [], sid), rows);
    const next = page.next_cursor ?? cursor;
    hasMore = (page.has_more ?? false) && next < cursor;
    cursor = next;
  }
  signal.throwIfAborted();
  const caughtUp: Action[] = [];
  const reached = catchUp ? await catchUp(tail.highest_seq, (a) => caughtUp.push(a)) : null;
  if (catchUp && reached === null) {
    signal.throwIfAborted();
    caughtUp.filter((a) => a.kind === "lagged").forEach(dispatch);
    return false;
  }
  signal.throwIfAborted();
  // Withdrawals the catch-up brings must be known before the tail's rows, which may predate them.
  const isRows = (a: Action) => a.kind === "frames" && a.rows !== undefined;
  caughtUp.filter((a) => !isRows(a)).forEach(dispatch);
  if (dropHeldRows) dispatch({ kind: "drop_rows" });
  const head = tailRows.highest_seq;
  dispatch({ kind: "frames", frames: applyFrames ? (tail.frames ?? []) : [], rows, head, oldestSeq: cursor });
  caughtUp.filter(isRows).forEach(dispatch);
  // The dial reads this ref before React commits the dispatches above, so hand the cursor over explicitly.
  if (reached !== null && reached > lastSeq.current) lastSeq.current = reached;
  setHasMoreOlder(hasMore);
  if (applyFrames && tail.highest_seq > lastSeq.current) lastSeq.current = tail.highest_seq;
  onCommitted?.(tailRows.highest_seq, cursor);
  if (needsHandshake) {
    try {
      const hsRes = await getReplay(sid, `since=0&limit=${HANDSHAKE_PREFIX_SIZE}`, signal);
      if (hsRes.ok) {
        const hs = (await hsRes.json()) as ReplayPageResponse;
        signal.throwIfAborted();
        if ((hs.frames ?? []).length > 0) dispatch({ kind: "handshake", frames: hs.frames });
      }
    } catch {
      // The tail is already published; only an abort ends the recovery.
      signal.throwIfAborted();
    }
  }
  dispatch({ kind: "lagged_resolved" });
  return true;
}

type ForwardLegs = "both" | "frames" | "rows";

/** Returns the seq the catch-up reached, or null when a failed request ended it early. Throws `CursorLost`. */
async function fetchForward(
  sid: string,
  lastSeq: number,
  dispatch: Dispatch,
  signal: AbortSignal,
  legs: ForwardLegs = "both",
  overlap = REPLAY_OVERLAP,
): Promise<number | null> {
  const firstSince = Math.max(0, lastSeq - overlap);
  let cursor = firstSince;
  let overlapped = overlap > 0;
  let target: number | null = null;
  for (;;) {
    const params = `since=${cursor}&limit=${REPLAY_PAGE_SIZE}`;
    // `rows` mode reads only the rows view, which also carries the cursor fields.
    const rowsOnly = legs === "rows";
    const [res, rowsRes] = await Promise.all([
      getReplay(sid, rowsOnly ? `${params}&view=rows` : params, signal),
      legs === "both" ? getReplay(sid, `${params}&view=rows`, signal) : null,
    ]);
    if (!res.ok || (rowsRes && !rowsRes.ok)) return null;
    const data = (await res.json()) as ReplayPageResponse;
    const rowsData = rowsRes ? ((await rowsRes.json()) as ReplayPageResponse) : data;
    const pageRows = rowsData.rows ?? [];
    signal.throwIfAborted();
    if (target === null) {
      target = data.highest_seq;
      // The server's log is behind our cursor (e.g. it was reset), so start over.
      if (data.highest_seq < firstSince) dispatch({ kind: "reset" });
    }
    if (data.lost) {
      // The server judges the overlapped start; retry from the real cursor before declaring the history lost.
      if (!overlapped) throw new CursorLost();
      overlapped = false;
      cursor = lastSeq;
      continue;
    }
    overlapped = false;
    if ((data.frames ?? []).length > 0 || pageRows.length > 0) {
      const rows = legs === "frames" ? undefined : toActivityRows(pageRows, sid);
      dispatch({ kind: "frames", frames: data.frames ?? [], rows, head: rowsData.highest_seq });
    }
    const next = data.next_cursor;
    if (!(data.has_more && next != null && next > cursor && next < target)) break;
    cursor = next;
  }
  dispatch({ kind: "lagged_resolved" });
  return target;
}

/**
 * Page back from `before` until a page has rows: one can come back without any, its only row withdrawn since.
 * Returns whether more older history remains, or null on failure.
 */
export async function fetchOlderPage(
  sid: string,
  before: number,
  dispatch: Dispatch,
  signal: AbortSignal,
): Promise<boolean | null> {
  let cursor = before;
  for (;;) {
    const res = await getReplay(sid, `before=${cursor}&limit=${REPLAY_PAGE_SIZE}&view=rows`, signal);
    if (!res.ok) return null;
    const data = (await res.json()) as ReplayPageResponse;
    signal.throwIfAborted();
    const rows = toActivityRows(data.rows ?? [], sid);
    const next = data.next_cursor ?? cursor;
    const hasMore = (data.has_more ?? false) && next < cursor;
    dispatch({ kind: "prepend", rows, head: data.highest_seq, oldestSeq: next });
    if (rows.length > 0 || !hasMore) return hasMore;
    cursor = next;
  }
}
