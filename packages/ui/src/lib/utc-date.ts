const MONTHS = [
  'January',
  'February',
  'March',
  'April',
  'May',
  'June',
  'July',
  'August',
  'September',
  'October',
  'November',
  'December',
];

// "<Month> <day>[, <year>] at HH:mm UTC". Not followed by an offset or word
// character, so `UTC+2` and `UTC2` are left alone. Sentence punctuation such
// as `UTC:` is fine, but `UTC:30` is not.
const UTC_DATE_PATTERN = new RegExp(
  `\\b(${MONTHS.join('|')})\\s+(\\d{1,2})(?:,?\\s+(\\d{4}))?\\s+at\\s+(\\d{1,2}):(\\d{2})\\s+UTC(?!\\s*[+−-]\\d|\\w|:[\\w+\\-−])`,
  'g'
);

/** Start offset of each source field in the searched text. */
export interface FieldOffsets {
  month: number;
  day: number;
  year?: number;
  hour: number;
  minute: number;
  zone: number;
}

export interface UtcDateMatch {
  start: number;
  end: number;
  /** 0-based month index. */
  month: number;
  day: number;
  year?: number;
  hour: number;
  minute: number;
  offsets: FieldOffsets;
}

/** A piece of localized output and the source field it replaces. */
export interface LocalPart {
  field: boolean;
  text: string;
  /** Offset, in the searched text, of the field this part derives from. */
  offset: number;
}

export interface FormatOptions {
  locale?: string | string[];
  timeZone?: string;
}

/** Find "December 6 at 01:55 UTC" style mentions in plain text. */
export function findUtcDateMatches(text: string): UtcDateMatch[] {
  const matches: UtcDateMatch[] = [];
  for (const m of text.matchAll(UTC_DATE_PATTERN)) {
    const base = m.index;
    const end = base + m[0].length;
    const rangeAfter =
      /^\s*(?:[-–—]|to\b|through\b|until\b)\s*(?:\d{1,2}(?::\d{2}|\s*[ap]m\b)|\d{4}-\d{2}-\d{2}|(?:January|February|March|April|May|June|July|August|September|October|November|December)\s+\d{1,2}(?:,?\s+\d{4})?\s+at\s+\d{1,2}:\d{2})/i;
    const rangeBefore =
      /\d{1,2}:\d{2}(?:\s+UTC)?\s*(?:[-–—]|\bto|\bthrough|\buntil)\s*$/i;
    if (
      rangeAfter.test(text.slice(end)) ||
      rangeBefore.test(text.slice(0, base))
    )
      continue;
    // A weekday outside the match could become incorrect after a date rollover.
    if (
      /\b(?:Sun(?:day)?|Mon(?:day)?|Tue(?:s(?:day)?)?|Wed(?:nesday)?|Thu(?:rs(?:day)?)?|Fri(?:day)?|Sat(?:urday)?)\.?[,]?\s+$/i.test(
        text.slice(0, base)
      )
    )
      continue;
    const day = m[0].indexOf(m[2], m[1].length);
    const year =
      m[3] === undefined ? undefined : m[0].indexOf(m[3], day + m[2].length);
    const hour = m[0].indexOf(m[4], m[0].indexOf('at', day + m[2].length) + 2);
    matches.push({
      start: base,
      end: base + m[0].length,
      month: MONTHS.indexOf(m[1]),
      day: Number(m[2]),
      year: m[3] === undefined ? undefined : Number(m[3]),
      hour: Number(m[4]),
      minute: Number(m[5]),
      offsets: {
        month: base,
        day: base + day,
        year: year === undefined ? undefined : base + year,
        hour: base + hour,
        minute: base + hour + m[4].length + 1,
        zone: base + m[0].length - 3,
      },
    });
  }
  return matches;
}

/** The UTC instant for the fields, or null if they are not a real date. */
function toInstant(
  year: number,
  month: number,
  day: number,
  hour: number,
  minute: number
): number | null {
  if (hour > 23 || minute > 59) return null;
  const date = new Date(0);
  date.setUTCFullYear(year, month, day);
  date.setUTCHours(hour, minute, 0, 0);
  if (
    date.getUTCFullYear() !== year ||
    date.getUTCMonth() !== month ||
    date.getUTCDate() !== day
  ) {
    return null;
  }
  return date.getTime();
}

