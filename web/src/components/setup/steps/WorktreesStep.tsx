import type { SettingsFieldDescriptor } from "../../../lib/types";
import { SchemaSection } from "../../settings/SchemaSection";

interface Props {
  schema: SettingsFieldDescriptor[];
  values: Record<string, unknown>;
  onSaveField: (section: string, field: string, value: unknown) => Promise<boolean>;
}

/** Where worktrees go and when they are removed live in Settings › Worktrees. */
export function WorktreesStep({ schema, values, onSaveField }: Props) {
  return (
    <div className="rounded-lg border border-surface-700 bg-surface-900 p-4">
      <SchemaSection
        section="worktree"
        schema={schema}
        values={values}
        onSaveField={onSaveField}
        onlyFields={["enabled"]}
        compact
      />
    </div>
  );
}
