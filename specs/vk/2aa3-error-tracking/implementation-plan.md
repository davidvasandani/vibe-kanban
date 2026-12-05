1. Confirm the existing Rustrak project and client-side vault references.
2. Trace backend Sentry startup, consent, filtering and transport configuration.
3. Configure backend-only ingestion using runtime credentials and HTTPS. Bind Access headers to the intended origin and prevent redirect leakage.
4. Wire the deployment credentials to the Vibe Kanban service without exposing them to agent subprocesses or browser bundles.
5. Test disabled operation, authenticated event delivery, and failure isolation. Review independently, document, and merge.
