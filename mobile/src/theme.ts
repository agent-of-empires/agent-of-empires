import { createContext, useContext, useMemo } from "react";

/** The app's colors, and where the dashboard has them. The second name is for a dashboard without the first. */
export const PAGE_COLORS = {
  surface: ["--color-surface-900"],
  raised: ["--color-surface-800"],
  sheet: ["--color-surface-850"],
  field: ["--color-surface-950"],
  line: ["--color-surface-700"],
  text: ["--color-text-primary"],
  dim: ["--color-text-dim"],
  link: ["--color-brand-400"],
  brand: ["--color-brand-hover", "--color-brand-600"],
  onBrand: ["--color-text-on-brand"],
  warning: ["--color-status-waiting-text", "--color-status-waiting"],
  danger: ["--color-status-error-text"],
};

export type Colors = Record<keyof typeof PAGE_COLORS, string>;

export interface Look {
  light: boolean;
  colors: Colors;
}

/** The dashboard's default theme (web/src/index.css), until a page says what it looks like. */
export const DEFAULT_LOOK: Look = {
  light: false,
  colors: {
    surface: "#1f1f1f",
    raised: "#313131",
    sheet: "#2a2a2a",
    field: "#111111",
    line: "#404040",
    text: "#e5e5e5",
    dim: "#989898",
    link: "#f7b13c",
    brand: "#f59e0b",
    onBrand: "#000000",
    warning: "#fbbf24",
    danger: "#f26666",
  },
};

/** All of a look or none of it: half of one could put light text on a light surface. */
export function readLook(value: unknown): Look | null {
  const { light, colors } = (value ?? {}) as { light?: unknown; colors?: Partial<Record<string, unknown>> };
  const read = Object.keys(PAGE_COLORS).map((name) => [name, colors?.[name]] as const);
  if (!read.every(([, color]) => typeof color === "string" && /^#[0-9a-f]{6}$/i.test(color))) return null;
  return { light: light === true, colors: Object.fromEntries(read) as Colors };
}

export function readStoredLooks(json: string | null): Record<string, Look> {
  const looks: Record<string, Look> = {};
  try {
    for (const [origin, value] of Object.entries(JSON.parse(json ?? "{}") as object)) {
      const look = readLook(value);
      if (look) looks[origin] = look;
    }
  } catch {
    // The pages say it again.
  }
  return looks;
}

/** The colors of the page in front. */
export const ColorsContext = createContext(DEFAULT_LOOK.colors);

export function useStyles<T>(make: (colors: Colors) => T): T {
  const colors = useContext(ColorsContext);
  return useMemo(() => make(colors), [make, colors]);
}
