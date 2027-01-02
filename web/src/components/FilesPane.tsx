import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type DragEvent,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { File, FilePlus, FileSymlink, Folder, FolderPlus, RefreshCw } from "lucide-react";
import {
  createSessionEntry,
  deleteSessionEntry,
  moveSessionEntry,
  probeSessionDir,
  WRITE_RECEIPT_DEADLINE_MS,
  sessionRawFileUrl,
} from "../lib/api";
import { useWebSettings } from "../hooks/useWebSettings";
import {
  discardFileEditsWithin,
  fileEditsConsent,
  fileEditsWithin,
  savesWithin,
  type FileEditsConsent,
} from "../lib/fileEditGuard";
import { isImeComposing } from "../lib/ime";
import { toastBus } from "../lib/toastBus";
import { answeredSoFar, changedAt, changedSince, oneAtATime, overlapping } from "../lib/treeChanges";
import { BUTTON_GHOST_SM, BUTTON_SECONDARY_SM, INPUT } from "../lib/surfaces";
import { useFilesIndex } from "./acp/useFilesIndex";
import { Chevron } from "./diff/DiffFileRows";
import { FileContextMenu, type PathMenuState } from "./diff/FileContextMenu";
import { Centered } from "./diff/viewerChrome";
import { DeleteEntryConfirm } from "./files/DeleteEntryConfirm";
import { normalizePath, isWithin } from "../lib/treePath";
import { isGitPath, joinPath, parentOf, useFileTree, type TreeRow } from "./files/useFileTree";
import { useLongPress } from "./sidebar/useLongPress";

interface Props {
  sessionId: string | null;
  /** The session cannot change files: read-only dashboard, trashed or archived. */
  readOnly?: boolean;
  /** The file open in the main area, highlighted in the tree. */
  selectedPath?: string | null;
  /**
   * Asked as a New File starts: the opener App returns opens it only if nothing else was opened meanwhile. App
   * decides, since this tree may unmount before the Daemon answers.
   */
  deferOpen?: () => (path: string | null) => void;
  /** A row to focus once listed, or the filter once it is gone; App names it, since the tree may be unmounted. */
  focusPath?: string | null;
  /** The focus request is settled: taken, or dropped because focus moved elsewhere. */
  onFocused?: () => void;
  onOpenFile: (path: string) => void;
  onEntryMoved?: (from: string, to: string) => void;
  onEntryDeleted?: (path: string) => void;
}

/** What App hands the tree on desktop and phone alike. */
export type FileTreeProps = Omit<Props, "sessionId">;

type Editing = { kind: "file" | "dir"; parent: string } | { kind: "rename"; path: string; picked: number };

// Marks a tree drag; a separate type keeps drops of outside files and text out.
const DRAG_TYPE = "application/x-aoe-project-path";
/**
 * The entry this page is dragging. A drop names no entry itself, since another page can build any payload; it carries
 * this drag's random token, which no other page knows.
 */
let dragging: { sessionId: string; path: string; token: string; picked: number } | null = null;
const ROW =
  "w-full flex items-center gap-1.5 pr-3 py-1 max-md:py-2.5 text-left font-mono md:text-meta max-md:text-[13px]";
const indent = (depth: number) => ({ paddingLeft: `${depth * 16 + 12}px` });
const MAX_MATCHES = 500;
/** The filter per Session for this page load, kept like the open folders when a phone switches views. */
const filterBySession = new Map<string, string>();
/** The mounted panes' project index reloads per session: a move or delete can land after its pane remounted. */
const indexReloads = new Map<string, Set<() => void>>();

/**
 * Whether `path`'s row may still appear: a folder on its way down is open and loading, or, while filtering, the
 * project index has not answered.
 */
function mayStillList(path: string, rows: TreeRow[], status: (dir: string) => string | null, indexPending: boolean) {
  if (indexPending) return true;
  const dirs = path.split("/").slice(0, -1);
  for (let depth = 0; ; depth++) {
    if (status(dirs.slice(0, depth).join("/")) === "loading") return true;
    const next = dirs.slice(0, depth + 1).join("/");
    if (depth === dirs.length || !rows.some((r) => r.path === next && r.expanded)) return false;
  }
}

