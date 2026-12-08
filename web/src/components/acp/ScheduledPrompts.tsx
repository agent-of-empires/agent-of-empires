import { useRef, useState } from "react";
import { ChevronDown } from "lucide-react";
import { BUTTON_GHOST_SM, BUTTON_PRIMARY_SM, INPUT, MENU, MENU_ITEM } from "../../lib/surfaces";

import type { useScheduledPrompts } from "./useScheduledPrompts";
import { TRANSCRIPT_COLUMN } from "./transcriptColumn";

const presets = [
  { minutes: 15, label: "15 min" },
  { minutes: 30, label: "30 min" },
  { minutes: 60, label: "1 hour" },
  { minutes: 120, label: "2 hours" },
];

function localDateTime(value: string | null): string {
  if (!value) return "";
  const date = new Date(value);
  return new Date(date.getTime() - date.getTimezoneOffset() * 60_000).toISOString().slice(0, 16);
}

function formatTime(date: Date): string {
  return date.toLocaleString(undefined, { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
}

export function SendLaterMenu({
  disabled,
  pending,
  save,
  attachments,
}: {
  disabled: boolean;
  pending: boolean;
  save: (dueAt: string | null) => Promise<boolean>;
  attachments: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [custom, setCustom] = useState(false);
  const [when, setWhen] = useState("");
  const [openedAt, setOpenedAt] = useState(0);
  const trigger = useRef<HTMLButtonElement>(null);

  function close() {
    setOpen(false);
    setCustom(false);
    trigger.current?.focus();
  }

  async function submit(dueAt: string | null) {
    if (await save(dueAt)) close();
  }

  return (
    <div
      className="relative"
      onBlur={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget)) {
          setOpen(false);
          setCustom(false);
        }
      }}
      onKeyDown={(event) => {
        if (event.key === "Escape" && open) {
          event.stopPropagation();
          close();
        }
      }}
    >
      <button
        ref={trigger}
        type="button"
        className={`${BUTTON_GHOST_SM} min-w-8 !px-1.5 max-md:min-w-11`}
        disabled={disabled || pending}
        aria-label="Send options"
        aria-expanded={open && !disabled}
        title={attachments ? "Send later is available for text messages" : "Send options"}
        onClick={() => {
          if (open) close();
          else {
            setOpenedAt(Date.now());
            setOpen(true);
          }
        }}
      >
        <ChevronDown className="size-4" />
      </button>
      {open && !disabled && (
        <div className={`${MENU} absolute bottom-full right-0 z-30 mb-2 w-64`} role="group" aria-label="Send later">
          <button type="button" className={MENU_ITEM} disabled={pending} onClick={() => void submit(null)}>
            Hold for later
          </button>
          {presets.map(({ minutes, label }) => (
            <button
              key={minutes}
              className={MENU_ITEM}
              type="button"
              disabled={pending}
              onClick={() => void submit(new Date(openedAt + minutes * 60_000).toISOString())}
            >
              <span>In {label}</span>
              <span className="ml-auto text-xs text-text-dim">{formatTime(new Date(openedAt + minutes * 60_000))}</span>
            </button>
          ))}
          <button type="button" className={MENU_ITEM} disabled={pending} onClick={() => setCustom(!custom)}>
            Pick a time…
          </button>
          {custom && (
            <div className="grid gap-2 px-3 py-2">
              <input
                type="datetime-local"
                className={INPUT}
                aria-label="Send date and time"
                value={when}
                onChange={(event) => setWhen(event.target.value)}
              />
              <button
                type="button"
                className={BUTTON_PRIMARY_SM}
                disabled={pending || !(new Date(when).getTime() > openedAt)}
                onClick={() => void submit(new Date(when).toISOString())}
              >
                Schedule message
              </button>
            </div>
          )}
        </div>
      )}
    </div>
  );
}

export function ScheduledPromptRows({
  prompts,
  readAt,
  pending,
  error,
  update,
  turnActive,
  readOnly,
}: ReturnType<typeof useScheduledPrompts> & { turnActive: boolean; readOnly: boolean }) {
  const [edit, setEdit] = useState<{ id: string; text: string; when: string }>();
  if (!error && prompts.length === 0) return null;
  return (
    <div className={TRANSCRIPT_COLUMN}>
      {error && (
        <p role="alert" className="px-3 py-1 text-xs text-status-error">
          {error}
        </p>
      )}
      {prompts.length > 0 && (
        <ul
          aria-label="Held and scheduled messages"
          className="mb-2 divide-y divide-surface-700 rounded-lg border border-surface-700 bg-surface-850"
        >
          {prompts.map((prompt) => {
            const date = prompt.due_at ? new Date(prompt.due_at) : null;
            const status = prompt.delivery_started
              ? "Delivery unconfirmed"
              : !date
                ? "Held for later"
                : date.getTime() > readAt
                  ? `Scheduled for ${formatTime(date)}`
                  : turnActive
                    ? "Due · waiting for current turn"
                    : "Due · waiting for session";
            return (
              <li key={prompt.id} className="px-3 py-2">
                <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                  <span className="text-xs font-medium text-brand-400">{status}</span>
                  <span className="min-w-0 flex-1 truncate text-xs text-text-secondary" title={prompt.text}>
                    {prompt.text}
                  </span>
                  {!readOnly && (
                    <div className="flex flex-wrap items-center gap-1">
                      <button
                        type="button"
                        className={BUTTON_GHOST_SM}
                        disabled={pending}
                        title={prompt.delivery_started ? "Check the conversation before retrying delivery" : undefined}
                        onClick={() => void update({ action: "send_now", id: prompt.id })}
                      >
                        {prompt.delivery_started ? "Retry send" : "Send now"}
                      </button>
                      {!prompt.delivery_started && (
                        <button
                          type="button"
                          className={BUTTON_GHOST_SM}
                          disabled={pending}
                          onClick={() =>
                            setEdit({ id: prompt.id, text: prompt.text, when: localDateTime(prompt.due_at) })
                          }
                        >
                          Edit or reschedule
                        </button>
                      )}
                      <button
                        type="button"
                        className={BUTTON_GHOST_SM}
                        disabled={pending}
                        onClick={() => void update({ action: "cancel", id: prompt.id })}
                      >
                        Cancel
                      </button>
                    </div>
                  )}
                </div>
                {edit?.id === prompt.id && !readOnly && !prompt.delivery_started && (
                  <div className="mt-2 grid gap-2">
                    <textarea
                      className={INPUT}
                      aria-label="Saved message"
                      value={edit.text}
                      onChange={(event) => setEdit({ ...edit, text: event.target.value })}
                    />
                    <input
                      type="datetime-local"
                      className={INPUT}
                      aria-label="Send date and time"
                      value={edit.when}
                      onChange={(event) => setEdit({ ...edit, when: event.target.value })}
                    />
                    <span className="text-xs text-text-dim">Leave the time blank to hold the message.</span>
                    <div className="flex items-center gap-2">
                      <button
                        type="button"
                        className={BUTTON_PRIMARY_SM}
                        disabled={pending || !edit.text.trim()}
                        onClick={async () => {
                          const due_at =
                            edit.when === localDateTime(prompt.due_at)
                              ? prompt.due_at
                              : edit.when
                                ? new Date(edit.when).toISOString()
                                : null;
                          if (await update({ action: "edit", id: prompt.id, text: edit.text, due_at }))
                            setEdit(undefined);
                        }}
                      >
                        Save changes
                      </button>
                      <button type="button" className={BUTTON_GHOST_SM} onClick={() => setEdit(undefined)}>
                        Close
                      </button>
                    </div>
                  </div>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}
