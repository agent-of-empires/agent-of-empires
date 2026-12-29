/** The one way for the app to load a page again: it asks first when something there may not be saved. */
export async function loadAgain(
  page: { unsaved: () => Promise<boolean> } | null | undefined,
  ask: (load: () => void) => void,
  load: () => void,
): Promise<void> {
  if (await page?.unsaved()) ask(load);
  else load();
}
