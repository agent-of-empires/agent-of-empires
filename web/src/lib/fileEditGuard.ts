import type { SessionFileResponse, saveSessionFile } from "./api";
import { toastBus } from "./toastBus";
import { isWithin, normalizePath } from "./treePath";

interface FileSave {
  promise: ReturnType<typeof saveSessionFile>;
  result?: Awaited<ReturnType<typeof saveSessionFile>>;
}

interface FileDraft {
  /** The snapshot the edit started from; its version guards the save. */
  original: SessionFileResponse;
  text: string;
  pendingSave: FileSave | null;
}

// Unsaved drafts outlive their editor, so a layout switch or reopening the file restores them.
// Leaving an open editor asks first; a page unload loses every draft.
const drafts = new Map<string, FileDraft>();
// One editor owns each draft, even when multiple views show the same file.
const editors = new Map<string, { discard: () => void }>();

export function fileDraftKey(sessionId: string, filePath: string): string {
  return `${sessionId} ${filePath}`;
}

export function getFileDraft(key: string): FileDraft | undefined {
  return drafts.get(key);
}

/** Store an unsaved draft, or drop it with `null` once saved, discarded or clean. */
export function setFileDraft(key: string, draft: FileDraft | null): void {
  if (draft) drafts.set(key, draft);
  else drafts.delete(key);
}

// Saves pressed per draft: one pressed after agreeing to discard is a change of mind, also once refused.
const saveAttempts = new Map<string, number>();

/** The request settles independently of whichever layout currently owns the editor. */
export function startFileSave(
  key: string,
  draft: Omit<FileDraft, "pendingSave">,
  promise: ReturnType<typeof saveSessionFile>,
): FileSave {
  const save: FileSave = { promise };
  saveAttempts.set(key, (saveAttempts.get(key) ?? 0) + 1);
  setFileDraft(key, { ...draft, pendingSave: save });
  void promise.then((result) => {
    save.result = result;
  });
  return save;
}

export function isFileSaving(key: string): boolean {
  const save = drafts.get(key)?.pendingSave;
  return save != null && save.result === undefined;
}

function isUnsaved(draft: FileDraft): boolean {
  return !draft.pendingSave?.result?.ok;
}

export function registerFileEditor(key: string, discard: () => void): () => void {
  editors.get(key)?.discard();
  const editor = { discard };
  editors.set(key, editor);
  return () => {
    if (editors.get(key) === editor) editors.delete(key);
  };
}

/** An open editor owns Escape: it cancels the edit rather than closing the file. */
export function isFileEditorOpen(): boolean {
  return editors.size > 0;
}

function blockingDrafts(): [string, FileDraft][] {
  return [...drafts].filter(([key, draft]) => isUnsaved(draft) && (editors.has(key) || isFileSaving(key)));
}

export function hasUnsavedFileEdits(): boolean {
  return blockingDrafts().length > 0;
}

export function confirmFileEditNavigation(): boolean {
  return confirmDrafts(blockingDrafts());
}

/** Asks before leaving the open editors; parked drafts stay. */
export function confirmOpenFileEdits(): boolean {
  return confirmDrafts(blockingDrafts().filter(([key]) => editors.has(key)));
}

/** Closing one editor leaves every other draft alone. */
export function confirmFileEditClose(key: string): boolean {
  return confirmDrafts(blockingDrafts().filter(([draftKey]) => draftKey === key));
}

/** Removing a Session also discards drafts parked outside the current layout. */
export function confirmFileEditRemoval(sessionIds: readonly string[]): boolean {
  return confirmDrafts(
    [...drafts].filter(
      ([key, draft]) => isUnsaved(draft) && sessionIds.some((id) => key.startsWith(fileDraftKey(id, ""))),
    ),
  );
}

/**
 * Unsaved drafts of `sessionId` at or below the tree path `entry`, open in an editor or not: by the path the
 * draft was opened at, in any spelling, or by the file it resolved to. Tree paths never pass through a symlink,
 * so deleting a link affects the drafts opened through it and deleting its target those of the target. An
 * absolute path is matched only by the file it resolved to.
 */
function draftsWithin(sessionId: string, entry: string): [string, FileDraft][] {
  const prefix = fileDraftKey(sessionId, "");
  return [...drafts].filter(([key, draft]) => {
    if (!key.startsWith(prefix) || !isUnsaved(draft)) return false;
    const path = key.slice(prefix.length);
    const resolved = draft.original.tree_path;
    return (
      (!path.startsWith("/") && isWithin(entry, normalizePath(path))) || (resolved != null && isWithin(entry, resolved))
    );
  });
}

/** The draft texts at or below an entry that the user agreed to discard. */
/** Per draft, the text agreed to be discarded and how many saves had been pressed by then. */
export type FileEditsConsent = ReadonlyMap<string, { text: string; saves: number }>;

