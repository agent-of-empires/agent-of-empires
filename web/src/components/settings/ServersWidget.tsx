import { useContext, useRef, useState } from "react";

import {
  addressLabel,
  addServer,
  readOwnName,
  readServers,
  removeServer,
  type SavedServer,
  type ServerSave,
} from "../../lib/servers";
import { SettingsPageContext } from "../../lib/settingRow";
import { BUTTON_DANGER_GHOST_SM, BUTTON_SECONDARY_SM, ROWS } from "../../lib/surfaces";
import { AddServerDialog } from "../AddServerDialog";
import type { CustomWidgetProps } from "./customWidgets";
import { rowGroupProps } from "./rowLabel";

/** The servers the sidebar's switcher lists: this one's name, and the others' names and addresses. */
export function ServersWidget({ value, values, save, row }: CustomWidgetProps) {
  const ownName = readOwnName(values?.server_name);
  const others = readServers(value);
  const { onSaveFailed } = useContext(SettingsPageContext);
  const [dialog, setDialog] = useState<"add" | "own" | null>(null);
  const addRef = useRef<HTMLButtonElement>(null);
  const openerRef = useRef<HTMLElement | null>(null);
  const saveList = async (servers: string[]) => !!(await save(servers));
  const saveOwnName = async (name: string) => !!(await save(name, "server_name"));
  const open = (kind: "add" | "own", button: HTMLElement) => {
    openerRef.current = button;
    setDialog(kind);
  };
  const removable = (server: SavedServer, remove: () => Promise<ServerSave>) => (
    <li key={`${server.name}=${server.address}`} className="flex min-h-11 items-center gap-3">
      <span className="min-w-0 flex-1">
        <span className="block truncate text-[15px] md:text-sm text-text-primary">{server.name}</span>
        <span className="block truncate text-meta text-text-secondary">{addressLabel(server.address)}</span>
      </span>
      <button
        type="button"
        aria-label={`Remove ${server.name}`}
        className={BUTTON_DANGER_GHOST_SM}
        onClick={() => {
          void remove().then((saved) => saved === true || onSaveFailed?.());
          addRef.current?.focus();
        }}
      >
        Remove
      </button>
    </li>
  );
  return (
    <div {...rowGroupProps(row)} className="space-y-3">
      {(ownName || others.length > 0) && (
        <ul className={ROWS}>
          {ownName && removable({ name: ownName, address: window.location.origin }, () => saveOwnName(""))}
          {others.map((s) => removable(s, () => removeServer(s, saveList)))}
        </ul>
      )}
      <div className="flex flex-wrap gap-2">
        <button
          ref={addRef}
          type="button"
          className={BUTTON_SECONDARY_SM}
          onClick={(e) => open("add", e.currentTarget)}
        >
          Add server
        </button>
        {!ownName && (
          <button type="button" className={BUTTON_SECONDARY_SM} onClick={(e) => open("own", e.currentTarget)}>
            Name this server
          </button>
        )}
      </div>
      {dialog && (
        <AddServerDialog
          own={dialog === "own"}
          onSave={(server) => (dialog === "own" ? saveOwnName(server.name) : addServer(server, saveList))}
          onClose={() => {
            // A name, saved or refused, takes the button that opened the form away.
            if (!openerRef.current?.isConnected) openerRef.current = addRef.current;
            setDialog(null);
          }}
          returnFocusTo={openerRef}
        />
      )}
    </div>
  );
}
