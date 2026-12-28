import { useContext, useRef, useState } from "react";

import { phoneApp } from "../../lib/phoneApp";
import {
  addressLabel,
  addServer,
  nameServer,
  readOwnName,
  readServers,
  removeServer,
  type SavedServer,
  type ServerSave,
} from "../../lib/servers";
import { SettingsPageContext } from "../../lib/settingRow";
import { REJECTED_ERROR } from "../../lib/settingsStore";
import { BUTTON_DANGER_GHOST_SM, BUTTON_SECONDARY_SM, ROWS } from "../../lib/surfaces";
import { AddServerDialog } from "../AddServerDialog";
import type { CustomWidgetProps } from "./customWidgets";
import { rowGroupProps } from "./rowLabel";

/** The servers the sidebar's switcher lists: this one's name, and the others' names and addresses. */
export function ServersWidget({ value, values, row }: CustomWidgetProps) {
  const ownName = readOwnName(values?.server_name);
  const others = readServers(value);
  const { readOnly, trackSave } = useContext(SettingsPageContext);
  const [dialog, setDialog] = useState<"add" | "own" | null>(null);
  const addRef = useRef<HTMLButtonElement>(null);
  const openerRef = useRef<HTMLElement | null>(null);
  const saveForm = async (save: Promise<ServerSave>) => {
    // The form shows its own error.
    void trackSave(() => save.then(() => null));
    const saved = await save;
    // A name that is or may be saved takes the button that opened the form away.
    if (saved && dialog === "own") openerRef.current = addRef.current;
    return saved;
  };
  const remove = (save: () => Promise<ServerSave>) =>
    trackSave(() => save().then((saved) => (saved === true ? null : saved || REJECTED_ERROR)));
  const open = (kind: "add" | "own", button: HTMLElement) => {
    openerRef.current = button;
    setDialog(kind);
  };
  const removable = (server: SavedServer, onRemove: () => unknown) => (
    <li key={`${server.name}=${server.address}`} className="flex min-h-11 items-center gap-3">
      <span className="min-w-0 flex-1">
        <span className="block truncate text-[15px] md:text-sm text-text-primary">{server.name}</span>
        <span className="block truncate text-meta text-text-secondary">{addressLabel(server.address)}</span>
      </span>
      {!readOnly && (
        <button
          type="button"
          aria-label={`Remove ${server.name}`}
          className={BUTTON_DANGER_GHOST_SM}
          onClick={() => {
            onRemove();
            addRef.current?.focus();
          }}
        >
          Remove
        </button>
      )}
    </li>
  );
  return (
    <div {...rowGroupProps(row)} className="space-y-3">
      {phoneApp() && (
        <p className="text-meta text-text-secondary">These are for browsers. This app keeps its own list of servers.</p>
      )}
      {(ownName || others.length > 0) && (
        <ul className={ROWS}>
          {ownName && removable({ name: ownName, address: window.location.origin }, () => remove(() => nameServer("")))}
          {others.map((s) => removable(s, () => remove(() => removeServer(s))))}
        </ul>
      )}
      {!readOnly && (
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
      )}
      {dialog && (
        <AddServerDialog
          own={dialog === "own"}
          onSave={(server) => saveForm(dialog === "own" ? nameServer(server.name) : addServer(server))}
          onClose={() => {
            // A name read meanwhile takes the button that opened the form away.
            if (!openerRef.current?.isConnected) openerRef.current = addRef.current;
            setDialog(null);
          }}
          returnFocusTo={openerRef}
        />
      )}
    </div>
  );
}