export function fileEditsConsent(sessionId: string, entry: string): FileEditsConsent {
  return new Map(
    draftsWithin(sessionId, entry).map(([key, draft]) => [
      key,
      { text: draft.text, saves: saveAttempts.get(key) ?? 0 },
    ]),
  );
}

/**
 * What moving or deleting `entry` would lose beyond `consent`: "saving" while a save there is in flight,
 * true for a draft typed, changed or saved since.
 */
export function fileEditsWithin(
  sessionId: string,
  entry: string,
  consent: FileEditsConsent = new Map(),
): "saving" | boolean {
  const affected = draftsWithin(sessionId, entry);
  if (affected.some(([key]) => isFileSaving(key))) return "saving";
  return affected.some(([key, draft]) => {
    const agreed = consent.get(key);
    return agreed?.text !== draft.text || agreed.saves !== (saveAttempts.get(key) ?? 0);
  });
}

/** The saves still running at or below `entry`. */
export function savesWithin(sessionId: string, entry: string): FileSave["promise"][] {
  return draftsWithin(sessionId, entry).flatMap(([key, draft]) =>
    isFileSaving(key) && draft.pendingSave ? [draft.pendingSave.promise] : [],
  );
}

/** Once `entry` moved or was deleted, its drafts name a path that is gone. */
export function discardFileEditsWithin(sessionId: string, entry: string): void {
  draftsWithin(sessionId, entry).forEach(([key]) => {
    drafts.delete(key);
    editors.get(key)?.discard();
  });
}

function confirmDrafts(affected: [string, FileDraft][]): boolean {
  if (affected.some(([key]) => isFileSaving(key))) {
    toastBus.handler?.error("Wait for the file save to finish.");
    return false;
  }
  if (affected.length === 0) return true;
  if (!window.confirm("Discard unsaved file changes?")) return false;
  affected.forEach(([key]) => {
    drafts.delete(key);
    editors.get(key)?.discard();
  });
  return true;
}

let askingOthers = false;

/** Whether leaving would lose something besides file edits. A navigation inside the page asks only about those. */
export function hasOtherUnsavedChanges(): boolean {
  const leaving = new Event("beforeunload", { cancelable: true });
  askingOthers = true;
  window.dispatchEvent(leaving);
  askingOthers = false;
  return leaving.defaultPrevented;
}

let previousLocation: { index: number | undefined; state: unknown; url: string } | null = null;
let restoringHistory = false;
let installed = false;

export function rememberFileEditLocation(): void {
  if (restoringHistory) return;
  previousLocation = {
    index: window.history.state?.idx as number | undefined,
    state: window.history.state,
    url: window.location.href,
  };
}

/** Install before BrowserRouter so its popstate listener cannot unmount a dirty editor first. */
export function installFileEditGuards(): void {
  if (installed) return;
  installed = true;
  window.addEventListener("beforeunload", (event) => {
    if (askingOthers || ![...drafts.values()].some(isUnsaved)) return;
    event.preventDefault();
    event.returnValue = "";
  });
  window.addEventListener(
    "popstate",
    (event: PopStateEvent) => {
      if (restoringHistory) {
        restoringHistory = false;
        event.stopImmediatePropagation();
        return;
      }
      if (!previousLocation || !hasUnsavedFileEdits() || confirmFileEditNavigation()) return;
      event.stopImmediatePropagation();
      const index = window.history.state?.idx as number | undefined;
      if (index !== undefined && previousLocation.index !== undefined && index !== previousLocation.index) {
        restoringHistory = true;
        window.history.go(previousLocation.index - index);
      } else {
        window.history.pushState(previousLocation.state, "", previousLocation.url);
      }
    },
    true,
  );
  document.addEventListener(
    "click",
    (event) => {
      const link = event.target instanceof Element ? event.target.closest("a[href]") : null;
      if (!(link instanceof HTMLAnchorElement) || !leavesPage(link, event) || confirmFileEditNavigation()) return;
      event.preventDefault();
      event.stopPropagation();
    },
    true,
  );
}

/** Downloads and new tabs keep this page, and its editors, in place. */
function leavesPage(link: HTMLAnchorElement, event: MouseEvent): boolean {
  return (
    event.button === 0 &&
    !event.metaKey &&
    !event.ctrlKey &&
    !event.shiftKey &&
    !link.hasAttribute("download") &&
    link.target !== "_blank" &&
    link.href !== window.location.href
  );
}

/** A textarea normalizes CRLF and CR. Keep each original line ending where it exists. */
export function preserveLineEndings(edited: string, original: string): string {
  const endings = original.match(/\r\n|\r|\n/g) ?? [];
  const fallback = endings[0] ?? "\n";
  let index = 0;
  return edited.replace(/\r\n|\r|\n/g, () => endings[index++] ?? fallback);
}
