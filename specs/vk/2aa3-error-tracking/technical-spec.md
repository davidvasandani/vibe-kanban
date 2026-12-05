# Vibe Kanban error tracking

Route errors from the deployed Vibe Kanban service to its designated Rustrac project. Reuse existing error instrumentation and configure the destination through the deployment's configuration mechanism. Keep credentials out of source control. A missing destination must allow local development and service startup to continue. Verify the effective configuration and confirm receipt of a synthetic event before claiming end-to-end delivery. Changes to the receiving service require separate authorization.
