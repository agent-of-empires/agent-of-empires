import { useEffect, useMemo, useState } from "react";
import { fetchProfiles, fetchSettings, getSettingsSchema, updateSettings } from "../lib/api";
import { reportError, reportInfo } from "../lib/toastBus";
import type { CommandAction } from "../components/command-palette/types";
import { fieldShownOn, pageForTabId, pluginIdOf, settingsPage, tabOf } from "../components/settings/settingsRoutes";
import type { SettingsFieldDescriptor } from "../lib/types";

interface Args {
  open: boolean;
  readOnly: boolean;
  /** The Daemon's OS from `/api/about`: fields in a section it doesn't apply to are left out. */
  daemonPlatform?: string;
  /** `field` is the setting to scroll to, as `section.field`. */
  onOpenSettingsTab: (tab: string, field?: string) => void;
}

export function useSettingsCommands({ open, readOnly, daemonPlatform, onOpenSettingsTab }: Args): CommandAction[] {
  const [schema, setSchema] = useState<SettingsFieldDescriptor[]>([]);
  const [values, setValues] = useState<Record<string, unknown>>({});
  const [defaultProfile, setDefaultProfile] = useState("default");
  const [reloadNonce, setReloadNonce] = useState(0);
  const request = useMemo(() => ({ open, reloadNonce }), [open, reloadNonce]);
  const [loadedRequest, setLoadedRequest] = useState<typeof request | null>(null);

  useEffect(() => {
    if (!request.open) return;
    let cancelled = false;
    void (async () => {
      const [s, profiles] = await Promise.all([getSettingsSchema(), fetchProfiles()]);
      if (cancelled) return;
      if (s) setSchema(s);
      const profile = profiles.find((p) => p.is_default)?.name ?? "default";
      const settings = await fetchSettings();
      if (cancelled) return;
      if (settings) {
        setDefaultProfile(profile);
        setValues(settings as Record<string, unknown>);
        setLoadedRequest(request);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [request]);

  return useMemo(() => {
    const actions: CommandAction[] = [];
    for (const f of schema) {
      if (f.web_write.policy === "local_only" || !fieldShownOn(f, daemonPlatform)) continue;
      // Bespoke pages (diff, skills, telemetry) are not in the search index but the palette still opens them.
      const tab = tabOf(f) ?? pageForTabId(f.section, false);

      const sectionValues = (values[f.section] ?? {}) as Record<string, unknown>;
      const current = sectionValues[f.field];
      const keywords = [f.section, f.field, f.category, f.label, f.widget.kind, "setting", "config"];
      const id = `setting:${f.section}.${f.field}`;

      // Telemetry must use its dedicated consent flow.
      const inlineToggle =
        f.section !== "telemetry" &&
        f.widget.kind === "toggle" &&
        f.web_write.policy === "allow" &&
        loadedRequest === request &&
        typeof current === "boolean" &&
        !readOnly;

      if (inlineToggle) {
        const isOn = current === true;
        const scope = f.profile_overridable ? defaultProfile : "Global";
        actions.push({
          id,
          title: f.label,
          subtitle: `${isOn ? "On" : "Off"} · ${scope}`,
          group: "Settings",
          keywords,
          perform: () => {
            const next = !isOn;
            void (async () => {
              const patch = { [f.section]: { [f.field]: next } };
              const outcome = await updateSettings(patch);
              if (outcome !== "committed") {
                reportError(
                  outcome === "uncertain" ? `Could not confirm ${f.label} was updated` : `Failed to update ${f.label}`,
                );
                return;
              }
              const where = f.profile_overridable ? ` (profile ${defaultProfile})` : "";
              reportInfo(`${f.label} ${next ? "enabled" : "disabled"}${where}`);
              setReloadNonce((n) => n + 1);
            })();
          },
        });
        continue;
      }

      if (!tab) continue;
      actions.push({
        id,
        title: f.label,
        subtitle: `Opens settings · ${settingsPage(tab).label}`,
        group: "Settings",
        keywords,
        // A plugin's settings are on a page of their own, which the field names.
        perform: () =>
          pluginIdOf(f.section) ? onOpenSettingsTab(tab, `${f.section}.${f.field}`) : onOpenSettingsTab(tab),
      });
    }
    return actions;
  }, [schema, values, defaultProfile, readOnly, daemonPlatform, onOpenSettingsTab, loadedRequest, request]);
}
