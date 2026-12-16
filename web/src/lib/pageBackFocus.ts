const mounted = new Set<HTMLButtonElement>();
// A Back left with focus, and the one replacing it has yet to mount.
let awaiting = false;

/** Ref for a full page's Back. The app header draws one on a wide screen and the page another on a phone; when one
 *  replaces the other, focus follows. */
export function pageBackRef(el: HTMLButtonElement) {
  mounted.add(el);
  // Only fills the focus the other lost, never takes it from where the user has since put it.
  if (awaiting && document.activeElement === document.body) el.focus();
  return () => {
    mounted.delete(el);
    if (document.activeElement !== el) return;
    const [other] = mounted;
    if (other) {
      other.focus();
      return;
    }
    awaiting = true;
    // The replacement mounts synchronously; with none by then, the page itself was left.
    queueMicrotask(() => {
      awaiting = false;
    });
  };
}
