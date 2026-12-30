import { useEffect, useRef, useState } from "react";
import { Pencil } from "lucide-react";
import { TextFileEditor } from "./TextFileEditor";
import { requestComposerPrefill } from "../../lib/composerPrefill";
import { getSessionFile, type SessionFileResponse } from "../../lib/api";
import { fileDraftKey, getFileDraft } from "../../lib/fileEditGuard";
import { useWebSettings } from "../../hooks/useWebSettings";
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
}

/** A session file: Markdown with a Rendered/Raw toggle, otherwise highlighted source. */
export function FileContentViewer(props: Props) {
  return <SessionFileViewer key={fileDraftKey(props.sessionId, props.filePath)} {...props} />;
}

function SessionFileViewer({ sessionId, filePath, onBack, structured }: Props) {
  const { settings } = useWebSettings();
  // The opened snapshot, frozen so a refetch cannot move the version under a draft.
  // An unsaved draft from before a layout switch reopens the editor.
  const [editing, setEditing] = useState<SessionFileResponse | null>(
    () => getFileDraft(fileDraftKey(sessionId, filePath))?.original ?? null,
  );
  const [restored, setRestored] = useState(() => getFileDraft(fileDraftKey(sessionId, filePath))?.restored === true);
  const [revision, setRevision] = useState(0);
  const [saved, setSaved] = useState(false);
  const containerRef = useRef<HTMLDivElement>(null);
  // Keyed by target so a stale response from a fast switch is ignored at render.
  const key = `${sessionId} ${filePath} ${revision} ${settings.fileEditing}`;
  const [loaded, setLoaded] = useState<{ key: string; data: SessionFileResponse | null; error: string | null }>({
    key,
    data: null,
    error: null,
  });

  useEffect(() => {
    let cancelled = false;
    getSessionFile(sessionId, filePath, { editing: settings.fileEditing })
      .then((resp) => {
        if (cancelled) return;
        setLoaded({ key, data: resp ?? null, error: resp ? null : "Failed to load file" });
      })
      .catch(() => {
        if (!cancelled) setLoaded({ key, data: null, error: "Failed to load file" });
      });
    return () => {
      cancelled = true;
    };
  }, [sessionId, filePath, key, settings.fileEditing]);

  const current = loaded.key === key ? loaded : { key, data: null, error: null };
  const data = current.data;
  // A recovered draft must not bypass a fresh server-side file read.
  const canEdit = !!data?.version && !data.is_binary && !data.truncated && !data.edit_disabled_reason;
  const activeEditing = settings.fileEditing && (!restored || canEdit) ? editing : null;
  const error = current.error;
  const loading = data === null && error === null;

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
              disabled={!canEdit}
              title={data.edit_disabled_reason ?? undefined}
              className={BUTTON_SECONDARY_SM}
              onClick={() => {
                const draft = getFileDraft(fileDraftKey(sessionId, filePath));
                setRestored(draft?.restored === true);
                setEditing(draft?.original ?? data);
                setSaved(false);
              }}
            >
              <Pencil size={13} aria-hidden="true" />
              Edit
            </button>
          )}
        </div>
      )}

      {!activeEditing && settings.fileEditing && data?.edit_disabled_reason && (
        <div className="px-3 py-2 text-meta text-text-secondary">{data.edit_disabled_reason}</div>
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
          initialVersionChanged={restored && data?.version !== activeEditing.version}
          onBack={onBack}
          onCancel={() => {
            setRestored(false);
            setEditing(null);
            setRevision((value) => value + 1);
          }}
          onSaved={() => {
            setRestored(false);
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
