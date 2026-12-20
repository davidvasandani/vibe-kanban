# Prior knowledge (wiki/unattended-reauth.md)
- Credentials go only to exact HTTPS Entra origins; page text never decides.
- AWS approval pages render on awsapps.com, device.sso.<region>.amazonaws.com, <region>.signin.aws.
- The aws CLI child polls and writes ~/.aws/sso/cache itself after approval.
- Never echo browser script responses; redact URL queries (device codes live there).
- Refusals latch process-wide; Unknown steps never submit anything.
- Knowledge base has no page on MCAS or windows-mcp (first task on this topic).
