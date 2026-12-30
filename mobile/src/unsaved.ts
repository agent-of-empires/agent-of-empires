/** The one way for the app to load a page again: it asks first when something there may not be saved. */
export async function loadAgain(
  page: { unsaved: () => Promise<boolean> } | null | undefined,
  ask: (load: () => void) => void,
  load: () => void,
): Promise<void> {
  if (await page?.unsaved()) ask(load);
  else load();
}

/** Questions to a page. Each answer names its question, so one that comes too late settles no other. */
export class Questions<Answer> {
  private open = new Map<unknown, (answer: Answer) => void>();
  private last = 0;

  /** `silence` is what counts when the page says nothing in time. */
  ask(limitMs: number, silence: Answer, send: (id: number) => void): Promise<Answer> {
    const id = ++this.last;
    return new Promise((resolve) => {
      this.open.set(id, resolve);
      setTimeout(() => this.answered(id, silence), limitMs);
      send(id);
    });
  }

  answered(id: unknown, answer: Answer) {
    this.open.get(id)?.(answer);
    this.open.delete(id);
  }

  /** The page is gone, and with it every answer. */
  end(answer: Answer) {
    for (const id of [...this.open.keys()]) this.answered(id, answer);
  }
}
