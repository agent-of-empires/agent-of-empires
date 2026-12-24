/** After a rename, focus goes to the header at the new path in the same Repository, once the refresh has removed the
 *  one the rename started from. One slot, shared by every header. */
export const renameHandoff: { current: { path: string; scope: string; from: HTMLElement } | null } = { current: null };

/** Run by the list after each refresh, once every header's own effect has had its turn: a handoff whose source header
 *  is gone and that no header took (the renamed Group isn't shown) gives focus to `fallback` instead of the page. */
export function settleRenameHandoff(fallback: () => HTMLElement | null | undefined) {
  const handoff = renameHandoff.current;
  if (!handoff || handoff.from.isConnected) return;
  renameHandoff.current = null;
  if (!document.activeElement || document.activeElement === document.body) fallback()?.focus();
}