/** The session's project tree: browse it, open files in the main area, and manage entries. */
export function FilesPane({ sessionId, ...props }: Props) {
  if (!sessionId) {
    return <Centered className="bg-surface-900 text-text-secondary">No active session</Centered>;
  }
  return <ProjectTree sessionId={sessionId} {...props} />;
}

function ProjectTree({
  sessionId,
  readOnly,
  selectedPath,
  deferOpen,
  focusPath,
  onFocused,
  onOpenFile,
  onEntryMoved,
  onEntryDeleted,
}: Props & { sessionId: string }) {
  const { settings } = useWebSettings();
  const canEdit = settings.fileEditing && !readOnly;
  const { root, rows, loaded, listedSince, listingAt, truncated, status, setOpen, reveal, load, refresh, relocate } =
    useFileTree(sessionId);
  // Unopened folders are searched through the project index, which skips hidden and ignored files.
  const index = useFilesIndex(sessionId);
  const { reload: reloadIndex } = index;
  useEffect(() => {
    const reloads = indexReloads.get(sessionId) ?? new Set();
    indexReloads.set(sessionId, reloads.add(reloadIndex));
    return () => {
      reloads.delete(reloadIndex);
      if (!reloads.size) indexReloads.delete(sessionId);
    };
  }, [sessionId, reloadIndex]);
  const reloadIndexes = () => indexReloads.get(sessionId)?.forEach((reload) => reload());
  const [filter, setFilterState] = useState(() => filterBySession.get(sessionId) ?? "");
  const setFilter = (value: string) => {
    filterBySession.set(sessionId, value);
    setFilterState(value);
  };
  const [menu, setMenu] = useState<PathMenuState | null>(null);
  const closeMenu = useCallback(() => setMenu(null), []);
  const [editing, setEditing] = useState<Editing | null>(null);
  const [deleting, setDeleting] = useState<{
    row: TreeRow;
    unsaved: boolean;
    consent: FileEditsConsent;
    picked: number;
  } | null>(null);
  // A pending name entry, delete confirmation or menu ends when editing stops being allowed, and stays ended.
  const [editAllowed, setEditAllowed] = useState(canEdit);
  if (editAllowed !== canEdit) {
    setEditAllowed(canEdit);
    if (!canEdit) {
      setEditing(null);
      setDeleting(null);
      setMenu(null);
    }
  }
  const [dropTarget, setDropTarget] = useState<string | null>(null);
  const rowRefs = useRef<(HTMLButtonElement | null)[]>([]);
  const filterRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);

  const query = filter.trim().toLowerCase();

  // An effect, since the row takes focus only once the viewer is gone, a phone's tree is no longer inert, and a
  // reopened sheet has listed the row's folder.
  useEffect(() => {
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler -- waits for the row's listing
    if (!focusPath) return;
    // A sheet holding the tree focuses itself as it opens; focus anywhere else drops the request.
    const active = document.activeElement;
    if (active && active !== document.body && !active.contains(listRef.current)) {
      onFocused?.();
      return;
    }
    const row = listRef.current?.querySelector<HTMLElement>(`[data-path="${CSS.escape(focusPath)}"]`);
    if (!row && mayStillList(focusPath, rows, status, !!query && index.loading)) return;
    (row ?? filterRef.current)?.focus();
    onFocused?.();
  }, [focusPath, onFocused, rows, status, query, index.loading]);

  const matches: TreeRow[] = useMemo(() => {
    if (!query) return [];
    const known = new Map(loaded.map((entry) => [entry.path, entry.kind]));
    // A folder listed in full since the index answers for what is below it: the agent may have moved it away, or
    // replaced a folder on the way with a file.
    const gone = (path: string) => {
      const parts = path.split("/");
      return parts.some(
        (_, i) =>
          listedSince(parts.slice(0, i).join("/"), index.at) &&
          (i === parts.length - 1 || known.get(parts.slice(0, i + 1).join("/")) !== "dir"),
      );
    };
    return [
      ...loaded,
      ...index.files
        .filter((path) => !known.has(path) && !gone(path))
        .map((path) => ({ path, kind: "file" as const, unlisted: true })),
    ]
      .filter((entry) => entry.path.toLowerCase().includes(query))
      .map((entry) => ({ ...entry, name: entry.path, depth: 0, expanded: false }));
  }, [query, loaded, listedSince, index.files, index.at]);
  const shown = query ? matches.slice(0, MAX_MATCHES) : rows;

  // A request that got no answer may still have made the change.
  const fail = (verb: string, done: string, path: string, result: { error?: string; unanswered?: boolean }) =>
    toastBus.handler?.error(
      result.unanswered
        ? `No answer came back, so ${path} may have been ${done}. The tree was reloaded; check it before trying again.`
        : `Couldn't ${verb} ${path}: ${result.error ?? "it was refused."}`,
    );

  const writable = (path: string) => canEdit && !isGitPath(path);
  // Listed before a change there was answered, a row may show what that change moved away or replaced.
  const stale = (path: string) => changedAt(sessionId, path).some((at) => (listingAt(parentOf(path)) ?? -1) < at);
  const writableRow = (row: TreeRow) => writable(row.path) && !row.unlisted && !stale(row.path);

  const startCreate = (kind: "file" | "dir", parent: string) => {
    if (parent) reveal(parent);
    setFilter("");
    setEditing({ kind, parent });
  };

  /** A draft's version names its path, so moving or deleting the file leaves it unsavable. */
  const unsavedEdits = (path: string, consent?: FileEditsConsent) => {
    const edits = fileEditsWithin(sessionId, path, consent);
    if (edits === "saving") toastBus.handler?.error("Wait for the file save to finish.");
    return edits;
  };

  /**
   * After the Daemon made the change: drops the drafts at or below `path`, unless some were typed while the
   * request ran, which nobody confirmed. Declining keeps them, and the editor stays on them to copy from.
   */
  const settleEdits = async (path: string, consent: FileEditsConsent) => {
    // A save sent meanwhile settles first: its result decides whether anything is left unsaved. Saving after
    // agreeing to discard is a change of mind, so a refused save is asked about even with its text unchanged.
    let timer: ReturnType<typeof setTimeout> | undefined;
    const saves = await Promise.race([
      Promise.all(savesWithin(sessionId, path)),
      // One the Daemon never answers must not hold the tree change, or its paths, for good.
      new Promise<null>((resolve) => (timer = setTimeout(() => resolve(null), WRITE_RECEIPT_DEADLINE_MS))),
    ]);
    clearTimeout(timer);
    const question = !saves
      ? `A save in ${path} has not been answered. Discard its unsaved changes?`
      : saves.some((save) => !save.ok)
        ? `A save in ${path} did not go through. Discard its unsaved changes?`
        : fileEditsWithin(sessionId, path, consent) !== false
          ? `Discard unsaved file changes made in ${path} meanwhile?`
          : null;
    if (question && !window.confirm(question)) return false;
    discardFileEditsWithin(sessionId, path);
    return true;
  };

  const overdue = (doing: string, path: string) => () =>
    toastBus.handler?.info(
      `Still waiting for an answer about ${doing} ${path}. The tree updates when it comes; reload the page if it never does.`,
    );

  // A change on what one still running may move in or away waits: it was confirmed against the tree as it was.
  const busy = (...paths: string[]) => {
    const other = overlapping(sessionId, paths);
    if (other !== null) toastBus.handler?.error(`Wait for the change to ${other} to finish, then try again.`);
    return other !== null;
  };

  // Picked from a row a change has since replaced, or changed while a dialog, rename or drag was open.
  const changedSincePicked = (path: string, picked: number) => {
    if (!stale(path) && !changedSince(sessionId, path, picked)) return false;
    toastBus.handler?.error(`${path} changed since you picked it. Check it and try again.`);
    load(parentOf(path));
    return true;
  };

  const move = async (from: string, to: string, picked: number) => {
    if (!writable(from) || from === to || busy(from, to) || changedSincePicked(from, picked)) return;
    const edits = unsavedEdits(from);
    if (edits === "saving" || (edits && !window.confirm(`Discard unsaved file changes in ${from}?`))) return;
    const consent = fileEditsConsent(sessionId, from);
    return oneAtATime(
      sessionId,
      [from, to],
      () => moveSessionEntry(sessionId, from, to),
      async (result) => {
        if (!result.ok) {
          // A lost response may hide a move that happened.
          refresh();
          reloadIndexes();
          return fail("move", "moved", from, result);
        }
        reloadIndexes();
        relocate(from, to);
        load(parentOf(from));
        load(parentOf(to));
        if (await settleEdits(from, consent)) onEntryMoved?.(from, to);
      },
      overdue("moving", from),
    );
  };

  const commit = async (value: string) => {
    const edit = editing;
    setEditing(null);
    const name = normalizePath(value.trim());
    if (!edit || !name || !canEdit) return;
    if (edit.kind === "rename") {
      // A name with a folder in it, or a leading "/", is a path from the project root, so renaming can also move.
      const fromRoot = value.trim().startsWith("/") || name.includes("/");
      return move(edit.path, fromRoot ? name : joinPath(parentOf(edit.path), name), edit.picked);
    }
    const path = joinPath(edit.parent, name);
    if (busy(path)) return;
    const open =
      edit.kind === "file"
        ? (deferOpen?.() ?? ((created: string | null) => created && onOpenFile(created)))
        : undefined;
    return oneAtATime(
      sessionId,
      [path],
      () => createSessionEntry(sessionId, path, edit.kind),
      (result) => {
        load(parentOf(path));
        // Its folder may be one the tree never listed, so only the index shows it to the filter.
        if (result.ok) reloadIndexes();
        open?.(result.ok ? path : null);
        if (!result.ok) return fail("create", "created", path, result);
      },
      overdue("creating", path),
    );
  };

  const askDelete = (row: TreeRow, picked: number) => {
    const edits = unsavedEdits(row.path);
    if (edits !== "saving")
      setDeleting({ row, unsaved: edits, consent: fileEditsConsent(sessionId, row.path), picked });
  };

  const remove = async (row: TreeRow, asked: FileEditsConsent, picked: number) => {
    setDeleting(null);
    if (!writable(row.path) || busy(row.path) || changedSincePicked(row.path, picked)) return;
    // A save may have started, or a draft changed, while the dialog was open.
    const late = unsavedEdits(row.path, asked);
    if (late === "saving" || (late && !window.confirm(`Discard unsaved file changes in ${row.path}?`))) return;
    const consent = fileEditsConsent(sessionId, row.path);
    return oneAtATime(
      sessionId,
      [row.path],
      () => deleteSessionEntry(sessionId, row.path, row.kind),
      async (result) => {
        if (!result.ok) {
          // A folder may be partly removed before the failure.
          refresh();
          reloadIndexes();
          return fail("delete", "deleted", row.path, result);
        }
        reloadIndexes();
        relocate(row.path, null);
        load(parentOf(row.path));
        if (await settleEdits(row.path, consent)) onEntryDeleted?.(row.path);
      },
      overdue("deleting", row.path),
    );
  };

  // A link's listing says only that it is a link; the Daemon lists one that leads to a folder (#7969).
  const openLink = async (path: string) => {
    const open = deferOpen?.() ?? ((link: string | null) => link && onOpenFile(link));
    const probe = await probeSessionDir(sessionId, path);
    const refusal = probe.ok
      ? `${path} links to a folder, which the Files tree can't open yet. Open the folder it points to.`
      : probe.status === undefined || probe.status >= 500
        ? `Couldn't open ${path}: no answer came back. Try again.`
        : null;
    // A link to a file, or one the listing refuses: the viewer reads files the agent used outside the project too.
    open(refusal ? null : path);
    if (refusal) toastBus.handler?.error(refusal);
  };

  const activate = (row: TreeRow) => {
    if (row.kind === "symlink") return void openLink(row.path);
    if (row.kind !== "dir") return onOpenFile(row.path);
    // A filtered folder match opens in the tree, which the filter would hide.
    if (query) {
      setFilter("");
      reveal(row.path);
    } else setOpen(row.path, !row.expanded);
  };

  const onRowKey = (e: KeyboardEvent, row: TreeRow, i: number) => {
    const focus = (j: number) => rowRefs.current[j]?.focus();
    if (e.key === "ArrowDown") focus(i + 1);
    else if (e.key === "ArrowUp") focus(i - 1);
    else if (row.kind === "dir" && (e.key === "ArrowRight" || e.key === "ArrowLeft")) {
      setOpen(row.path, e.key === "ArrowRight");
    } else if (writableRow(row) && e.key === "F2")
      setEditing({ kind: "rename", path: row.path, picked: answeredSoFar() });
    // A Mac laptop's delete key sends Backspace; Cmd+Backspace deletes, as in Finder.
    else if (writableRow(row) && (e.key === "Delete" || (e.key === "Backspace" && e.metaKey)))
      askDelete(row, answeredSoFar());
    else return;
    e.preventDefault();
  };

  const openMenu = (x: number, y: number, row: TreeRow) => {
    const folder = row.kind === "dir" ? row.path : parentOf(row.path);
    // Picked when the menu opened: a change may land while it stays open.
    const picked = answeredSoFar();
    setMenu({
      x,
      y,
      path: row.path,
      open: row.kind === "dir" ? undefined : { url: sessionRawFileUrl(sessionId, row.path) },
      actions: writableRow(row)
        ? [
            { label: "New file", run: () => startCreate("file", folder) },
            { label: "New folder", run: () => startCreate("dir", folder) },
            { label: "Rename", run: () => setEditing({ kind: "rename", path: row.path, picked }) },
            { label: "Delete", run: () => askDelete(row, picked), danger: true },
          ]
        : undefined,
    });
  };
  // iOS fires no contextmenu on a touch hold.
  const pressed = useRef<TreeRow | null>(null);
  const longPress = useLongPress(true, (x, y) => pressed.current && openMenu(x, y, pressed.current));

  // Desktop drag and drop: onto a folder, a file (its folder), or the background (the project root).
  /** `row` is the entry dropped on, when it is a file standing for its folder. */
  const dropProps = (folder: string, row?: TreeRow) =>
    writable(folder) && (!row || writableRow(row))
      ? {
          onDragOver: (e: DragEvent) => {
            if (!e.dataTransfer.types.includes(DRAG_TYPE)) return;
            e.preventDefault();
            e.stopPropagation();
            setDropTarget(folder);
          },
          onDragLeave: () => setDropTarget((t) => (t === folder ? null : t)),
          onDrop: (e: DragEvent) => {
            e.preventDefault();
            e.stopPropagation();
            setDropTarget(null);
            // Only an entry this page started dragging moves, and only on its own drop: a row gone before dragend
            // leaves `dragging` set for a drop from another page.
            const dragged = dragging;
            dragging = null;
            if (dragged?.sessionId !== sessionId || e.dataTransfer.getData(DRAG_TYPE) !== dragged.token) return;
            if (isWithin(dragged.path, folder)) return;
            void move(
              dragged.path,
              joinPath(folder, dragged.path.slice(dragged.path.lastIndexOf("/") + 1)),
              dragged.picked,
            );
          },
        }
      : canEdit
        ? {
            // Refuse the drop here, so it does not fall through to the project root behind the row.
            onDragOver: (e: DragEvent) => {
              e.stopPropagation();
              setDropTarget(null);
            },
          }
        : {};

  const nameInput = (depth: number, initial: string, icon: ReactNode) => (
    <div className={`${ROW} bg-surface-800`} style={indent(depth)}>
      <span className="w-3 shrink-0" />
      {icon}
      <input
        autoFocus
        data-owns-escape="open"
        defaultValue={initial}
        aria-label={editing?.kind === "rename" ? "New name" : editing?.kind === "dir" ? "Folder name" : "File name"}
        className={`${INPUT} !py-0.5 font-mono flex-1 min-w-0`}
        onKeyDown={(e) => {
          // A name left as it was commits nothing, though trimming would change it.
          if (e.key === "Enter" && !isImeComposing(e))
            void commit(e.currentTarget.value === initial ? "" : e.currentTarget.value);
          else if (e.key === "Escape") setEditing(null);
          else return;
          e.preventDefault();
          e.stopPropagation();
        }}
        onBlur={() => setEditing(null)}
      />
    </div>
  );

  const newEntryRow = (parent: string, depth: number) =>
    editing && editing.kind !== "rename" && editing.parent === parent
      ? nameInput(
          depth,
          "",
          editing.kind === "dir" ? <Folder className="size-3.5 shrink-0" /> : <File className="size-3.5 shrink-0" />,
        )
      : null;

  const renderRow = (row: TreeRow, i: number) => {
    const Icon = row.kind === "dir" ? Folder : row.kind === "symlink" ? FileSymlink : File;
    const icon = <Icon className="size-3.5 shrink-0 text-text-dim" aria-hidden />;
    if (editing?.kind === "rename" && editing.path === row.path) return nameInput(row.depth, row.name, icon);
    const selected = row.path === selectedPath;
    return (
      <button
        type="button"
        ref={(el) => {
          rowRefs.current[i] = el;
        }}
        draggable={writableRow(row)}
        onDragStart={(e) => {
          const token = Math.random().toString(36).slice(2);
          e.dataTransfer.setData(DRAG_TYPE, token);
          e.dataTransfer.effectAllowed = "move";
          dragging = { sessionId, path: row.path, token, picked: answeredSoFar() };
        }}
        onDragEnd={() => (dragging = null)}
        {...dropProps(row.kind === "dir" ? row.path : parentOf(row.path), row)}
        onClick={() => {
          if (!longPress.fired.current) activate(row);
        }}
        {...longPress.handlers}
        onTouchStart={(e) => {
          pressed.current = row;
          longPress.handlers.onTouchStart(e);
        }}
        onKeyDown={(e) => onRowKey(e, row, i)}
        onContextMenu={(e) => {
          e.preventDefault();
          openMenu(e.clientX, e.clientY, row);
        }}
        aria-expanded={row.kind === "dir" ? row.expanded : undefined}
        aria-current={selected || undefined}
        title={row.path}
        data-path={row.path}
        className={`${ROW} cursor-pointer select-none [-webkit-touch-callout:none] ${
          dropTarget === row.path
            ? "bg-brand-600/20 text-text-primary"
            : selected
              ? "bg-surface-850 text-text-primary"
              : "text-text-secondary hover:bg-surface-800 hover:text-text-primary"
        }`}
        style={indent(row.depth)}
      >
        {row.kind === "dir" ? <Chevron collapsed={!row.expanded} /> : <span className="w-3 shrink-0" />}
        {icon}
        <span className="truncate">{row.name}</span>
      </button>
    );
  };

  /** Loading, a failed listing with Retry, or the entry cap, for an open folder. */
  const folderNote = (path: string, depth: number) => {
    const state = status(path);
    if (!state) return null;
    return (
      <div className={`${ROW} ${state === "error" ? "text-status-error-text" : "text-text-dim"}`} style={indent(depth)}>
        <span className="w-3 shrink-0" />
        {state === "loading" && "Loading..."}
        {state === "truncated" && "Showing the first 5,000 entries"}
        {state === "error" && (
          <>
            <span>Could not load this folder</span>
            <button type="button" onClick={() => load(path)} className={BUTTON_GHOST_SM}>
              Retry
            </button>
          </>
        )}
      </div>
    );
  };

  const body = () => {
    // With a query the index answers even while the root listing is unavailable.
    if (root === "loading" && !query)
      return <Centered className="h-full text-text-secondary">Loading files...</Centered>;
    if (root === "error" && !query) {
      // A failed fetch must not read as "this session has no files".
      return (
        <Centered className="h-full flex-col gap-2 text-status-error-text">
          <span>Could not load the file list</span>
          <button type="button" onClick={refresh} className={BUTTON_SECONDARY_SM}>
            Retry
          </button>
        </Centered>
      );
    }
    // The filter cannot see past a folder's entry cap, nor the index's.
    const capNote = query && (truncated || index.truncated) && (
      <div className={`${ROW} text-text-dim`} style={indent(0)}>
        {index.truncated
          ? "The search covers only the project's first 5,000 files"
          : "Some folders list only their first 5,000 entries"}
      </div>
    );
    // Unopened folders are searched only through the index, so a failed index is not "no matches".
    const indexNote = query && index.error && !index.loading && (
      <div className={`${ROW} text-status-error-text`} style={indent(0)}>
        <span>Could not search unopened folders</span>
        <button type="button" onClick={index.reload} className={BUTTON_GHOST_SM}>
          Retry
        </button>
      </div>
    );
    if (shown.length === 0 && !editing) {
      return (
        <Centered className="h-full flex-col text-text-secondary">
          {!query ? "No files in this session" : index.loading ? "Searching..." : "No matching files"}
          {indexNote}
          {capNote}
        </Centered>
      );
    }
    return (
      <>
        {newEntryRow("", 0)}
        {shown.map((row, i) => (
          <div key={row.path}>
            {renderRow(row, i)}
            {row.kind === "dir" && row.expanded && newEntryRow(row.path, row.depth + 1)}
            {row.kind === "dir" && row.expanded && folderNote(row.path, row.depth + 1)}
          </div>
        ))}
        {!query && status("") === "truncated" && folderNote("", 0)}
        {matches.length > MAX_MATCHES && (
          <div className={`${ROW} text-text-dim`} style={indent(0)}>
            Showing the first {MAX_MATCHES} of {matches.length.toLocaleString()} matches
          </div>
        )}
        {indexNote}
        {capNote}
      </>
    );
  };

  return (
    <div className="flex-1 flex flex-col bg-surface-900 overflow-hidden">
      <FileContextMenu menu={menu} onClose={closeMenu} />
      {deleting && (
        <DeleteEntryConfirm
          path={deleting.row.path}
          folder={deleting.row.kind === "dir"}
          unsaved={deleting.unsaved}
          onConfirm={() => void remove(deleting.row, deleting.consent, deleting.picked)}
          onCancel={() => setDeleting(null)}
        />
      )}
      <div className="px-3 py-2 border-b border-surface-700/50 shrink-0 flex items-center gap-1">
        <input
          ref={filterRef}
          type="text"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          placeholder="Filter files..."
          aria-label="Filter files"
          className={`${INPUT} !py-1 font-mono flex-1 min-w-0`}
        />
        {canEdit && (
          <>
            <button
              type="button"
              className={BUTTON_GHOST_SM}
              title="New file"
              aria-label="New file"
              onClick={() => startCreate("file", "")}
            >
              <FilePlus className="size-3.5" aria-hidden />
            </button>
            <button
              type="button"
              className={BUTTON_GHOST_SM}
              title="New folder"
              aria-label="New folder"
              onClick={() => startCreate("dir", "")}
            >
              <FolderPlus className="size-3.5" aria-hidden />
            </button>
          </>
        )}
        <button
          type="button"
          className={BUTTON_GHOST_SM}
          title="Refresh"
          aria-label="Refresh"
          onClick={() => {
            refresh();
            index.reload();
          }}
        >
          <RefreshCw className="size-3.5" aria-hidden />
        </button>
      </div>
      <div
        ref={listRef}
        className={`flex-1 min-h-0 overflow-auto ${dropTarget === "" ? "bg-brand-600/10" : ""}`}
        {...dropProps("")}
      >
        {body()}
      </div>
    </div>
  );
}
