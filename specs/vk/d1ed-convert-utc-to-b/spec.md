# Feature Specification: Browser-local dates in assistant messages

**Feature dir**: `specs/vk/d1ed-convert-utc-to-b/`

**Created**: 2026-12-06

**Status**: Draft

**Input**: User description: "Implement the technical-spec.md in homelab/specs/vk/d1ed-convert-utc-to-b. Assistant message screenshot shows December 6 at 01:55 UTC in bold."

## Clarifications

### Session 2026-12-06

- Q: Which date forms are converted? → A: Only English month-day at HH:mm UTC prose with an optional year. Standalone times, ranges and ISO timestamps are outside the required grammar and left alone.
- Q: What does copying copy? → A: Native selection copies the visible (converted) text.
- Q: Is a tooltip with the original UTC wording needed? → A: No.
- Q: What is preserved? → A: Links, inline code and fenced code are preserved; code is never converted.
- Note: Recognition is English-only. Output formatting still follows the browser locale (see User Story 1, scenario 4).

## User Scenarios & Testing *(mandatory)*

### User Story 1 - See an explicit UTC date in my own time (Priority: P1)

An assistant message states a date and time in UTC, such as **December 6 at 01:55 UTC** (shown in bold in the reported screenshot). A reader in Los Angeles sees the same moment written in their own timezone and locale, so they don't have to convert it in their head. In Los Angeles that moment is December 5, evening.

**Why this priority**: This is the whole point of the feature. A reader who misreads a UTC date by a day, as the screenshot invites, acts on the wrong date.

**Independent Test**: Render an assistant message containing "December 6 at 01:55 UTC" with the browser set to America/Los_Angeles. The message shows December 5 at 5:55 PM (Pacific Standard Time) in place of the UTC wording. Change the browser timezone and the displayed value changes with it.

**Acceptance Scenarios**:

1. **Given** a message dated in December 2026 that says "December 6 at 01:55 UTC" and a Los Angeles browser, **When** the message renders, **Then** the reader sees December 5 at 5:55 PM local time, with the date rolled back a day.
2. **Given** the same message and a browser in UTC, **When** it renders, **Then** the reader sees December 6 at 1:55 AM in the locale's format.
3. **Given** the same message and a browser in a timezone ahead of UTC (for example Tokyo), **When** it renders, **Then** the date rolls forward correctly, to December 6 at 10:55 AM.
4. **Given** the same message viewed in browsers with different locales, **When** it renders, **Then** month names, ordering and 12/24-hour style follow each browser's locale.

---

### User Story 2 - Formatting and literal text survive conversion (Priority: P1)

The converted date keeps the surrounding Markdown styling. A bold date stays bold, a linked date stays a link, and a date inside code stays exactly as written. The stored message text is never changed, so reloading, copying the source or viewing from another timezone always starts from the original text.

**Why this priority**: Rewriting dates must not damage messages. Dates in code blocks, commands or logs are literal, and changing them would give wrong information.

**Independent Test**: Render messages with the same UTC date in bold, italic, a link, inline code and a fenced code block. Only the prose forms are converted, and the emphasis and link remain. Compare the stored text before and after: it must be identical.

**Acceptance Scenarios**:

1. **Given** "**December 6 at 01:55 UTC**" in bold, **When** rendered, **Then** the converted date is still bold.
2. **Given** a UTC date inside a link's text, **When** rendered, **Then** it is converted and the link target is unchanged.
3. **Given** a UTC date in inline code or a fenced code block, **When** rendered, **Then** it is shown exactly as written.
4. **Given** any converted message, **When** the stored message is inspected, **Then** its text is byte-for-byte unchanged.

---

### User Story 3 - Dates without a year resolve sensibly (Priority: P2)

Assistants usually write "December 6" with no year. The year is chosen as the occurrence nearest to when the message was sent, so a message from late December that mentions "January 2" resolves to the coming January, and an old message keeps its original year.

**Why this priority**: Without a year, the date can't be converted at all, and daylight saving rules depend on the year. It matters less than the basic conversion because dates with explicit years work without it.

**Independent Test**: Render messages stamped late December and early January that mention yearless dates on each side of New Year, and confirm the nearest-year choice.

**Acceptance Scenarios**:

1. **Given** a message sent 2026-12-06 that says "December 6 at 01:55 UTC", **When** rendered, **Then** the year used is 2026.
2. **Given** a message sent 2026-12-30 that says "January 2 at 10:00 UTC", **When** rendered, **Then** the year used is 2027.
3. **Given** a message sent 2027-01-02 that says "December 30 at 23:00 UTC", **When** rendered, **Then** the year used is 2026.
4. **Given** a date that exists only in a leap year, such as February 29, **When** the nearest occurrence is chosen, **Then** the nearest leap year is used.
5. **Given** a message with no timestamp, **When** it says "December 6 at 01:55 UTC" (no year), **Then** the text is unchanged; and when it says "December 6, 2026 at 01:55 UTC", **Then** it is converted.

---

