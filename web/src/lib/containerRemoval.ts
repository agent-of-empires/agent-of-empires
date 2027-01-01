/** Set by the mounted `ContainerRemovalPrompt`. `reason` is the Daemon's own words: why, and what is lost or left.
 *  `leave` asks to leave an unreachable container behind rather than remove one. */
export const containerRemovalBus: { ask: ((reason: string, leave: boolean) => Promise<boolean>) | null } = {
  ask: null,
};

/** Whether the person agrees. Nothing agrees for them, so false without a prompt. */
export async function confirmContainerRemoval(reason: string, leave: boolean): Promise<boolean> {
  return (await containerRemovalBus.ask?.(reason, leave)) ?? false;
}
