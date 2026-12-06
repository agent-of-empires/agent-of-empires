import type { Page } from "@playwright/test";

/** Collect uncaught errors from `page` and every other page in its context, including ones opened later. */
export function collectPageErrors(page: Page): string[] {
  const errors: string[] = [];
  const track = (p: Page) => p.on("pageerror", (error) => errors.push(error.stack ?? error.message));
  const context = page.context();
  context.pages().forEach(track);
  context.on("page", track);
  return errors;
}
