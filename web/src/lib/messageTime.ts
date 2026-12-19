// Message times for the structured view: the local time a message was sent, with the date when it
// isn't today, in the viewer's own zone and locale. Mirrors `src/tui/message_time.rs`.

// Building a formatter costs far more than using one, and a long transcript formats every message.
const formatters = new Map<string, Intl.DateTimeFormat>();

function formatter(locale: string | undefined, options: Intl.DateTimeFormatOptions): Intl.DateTimeFormat {
  const key = JSON.stringify([locale, options]);
  let cached = formatters.get(key);
  if (!cached) {
    cached = new Intl.DateTimeFormat(locale, options);
    formatters.set(key, cached);
  }
  return cached;
}

/** The calendar day of `at` in `timeZone`, read back as Gregorian numbers whatever the locale. */
function dayOf(at: Date, timeZone?: string): { year: string; key: string } {
  const parts = formatter("en-US-u-ca-gregory-nu-latn", {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    timeZone,
  }).formatToParts(at);
  const part = (type: string) => parts.find((p) => p.type === type)?.value ?? "";
  return { year: part("year"), key: `${part("year")}-${part("month")}-${part("day")}` };
}

/** `2:05 PM` today, `Dec 3, 2:05 PM` this year, `Dec 3, 2025, 2:05 PM` before. */
export function messageTimeLabel(at: Date, now: Date, locale?: string, timeZone?: string): string {
  const time: Intl.DateTimeFormatOptions = { hour: "numeric", minute: "2-digit", timeZone };
  const [day, today] = [dayOf(at, timeZone), dayOf(now, timeZone)];
  if (day.key === today.key) return formatter(locale, time).format(at);
  const year = day.year === today.year ? {} : { year: "numeric" as const };
  return formatter(locale, { month: "short", day: "numeric", ...year, ...time }).format(at);
}

/** The full date and time, for the hover. */
export function messageTimeFull(at: Date, locale?: string, timeZone?: string): string {
  return formatter(locale, { dateStyle: "full", timeStyle: "long", timeZone }).format(at);
}
