# Browser-local dates in assistant Markdown

Use the normalized entry timestamp to resolve an omitted year. Live message storage assigns the timestamp when it first observes the entry. Replay can lack that timestamp. The browser can still convert an explicit-year date in those messages.

Assistant entries opt into localization during read-only Markdown import. Parsing first lets the renderer recognize a date across emphasis and link boundaries while preserving code literals. The controlled Markdown value remains the source for subsequent renders. When a conversion would change the meaning of a partial link, the renderer keeps the original date and link together.

## Contributed by

- vk/d1ed-convert-utc-to-b
