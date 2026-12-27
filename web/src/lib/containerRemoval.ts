/** Set by the mounted `ContainerRemovalPrompt`. `reason` is the Daemon's own words: why, and what the removal loses. */
export const containerRemovalBus: { ask: ((reason: string) => Promise<boolean>) | null } = { ask: null };

/** Whether the person agrees to lose the container. Nothing agrees for them, so false without a prompt. */
export async function confirmContainerRemoval(reason: string): Promise<boolean> {
  return (await containerRemovalBus.ask?.(reason)) ?? false;
}
