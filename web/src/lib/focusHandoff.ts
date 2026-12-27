/** A held Enter pressed the control that left; its repeats must not press the one that took the focus. */
const ignoreRepeat = (e: KeyboardEvent) => {
  if (e.repeat && e.key === "Enter") e.preventDefault();
};

/** Makes one ref for controls that replace each other: when one leaves with focus, focus moves to the one mounted
 *  instead, or to `fallback` when nothing replaces it or a hidden parent keeps that one from taking it. */
export function focusHandoffRef<E extends HTMLElement = HTMLButtonElement>(fallback?: () => HTMLElement | null) {
  const mounted = new Set<E>();
  // One left with focus, and the one replacing it has yet to mount.
  let awaiting = false;
  const toFallback = () => {
    const el = fallback?.();
    el?.addEventListener("keydown", ignoreRepeat);
    el?.focus();
  };
  const handTo = (el: HTMLElement) => {
    el.focus();
    if (document.activeElement !== el) toFallback();
  };
  return (el: E) => {
    mounted.add(el);
    el.addEventListener("keydown", ignoreRepeat);
    // Only fills the focus the other lost, never takes it from where the user has since put it.
    if (awaiting && document.activeElement === document.body) handTo(el);
    return () => {
      mounted.delete(el);
      el.removeEventListener("keydown", ignoreRepeat);
      if (document.activeElement !== el) return;
      const [other] = mounted;
      if (other) {
        handTo(other);
        return;
      }
      awaiting = true;
      // The replacement mounts synchronously; with none by then, nothing replaces it.
      queueMicrotask(() => {
        awaiting = false;
        if (document.activeElement === document.body) toFallback();
      });
    };
  };
}
