/** Two blocks of sound make one bar, about twelve a second. */
const BLOCKS = 2;
export const BAR_MS = 85;

export const barCount = (levels: readonly number[]) => Math.floor(levels.length / BLOCKS);

/** How tall a bar is, 0 to 1: from a quiet room to a raised voice. */
export function barHeight(levels: readonly number[], bar: number) {
  const loud = bar < 0 ? 0 : (levels[bar * BLOCKS]! + levels[bar * BLOCKS + 1]!) / 2;
  return Math.min(1, Math.max(0, (20 * Math.log10(loud || 1e-9) + 50) / 38)) ** 1.6;
}
