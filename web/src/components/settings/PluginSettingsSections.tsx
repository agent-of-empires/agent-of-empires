import { useMemo, type ComponentProps, type ReactNode } from "react";

import type { SettingsFieldDescriptor } from "../../lib/types";
import { SchemaSection } from "./SchemaSection";

type FocusRequest = ComponentProps<typeof SchemaSection>["focusRequest"];

const PLUGIN_PREFIX = "plugin:";
/** Plugin settings with this key prefix also show in Settings > Suggestions. */
const SUGGESTION_PREFIX = "suggestion_";

interface Props {
  /** Includes the virtual `plugin:<id>` sections. */
  schema: SettingsFieldDescriptor[];
  settings: Record<string, unknown> | null;
  /** Saves through the settings store, which keeps edits across remounts and retries uncertain ones. */
  onSaveField: (section: string, field: string, value: unknown) => Promise<boolean>;
  /** A settings-search jump to a plugin field. */
  focusRequest?: FocusRequest;
}

/** Manifest defaults overlaid with the stored plugin settings. */
function pluginValues(
  schema: SettingsFieldDescriptor[],
  settings: Record<string, unknown> | null,
  id: string,
): Record<string, unknown> {
  const values: Record<string, unknown> = {};
  for (const d of schema) {
    if (d.section === PLUGIN_PREFIX + id && d.default !== undefined) values[d.field] = d.default;
  }
  const plugins = (settings?.plugins ?? {}) as Record<string, { settings?: Record<string, unknown> }>;
  return Object.assign(values, plugins[id]?.settings);
}

/** One active plugin's settings; they are global, saved via `PATCH /api/settings`. */
export function PluginSettingsSection({
  pluginId,
  schema,
  settings,
  onSaveField,
  focusRequest,
  guard,
}: Props & { pluginId: string; guard?: ReactNode }) {
  return (
    <SchemaSection
      title="Settings"
      description="Read by this plugin."
      testId="plugin-page-settings"
      section={PLUGIN_PREFIX + pluginId}
      schema={schema}
      values={pluginValues(schema, settings, pluginId)}
      onSaveField={onSaveField}
      focusRequest={focusRequest}
      guard={guard}
    />
  );
}

/** One plugin's `suggestion_*` settings, unfolded, saved like on the Plugins tab. */
export function PluginSuggestionSettings({
  pluginId,
  title,
  schema,
  settings,
  onSaveField,
}: Props & { pluginId: string; title: string }) {
  const section = PLUGIN_PREFIX + pluginId;
  const fields = useMemo(
    () =>
      schema
        .filter((d) => d.section === section && d.field.startsWith(SUGGESTION_PREFIX))
        .map((d) => ({ ...d, advanced: false })),
    [schema, section],
  );
  if (fields.length === 0) return null;
  return (
    <SchemaSection
      title={title}
      description="Suggestions this plugin offers."
      label={title}
      section={section}
      schema={fields}
      values={pluginValues(schema, settings, pluginId)}
      onSaveField={onSaveField}
    />
  );
}