/** Pick the year whose occurrence is nearest the anchor (±4 covers Feb 29). */
export function resolveYear(
  match: Pick<UtcDateMatch, 'month' | 'day' | 'hour' | 'minute'>,
  anchorMs: number
): number | null {
  const anchorYear = new Date(anchorMs).getUTCFullYear();
  let best: { year: number; distance: number } | null = null;
  for (let year = anchorYear - 4; year <= anchorYear + 4; year++) {
    const instant = toInstant(
      year,
      match.month,
      match.day,
      match.hour,
      match.minute
    );
    if (instant === null) continue;
    const distance = Math.abs(instant - anchorMs);
    if (!best || distance < best.distance) best = { year, distance };
  }
  return best?.year ?? null;
}

/**
 * Localize a match into parts in the reader's timezone and locale, each tied
 * to the source field it came from so callers can keep that field's inline
 * formatting. Null when it cannot be converted safely (invalid date, yearless
 * without an anchor, no timezone).
 */
export function localizeMatch(
  match: UtcDateMatch,
  anchorMs: number | null,
  { locale, timeZone }: FormatOptions = {}
): LocalPart[] | null {
  let year = match.year;
  if (year === undefined) {
    if (anchorMs === null || !Number.isFinite(anchorMs)) return null;
    const resolved = resolveYear(match, anchorMs);
    if (resolved === null) return null;
    year = resolved;
  }
  const instant = toInstant(
    year,
    match.month,
    match.day,
    match.hour,
    match.minute
  );
  if (instant === null) return null;

  try {
    const zone =
      timeZone ?? new Intl.DateTimeFormat().resolvedOptions().timeZone;
    if (!zone) return null;
    const parts = new Intl.DateTimeFormat(locale, {
      month: 'long',
      day: 'numeric',
      year: match.year === undefined ? undefined : 'numeric',
      hour: 'numeric',
      minute: '2-digit',
      timeZoneName: 'short',
      timeZone: zone,
    }).formatToParts(instant);

    const { offsets } = match;
    const sourceOf: Record<string, number | undefined> = {
      month: offsets.month,
      day: offsets.day,
      year: offsets.year,
      relatedYear: offsets.year,
      yearName: offsets.year,
      hour: offsets.hour,
      minute: offsets.minute,
      dayPeriod: offsets.minute,
      timeZoneName: offsets.zone,
    };
    // Separators take the field before them; leading ones the field after.
    const ends = new Map<number, number>([
      [offsets.month, offsets.month + MONTHS[match.month].length - 1],
      [offsets.day, offsets.day + match.day.toString().length - 1],
      [offsets.hour, offsets.minute - 2],
      [offsets.minute, offsets.minute + 1],
      [offsets.zone, offsets.zone + 2],
    ]);
    if (offsets.year !== undefined) ends.set(offsets.year, offsets.year + 3);
    let previousEnd = -1;
    const result: LocalPart[] = [];
    for (const part of parts) {
      result.push({
        field: sourceOf[part.type] !== undefined,
        text: part.value,
        offset:
          sourceOf[part.type] ??
          (previousEnd < 0 ? -1 : Math.min(match.end - 1, previousEnd + 1)),
      });
      const start = sourceOf[part.type];
      if (start !== undefined) previousEnd = ends.get(start) ?? start;
    }
    const first = result.find((p) => p.offset !== -1)?.offset ?? offsets.month;
    for (const p of result) if (p.offset === -1) p.offset = first;
    return result;
  } catch {
    return null;
  }
}

/** Format a match in the reader's timezone and locale, or null. */
export function formatLocal(
  match: UtcDateMatch,
  anchorMs: number | null,
  options?: FormatOptions
): string | null {
  const parts = localizeMatch(match, anchorMs, options);
  return parts && parts.map((p) => p.text).join('');
}

/** Replace every convertible mention in `text`; returns `text` if none. */
export function convertUtcDates(
  text: string,
  anchorMs: number | null,
  options?: FormatOptions
): string {
  let result = text;
  const matches = findUtcDateMatches(text);
  for (let i = matches.length - 1; i >= 0; i--) {
    const m = matches[i];
    const local = formatLocal(m, anchorMs, options);
    if (local === null) continue;
    result = result.slice(0, m.start) + local + result.slice(m.end);
  }
  return result;
}
