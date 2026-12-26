/** A held Enter pressed the control that left; its repeats must not press the one that took the focus. */
const ignoreRepeat = (e: KeyboardEvent) => {
  if (e.repeat && e.key === "Enter") e.preventDefault();
};

/** Makes one ref for controls that replace each other: when one leaves with focus, focus moves to the one mounted
 *  instead. */
export function focusHandoffRef() {
  const mounted = new Set<HTMLButtonElement>();
  // One left with focus, and the one replacing it has yet to mount.
  let awaiting = false;
  return (el: HTMLButtonElement) => {
    mounted.add(el);
    el.addEventListener("keydown", ignoreRepeat);
    // Only fills the focus the other lost, never takes it from where the user has since put it.
    if (awaiting && document.activeElement === document.body) el.focus();
    return () => {
      mounted.delete(el);
      el.removeEventListener("keydown", ignoreRepeat);
      if (document.activeElement !== el) return;
      const [other] = mounted;
      if (other) {
        other.focus();
        return;
      }
      awaiting = true;
      // The replacement mounts synchronously; with none by then, nothing replaces it.
      queueMicrotask(() => {
        awaiting = false;
      });
    };
  };
}
