# Technical plan

In `packages/web-core/src/shared/components/WYSIWYGEditor.tsx`, enable Lexical's table scroll wrapper and give it bounded horizontal overflow. Keep automatic table layout and full width. Give cells a modest minimum width and use normal word breaks, with emergency wrapping for long tokens.

Check the table at narrow and wide widths, including reachable trailing columns and surrounding content width. Run the table-transformer regression tests and shared frontend checks. This reuses the shared editor and preserves native table semantics, honoring constitution principles II, III and IV. The change needs no data or API updates.

Use a TableNode mutation listener to make the read-only scroll wrapper
keyboard-focusable, including when streamed Markdown replaces a table.
Restore the horizontal scroll positions after an append-only read-only Markdown reparse.
Restore a focused wrapper by its position among the editor blocks when focus fell back to the page.
Cover streaming replacement and editable mode in the rendered editor tests.
