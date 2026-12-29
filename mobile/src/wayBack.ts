/**
 * Whether a server's page was left for a document that is no dashboard, as a link to one of the server's own files does.
 * The app then shows the way back. A document's first word comes from `bridgeScript`; one that runs no script, a PDF for
 * example, says nothing. `failed`: it is only the error page of the server or of a proxy.
 */
export function wayBack(show: (back: boolean, failed: boolean) => void) {
  let spoke = true;
  let failed = false;
  return {
    /** A new page has nothing behind it, whatever the one before it showed. */
    begins() {
      show(false, false);
    },
    starts() {
      spoke = false;
      failed = false;
    },
    /** What was shown stays: the dashboard is still behind a document that does not load again. */
    fails() {
      failed = true;
    },
    says(kind: string, canGoBack: boolean) {
      if (kind === "connecting") spoke = true;
      if (kind === "other") show(canGoBack, failed);
      else if (kind === "connecting" || kind === "switcher") show(false, failed);
    },
    loaded(canGoBack: boolean) {
      if (!spoke) show(canGoBack, failed);
    },
  };
}
