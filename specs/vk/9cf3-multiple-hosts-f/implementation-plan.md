1. Identify the node-local Connect listener and trusted configuration source in the VK deployment.
2. Extend the shared launch resolver to attempt the local endpoint before the VIP with the selected Connect token. Scope timeout suppression to each endpoint and preserve existing service-account fallback and invalid-value handling.
3. Verify request order, duplicate suppression, credential isolation and single-host behavior using a fake CLI. Update settings documentation.
4. Review the diff independently, document validated behavior in the wiki, and merge through a pull request.
