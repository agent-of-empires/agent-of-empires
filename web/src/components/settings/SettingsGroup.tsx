import type { ReactNode } from "react";

import { RESTART_TAG } from "../../lib/settingRow";
import { SECTION_DESCRIPTION, SECTION_HEADING, SETTING_TAG } from "../../lib/surfaces";

/** One Settings section: a heading, an optional line under it and a "Needs restart" tag, then its rows. */
export function SettingsGroup({
  title,
  description,
  restart = false,
  testId,
  children,
}: {
  title: string;
  description?: ReactNode;
  /** Every open row of the section needs a restart; the rows then leave the tag off. */
  restart?: boolean;
  testId?: string;
  children: ReactNode;
}) {
  return (
    <section className="space-y-2.5" data-testid={testId} data-settings-group={title}>
      <div className="space-y-1">
        <h3 className={SECTION_HEADING}>
          {title}
          {restart && <span className={SETTING_TAG}>{RESTART_TAG}</span>}
        </h3>
        {description && <p className={SECTION_DESCRIPTION}>{description}</p>}
      </div>
      {children}
    </section>
  );
}