### User Story 4 - Daylight saving and bad input never mislead (Priority: P2)

Conversion follows the browser timezone's rules for the date in question, so the same UTC time shows a different offset in summer than in winter. Text that looks like a date but isn't valid is left alone.

**Why this priority**: Wrong offsets or invented dates would be worse than no conversion.

**Independent Test**: Render dates either side of the spring and autumn clock changes in a Los Angeles browser, and render impossible dates such as "February 30 at 01:55 UTC".

**Acceptance Scenarios**:

1. **Given** "July 4 at 01:55 UTC" in a Los Angeles browser, **When** rendered, **Then** it shows July 3 at 6:55 PM (Pacific Daylight Time), one hour later than the winter offset would give.
2. **Given** a UTC time that falls at a clock-change boundary, **When** rendered, **Then** the displayed local time is the real local time for that moment.
3. **Given** "February 30 at 01:55 UTC", "December 6 at 25:99 UTC" or an unknown month name, **When** rendered, **Then** the original text is shown unchanged.
4. **Given** the browser's timezone can't be determined, **When** rendered, **Then** the original UTC text is shown unchanged.

---

### Edge Cases

- A message with several UTC dates converts each one independently.
- A UTC time with no date (only "01:55 UTC") is out of scope and left alone.
- A date range ("December 6 01:55 to 03:00 UTC") is out of scope and left alone.
- Dates that name a different zone (PST, EST, +02:00) are left alone; only explicit UTC is converted.
- ISO-style timestamps such as `2026-12-06T01:55:00Z` in prose are out of scope and left alone. Only month-name dates are converted.
- No tooltip or other way to see the original UTC wording is required.
- Only assistant messages are converted. User messages, tool output, logs and other surfaces keep their text.
- Copying text from the page uses native browser selection, so it copies the visible (converted local) text. No special copy handling is added.
- A message with no timestamp: yearless dates are left alone, explicit-year dates still convert.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The system MUST show explicit UTC dates and times in assistant message prose in the reader's browser timezone and locale.
- **FR-001a**: The recognised grammar is English prose of the form `<Month name> <day> at HH:mm UTC`, with an optional year (for example "December 6 at 01:55 UTC" or "December 6, 2026 at 01:55 UTC"). Standalone times, ranges and ISO timestamps are outside this grammar and MUST be left unchanged.
- **FR-012**: The system MUST NOT add a tooltip or custom copy behaviour. Native text selection copies the visible text.
- **FR-002**: The system MUST resolve a month-and-day date without a year to the occurrence nearest the entry's event timestamp (the entry's own `content.timestamp`, never the process creation time) where one is available.
- **FR-002a**: The system MUST convert dates that carry an explicit year even when the entry has no timestamp. When both a year and a timestamp are present, the explicit year wins.
- **FR-003**: The system MUST apply the daylight saving rules of the browser timezone for the specific date being shown.
- **FR-004**: The system MUST preserve Markdown emphasis (bold, italic), links and surrounding formatting on converted dates.
- **FR-005**: The system MUST NOT convert dates in inline code or code blocks.
- **FR-006**: The system MUST NOT modify stored message text. Conversion happens only at display time.
- **FR-007**: The system MUST leave text unchanged when a date or time is invalid, ambiguous, or can't be resolved.
- **FR-008**: The system MUST limit conversion to assistant messages and MUST NOT change how other message types or surfaces render.
- **FR-009**: The system MUST convert only dates marked as UTC, and MUST NOT alter dates in other timezones.
- **FR-010**: The system MUST convert every qualifying date in a message independently.
- **FR-011**: The reported example, "December 6 at 01:55 UTC" in bold, MUST display as December 5 in a Los Angeles browser, still bold.

### Key Entities

- **Assistant message**: Stored Markdown text with a send timestamp. The timestamp anchors yearless dates.
- **UTC date mention**: A span of prose naming a month, day, optional year and a time with an explicit UTC marker.
- **Reader environment**: The browser's timezone and locale, which decide how a mention is shown.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: In a Los Angeles browser, "December 6 at 01:55 UTC" displays as December 5 in 100% of test renders, with its bold styling intact.
- **SC-002**: Across tests for winter and summer dates in at least three timezones, every displayed time matches the correct local time for that moment.
- **SC-003**: Stored message text is identical before and after rendering in 100% of tests.
- **SC-004**: Every invalid-date and code-literal test case displays its original text unchanged.
- **SC-005**: Yearless dates around New Year resolve to the nearest year in 100% of test cases.

## Assumptions

- The feature applies to the assistant message display in the Vibe Kanban web app, which is also where the screenshot was taken.
- The browser provides its own timezone and locale. No user setting for timezone is added.
- Live executions carry a first-observed timestamp on each entry. Replayed or older ones may not, so yearless dates there stay unchanged.
- Scope is display only, in line with the existing guidance to confine changes to the assistant display layer and leave literal code alone.
- The implementation plan's last step (review, record rendering guidance, merge the reviewed PR) follows the normal repository process and isn't a product requirement.
