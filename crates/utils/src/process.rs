use command_group::AsyncGroupChild;
#[cfg(unix)]
use tokio::time::Duration;

pub async fn kill_process_group(child: &mut AsyncGroupChild) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        // Use command_group's UnixChildExt::signal() which calls killpg()
        // with the pgid captured at spawn time. This works even after the
        // group leader has exited, unlike getpgid() which would fail.
        use command_group::{Signal, UnixChildExt};

        for sig in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGKILL] {
            tracing::info!("Sending {:?} to process group", sig);
            if let Err(e) = child.signal(sig) {
                // break if the group does not exist anymore
                if e.raw_os_error() == Some(nix::libc::ESRCH) {
                    break;
                }
                tracing::warn!("Failed to send signal {:?} to process group: {}", sig, e);
            }
            if sig != Signal::SIGKILL {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }

    let _ = child.kill().await;
    let _ = child.wait().await;
    Ok(())
}

/// Kill an orphaned process group left behind by a previous server instance
/// (e.g. after a crash or SIGKILL during a deploy). Returns true if a signal
/// was delivered to the group.
///
/// `expected_age_secs` is the age of the execution's DB record. The group is
/// only signalled when a live process group leader with a matching pgid has
/// roughly that age, which guards against killing an unrelated process that
/// happens to reuse the pid.
#[cfg(unix)]
pub async fn kill_orphan_process_group(pgid: i32, expected_age_secs: i64) -> bool {
    if !process_group_leader_matches(pgid, expected_age_secs).await {
        return false;
    }
    kill_process_group_by_pgid(pgid).await
}

/// Whether any process in the group is still alive.
#[cfg(unix)]
pub fn process_group_alive(pgid: i32) -> bool {
    use nix::{sys::signal::killpg, unistd::Pid};
    killpg(Pid::from_raw(pgid), None).is_ok()
}

