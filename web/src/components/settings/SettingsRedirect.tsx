import { useEffect, useState, type ReactNode } from "react";
import { Navigate, useLocation, useSearchParams } from "react-router-dom";
import { getSettingsSchema, onSettingsSchemaLoaded } from "../../lib/api";
import type { SettingsFieldDescriptor } from "../../lib/types";
import { resolveSettingsRoute } from "./settingsRoutes";

/** Renders `children` on a Settings URL that is already right; otherwise replaces it with the page that
 *  shows it: an earlier tab's id, or a `?field=` another page now holds. Query keys are kept. */
export function SettingsRedirect({
  tab,
  plugin = null,
  cityhall,
  children,
}: {
  tab: string | null;
  /** The plugin whose page the URL names. */
  plugin?: string | null;
  cityhall: boolean;
  children: ReactNode;
}) {
  const location = useLocation();
  const [searchParams] = useSearchParams();
  const field = searchParams.get("field");
  // The schema says which page holds a field. The fetch is cached and shared with SettingsView, whose Retry
  // reaches this component through the load listener after a failed first fetch.
  const [schema, setSchema] = useState<SettingsFieldDescriptor[] | null>(null);
  useEffect(() => {
    if (!field) return;
    let cancelled = false;
    const take = (s: SettingsFieldDescriptor[] | null) => {
      if (!cancelled && s) setSchema(s);
    };
    const unsubscribe = onSettingsSchemaLoaded(take);
    void getSettingsSchema().then(take);
    return () => {
      cancelled = true;
      unsubscribe();
    };
  }, [field]);
  const route = resolveSettingsRoute(tab, field, cityhall, schema, plugin);
  const [rendered, setRendered] = useState(false);
  if (!route && !rendered) setRendered(true);
  const redirect = route && <Navigate to={`${route}${location.search}`} replace />;
  // Before the page has rendered, the redirect replaces it, so an earlier tab's id never draws. After, the
  // children keep the same position in both branches, so React keeps them mounted.
  if (redirect && !rendered) return redirect;
  return (
    <>
      {redirect || null}
      {children}
    </>
  );
}
