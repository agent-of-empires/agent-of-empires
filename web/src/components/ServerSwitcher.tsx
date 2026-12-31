import { useEffect, useId, useRef, useState, type ComponentProps } from "react";
import { ChevronsUpDown, Plus, Settings2 } from "lucide-react";

import { useMediaQuery } from "../hooks/useMediaQuery";
import { addressLabel, addServer, hostOf, type ServerList } from "../lib/servers";
import { phoneApp, tellAppOfSettings, usePhoneAppServerName } from "../lib/phoneApp";
import { AddServerDialog } from "./AddServerDialog";
import { ContextMenu, DropdownMenu, MenuHeading, MenuItem, MenuSeparator } from "./ContextMenu";
import { moveMenuFocus } from "./menuFocus";
import { useContextMenu } from "./useContextMenu";

const TITLE = "Switch server";

export function Initial({ name, className }: { name: string; className: string }) {
  return (
    <span
      aria-hidden
      className={`inline-flex shrink-0 items-center justify-center rounded-md bg-surface-700 font-semibold text-text-primary ${className}`}
    >
      {[...name][0]?.toUpperCase()}
    </span>
  );
}

const SLOT = "min-w-0 flex-1 max-md:-order-1 max-md:basis-full";

function SwitcherButton({ name, ...button }: { name: string } & ComponentProps<"button">) {
  return (
    <button
      type="button"
      aria-label={`${name}, ${TITLE.toLowerCase()}`}
      title={name}
      className={`flex w-full items-center gap-2 h-8 max-md:h-11 px-1.5 max-md:px-2 rounded-md max-md:rounded-xl text-[15px] md:text-body font-medium text-text-primary hover:bg-surface-800 cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500 ${
        button["aria-expanded"] ? "bg-surface-800" : ""
      }`}
      {...button}
    >
      <Initial name={name} className="size-5 text-[11px] max-md:size-7 max-md:text-[13px]" />
      <span className="truncate">{name}</span>
      <ChevronsUpDown className="ml-auto size-3.5 shrink-0 text-text-dim" strokeWidth={1.75} aria-hidden />
    </button>
  );
}

interface Props {
  servers: ServerList;
  /** Opens the list in Settings; omitted where it can't be changed. */
  onManage?: () => void;
}

/** The sidebar's account-style switcher: names the server this page is from, and opens another one's own dashboard. */
export function ServerSwitcher(props: Props) {
  const appName = usePhoneAppServerName();
  return appName === undefined ? <BrowserSwitcher {...props} /> : <AppSwitcher name={appName} />;
}

/** The phone app draws the list itself. */
function AppSwitcher({ name }: { name: string }) {
  useEffect(() => {
    phoneApp()?.hasSwitcher();
    tellAppOfSettings();
  }, []);
  return (
    <div className={SLOT}>
      <SwitcherButton name={name} aria-haspopup="dialog" onClick={() => phoneApp()?.openServers()} />
    </div>
  );
}

function BrowserSwitcher({ servers, onManage }: Props) {
  const wide = useMediaQuery("(min-width: 768px)");
  const { menu, menuRef, openMenu, closeMenu } = useContextMenu<{ x: number; y: number }>();
  const [adding, setAdding] = useState(false);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const reasonId = useId();
  const { origin: here, hostname } = window.location;
  const own = { name: servers.ownName || hostOf(here), address: here };
  const shown = [own, ...servers.others.filter((s) => s.address !== here)];
  // Add server refuses another port of the page's host name, but the page can have been at another name then.
  const sharesSignIn = (address: string) => address !== here && new URL(address).hostname === hostname;
  // Nothing to switch to, and nothing to add.
  if (shown.length === 1 && !onManage) return null;

  const items = (
    <>
      {shown.map((s) => (
        <MenuItem
          key={s.address}
          role="menuitemradio"
          checked={s === own}
          icon={<Initial name={s.name} className="!size-7 text-[13px]" />}
          detail={s === own && !servers.ownName ? "This server" : addressLabel(s.address)}
          href={s === own ? undefined : s.address}
          disabledBy={sharesSignIn(s.address) ? reasonId : undefined}
          onClick={() => {
            closeMenu();
            // A link opened in another tab leaves this page here.
            triggerRef.current?.focus();
          }}
        >
          {s.name}
        </MenuItem>
      ))}
      {shown.some((s) => sharesSignIn(s.address)) && (
        <div id={reasonId} className="px-3 pt-1 pb-1.5 text-[12px] md:text-meta text-text-muted wrap-anywhere">
          Other servers at {hostname} can't open from here: signing in there can sign you out of this one. Open this
          dashboard at another of its addresses first.
        </div>
      )}
      {onManage && (
        <>
          <MenuSeparator />
          <MenuItem
            role="menuitem"
            icon={<Plus strokeWidth={1.6} />}
            onClick={() => {
              closeMenu();
              setAdding(true);
            }}
          >
            Add server
          </MenuItem>
          {(servers.ownName || servers.others.length > 0) && (
            <MenuItem
              role="menuitem"
              icon={<Settings2 strokeWidth={1.6} />}
              onClick={() => {
                closeMenu();
                onManage();
              }}
            >
              Manage servers
            </MenuItem>
          )}
        </>
      )}
    </>
  );

  return (
    <div className={SLOT}>
      <SwitcherButton
        ref={triggerRef}
        name={own.name}
        aria-haspopup="menu"
        aria-expanded={!!menu}
        onClick={() => (menu ? closeMenu() : openMenu({ x: 0, y: 0 }))}
      />
      {menu && wide && (
        // Against the sidebar's footer, so it is as wide as the sidebar and never under the page.
        <DropdownMenu
          menuRef={menuRef}
          label={TITLE}
          initialFocus="checked"
          className="absolute inset-x-2 bottom-full z-50 max-w-80 max-h-[70vh]"
          onKeyDown={(e) => {
            if (e.key !== "Escape") return moveMenuFocus(e);
            e.preventDefault();
            closeMenu();
            triggerRef.current?.focus();
          }}
        >
          <MenuHeading decorative>{TITLE}</MenuHeading>
          {items}
        </DropdownMenu>
      )}
      {menu && !wide && (
        <ContextMenu
          menu={menu}
          menuRef={menuRef}
          testId="server-sheet"
          sheetOnMobile
          label={TITLE}
          heading={<span className="text-[17px] font-semibold text-text-primary">{TITLE}</span>}
          onClose={closeMenu}
          returnFocusTo={triggerRef}
        >
          {items}
        </ContextMenu>
      )}
      {adding && <AddServerDialog onSave={addServer} onClose={() => setAdding(false)} returnFocusTo={triggerRef} />}
    </div>
  );
}
