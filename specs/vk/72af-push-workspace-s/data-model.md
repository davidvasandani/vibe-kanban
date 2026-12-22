# Data model

One last-known value per cache slot. A revision identifies the most recent
accepted publication. A bounded broadcast carries workspace IDs. Each shared
stream holds a projection keyed by its workspace IDs. No migrations.

The cache assigns a random stats_epoch at startup. Each accepted result
advances the instance counter. Ordering across restarts is independent of
wall-clock time.
