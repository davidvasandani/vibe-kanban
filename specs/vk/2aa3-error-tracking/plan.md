# Backend delivery to Rustrak

The coordinator starts the existing Sentry layer in crates/server/src/main.rs. Extend crates/utils/src/sentry.rs to initialize its backend client using a deployment-provided credential helper. Parse the DSN and require the HTTPS errors.vasandani.dev origin on its standard port before constructing the SDK transport. Use ReqwestHttpTransport::with_client with sensitive default headers, redirects disabled and bounded network waits. Preserve existing Sentry initialization when the feature is unconfigured.

The coordinator stanza of modules/vibe-kanban-rebuild.nix should resolve the three vault fields with its existing 1Password Connect credential on demand and pass the values to the backend over the helper’s stdout pipe. Keep secret values out of inherited environment variables, the store, and logs. Credential lookup failures must allow startup. Test invalid destinations, missing credentials and the ordinary backend path, then verify delivery by identifying a synthetic event in the target project.

This design reuses the existing error filter, SDK queue and release metadata. It applies the constitution's credential isolation, failure handling and contract verification requirements. No database migration is needed.

Review refined startup isolation. A bounded delivery queue starts with the Sentry client. Its worker resolves credentials independently of HTTP readiness and retries after a failed lookup. The deployment helper reads both Cloudflare fields from one vault item snapshot and returns credentials through a pipe.
