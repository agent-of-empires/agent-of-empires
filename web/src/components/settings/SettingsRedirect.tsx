import { useEffect, useState, type ReactNode } from "react";
import { Navigate, useLocation, useSearchParams } from "react-router-dom";
import { getSettingsSchema } from "../../lib/api";
import type { SettingsFieldDescriptor } from "../../lib/types";
import { resolveSettingsRoute } from "./settingsRoutes";

/** Renders `children` on a Settings URL that is already right; otherwise replaces it with the page that
 *  shows it: an earlier tab's id, or a `?field=` another page now holds. Query keys are kept. */
export function SettingsRedirect({
  tab,
  cityhall,
  children,
}: {
  tab: string | null;
  cityhall: boolean;
  children: ReactNode;
}) {
  const location = useLocation();
  const [searchParams] = useSearchParams();
  const field = searchParams.get("field");
  // The schema says which page holds a field; the fetch is cached and shared with SettingsView.
  const [schema, setSchema] = useState<SettingsFieldDescriptor[] | null>(null);
  useEffect(() => {
    if (!field) return;
    let cancelled = false;
    void getSettingsSchema().then((s) => {
      if (!cancelled) setSchema(s);
    });
    return () => {
      cancelled = true;
    };
  }, [field]);
  const route = resolveSettingsRoute(tab, field, cityhall, schema);
  return route ? <Navigate to={`/settings/${route}${location.search}`} replace /> : children;
}
