# Coordinator error tracking

The coordinator sends Sentry envelopes over /run/vk-rustrak.sock. The socket accepts submissions from the vibe-kanban-dev group. The vk-rustrak service uses its own dynamic identity and forwards only to the Rustrak project at errors.vasandani.dev. It relays Retry-After and X-Sentry-Rate-Limits so the SDK can honor receiver backoff.

The Ingest item in the dedicated Vibe Kanban Rustrak vault holds dsn, client_id and client_secret. Provision its read-only service account as the root-only /run/secrets/vk-rustrak-reader on think2 using a persistent host secret mechanism. The coordinator and agents must lack access to that vault and its reader. Revoke shared-vault copies during cutover. The forwarder refreshes the item after an Access rejection or when the cache expires. Replacing the reader file triggers a forwarder restart through systemd.

Verify delivery by looking up the SDK event ID in the target project and checking its backend source tag. A successful socket write alone proves only local submission.

## Contributed by

- vk/2aa3-error-tracking
