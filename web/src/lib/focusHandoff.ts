/** A held Enter pressed the control that left; its repeats must not press the one that took the focus. */
const ignoreRepeat = (e: KeyboardEvent) => {
  if (e.repeat && e.key === "Enter") e.preventDefault();
};

/** Whether the user can see `el`: inside the window, and not scrolled or folded away. */
const inView = (el: HTMLElement) => {
  const { x, y, width, height } = el.getBoundingClientRect();
  return el.contains(document.elementFromPoint?.(x + width / 2, y + height / 2));
};

/** Makes one ref for controls that replace each other: when one leaves with focus, focus moves to the one mounted
 *  instead, or to `fallback` when nothing replaces it or a hidden parent keeps that one from taking it. */
export function focusHandoffRef<E extends HTMLElement = HTMLButtonElement>(fallback?: () => HTMLElement | null) {
  const mounted = new Set<E>();
  // One left with focus, and the one replacing it has yet to mount.
  let awaiting = false;
  // Set when the one that left was scrolled out of view, so that the page does not jump back to it.
  let preventScroll = false;
  // The one that just took the focus from another; if it leaves in the same commit, the first one's answer holds.
  let relay: E | null = null;
  const toFallback = () => {
    const el = fallback?.();
    el?.addEventListener("keydown", ignoreRepeat);
    el?.focus({ preventScroll });
  };
  const handTo = (el: HTMLElement) => {
    el.focus({ preventScroll });
    if (document.activeElement !== el) toFallback();
  };
  return (el: E) => {
    mounted.add(el);
    el.addEventListener("keydown", ignoreRepeat);
    // Only fills the focus the other lost, never takes it from where the user has since put it.
    // An unchecked radio leaves it to the checked one of its group.
    if (awaiting && document.activeElement === document.body && !el.matches("[type=radio]:not(:checked)")) handTo(el);
    return () => {
      mounted.delete(el);
      el.removeEventListener("keydown", ignoreRepeat);
      if (document.activeElement !== el) return;
      if (el !== relay) preventScroll = !inView(el);
      const [other] = mounted;
      if (other) {
        relay = other;
        queueMicrotask(() => (relay = null));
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
