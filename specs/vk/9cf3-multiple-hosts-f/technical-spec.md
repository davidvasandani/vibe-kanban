# Local-first 1Password Connect reads
Vibe Kanban should resolve secret references through Connect on the host performing resolution. When that endpoint is unavailable, retry through the configured virtual IP. Preserve existing single-endpoint installations and token handling. Verify local success, local failure with VIP recovery, and failure of both endpoints without logging credentials.