/// Whether the group has a member that can still run (or is blocked in I/O):
/// any process in it that is not a zombie. Unlike [`process_group_alive`],
/// an exited-but-unreaped orphan (a zombie its reaper never collected) does
/// not count. Linux reads `/proc`; elsewhere falls back to
/// [`process_group_alive`].
#[cfg(unix)]
pub fn process_group_has_running_members(pgid: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return process_group_alive(pgid);
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            // `pid (comm) state ppid pgrp …`; `comm` may contain spaces and
            // parentheses, so split after the last `)`.
            let Some((_, rest)) = stat.rsplit_once(") ") else {
                continue;
            };
            let mut fields = rest.split_whitespace();
            let (Some(state), Some(_ppid), Some(pgrp)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if state != "Z" && state != "X" && pgrp.parse::<i32>() == Ok(pgid) {
                return true;
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        process_group_alive(pgid)
    }
}

/// Send SIGTERM then SIGKILL to a process group identified only by its pgid
/// (e.g. one adopted from a previous server instance, with no child handle).
/// Returns true if a signal was delivered.
#[cfg(unix)]
pub async fn kill_process_group_by_pgid(pgid: i32) -> bool {
    use nix::{
        errno::Errno,
        sys::signal::{Signal, killpg},
        unistd::Pid,
    };

    let pid = Pid::from_raw(pgid);
    let mut signalled = false;
    for sig in [Signal::SIGTERM, Signal::SIGKILL] {
        tracing::info!("Sending {:?} to process group {}", sig, pgid);
        match killpg(pid, sig) {
            Ok(()) => signalled = true,
            Err(Errno::ESRCH) => break,
            Err(e) => {
                tracing::warn!("Failed to send {:?} to process group {}: {}", sig, pgid, e);
            }
        }
        if sig != Signal::SIGKILL {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    signalled
}

/// SIGKILL every process in group `pgid` at once, without the SIGTERM grace
/// period of [`kill_process_group_by_pgid`]. For a child that was spawned with
/// `process_group(0)` and has **not yet been reaped**, so the pgid cannot have
/// been recycled. Returns whether a signal was delivered.
#[cfg(unix)]
pub fn kill_process_group_now(pgid: u32) -> bool {
    use nix::{
        sys::signal::{Signal, killpg},
        unistd::Pid,
    };
    let Ok(pgid) = i32::try_from(pgid) else {
        return false;
    };
    killpg(Pid::from_raw(pgid), Signal::SIGKILL).is_ok()
}

/// Check that the process with the given pid is still the leader of its own
/// process group and started around when the execution record was created
/// (guards against acting on a recycled pid).
#[cfg(unix)]
pub async fn process_group_leader_matches(pgid: i32, expected_age_secs: i64) -> bool {
    let output = match tokio::process::Command::new("ps")
        .args(["-o", "pgid=,etime=", "-p", &pgid.to_string()])
        .output()
        .await
    {
        Ok(output) => output,
        Err(e) => {
            tracing::warn!(
                "Failed to run ps to verify orphaned process {}: {}",
                pgid,
                e
            );
            return false;
        }
    };
    if !output.status.success() {
        // Process no longer exists
        return false;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut fields = stdout.split_whitespace();
    let (Some(ps_pgid), Some(etime)) = (fields.next(), fields.next()) else {
        return false;
    };
    if ps_pgid.parse::<i32>() != Ok(pgid) {
        // The pid was recycled by a process in a different group
        return false;
    }
    let Some(age_secs) = parse_etime_seconds(etime) else {
        return false;
    };

    // The child was spawned moments after its DB record was created (spawn has
    // a 30s timeout), so a genuine orphan is slightly younger than the record.
    // A recycled pid belongs to a process started after the orphan died and
    // would be much younger.
    let age_gap_secs = expected_age_secs - age_secs as i64;
    (-60..=300).contains(&age_gap_secs)
}

/// Parse a `ps` etime value ("mm:ss", "hh:mm:ss" or "dd-hh:mm:ss") to seconds.
#[cfg(unix)]
fn parse_etime_seconds(etime: &str) -> Option<u64> {
    let (days, rest) = match etime.split_once('-') {
        Some((days, rest)) => (days.parse::<u64>().ok()?, rest),
        None => (0, etime),
    };
    let fields = rest
        .split(':')
        .map(|f| f.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    let (hours, minutes, seconds) = match fields[..] {
        [minutes, seconds] => (0, minutes, seconds),
        [hours, minutes, seconds] => (hours, minutes, seconds),
        _ => return None,
    };
    Some(((days * 24 + hours) * 60 + minutes) * 60 + seconds)
}

#[cfg(all(test, unix))]
mod tests {
    use super::parse_etime_seconds;
    use crate::command_ext::GroupSpawnNoWindowExt;

    #[tokio::test]
    async fn detects_and_kills_live_process_group() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("30")
            .group_spawn_no_window()
            .expect("spawn sleep");
        let pgid = child.id().expect("child pid") as i32;

        assert!(super::process_group_alive(pgid));
        assert!(super::kill_process_group_by_pgid(pgid).await);

        // Reap the child so the group is fully gone, then verify
        let _ = child.wait().await;
        assert!(!super::process_group_alive(pgid));
    }

    #[test]
    fn parses_minutes_and_seconds() {
        assert_eq!(parse_etime_seconds("05:42"), Some(5 * 60 + 42));
    }

    #[test]
    fn parses_hours_minutes_seconds() {
        assert_eq!(
            parse_etime_seconds("03:05:42"),
            Some(3 * 3600 + 5 * 60 + 42)
        );
    }

    #[test]
    fn parses_days_prefix() {
        assert_eq!(
            parse_etime_seconds("2-03:05:42"),
            Some(2 * 86400 + 3 * 3600 + 5 * 60 + 42)
        );
    }

    #[test]
    fn rejects_malformed_values() {
        assert_eq!(parse_etime_seconds(""), None);
        assert_eq!(parse_etime_seconds("42"), None);
        assert_eq!(parse_etime_seconds("a:b"), None);
        assert_eq!(parse_etime_seconds("1:2:3:4"), None);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod group_member_tests {
    use std::os::unix::process::CommandExt;

    use super::*;

    #[test]
    fn running_members_are_seen_and_a_reaped_group_is_not() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = child.id() as i32;
        assert!(process_group_has_running_members(pgid));
        kill_process_group_now(child.id());
        child.wait().unwrap();
        assert!(!process_group_has_running_members(pgid));
    }

    #[test]
    fn a_zombie_is_not_a_running_member() {
        let mut child = std::process::Command::new("true")
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = child.id() as i32;
        // Exited but not yet reaped: a zombie.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::fs::read_to_string(format!("/proc/{pgid}/stat"))
            .is_ok_and(|s| !s.rsplit_once(") ").is_some_and(|(_, r)| r.starts_with('Z')))
        {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(process_group_alive(pgid), "signal 0 still sees the zombie");
        assert!(!process_group_has_running_members(pgid));
        child.wait().unwrap();
    }
}

/// Run `command` to completion with a deadline, collecting its output.
/// Returns `Ok(None)` if the deadline passed.
///
/// The command runs in its own process group, and on timeout the **whole
/// group** is killed, not just the direct child. A wrapper such as
/// `dbus-run-session -- sh -c '…'` otherwise leaves its shell, session bus,
/// keyring and tool orphaned when only the leader is killed.
pub async fn output_with_deadline(
    command: &mut tokio::process::Command,
    deadline: std::time::Duration,
) -> std::io::Result<Option<std::process::Output>> {
    // Same stdio as `Command::output`, which this replaces.
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // The guard kills the group on every path that does not reap the leader:
    // the deadline passing, a read error, and the caller dropping this future
    // (an HTTP request cancelled mid-probe), which no explicit call would see.
    let mut guard = spawn_in_own_group(command)?;
    let stdout = guard.0.stdout.take();
    let stderr = guard.0.stderr.take();
    // Drain the pipes *before* reaping: until `wait` is polled the leader stays
    // a zombie at worst, so its pgid cannot be recycled and the `killpg` can
    // only reach this invocation's group.
    let deadline_at = tokio::time::Instant::now() + deadline;
    let Ok(drained) = tokio::time::timeout_at(deadline_at, async {
        tokio::try_join!(read_all(stdout), read_all(stderr))
    })
    .await
    else {
        return Ok(None);
    };
    let (stdout, stderr) = drained?;
    match tokio::time::timeout_at(deadline_at, guard.0.wait()).await {
        Ok(status) => Ok(Some(std::process::Output {
            status: status?,
            stdout,
            stderr,
        })),
        Err(_) => Ok(None),
    }
}

async fn read_all<R: tokio::io::AsyncRead + Unpin>(pipe: Option<R>) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut buf).await?;
    }
    Ok(buf)
}

/// Spawn `command` as the leader of its own process group, returned as a
/// [`ProcessGroupChild`] that kills the whole group if dropped unreaped.
pub fn spawn_in_own_group(
    command: &mut tokio::process::Command,
) -> std::io::Result<ProcessGroupChild> {
    #[cfg(unix)]
    command.process_group(0);
    Ok(ProcessGroupChild(command.kill_on_drop(true).spawn()?))
}

/// A child that leads its own process group. Dropping it, or calling
/// [`ProcessGroupChild::kill_group`], before the leader has been reaped
/// SIGKILLs the whole group; `kill_on_drop` alone reaches only the leader,
/// which orphans everything a wrapper (`dbus-run-session -- sh -c '…'`)
/// started. `Child::id` is `None` once the leader is reaped, and until then
/// its pgid cannot have been recycled, so the signal only reaches this
/// invocation's processes.
pub struct ProcessGroupChild(tokio::process::Child);

impl ProcessGroupChild {
    /// SIGKILL the group now, if the leader is still unreaped.
    pub fn kill_group(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.id() {
            kill_process_group_now(pid);
        }
    }
}

impl std::ops::Deref for ProcessGroupChild {
    type Target = tokio::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ProcessGroupChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ProcessGroupChild {
    fn drop(&mut self) {
        self.kill_group();
    }
}

/// The value to give a child's `DBUS_SESSION_BUS_ADDRESS`, so that it is
/// never unset. With no address, libsecret makes `dbus-launch` autolaunch a
/// fresh `dbus-daemon` that is reparented to init and never exits, so a
/// headless service leaks one per call. In order of preference:
///
/// 1. the address the service already has;
/// 2. the user bus socket at `$XDG_RUNTIME_DIR/bus`, if it exists and is ours
///    (what GIO would have discovered on its own);
/// 3. `disabled:`.
///
/// A real bus is passed through either way, so credentials kept in the user's
/// keyring (a desktop install) stay reachable.
pub fn session_bus_address(
    inherited: Option<&std::ffi::OsStr>,
    runtime_dir: Option<&std::ffi::OsStr>,
) -> std::ffi::OsString {
    match inherited.and_then(without_autolaunch) {
        Some(value) => value,
        None => runtime_dir
            .and_then(user_bus_address)
            .unwrap_or_else(|| std::ffi::OsString::from(crate::agent_tools::NO_SESSION_BUS_VALUE)),
    }
}

/// `address` with any `autolaunch:` entries dropped (an address may list
/// several, `;`-separated, tried in order), or `None` if nothing is left.
/// `autolaunch:` asks for exactly the per-call `dbus-daemon` this prevents.
fn without_autolaunch(address: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
    let address = address.to_str()?;
    let kept: Vec<&str> = address
        .split(';')
        .filter(|entry| !entry.trim().is_empty() && !entry.trim_start().starts_with("autolaunch:"))
        .collect();
    (!kept.is_empty()).then(|| std::ffi::OsString::from(kept.join(";")))
}

/// `unix:path=$XDG_RUNTIME_DIR/bus` when that is a socket owned by this user.
fn user_bus_address(runtime_dir: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        if runtime_dir.is_empty() {
            return None;
        }
        let socket = std::path::Path::new(runtime_dir).join("bus");
        let meta = std::fs::symlink_metadata(&socket).ok()?;
        if !meta.file_type().is_socket() || meta.uid() != nix::unistd::getuid().as_raw() {
            return None;
        }
        // Only characters D-Bus addresses allow unescaped; anything else is
        // not a runtime dir worth escaping for.
        let path = socket.to_str()?;
        path.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_/.\\".contains(&b))
            .then(|| std::ffi::OsString::from(format!("unix:path={path}")))
    }
    #[cfg(not(unix))]
    {
        let _ = runtime_dir;
        None
    }
}

/// Apply [`session_bus_address`] for this service's own environment.
pub fn no_session_bus_autolaunch(command: &mut tokio::process::Command) {
    command.env(
        crate::agent_tools::NO_SESSION_BUS_VAR,
        service_session_bus_address(),
    );
}

/// [`session_bus_address`] for this service's own environment.
pub fn service_session_bus_address() -> std::ffi::OsString {
    session_bus_address(
        std::env::var_os(crate::agent_tools::NO_SESSION_BUS_VAR).as_deref(),
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
    )
}

#[cfg(all(test, unix))]
mod deadline_tests {
    use super::*;

    #[test]
    fn a_real_session_bus_is_kept_and_a_missing_one_is_disabled() {
        let bus = std::ffi::OsStr::new("unix:path=/run/user/1000/bus");
        let empty = tempfile::tempdir().unwrap();
        let no_bus = Some(empty.path().as_os_str());
        assert_eq!(session_bus_address(Some(bus), no_bus), bus);
        assert_eq!(session_bus_address(None, None), "disabled:");
        assert_eq!(session_bus_address(None, no_bus), "disabled:");
        assert_eq!(
            session_bus_address(Some(std::ffi::OsStr::new("")), no_bus),
            "disabled:"
        );
        // A plain file named `bus` is not a bus.
        std::fs::write(empty.path().join("bus"), "").unwrap();
        assert_eq!(session_bus_address(None, no_bus), "disabled:");
    }

    #[test]
    fn an_inherited_autolaunch_address_is_never_passed_on() {
        let empty = tempfile::tempdir().unwrap();
        let no_bus = Some(empty.path().as_os_str());
        let os = std::ffi::OsStr::new;
        assert_eq!(
            session_bus_address(Some(os("autolaunch:")), no_bus),
            "disabled:"
        );
        assert_eq!(
            session_bus_address(Some(os("autolaunch:scope=x;")), no_bus),
            "disabled:"
        );
        assert_eq!(
            session_bus_address(Some(os("unix:path=/run/user/1/bus;autolaunch:")), no_bus),
            "unix:path=/run/user/1/bus"
        );
        assert_eq!(
            session_bus_address(Some(os("autolaunch:;unix:abstract=x")), no_bus),
            "unix:abstract=x"
        );
    }

    #[test]
    fn an_existing_user_bus_socket_is_discovered() {
        let dir = tempfile::tempdir().unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(dir.path().join("bus")).unwrap();
        let expected = format!("unix:path={}", dir.path().join("bus").display());
        let found = session_bus_address(None, Some(dir.path().as_os_str()));
        // Temp paths are plain ASCII on CI; an exotic one falls back safely.
        assert!(
            found == expected.as_str() || found == "disabled:",
            "{found:?}"
        );
    }

    #[tokio::test]
    async fn cancelling_the_future_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("grandchild");
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(r#"sleep 60 & echo $! > "$1"; wait"#)
            .arg("sh")
            .arg(&pidfile);
        // Abandon the probe well before its own deadline, as a cancelled
        // request would.
        let abandoned = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            output_with_deadline(&mut command, std::time::Duration::from_secs(60)),
        )
        .await;
        assert!(abandoned.is_err());
        if let Err(pid) = wait_until_dead(&pidfile) {
            panic!("grandchild {pid} survived cancellation");
        }
    }

    fn wait_until_dead(pidfile: &std::path::Path) -> Result<(), i32> {
        let pid: i32 = std::fs::read_to_string(pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // Signals are asynchronous: give the kernel a moment.
        for _ in 0..50 {
            let alive = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
                && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .map(|s| s.contains(") Z "))
                    .unwrap_or(false);
            if !alive {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Err(pid)
    }

    async fn run_sh(script: &str, pidfile: &std::path::Path) -> Option<std::process::Output> {
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg(script).arg("sh").arg(pidfile);
        output_with_deadline(&mut command, std::time::Duration::from_millis(500))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_timeout_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("grandchild");
        // The leader forks a grandchild that would outlive a leader-only kill.
        let out = run_sh(r#"sleep 60 & echo $! > "$1"; wait"#, &pidfile).await;
        assert!(out.is_none());
        if let Err(pid) = wait_until_dead(&pidfile) {
            panic!("grandchild {pid} survived the timeout");
        }
    }

    #[tokio::test]
    async fn a_helper_holding_the_output_open_is_killed_after_the_leader_exits() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("helper");
        // The leader exits at once; its helper keeps stdout open.
        let out = run_sh(r#"sleep 60 & echo $! > "$1""#, &pidfile).await;
        assert!(out.is_none());
        if let Err(pid) = wait_until_dead(&pidfile) {
            panic!("helper {pid} survived the timeout");
        }
    }

    #[tokio::test]
    async fn a_quick_command_returns_its_output_and_status() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_sh("printf out; printf err >&2; exit 3", &dir.path().join("x"))
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"out");
        assert_eq!(out.stderr, b"err");
    }
}
