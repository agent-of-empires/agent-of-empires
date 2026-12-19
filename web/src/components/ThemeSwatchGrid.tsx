import { Fragment, useEffect, useRef, useState, type CSSProperties, type KeyboardEvent } from "react";
import type { ThemeChoice } from "../lib/api";
import { loadThemeSwatch, type ThemeSwatch } from "../lib/themeSwatches";

interface Props {
  themes: readonly ThemeChoice[];
  /** The picked theme's name; when no theme matches, none is checked and the first takes Tab. */
  value: string;
  onChange: (name: string) => void;
  /** The visible heading that names the group. */
  labelledBy: string;
  describedBy?: string;
}

/** Each theme's colors as they arrive; a swatch keeps its size while it waits. */
function useSwatches(names: readonly string[]): ReadonlyMap<string, ThemeSwatch> {
  const [swatches, setSwatches] = useState<ReadonlyMap<string, ThemeSwatch>>(() => new Map());
  // A theme file's name may hold any character, a newline included, so the key round-trips through JSON.
  const key = JSON.stringify(names);
  useEffect(() => {
    let live = true;
    for (const name of JSON.parse(key) as string[]) {
      void loadThemeSwatch(name).then((swatch) => {
        if (live && swatch) setSwatches((prev) => (prev.get(name) === swatch ? prev : new Map(prev).set(name, swatch)));
      });
    }
    return () => {
      live = false;
    };
  }, [key]);
  return swatches;
}

// The theme's own colors, split on the diagonal: background above, accent below.
const SWATCH_FILL = "bg-[linear-gradient(135deg,var(--swatch-bg)_50%,var(--swatch-accent)_50%)]";

const STEP: Record<string, number | "first" | "last"> = {
  ArrowRight: 1,
  ArrowDown: 1,
  ArrowLeft: -1,
  ArrowUp: -1,
  Home: "first",
  End: "last",
};

/** A radio group of theme swatches (background and accent), one per theme, with its name under it. One Tab stop;
 *  the arrow keys move and pick, wrapping at the ends, as a native radio group does. */
export function ThemeSwatchGrid({ themes, value, onChange, labelledBy, describedBy }: Props) {
  const swatches = useSwatches(themes.map((t) => t.name));
  const buttons = useRef<(HTMLButtonElement | null)[]>([]);
  const checked = themes.findIndex((t) => t.name === value);
  const tabStop = checked === -1 ? 0 : checked;

  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const step = STEP[event.key];
    // A held Alt, Ctrl or Meta makes a browser shortcut, such as Back (Alt+Left, Cmd+Left).
    if (step === undefined || event.altKey || event.ctrlKey || event.metaKey) return;
    event.preventDefault();
    const from = buttons.current.findIndex((b) => b === document.activeElement);
    const start = from === -1 ? tabStop : from;
    const next =
      step === "first" ? 0 : step === "last" ? themes.length - 1 : (start + step + themes.length) % themes.length;
    const target = themes[next];
    if (!target) return;
    buttons.current[next]?.focus();
    if (target.name !== value) onChange(target.name);
  };

  return (
    <div
      role="radiogroup"
      aria-labelledby={labelledBy}
      aria-describedby={describedBy}
      onKeyDown={onKeyDown}
      className="grid grid-cols-3 gap-3 sm:grid-cols-[repeat(auto-fill,minmax(6rem,1fr))]"
    >
      {themes.map((theme, i) => {
        const on = i === checked;
        const swatch = swatches.get(theme.name);
        return (
          <button
            key={theme.name}
            ref={(el) => {
              buttons.current[i] = el;
            }}
            type="button"
            role="radio"
            aria-checked={on}
            tabIndex={i === tabStop ? 0 : -1}
            onClick={() => !on && onChange(theme.name)}
            className={`flex min-w-0 flex-col items-center gap-1.5 rounded-lg p-1 text-center text-meta leading-tight cursor-pointer disabled:cursor-default focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500 ${
              on ? "font-medium text-text-primary" : "text-text-secondary hover:text-text-primary"
            }`}
          >
            <span
              aria-hidden="true"
              data-theme-swatch={theme.name}
              data-loading={swatch ? undefined : true}
              className={`block h-10 w-full rounded-md ${on ? "border-2 border-brand-500" : "border border-surface-600"} ${
                swatch ? SWATCH_FILL : "bg-surface-800"
              }`}
              style={
                swatch
                  ? ({ "--swatch-bg": swatch.background, "--swatch-accent": swatch.accent } as CSSProperties)
                  : undefined
              }
            />
            {/* One run of text, so the name reads as one word: it breaks after a hyphen, and inside a part only when that
                part alone is wider than the cell. */}
            <span className="w-full wrap-anywhere">
              {theme.label.split(/(?<=-)/).map((part, j) => (
                <Fragment key={j}>
                  {j > 0 && <wbr />}
                  {part}
                </Fragment>
              ))}
            </span>
          </button>
        );
      })}
    </div>
  );
}
