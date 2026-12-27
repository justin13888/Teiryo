//! How a client reaches a daemon: the stream the handshake and the frames run
//! over, and spawn-on-demand of a local `teiryod`.
//!
//! The protocol is defined over any byte stream ([`Transport`]). A local
//! client uses the daemon's Unix socket, found by [`connect_or_spawn`]; a
//! remote client uses an ssh child's stdio ([`super::ssh`]), at whose far end
//! `teiryod bridge` calls [`connect_or_spawn`] in turn. Both binaries share
//! this one copy of the spawn logic, so a daemon the TUI starts and one the
//! bridge starts are started alike.
//!
//! A spawned daemon is detached (tmux's client/server pattern): it outlives
//! whoever started it and is shared by every later client. That is also why
//! a daemon can be left behind by an upgrade: [`replace_daemon`] is how a
//! client that finds one of another protocol version on the socket stops it,
//! so the next [`connect_or_spawn`] starts the matching one.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;

use crate::paths::{lock_path, log_path, socket_path};

/// A byte stream a client can speak the protocol over: a Unix socket, or the
/// stdio of an ssh child that runs `teiryod bridge`.
pub trait Transport: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin + ?Sized> Transport for T {}

/// A [`Transport`] whose kind is decided at run time.
pub type BoxedTransport = Box<dyn Transport>;

/// Attempts made while waiting for a freshly spawned daemon to bind.
const CONNECT_ATTEMPTS: u32 = 25;
/// Delay between connection attempts.
const CONNECT_BACKOFF: Duration = Duration::from_millis(200);

/// Why [`connect_or_spawn`] found no daemon.
#[derive(Debug)]
pub enum SpawnError {
    /// The daemon binary could not be launched at all. The caller words this:
    /// it knows where it looked for the binary.
    Launch(io::Error),
    /// The daemon was launched but never bound its socket: it died on
    /// startup. A complete sentence that names the socket and the log.
    NeverBound(String),
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnError::Launch(e) => write!(f, "cannot start teiryod: {e}"),
            SpawnError::NeverBound(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SpawnError {}

/// Connect to the daemon socket, spawning `binary` as the daemon if nothing
/// is listening.
///
/// A first straight connect is tried; on failure the daemon is spawned once
/// and the connect retried with a short backoff until it binds.
pub async fn connect_or_spawn(binary: &Path) -> Result<UnixStream, SpawnError> {
    let path = socket_path();
    if let Ok(stream) = UnixStream::connect(&path).await {
        return Ok(stream);
    }

    spawn_daemon(binary).map_err(SpawnError::Launch)?;

    let mut last_err = io::Error::new(io::ErrorKind::ConnectionRefused, "daemon did not start");
    for _ in 0..CONNECT_ATTEMPTS {
        tokio::time::sleep(CONNECT_BACKOFF).await;
        match UnixStream::connect(&path).await {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = e,
        }
    }
    // The daemon was spawned but never bound: it died on startup, and its
    // output went to the log file.
    Err(SpawnError::NeverBound(match log_path() {
        Some(log) => format!(
            "teiryod started but never bound {} ({last_err}) — see {}",
            path.display(),
            log.display()
        ),
        None => format!(
            "teiryod started but never bound {} ({last_err})",
            path.display()
        ),
    }))
}

/// How long a daemon asked to stop with SIGTERM has before it is killed.
/// Normally it is gone at once; one renewing a login finishes that first, for
/// which it allows itself a little less than this.
const TERM_GRACE: Duration = Duration::from_secs(35);
/// How long a killed daemon has to release its instance lock.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// Delay between checks of the instance lock while a daemon stops.
const LOCK_POLL: Duration = Duration::from_millis(100);

/// Stop the daemon at the far end of `stream`, a connection to the daemon
/// socket, and wait until it has released the instance lock, so the next
/// [`connect_or_spawn`] starts a daemon of the caller's choosing.
///
/// For a daemon that speaks another protocol version: one left running across
/// an upgrade. A daemon keeps no state that a restart loses (storage writes
/// are synchronous, and the next one re-reads everything), so replacing it is
/// always safe. Only a daemon of this user is touched: the socket lives in a
/// per-user directory, and the peer's uid is checked all the same, so on a
/// host shared by several users nobody else's daemon is ever signalled.
///
/// The daemon's pid is the socket peer's, read and signalled while `stream`
/// is still open, so it cannot have been reused by another process. SIGTERM
/// first, which the daemon handles by unlinking its socket; SIGKILL after
/// [`TERM_GRACE`]. Done is when the instance lock is free, not when the pid
/// is gone: a zombie keeps its pid but no longer holds the lock.
pub async fn replace_daemon(stream: UnixStream) -> io::Result<()> {
    let cred = stream.peer_cred()?;
    let pid = cred
        .pid()
        .ok_or_else(|| io::Error::other("the OS does not name the daemon's process"))?;
    // SAFETY: getuid cannot fail and only reads process state.
    let uid = unsafe { libc::getuid() };
    if cred.uid() != uid {
        return Err(io::Error::other(format!(
            "the daemon (pid {pid}) runs as uid {}, not as this user",
            cred.uid()
        )));
    }
    stop(
        pid,
        &lock_path(&socket_path()),
        stream,
        TERM_GRACE,
        KILL_GRACE,
    )
    .await
}

/// Signal `pid` to stop, then wait for `lock` to be free; SIGKILL once
/// `term_grace` runs out. `held` is dropped only after the first signal, so
/// `pid` cannot be reused before it is sent.
async fn stop<T>(
    pid: libc::pid_t,
    lock: &Path,
    held: T,
    term_grace: Duration,
    kill_grace: Duration,
) -> io::Result<()> {
    send_signal(pid, libc::SIGTERM)?;
    drop(held);
    if wait_unlocked(lock, term_grace).await? {
        return Ok(());
    }
    send_signal(pid, libc::SIGKILL)?;
    if wait_unlocked(lock, kill_grace).await? {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "teiryod (pid {pid}) still holds {} after SIGKILL",
        lock.display()
    )))
}

