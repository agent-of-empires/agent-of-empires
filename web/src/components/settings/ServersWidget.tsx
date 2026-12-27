import { useRef, useState } from "react";

import { hostOf, readServers, storeServers } from "../../lib/servers";
import { BUTTON_DANGER_GHOST_SM, BUTTON_SECONDARY_SM, ROWS } from "../../lib/surfaces";
import { AddServerDialog } from "../AddServerDialog";
import type { CustomWidgetProps } from "./customWidgets";
import { rowGroupProps } from "./rowLabel";

/** The servers the sidebar's switcher lists: their names and addresses. */
export function ServersWidget({ value, save, row }: CustomWidgetProps) {
  const servers = readServers(value);
  const [dialog, setDialog] = useState<"add" | "own" | null>(null);
  const addRef = useRef<HTMLButtonElement>(null);
  const named = servers.some((s) => s.address === window.location.origin);
  return (
    <div {...rowGroupProps(row)} className="space-y-3">
      {servers.length > 0 && (
        <ul className={ROWS}>
          {servers.map((s) => (
            <li key={s.address} className="flex min-h-11 items-center gap-3">
              <span className="min-w-0 flex-1">
                <span className="block truncate text-[15px] md:text-sm text-text-primary">{s.name}</span>
                <span className="block truncate text-meta text-text-secondary">{hostOf(s.address)}</span>
              </span>
              <button
                type="button"
                aria-label={`Remove ${s.name}`}
                className={BUTTON_DANGER_GHOST_SM}
                onClick={() => {
                  void save(storeServers(servers.filter((o) => o !== s)));
                  addRef.current?.focus();
                }}
              >
                Remove
              </button>
            </li>
          ))}
        </ul>
      )}
      <div className="flex flex-wrap gap-2">
        <button ref={addRef} type="button" className={BUTTON_SECONDARY_SM} onClick={() => setDialog("add")}>
          Add server
        </button>
        {!named && (
          <button type="button" className={BUTTON_SECONDARY_SM} onClick={() => setDialog("own")}>
            Name this server
          </button>
        )}
      </div>
      {dialog && (
        <AddServerDialog
          servers={servers}
          own={dialog === "own"}
          onAdd={async (server) => !!(await save(storeServers([...servers, server])))}
          onClose={() => setDialog(null)}
          returnFocusTo={addRef}
        />
      )}
    </div>
  );
}
