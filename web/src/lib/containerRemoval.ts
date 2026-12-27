/** One change that goes on only once the containers of its Sessions are removed. */
export interface ContainerRemovalAsk {
  /** The Daemon's own words: why, and what the removal loses. */
  reason: string;
  /** How many Sessions lose their container. */
  sessions: number;
}

/** Set by the mounted `ContainerRemovalPrompt`. */
export const containerRemovalBus: { ask: ((ask: ContainerRemovalAsk) => Promise<boolean>) | null } = { ask: null };

/** Whether the person agrees to lose the containers. Nothing agrees for them, so false without a prompt. */
export async function confirmContainerRemoval(ask: ContainerRemovalAsk): Promise<boolean> {
  return (await containerRemovalBus.ask?.(ask)) ?? false;
}
