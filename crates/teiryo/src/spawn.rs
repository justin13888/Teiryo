//! Spawn-on-demand of a local `teiryod`.
//!
//! The TUI manages the daemon's lifecycle no further than this: if the socket
//! is unreachable it spawns `teiryod` detached (tmux's client/server pattern)
//! and retries the connection, and if the daemon there speaks another
//! protocol version it replaces it with this one (see
//! [`crate::client::Client::connect`]). How to spawn is
//! [`teiryo_core::protocol::transport`]'s, which `teiryod bridge` shares;
//! which binary, and how a failure reads, is this module's.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use teiryo_core::protocol::transport::{self, SpawnError};
use tokio::net::UnixStream;

use crate::client::ClientError;

/// Where `teiryod` sits next to the current executable — the common
/// cargo/packaging layout.
fn sibling_daemon() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("teiryod"))
}

/// Locate the `teiryod` binary: next to the current executable first, then
/// `$PATH`.
pub(crate) fn daemon_binary() -> PathBuf {
    match sibling_daemon() {
        Some(sibling) if sibling.is_file() => sibling,
        _ => PathBuf::from("teiryod"),
    }
}

/// How long `teiryod -V` may take before its answer is given up on.
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

/// The protocol version of the `teiryod` this TUI would spawn, from its `-V`;
/// `None` when it cannot be run or does not say. Replacing a stale daemon is
/// worth it only when this is the TUI's own version: anything else would
/// start a daemon just as incompatible as the one it replaced.
pub(crate) async fn installed_protocol() -> Option<u16> {
    let output = tokio::time::timeout(
        VERSION_TIMEOUT,
        tokio::process::Command::new(daemon_binary())
            .arg("-V")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    protocol_of(&String::from_utf8_lossy(&output.stdout))
}

/// The version on the `protocol: vN` line of a `-V` text
/// ([`teiryo_core::version::long_version`]).
fn protocol_of(version_text: &str) -> Option<u16> {
    version_text.lines().find_map(|line| {
        line.strip_prefix("protocol:")?
            .trim()
            .strip_prefix('v')?
            .parse()
            .ok()
    })
}

/// Why the daemon could not even be launched. A missing binary is the common
/// case and is actionable, so it gets its own wording.
fn spawn_error(binary: &Path, e: &io::Error) -> ClientError {
    if e.kind() != io::ErrorKind::NotFound {
        return ClientError::DaemonStart(format!("cannot start {}: {e}", binary.display()));
    }
    let looked = sibling_daemon().map_or_else(
        || "$PATH".to_owned(),
        |p| format!("{} and $PATH", p.display()),
    );
    ClientError::DaemonStart(format!(
        "cannot find the teiryod binary (looked in {looked}) — \
         install it with `mise run install`, or build it with \
         `cargo build -p teiryod` when running from a checkout"
    ))
}

/// Connect to the daemon socket, spawning the daemon if it is not running:
/// [`transport::connect_or_spawn`] with the `teiryod` this TUI finds, and its
/// failures worded for the TUI.
pub async fn connect_or_spawn() -> Result<UnixStream, ClientError> {
    let binary = daemon_binary();
    transport::connect_or_spawn(&binary)
        .await
        .map_err(|e| match e {
            SpawnError::Launch(e) => spawn_error(&binary, &e),
            SpawnError::NeverBound(message) => ClientError::DaemonStart(message),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read from what `-V` actually prints, so the two cannot drift.
    #[test]
    fn protocol_is_read_from_the_version_text() {
        let text = teiryo_core::version::long_version("teiryod", &teiryo_core::build_info!());
        assert_eq!(
            protocol_of(&text),
            Some(teiryo_core::protocol::handshake::PROTOCOL_VERSION)
        );
        assert_eq!(protocol_of("teiryod 1\nprotocol: v9\n"), Some(9));
    }

    /// A `-V` that names no protocol (one from before it did, or not a
    /// teiryod at all) is unknown, never a guess.
    #[test]
    fn a_version_text_without_a_protocol_is_unknown() {
        assert_eq!(protocol_of("teiryod 2026.01.01-abc\ncommit: abc"), None);
        assert_eq!(protocol_of("protocol: ten"), None);
        assert_eq!(protocol_of(""), None);
    }

    #[test]
    fn missing_daemon_error_names_both_ways_to_get_it() {
        let missing = io::Error::from(io::ErrorKind::NotFound);
        let ClientError::DaemonStart(message) =
            spawn_error(Path::new("/nowhere/teiryod"), &missing)
        else {
            panic!("a missing binary is a start failure");
        };
        // Spelled out end to end: the remedy spans two escaped line
        // continuations, and a botched one would only show up as stray
        // whitespace in the sentence the user actually reads.
        assert!(
            message.ends_with(
                "install it with `mise run install`, or build it with \
                 `cargo build -p teiryod` when running from a checkout"
            ),
            "{message}"
        );
    }

    /// The falsifier for the test above: only `NotFound` means "we could not
    /// find it", so any other failure keeps naming the binary it tried.
    #[test]
    fn other_spawn_failures_name_the_binary() {
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        let ClientError::DaemonStart(message) = spawn_error(Path::new("/nowhere/teiryod"), &denied)
        else {
            panic!("a failed start is a start failure");
        };
        assert!(message.contains("/nowhere/teiryod"), "{message}");
        assert!(!message.contains("mise run install"), "{message}");
    }
}
