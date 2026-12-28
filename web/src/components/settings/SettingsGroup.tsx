import type { ReactNode } from "react";

import { EVERY_PROFILE_TAG, RESTART_TAG } from "../../lib/settingRow";
import { SECTION_DESCRIPTION, SECTION_HEADING, SETTING_TAG } from "../../lib/surfaces";

/** At 1440px and wider a titled section is two columns, its heading and notes beside its rows, and runs 920px wide,
 *  past the page's 760px that untitled content keeps. */
const WIDE_SECTION =
  "min-[1440px]:grid min-[1440px]:w-[920px] min-[1440px]:grid-cols-[240px_minmax(0,640px)] min-[1440px]:gap-x-10 min-[1440px]:space-y-0";

/** One Settings section: a heading with its shared tags, an optional line under it, then its rows. */
export function SettingsGroup({
  title,
  description,
  restartId,
  sharedId,
  testId,
  anchor,
  label,
  children,
}: {
  title: string;
  description?: ReactNode;
  /** Set when most open rows of the section need a restart: the id of the heading's tag, which those rows leave off
   *  and are described by; the rest say "Applies now". */
  restartId?: string;
  /** Set when no open row can differ by Profile: the id of the heading's "Same for every Profile", which those rows
   *  leave off and are described by. */
  sharedId?: string;
  testId?: string;
  /** A settings search row's id: a hit scrolls to and highlights this heading. */
  anchor?: string;
  /** Names the section as a region, for a list that needs a shorter name than its heading. */
  label?: string;
  children: ReactNode;
}) {
  return (
    <section className={`space-y-2.5 ${WIDE_SECTION}`} data-testid={testId} aria-label={label}>
      <div className="space-y-1">
        <h3 className={SECTION_HEADING} data-settings-anchor={anchor}>
          {title}
          {restartId && (
            <span id={restartId} className={SETTING_TAG}>
              {RESTART_TAG}
            </span>
          )}
          {sharedId && (
            <span id={sharedId} className={SETTING_TAG}>
              {EVERY_PROFILE_TAG}
            </span>
          )}
        </h3>
        {description && <p className={SECTION_DESCRIPTION}>{description}</p>}
      </div>
      <div className="min-w-0 space-y-4">{children}</div>
    </section>
  );
}
