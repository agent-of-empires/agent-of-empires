/**
 * Whether a server's page was left for a document that is no dashboard, as a link to one of the server's own files does.
 * The app then shows the way back. A document's first word comes from `bridgeScript`; one that runs no script, a PDF for
 * example, says nothing.
 */
export function wayBack(show: (back: boolean) => void) {
  let spoke = true;
  return {
    starts() {
      spoke = false;
    },
    says(kind: string, canGoBack: boolean) {
      if (kind === "connecting") spoke = true;
      if (kind === "other") show(canGoBack);
      else if (kind === "connecting" || kind === "switcher") show(false);
    },
    loaded(canGoBack: boolean) {
      if (!spoke) show(canGoBack);
    },
  };
}
