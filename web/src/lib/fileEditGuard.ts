import { createContext } from "react";

import type { SessionFileResponse, saveSessionFile } from "./api";
import { toastBus } from "./toastBus";

interface FileSave {
  promise: ReturnType<typeof saveSessionFile>;
  result?: Awaited<ReturnType<typeof saveSessionFile>>;
}

interface FileDraft {
  /** The snapshot the edit started from; its version guards the save. */
  original: SessionFileResponse;
  text: string;
  pendingSave: FileSave | null;
  /** Restored from this tab's storage after a document reload. */
  restored?: boolean;
}

// Unsaved drafts outlive their editor, so a layout switch or reopening the file restores them.
// Leaving an open editor asks first; tab storage also survives a document reload.
const STORAGE_PREFIX = "aoe:file-draft:v1:";
type StoredDraft = Pick<FileDraft, "original" | "text">;

function restoreDrafts(): Map<string, FileDraft> {
  const restored = new Map<string, FileDraft>();

  try {
    const storage = globalThis.sessionStorage;
    for (let index = 0; index < storage.length; index++) {
      const storageKey = storage.key(index);
      if (!storageKey?.startsWith(STORAGE_PREFIX)) continue;

      try {
        const raw = storage.getItem(storageKey);
        if (!raw) continue;

        const record = JSON.parse(raw) as Partial<StoredDraft> | null;
        const original = record?.original;

        if (
          !original ||
          typeof original.content !== "string" ||
          typeof original.version !== "string" ||
          !original.version ||
          original.is_binary !== false ||
          original.truncated !== false ||
          typeof record?.text !== "string"
        ) {
          continue;
        }

        restored.set(storageKey.slice(STORAGE_PREFIX.length), {
          original,
          text: record.text,
          pendingSave: null,
          restored: true,
        });
      } catch {
        // Ignore malformed entries without losing other drafts.
      }
    }
  } catch {
    // Storage may be disabled or unavailable.
  }

  return restored;
}

const drafts = restoreDrafts();

/** Drop all file drafts after explicit discard or loss of authentication. */
export function clearFileDrafts(): void {
  drafts.clear();

  try {
    const storage = globalThis.sessionStorage;
    for (let index = storage.length - 1; index >= 0; index--) {
      const key = storage.key(index);
      if (key?.startsWith(STORAGE_PREFIX)) storage.removeItem(key);
    }
  } catch {
    // Storage cleanup is best-effort when the browser denies access.
  }

  const openEditors = [...editors.values()];
  editors.clear();
  openEditors.forEach((editor) => editor.discard());
}

function persistDraft(key: string, draft: FileDraft | null): void {
  const storageKey = STORAGE_PREFIX + key;

  try {
    const storage = globalThis.sessionStorage;

    if (draft && !draft.pendingSave?.result?.ok) {
      const record: StoredDraft = {
        original: draft.original,
        text: draft.text,
      };
      storage.setItem(storageKey, JSON.stringify(record));
    } else {
      storage.removeItem(storageKey);
    }
  } catch {
    // The in-memory draft remains usable when storage fails.
    // Avoid restoring an older edit if removing it is still possible.
    try {
      globalThis.sessionStorage.removeItem(storageKey);
    } catch {
      // Storage is unavailable.
    }
  }
}
// One editor owns each draft, even when multiple panes show the same file.
const editors = new Map<string, { pane: string | null; discard: () => void }>();

/** The dock tab hosting an editor; null in the main view, which dock layout changes never unmount. */
export const FileEditorPaneContext = createContext<string | null>(null);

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
  persistDraft(key, draft);
}

/** The request settles independently of whichever layout currently owns the editor. */
export function startFileSave(
  key: string,
  draft: Omit<FileDraft, "pendingSave">,
  promise: ReturnType<typeof saveSessionFile>,
): FileSave {
  const save: FileSave = { promise };
  setFileDraft(key, { ...draft, pendingSave: save });
  void promise.then((result) => {
    save.result = result;
    if (result.ok && drafts.get(key)?.pendingSave === save) {
      persistDraft(key, null);
    }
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

export function registerFileEditor(key: string, pane: string | null, discard: () => void): () => void {
  editors.get(key)?.discard();
  const editor = { pane, discard };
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

/** Asks only for the editors in the views being left: dock tab ids, or null for the main view. */
export function confirmFileEditPanes(panes: readonly (string | null)[]): boolean {
  return confirmDrafts(
    blockingDrafts().filter(([key]) => {
      const editor = editors.get(key);
      return editor !== undefined && panes.includes(editor.pane);
    }),
  );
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

function confirmDrafts(affected: [string, FileDraft][]): boolean {
  if (affected.some(([key]) => isFileSaving(key))) {
    toastBus.handler?.error("Wait for the file save to finish.");
    return false;
  }
  if (affected.length === 0) return true;
  if (!window.confirm("Discard unsaved file changes?")) return false;
  affected.forEach(([key]) => {
    setFileDraft(key, null);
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
