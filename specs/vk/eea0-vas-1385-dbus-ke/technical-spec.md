# VAS-1385: stop leaking dbus-daemon / gnome-keyring-daemon

## Causes
1. Probes of Entra CLIs (`az` auth/version/agent checks, `az repos` in git-host) ran with no
   `DBUS_SESSION_BUS_ADDRESS`; libsecret then autolaunches a `dbus-daemon` (dbus-launch form) that
   is reparented to init and never exits (~550/day).
2. The `mgc-beta` wrapper started `gnome-keyring-daemon --daemonize` inside `dbus-run-session`;
   the daemon detaches and outlives the session.
3. Probe timeouts killed only the direct child, so a wrapper's bus, keyring and tool were orphaned.

## Changes
- `utils::process::session_bus_address`: children always get a bus address — the inherited one
  (minus `autolaunch:` entries), else `$XDG_RUNTIME_DIR/bus` if it is our socket, else `disabled:`.
  Applied to agent probes, version/auth probes and `AzCli::run`.
- `utils::process::{output_with_deadline, spawn_in_own_group, ProcessGroupChild}`: probes and the
  interactive Graph sign-in run in their own process group; timeout, cancellation (drop) or error
  SIGKILLs the whole group while the leader is still unreaped. Output is drained before reaping.
- Graph CLI wrapper (generated shell):
  - keyring in the foreground with a private, short `--control-directory`
    (`<runtime>/vk-keyrings/<hostsum>-<pid>-<start>`, `/tmp/vk-keyrings-<uid>` if the path is long,
    symlinks refused); stale ones swept only when verifiably dead (Linux /proc);
  - ready = `org.freedesktop.secrets` owned on the session bus (`dbus-send`, now a checked runtime
    dependency); startup bounded at 10s of elapsed time; failures are runtime-dependency errors;
  - the tool runs as a tracked background child (stdin passed through); HUP/INT/TERM reach traps;
  - children are stopped with SIGTERM then SIGKILL after 2s, only after verifying their recorded
    identity (start time via builtins only); signals arriving while a pid is being recorded are held;
  - a watchdog notices `dbus-run-session` dying (kill of the wrapper pid alone) and the session
    then stops its tool, keyring and its own bus; it repeats its signal (bash defers traps that land
    as `wait` starts); no helper `sleep` is left even as a zombie.

## Verification
- Unit tests for each path (group kill on timeout/cancel, helper holding output, bus address
  selection, wrapper: normal run, missing dbus-send, keyring dying, keyring ignoring SIGTERM,
  hung tool cancelled, launcher-only kill, launcher killed just before tool exit, long runtime dir,
  symlinked parent, bus not reporting its pid). Mutation-checked: each new test fails without its fix.
- Real `dbus-run-session` + `gnome-keyring-daemon` on the worker: normal runs, overlapping runs,
  SIGTERM/SIGKILL to the launcher only — no processes or zombies left.

## Known residuals
- If the bus never reports its pid *and* the launcher is killed during that same ≤10s startup window,
  that bus is not stopped (there is no pid to signal).
- The final orphan check runs microseconds before the session shell exits; a launcher killed in that
  instant leaves its bus. Stopping the bus unconditionally would close it but makes
  `dbus-run-session` print "dbus-daemon exited" on every run.
- Not verifiable here: the live process count on think2 after deploy.
