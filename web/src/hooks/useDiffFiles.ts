import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { getSessionDiffFiles, reportTelemetrySeen } from "../lib/api";
import type { DiffScope } from "../lib/diffScope";
import type { RepoBase, RichDiffFile } from "../lib/types";

const POLL_INTERVAL = 10_000;
const DEFAULT_BASES: RepoBase[] = [{ base_branch: "main", repo_path: "" }];

interface UseDiffFilesResult {
  files: RichDiffFile[];
  perRepoBases: RepoBase[];
  warning: string | null;
  loading: boolean;
  revision: number;
  refresh: () => void;
  /** The scope the shown files were computed for. */
  scope: DiffScope;
}

export function useDiffFiles(
  sessionId: string | null,
  enabled: boolean,
  requestedScope: DiffScope = "branch",
): UseDiffFilesResult {
  const [files, setFiles] = useState<RichDiffFile[]>([]);
  const [scope, setScope] = useState<DiffScope>(requestedScope);
  const [perRepoBases, setPerRepoBases] = useState<RepoBase[]>(DEFAULT_BASES);
  const [warning, setWarning] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [revision, setRevision] = useState(0);
  const lastFingerprintRef = useRef("");
  const requestIdRef = useRef(0);
  const pendingRef = useRef(0);
  const currentSessionIdRef = useRef(sessionId);
  const diffPanelSeenForRef = useRef<string | null>(null);

  const fetchFiles = useCallback(async () => {
    if (!sessionId) return;
    const capturedSessionId = sessionId;
    if (capturedSessionId !== currentSessionIdRef.current) return;
    const reqId = ++requestIdRef.current;
    const shown = requestedScope;
    pendingRef.current += 1;
    let resp: Awaited<ReturnType<typeof getSessionDiffFiles>>;
    try {
      resp = await getSessionDiffFiles(capturedSessionId, shown);
    } finally {
      pendingRef.current -= 1;
    }
    if (reqId !== requestIdRef.current || capturedSessionId !== currentSessionIdRef.current) return;
    if (resp) {
      // Include bases and warning: a base change can leave the file list identical (#3329).
      const fingerprint = JSON.stringify({
        files: resp.files,
        per_repo_bases: resp.per_repo_bases,
        warning: resp.warning ?? null,
        scope: shown,
      });
      if (fingerprint !== lastFingerprintRef.current) {
        lastFingerprintRef.current = fingerprint;
        setScope(shown);
        setFiles(resp.files);
        setPerRepoBases(resp.per_repo_bases);
        setWarning(resp.warning ?? null);
        setRevision((r) => r + 1);
      }
    }
    setLoading(false);
  }, [sessionId, requestedScope]);

  const [trackedSessionId, setTrackedSessionId] = useState(sessionId);
  if (sessionId !== trackedSessionId) {
    setTrackedSessionId(sessionId);
    setFiles([]);
    setPerRepoBases(DEFAULT_BASES);
    setWarning(null);
    if (sessionId === null) {
      setLoading(false);
      setRevision(0);
    } else {
      setLoading(true);
    }
  }

  // Layout phase: drop in-flight responses before they can land on the new session.
  useLayoutEffect(() => {
    currentSessionIdRef.current = sessionId;
    requestIdRef.current += 1;
    lastFingerprintRef.current = "";
  }, [sessionId]);

  useEffect(() => {
    if (!sessionId) return;
    const timer = setTimeout(() => {
      void fetchFiles();
    }, 0);
    return () => clearTimeout(timer);
  }, [sessionId, fetchFiles]);

  // Opening the panel fetches at once, so diff_panel reports now rather than on the next poll tick.
  // A request already in flight reads `enabled` when it lands, so a second one would only supersede it.
  const wasEnabledRef = useRef(enabled);
  useEffect(() => {
    const opened = enabled && !wasEnabledRef.current;
    wasEnabledRef.current = enabled;
    // Reacts to the panel opening, which no handler in this hook observes.
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (opened && sessionId && pendingRef.current === 0) void fetchFiles();
  }, [enabled, sessionId, fetchFiles]);

  useEffect(() => {
    // The badge may have loaded the diff before the panel opened. Don't wait for another poll.
    if (!enabled || !sessionId || lastFingerprintRef.current === "" || diffPanelSeenForRef.current === sessionId)
      return;
    diffPanelSeenForRef.current = sessionId;
    reportTelemetrySeen("diff_panel");
  }, [enabled, sessionId, revision]);

  useEffect(() => {
    if (!enabled || !sessionId) return;
    const id = setInterval(() => void fetchFiles(), POLL_INTERVAL);
    return () => clearInterval(id);
  }, [enabled, sessionId, fetchFiles]);

  return {
    files,
    perRepoBases,
    warning,
    loading,
    revision,
    refresh: fetchFiles,
    scope,
  };
}
