import { describe, expect, it } from 'vitest';
import {
  convertUtcDates,
  findUtcDateMatches,
  resolveYear,
} from '@vibe/ui/lib/utc-date';

const LA = { locale: 'en-US', timeZone: 'America/Los_Angeles' };
const UTC = { locale: 'en-US', timeZone: 'UTC' };
const TOKYO = { locale: 'en-US', timeZone: 'Asia/Tokyo' };

const convert = (
  text: string,
  options = LA,
  anchor: string | null = null
): string =>
  convertUtcDates(text, anchor === null ? null : Date.parse(anchor), options);

describe('explicit-year dates', () => {
  const text = 'December 6, 2026 at 01:55 UTC';

  it('rolls back a day in Los Angeles', () => {
    const out = convert(text, LA);
    expect(out).toContain('December 5, 2026');
    expect(out).toMatch(/5:55\s?PM/);
  });

  it('keeps the date in UTC', () => {
    const out = convert(text, UTC);
    expect(out).toContain('December 6, 2026');
    expect(out).toMatch(/1:55\s?AM/);
  });

  it('rolls forward in Tokyo', () => {
    const out = convert(text, TOKYO);
    expect(out).toContain('December 6, 2026');
    expect(out).toMatch(/10:55\s?AM/);
  });

  it('follows the locale', () => {
    const out = convert(text, { locale: 'de-DE', timeZone: 'UTC' });
    expect(out).toContain('6. Dezember 2026');
    expect(out).toContain('01:55');
  });

  it('accepts a year without a comma', () => {
    expect(convert('December 6 2026 at 01:55 UTC', LA)).toContain(
      'December 5, 2026'
    );
  });
});

describe('findUtcDateMatches', () => {
  it('reports offsets, several matches and the year', () => {
    const text = 'a December 6 at 01:55 UTC b July 4, 2026 at 9:05 UTC.';
    const matches = findUtcDateMatches(text);
    expect(matches).toHaveLength(2);
    expect(text.slice(matches[0].start, matches[0].end)).toBe(
      'December 6 at 01:55 UTC'
    );
    expect(text.slice(matches[1].start, matches[1].end)).toBe(
      'July 4, 2026 at 9:05 UTC'
    );
    expect(matches[0]).toMatchObject({ month: 11, day: 6, year: undefined });
    expect(matches[1]).toMatchObject({ month: 6, day: 4, year: 2026 });
  });

  it('converts each date independently', () => {
    const out = convert(
      'December 6, 2026 at 01:55 UTC and July 4, 2026 at 01:55 UTC'
    );
    expect(out).toContain('December 5, 2026');
    expect(out).toContain('July 3, 2026');
    expect(out).not.toContain('UTC');
  });
});

describe('left unchanged', () => {
  it.each([
    'December 6, 2026 at 01:55 PST',
    'December 6, 2026 at 01:55 EST',
    'December 6, 2026 at 01:55 +02:00',
    'December 6, 2026 at 01:55 UTC+2',
    'at 01:55 UTC',
    '01:55 UTC',
    '2026-12-06T01:55:00Z',
    'December 6 01:55 to 03:00 UTC',
    'Decembre 6, 2026 at 01:55 UTC',
  ])('%s', (text) => {
    expect(convert(text, LA, '2026-12-06T00:00:00Z')).toBe(text);
  });
});

describe('daylight saving and invalid input', () => {
  it('uses the summer offset in July', () => {
    const out = convert('July 4, 2026 at 01:55 UTC', LA);
    expect(out).toContain('July 3, 2026');
    expect(out).toMatch(/6:55\s?PM/);
  });

  it('switches offsets across the March 2026 change', () => {
    // US clocks change 2026-03-08 10:00 UTC.
    expect(convert('March 8, 2026 at 09:59 UTC', LA)).toMatch(/1:59\s?AM/);
    expect(convert('March 8, 2026 at 10:00 UTC', LA)).toMatch(/3:00\s?AM/);
  });

  it('switches offsets across the November 2026 change', () => {
    // US clocks change 2026-11-01 09:00 UTC.
    expect(convert('November 1, 2026 at 08:59 UTC', LA)).toMatch(/1:59\s?AM/);
    expect(convert('November 1, 2026 at 09:00 UTC', LA)).toMatch(/1:00\s?AM/);
  });

  it.each([
    'December 6, 2026 at 01:55 UTC +02:00',
    'December 6, 2026 at 01:55 UTC to 03:00 UTC',
    'Sunday, December 6, 2026 at 01:55 UTC',
    'December 6, 2026 at 01:55 UTC−05:00',
    'February 30, 2026 at 01:55 UTC',
    'February 29, 2026 at 01:55 UTC',
    'December 6, 2026 at 25:99 UTC',
    'December 6, 2026 at 24:00 UTC',
    'December 6, 2026 at 01:60 UTC',
    'December 32, 2026 at 01:55 UTC',
    'December 0, 2026 at 01:55 UTC',
  ])('%s', (text) => {
    expect(convert(text, LA, '2026-12-06T00:00:00Z')).toBe(text);
  });

  it('leaves text alone when the timezone is unusable', () => {
    const text = 'December 6, 2026 at 01:55 UTC';
    expect(convert(text, { locale: 'en-US', timeZone: 'Not/AZone' })).toBe(
      text
    );
  });
});

describe('yearless dates use the anchor', () => {
  it.each([
    ['2026-12-06T00:00:00Z', 'December 6 at 01:55 UTC', 2026],
    ['2026-12-30T00:00:00Z', 'January 2 at 10:00 UTC', 2027],
    ['2027-01-02T00:00:00Z', 'December 30 at 23:00 UTC', 2026],
    ['2027-06-01T00:00:00Z', 'February 29 at 12:00 UTC', 2028],
    ['2025-01-01T00:00:00Z', 'February 29 at 12:00 UTC', 2024],
  ])('anchor %s: %s resolves to %i', (anchor, text, year) => {
    const [m] = findUtcDateMatches(text);
    expect(resolveYear(m, Date.parse(anchor))).toBe(year);
  });

  it('converts a yearless date and omits the year', () => {
    const out = convert('December 6 at 01:55 UTC', LA, '2026-12-06T00:00:00Z');
    expect(out).toContain('December 5');
    expect(out).toMatch(/5:55\s?PM/);
    expect(out).not.toContain('2026');
  });

  it('uses the resolved year for daylight saving', () => {
    // July 4 is summer time in the anchor's year.
    const out = convert('July 4 at 01:55 UTC', LA, '2026-07-01T00:00:00Z');
    expect(out).toContain('July 3');
    expect(out).toMatch(/6:55\s?PM/);
  });

  it('leaves yearless dates alone without a usable anchor', () => {
    const text = 'December 6 at 01:55 UTC';
    expect(convert(text, LA, null)).toBe(text);
    expect(convertUtcDates(text, Number.NaN, LA)).toBe(text);
  });

  it('prefers an explicit year over a conflicting anchor', () => {
    const out = convert(
      'December 6, 2026 at 01:55 UTC',
      LA,
      '2031-01-01T00:00:00Z'
    );
    expect(out).toContain('December 5, 2026');
  });
});
