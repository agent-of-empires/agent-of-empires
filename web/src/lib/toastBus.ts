export type ToastKind = "error" | "info";

/** Info messages are toasts; errors go to the bar under the header (`errorLog`). */
export interface ToastApi {
  push: (message: string, kind?: ToastKind) => void;
  error: (message: string) => void;
  /** `stay` keeps it until dismissed. */
  info: (message: string, stay?: boolean) => void;
  /** A click-to-open toast: tapping it opens `href` in a new tab. Used for a
   *  worker `ui.open_url`, which cannot `window.open` from an async push without
   *  the popup blocker, so the open waits for the user's click. */
  openLink: (message: string, href: string, kind?: ToastKind) => void;
  /** An error with one button, such as reopening what failed. It is dismissed once
   *  used, unless `onAction` returns false to keep it for later. */
  action: (message: string, label: string, onAction: () => boolean | void) => void;
  /** An info toast with one button, such as a link to where the change lives or an Undo. It times out like any
   *  info toast, is dismissed once used unless `onAction` returns false, and the returned function dismisses it. */
  infoAction: (message: string, label: string, onAction: () => boolean | void) => () => void;
}

interface ToastBus {
  handler: ToastApi | null;
}

export const toastBus: ToastBus = { handler: null };

export function reportError(message: string): void {
  toastBus.handler?.error(message);
}

/** For a restart that fails once its own screen is gone, so it names the Session. */
export function reportRestartFailed(title: string, reason = ""): void {
  reportError(`Couldn't restart ${title}. Open it to try again. ${reason}`.trim());
}

export function reportInfo(message: string): void {
  toastBus.handler?.info(message);
}

/** An info toast that stays until dismissed. */
export function reportStayingInfo(message: string): void {
  toastBus.handler?.info(message, true);
}

export function reportOpenLink(message: string, href: string, kind?: ToastKind): void {
  toastBus.handler?.openLink(message, href, kind);
}
