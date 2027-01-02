import { useCallback, useEffect, useMemo, useState } from "react";

/** Prefix matches, then label substrings, then description substrings; shorter labels first. */
export function fuzzyFilter<T extends { label: string; description?: string }>(
  items: T[],
  query: string,
  cap = 30,
): T[] {
  const q = query.toLowerCase();
  if (!q) return items.slice(0, cap);
  return items
    .map((it) => {
      const label = it.label.toLowerCase();
      const hint = it.description?.toLowerCase() ?? "";
      if (label.startsWith(q)) return { it, score: 0 };
      if (label.includes(q)) return { it, score: 1 };
      if (hint.includes(q)) return { it, score: 2 };
      return { it, score: 99 };
    })
    .filter((x) => x.score < 99)
    .sort((a, b) => a.score - b.score || a.it.label.length - b.it.label.length)
    .slice(0, cap)
    .map((x) => x.it);
}

/** The session's workspace file list, fetched once per session. */
export function useFilesIndex(sessionId: string): {
  files: string[];
  /** The Daemon listed only the first files. */
  truncated: boolean;
  /** When the request for the last list started, comparable with a folder listing's own request start. */
  at: number;
  loading: boolean;
  /** The last fetch failed, as opposed to an empty list. */
  error: boolean;
  reload: () => void;
} {
  const [files, setFiles] = useState<string[]>([]);
  const [truncated, setTruncated] = useState(false);
  const [at, setAt] = useState(0);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const reload = useCallback(() => {
    setAttempt((n) => n + 1);
    setLoading(true);
  }, []);
  const [trackedSessionId, setTrackedSessionId] = useState(sessionId);
  if (sessionId !== trackedSessionId) {
    setTrackedSessionId(sessionId);
    setLoading(true);
  }
  useEffect(() => {
    let cancelled = false;
    const started = Date.now();
    fetch(`/api/sessions/${encodeURIComponent(sessionId)}/acp/files`)
      .then((r) => {
        if (!r.ok) throw new Error(`files list failed: ${r.status}`);
        return r.json();
      })
      .then((data: { files?: string[]; truncated?: boolean }) => {
        if (cancelled) return;
        setFiles(data.files ?? []);
        setTruncated(!!data.truncated);
        setAt(started);
        setError(false);
      })
      .catch(() => {
        if (cancelled) return;
        setFiles([]);
        setTruncated(false);
        setError(true);
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [sessionId, attempt]);
  return useMemo(
    () => ({ files, truncated, at, loading, error, reload }),
    [files, truncated, at, loading, error, reload],
  );
}