/// `kill(pid, signal)`, where a process already gone is success.
fn send_signal(pid: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: kill only sends a signal; pid is a positive process id.
    if unsafe { libc::kill(pid, signal) } == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(err)
    }
}

/// Poll `lock` until no process holds it (`true`) or `limit` passes
/// (`false`).
async fn wait_unlocked(lock: &Path, limit: Duration) -> io::Result<bool> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if lock_is_free(lock)? {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(LOCK_POLL).await;
    }
}

/// Whether nobody holds the daemon's instance lock: it can be taken without
/// waiting, and is released again at once. A lock file that does not exist is
/// held by nobody.
fn lock_is_free(lock: &Path) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lock)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    // SAFETY: the descriptor is open for the duration of the call; closing
    // `file` releases the lock again.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(err)
    }
}

/// Where the spawned daemon's stdout/stderr go: the log file, so that a
/// failure *before* the daemon initialises `tracing` — a panic, a linker
/// error — is still recoverable. Falls back to discarding output rather than
/// refusing to start the daemon at all.
fn daemon_output() -> Stdio {
    let opened = log_path().and_then(|path| {
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    });
    opened.map_or_else(Stdio::null, Stdio::from)
}

/// Wait on `child` in the background. Nothing here waits on the daemon inline —
/// it deliberately outlives its spawner — but a `Child` dropped unwaited leaves
/// the daemon `<defunct>` in our process table for as long as we run, and the
/// TUI's reconnect loop may spawn one per backoff step for as long as the
/// socket is down. The thread parks in `wait` and dies with the process, which
/// reparents a daemon that is still running to init.
fn reap_in_background(mut child: Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

/// The variables a spawned daemon keeps from its spawner's environment,
/// besides every `TEIRYO_*` one ([`INHERITED_PREFIX`]). The daemon is shared by
/// every later client, from any shell, for as long as it runs, so it must not
/// carry whatever the first client's shell happened to hold: per-directory
/// mise `[env]` values, proxy and certificate settings, `cargo run`'s
/// variables.
///
/// `HOME`, `TMPDIR` and the `XDG_*` base directories are what the socket,
/// database, config and log paths resolve from; dropping one would make the
/// daemon bind or write somewhere other than where its clients look.
const INHERITED: &[&str] = &[
    "HOME",
    "PATH",
    "USER",
    "TMPDIR",
    "LANG",
    "TEIRYOD_LOG",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
];

/// The prefix of the daemon's own settings (`TEIRYO_CLAUDE_ACCOUNTS`,
/// `TEIRYO_CLAUDE_BASE_URL`, …), all of which a spawned daemon keeps.
const INHERITED_PREFIX: &[u8] = b"TEIRYO_";

/// Whether a spawned daemon keeps the variable `name`.
fn inherited(name: &OsStr) -> bool {
    let name = name.as_bytes();
    name.starts_with(INHERITED_PREFIX) || INHERITED.iter().any(|kept| kept.as_bytes() == name)
}

/// The command that starts `binary` as the daemon: [`detached`], with an
/// environment of only the variables of `env` that [`inherited`] keeps.
/// Production passes [`std::env::vars_os`]; tests pass their own. Stdio is
/// the caller's to set.
fn daemon_command(binary: &Path, env: impl IntoIterator<Item = (OsString, OsString)>) -> Command {
    let mut cmd = detached(binary);
    cmd.env_clear()
        .envs(env.into_iter().filter(|(name, _)| inherited(name)));
    cmd
}

/// Spawn `teiryod` detached: in a session of its own, so it has no
/// controlling terminal and its spawner's terminal (or ssh session) closing
/// cannot signal it; with `/` as its working directory, so it never pins the
/// directory it was launched from (and with it a volume that could otherwise
/// be ejected); with only the environment [`daemon_command`] keeps; and with
/// stdio routed away from its spawner's.
fn spawn_daemon(binary: &Path) -> io::Result<()> {
    let mut cmd = daemon_command(binary, std::env::vars_os());
    cmd.stdin(Stdio::null())
        .stdout(daemon_output())
        .stderr(daemon_output());
    cmd.spawn().map(reap_in_background)
}

/// `binary` as a command that starts in a new session with `/` as its
/// working directory. Stdio is the caller's to set.
fn detached(binary: &Path) -> Command {
    use std::os::unix::process::CommandExt;

    let mut cmd = Command::new(binary);
    cmd.current_dir("/");
    // SAFETY: runs in the forked child before exec, where only
    // async-signal-safe calls are allowed; setsid is one, and nothing here
    // allocates.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in daemon: a process that holds `lock` (as the real one holds
    /// its instance lock) until it exits, ignoring SIGTERM when `stubborn`.
    /// Returns once the lock is held.
    fn lock_holder(lock: &Path, stubborn: bool) -> Child {
        use std::io::BufRead;

        let mut child = Command::new("perl")
            .arg("-e")
            .arg(
                r#"use Fcntl ":flock";
                   $SIG{TERM} = "IGNORE" if $ARGV[1];
                   open(my $f, ">>", $ARGV[0]) or die "open: $!";
                   flock($f, LOCK_EX) or die "flock: $!";
                   $| = 1; print "locked\n"; sleep 30;"#,
            )
            .arg(lock)
            .arg(if stubborn { "1" } else { "0" })
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("perl should be spawnable");
        let mut line = String::new();
        io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "locked\n");
        child
    }

    fn pid_of(child: &Child) -> libc::pid_t {
        libc::pid_t::try_from(child.id()).expect("a pid fits in pid_t")
    }

    /// A daemon that honours SIGTERM is stopped by it alone, well inside its
    /// grace period, and its lock is free afterwards.
    #[tokio::test]
    async fn stop_ends_a_daemon_with_sigterm() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("teiryo.lock");
        let mut child = lock_holder(&lock, false);
        assert!(!lock_is_free(&lock).unwrap(), "the stand-in holds the lock");

        let started = std::time::Instant::now();
        stop(
            pid_of(&child),
            &lock,
            (),
            Duration::from_secs(10),
            Duration::ZERO,
        )
        .await
        .expect("SIGTERM is enough");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(lock_is_free(&lock).unwrap());
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGTERM));
    }

    /// The falsifier for the test above: a daemon that ignores SIGTERM is
    /// killed once the grace period runs out.
    #[tokio::test]
    async fn stop_kills_a_daemon_that_ignores_sigterm() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("teiryo.lock");
        let mut child = lock_holder(&lock, true);

        stop(
            pid_of(&child),
            &lock,
            (),
            Duration::from_millis(300),
            Duration::from_secs(5),
        )
        .await
        .expect("SIGKILL ends it");
        assert!(lock_is_free(&lock).unwrap());
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    /// No lock file means no daemon, and a process already gone is not an
    /// error: there is nothing left to stop.
    #[tokio::test]
    async fn stopping_what_is_already_gone_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("missing.lock");
        assert!(lock_is_free(&lock).unwrap());

        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        let pid = pid_of(&child);
        child.wait().unwrap();
        stop(pid, &lock, (), Duration::ZERO, Duration::ZERO)
            .await
            .expect("a reaped pid is already stopped");
    }

    /// The peer of a socket this process both listens and connects on is this
    /// process, of this user: `replace_daemon`'s checks read the right end.
    #[tokio::test]
    async fn the_socket_peer_is_the_listening_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        let _listener = tokio::net::UnixListener::bind(&path).unwrap();
        let stream = UnixStream::connect(&path).await.unwrap();
        let cred = stream.peer_cred().unwrap();
        assert_eq!(
            cred.pid(),
            Some(libc::pid_t::try_from(std::process::id()).unwrap())
        );
        // SAFETY: getuid cannot fail.
        assert_eq!(cred.uid(), unsafe { libc::getuid() });
    }

    /// The spawned daemon leads a session of its own and runs from `/`, so it
    /// neither shares its spawner's terminal session nor pins its directory.
    #[test]
    fn detached_child_has_its_own_session_and_root_cwd() {
        use std::io::BufRead;

        let mut child = detached(Path::new("/bin/sh"))
            .arg("-c")
            .arg("pwd; exec sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("/bin/sh should be spawnable");
        let mut cwd = String::new();
        io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut cwd)
            .unwrap();
        let pid = i32::try_from(child.id()).expect("a pid fits in pid_t");
        // SAFETY: getsid only reads the process table.
        let sid = unsafe { libc::getsid(pid) };
        // SAFETY: getsid(0) is the caller's own session.
        let ours = unsafe { libc::getsid(0) };
        child.kill().ok();
        child.wait().ok();

        assert_eq!(cwd.trim_end(), "/");
        assert_eq!(sid, pid, "the child leads a new session");
        assert_ne!(sid, ours);
    }

    /// A daemon spawned from a shell with arbitrary extra variables starts
    /// with only the allowlisted ones and the `TEIRYO_*` settings: the child
    /// is `env` itself, so its output is exactly the environment it got.
    #[test]
    fn daemon_command_passes_only_the_allowlist() {
        let parent = [
            ("HOME", "/home/u"),
            ("PATH", "/usr/bin:/bin"),
            ("USER", "u"),
            ("TMPDIR", "/tmp/u"),
            ("LANG", "C.UTF-8"),
            ("TEIRYOD_LOG", "debug"),
            ("XDG_CONFIG_HOME", "/home/u/.config"),
            ("XDG_DATA_HOME", "/home/u/.local/share"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("TEIRYO_CLAUDE_BASE_URL", "http://127.0.0.1:1"),
            ("HTTPS_PROXY", "http://proxy:3128"),
            ("SSL_CERT_FILE", "/etc/custom.pem"),
            ("CARGO_MANIFEST_DIR", "/src/teiryo"),
            ("MISE_ENV_VALUE", "x"),
            // Neither a prefix match nor a case-insensitive one.
            ("TEIRYO", "bare"),
            ("teiryo_lower", "x"),
            ("HOMEDIR", "/elsewhere"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));

        let output = daemon_command(Path::new("/usr/bin/env"), parent)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .expect("/usr/bin/env should be spawnable");
        assert!(output.status.success());
        let mut got: Vec<String> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        got.sort();

        let mut want = vec![
            "HOME=/home/u",
            "LANG=C.UTF-8",
            "PATH=/usr/bin:/bin",
            "TEIRYOD_LOG=debug",
            "TEIRYO_CLAUDE_BASE_URL=http://127.0.0.1:1",
            "TMPDIR=/tmp/u",
            "USER=u",
            "XDG_CONFIG_HOME=/home/u/.config",
            "XDG_DATA_HOME=/home/u/.local/share",
            "XDG_RUNTIME_DIR=/run/user/1000",
        ];
        want.sort_unstable();
        assert_eq!(got, want);
    }

    /// The falsifier for the test above: the test process's own environment
    /// (cargo sets `CARGO_*` for every test run) never leaks past the clear.
    #[test]
    fn daemon_command_does_not_inherit_the_real_environment() {
        let output = daemon_command(Path::new("/usr/bin/env"), std::iter::empty())
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .expect("/usr/bin/env should be spawnable");
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "");
    }

    /// A zombie keeps its pid valid for the life of its parent, so polling the
    /// pid is what separates "reaped" from "still sitting in our process
    /// table": without the background `wait` this never reaches `ESRCH`.
    #[test]
    fn reaped_child_leaves_no_zombie() {
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("/bin/sh should be spawnable");
        let pid = i32::try_from(child.id()).expect("a pid fits in pid_t");
        reap_in_background(child);

        for _ in 0..200 {
            // SAFETY: signal 0 performs no delivery, only an existence check.
            if unsafe { libc::kill(pid, 0) } == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("pid {pid} still exists: the child was never reaped");
    }
}
