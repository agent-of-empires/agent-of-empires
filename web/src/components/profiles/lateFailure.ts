/** What a failed Create or rename does with its error: the newest shows it; an older one waits while the newer
 *  submission's form is up and stays quiet if that one failed, so a newer error is never covered. */
export function lateFailure({
  newest,
  newestFailed,
  formOpen,
}: {
  newest: boolean;
  newestFailed: boolean;
  formOpen: boolean;
}): "show" | "park" | "drop" {
  if (newest) return "show";
  if (newestFailed) return "drop";
  return formOpen ? "park" : "show";
}
