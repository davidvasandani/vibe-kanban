# Error tracking for the deployed Vibe Kanban backend

Operators need to find backend failures in the Vibe Kanban project on Rustrak, with enough context to identify the source and release. Existing local development must work without credentials.

## Acceptance criteria

- A synthetic backend error appears in the intended project with the backend source tag.
- An unavailable receiver leaves the application usable.
- Machine credentials stay out of agent environments, logs and frontend assets.
- Delivery uses authenticated ingress at errors.vasandani.dev.

## Credential references

Use op://Homelab/Vibe Kanban Rustrak/dsn and the client_id and client_secret fields of the Homelab item Cloudflare Access Service Token - errors.vasandani.dev.
