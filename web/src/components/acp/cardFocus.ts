/** Where focus goes when a state card leaves while holding it: the composer's field on a fine pointer, else the
 *  transcript. A phone gets the transcript so its keyboard stays closed, and so does a composer that is folded, not
 *  drawn or refuses focus. */
export function focusAfterCard(composer: HTMLElement | null, transcript: HTMLElement | null, coarse: boolean) {
  const field = coarse ? null : (composer?.querySelector("textarea") ?? null);
  field?.focus();
  if (field === null || document.activeElement !== field) transcript?.focus();
}
