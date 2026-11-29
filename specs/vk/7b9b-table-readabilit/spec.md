# Readable Markdown tables

Readers of narrow conversations can compare labels, prices and notes without reading a column one character at a time.

- FR-1. Keep short values readable and wrap longer descriptions at word boundaries.
- FR-2. Let readers reach every column when the pane is too narrow, including by keyboard in read-only mode.
- FR-3. Preserve headers, formatting, links and surrounding message width.

## Acceptance

- At phone width, a three-column comparison keeps prices on one line and scrolls within the table when needed.
- At desktop width, a fitting table uses the available message width.
- A long token remains contained within the message's table scroll area.

## Clarifications

Use horizontal scrolling for overflow and keep the comparison in columns.
Apply the sizing to Markdown tables in the shared editor in both viewing and
editing modes. Use the current pane width so split views benefit too.

When a streamed update keeps a table visible, preserve its horizontal
position and keyboard focus. If the Markdown temporarily stops rendering a
table, the browser releases focus so the reader can continue navigating.
