# Implementation plan

1. Trace the message timestamp and assistant Markdown renderer.
2. Localize dated UTC prose in the display layer, with the message time anchoring omitted years.
3. Verify timezone rollover, daylight saving, emphasis, code and invalid inputs.
4. Review the diff, record rendering guidance and merge the reviewed PR.
