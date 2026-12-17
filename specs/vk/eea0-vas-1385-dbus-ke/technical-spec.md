# VAS-1385: stop leaking dbus-daemon / gnome-keyring-daemon

## Causes
1. Probes of Entra CLIs (`az` auth/version/agent checks, `az repos` in git-host) run with a cleared
   environment and no `DBUS_SESSION_BUS_ADDRESS`; libsecret then autolaunches `dbus-daemon`
   (dbus-launch form), which is reparented to init and never exits (~550/day).
2. The `mgc-beta` wrapper started `gnome-keyring-daemon --daemonize` inside `dbus-run-session`;
   the daemon detaches and outlives the session.

## Changes
- `utils::agent_tools::NO_SESSION_BUS_{VAR,VALUE}` (`DBUS_SESSION_BUS_ADDRESS=disabled:`) set on
  agent probes, `probe_version`, `probe_auth_with_output`, and `AzCli::run`. `dbus-run-session`
  overrides it for wrappers that need a bus.
- Wrapper runs the keyring in the foreground, waits for it to announce itself, runs the tool as a
  child (no `exec`), and kills the keyring on exit/HUP/INT/TERM.

## Tests
- Wrapper test: stand-in keyring records its pid; asserts it is dead after the wrapper exits.
- Probe test: child sees `DBUS_SESSION_BUS_ADDRESS=disabled:`.

## Out of scope
- Raising `TasksMax` on the homelab unit; other spawn sites (agents, git/gh) not found to use libsecret.
- Not verifiable here: a live count of leaked processes on think2 after deploy.
