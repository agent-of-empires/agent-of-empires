import { useEffect, useRef, useState } from "react";
import { Pencil } from "lucide-react";
import { TextFileEditor } from "./TextFileEditor";
import { requestComposerPrefill } from "../../lib/composerPrefill";
import { getSessionFile, type SessionFileResponse } from "../../lib/api";
import { fileDraftKey, getFileDraft } from "../../lib/fileEditGuard";
import { useWebSettings } from "../../hooks/useWebSettings";
import { useLatestRef } from "../../hooks/useLatestRef";
import { extensionToLanguage } from "./comments/language";
import { BinaryFileView } from "./BinaryFileView";
import { lazyView } from "../../lib/lazyView";
const FullFileViewer = lazyView(() => import("./FullFileViewer").then((m) => m.FullFileViewer), null);
const MarkdownFileView = lazyView(() => import("./MarkdownFileView").then((m) => m.MarkdownFileView), null);
import { BackButton, Centered, MarkdownToggle, TooLarge } from "./viewerChrome";
import { BUTTON_INLINE, BUTTON_SECONDARY_SM } from "../../lib/surfaces";

interface Props {
  sessionId: string;
  /** The server confines which paths may be read. */
  filePath: string;
  onBack?: () => void;
  structured?: boolean;
  /** Why this file cannot be edited here, when the Daemon would not say: a read-only dashboard, or an archived or trashed Session. */
  readOnly?: string;
  /** What opened the file; each opening reads it again and gets its own `onTreePath`. */
  opening?: object;
  /** The loaded file's path in the Files tree, which a symlinked path resolves away from; null outside it. */
  onTreePath?: (treePath: string | null, opening: object) => void;
  /** Counts the Files tree's completed moves and deletes: a read that overlaps one is read again. */
  treeEdits?: () => number;
}

/** A session file: Markdown with a Rendered/Raw toggle, otherwise highlighted source. */
export function FileContentViewer(props: Props) {
  return <SessionFileViewer key={fileDraftKey(props.sessionId, props.filePath)} {...props} />;
}

function SessionFileViewer({
  sessionId,
  filePath,
  onBack,
  structured,
  readOnly,
  opening,
  onTreePath,
  treeEdits,
}: Props) {
  const { settings } = useWebSettings();
  const reportTreePath = useLatestRef(onTreePath);
  const treeEditCount = useLatestRef(treeEdits);
  const canEdit = settings.fileEditing && !readOnly;
  // The opened snapshot, frozen so a refetch cannot move the version under a draft.
  // An unsaved draft from before a layout switch reopens the editor.
  const [editing, setEditing] = useState<SessionFileResponse | null>(
    () => getFileDraft(fileDraftKey(sessionId, filePath))?.original ?? null,
  );
  // Read-only blocks starting an edit; a draft, open or parked, still shows, read-only, to copy or save once restored.
  const activeEditing = settings.fileEditing ? editing : null;
  const [revision, setRevision] = useState(0);
  const [saved, setSaved] = useState(false);
  const containerRef = useRef<HTMLDivElement>(null);
  // Keyed by target so a stale response from a fast switch is ignored at render.
  const key = `${sessionId} ${filePath} ${revision}`;
  const [loaded, setLoaded] = useState<{ key: string; data: SessionFileResponse | null; error: string | null }>({
    key,
    data: null,
    error: null,
  });

  useEffect(() => {
    let cancelled = false;
    const edits = treeEditCount.current?.();
    getSessionFile(sessionId, filePath, { editing: settings.fileEditing })
      .then((resp) => {
        if (cancelled) return;
        // It may show what the tree just moved or deleted, and resolve to where that was.
        if (treeEditCount.current?.() !== edits) return setRevision((r) => r + 1);
        setLoaded({ key, data: resp ?? null, error: resp ? null : "Failed to load file" });
        if (resp && opening) reportTreePath.current?.(resp.tree_path ?? null, opening);
      })
      .catch(() => {
        if (!cancelled) setLoaded({ key, data: null, error: "Failed to load file" });
      });
    return () => {
      cancelled = true;
    };
  }, [sessionId, filePath, key, settings.fileEditing, reportTreePath, treeEditCount, opening]);

  const current = loaded.key === key ? loaded : { key, data: null, error: null };
  const data = current.data;
  const error = current.error;
  const loading = data === null && error === null;

  const disabledReason = data?.edit_disabled_reason ?? (readOnly && data ? readOnly : null);
  const isMarkdown = extensionToLanguage(filePath) === "markdown";
  const showRendered = isMarkdown && !data?.is_binary && settings.markdownPreview === "rendered";

  // Move focus into the viewer; FilesPane restores it to the row on close.
  useEffect(() => {
    containerRef.current?.focus();
  }, [filePath]);

  return (
    <div
      ref={containerRef}
      tabIndex={-1}
      className="flex-1 flex flex-col bg-surface-900 overflow-hidden focus:outline-none"
    >
      {!activeEditing && (
        <div className="px-3 py-2 border-b border-surface-700/50 flex items-center gap-2 shrink-0">
          {onBack && <BackButton label="Files" onClick={onBack} />}
          <span className="font-mono text-[12px] md:text-meta text-text-primary truncate flex-1">{filePath}</span>
          {isMarkdown && !data?.is_binary && <MarkdownToggle />}
          {settings.fileEditing && data && (
            <button
              type="button"
              disabled={!canEdit || !data.version || !!disabledReason}
              title={disabledReason ?? undefined}
              className={BUTTON_SECONDARY_SM}
              onClick={() => {
                setEditing(getFileDraft(fileDraftKey(sessionId, filePath))?.original ?? data);
                setSaved(false);
              }}
            >
              <Pencil size={13} aria-hidden="true" />
              Edit
            </button>
          )}
        </div>
      )}

      {!activeEditing && settings.fileEditing && disabledReason && (
        <div className="px-3 py-2 text-meta text-text-secondary">{disabledReason}</div>
      )}
      {saved && (
        <div
          role="status"
          className="px-3 py-2 text-[12px] md:text-meta text-text-secondary flex gap-2 items-center flex-wrap"
        >
          <span>File saved.</span>
          {structured ? (
            <button
              type="button"
              className={BUTTON_INLINE}
              onClick={() => {
                requestComposerPrefill(
                  sessionId,
                  `I edited ${filePath} in the file viewer. Please review the changes before continuing.`,
                  "after",
                );
                setSaved(false);
              }}
            >
              Draft a note to the agent
            </button>
          ) : (
            <span>Let the agent know you changed {filePath} in its terminal.</span>
          )}
        </div>
      )}
      {activeEditing ? (
        <TextFileEditor
          sessionId={sessionId}
          filePath={filePath}
          original={activeEditing}
          onBack={onBack}
          readOnly={readOnly}
          onCancel={() => {
            setEditing(null);
            setRevision((value) => value + 1);
          }}
          onSaved={() => {
            setEditing(null);
            setSaved(true);
            setRevision((value) => value + 1);
          }}
        />
      ) : loading ? (
        <Centered>
          <span>Loading file...</span>
        </Centered>
      ) : error ? (
        <Centered className="text-status-error">
          <span>{error}</span>
        </Centered>
      ) : data?.is_binary ? (
        <BinaryFileView sessionId={sessionId} filePath={filePath} />
      ) : data?.truncated ? (
        <TooLarge what="File too large to display inline" hint="Open it in your editor instead." />
      ) : data ? (
        showRendered ? (
          <MarkdownFileView content={data.content} />
        ) : (
          <FullFileViewer content={data.content} filePath={filePath} />
        )
      ) : null}
    </div>
  );
}
