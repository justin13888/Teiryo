//! `teiryod account`, run as the built binary against a stand-in `claude` and
//! a stand-in provider, with every directory in a scratch one.
//!
//! Not on macOS, where the socket and its lock are in a directory no
//! environment variable moves: these tests would take the real daemon's lock.
#![cfg(not(target_os = "macos"))]

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use teiryo_core::rollover::detect;
use teiryo_core::{
    Account, AccountId, PollEvent, PollId, PollOutcome, PollTrigger, QuotaUnit, QuotaWindow,
    ResetKind, Storage, WindowId, WindowScope,
};

const TEIRYOD: &str = env!("CARGO_BIN_EXE_teiryod");
const HOME_UUID: &str = "11111111-1111-4111-8111-111111111111";
const WORK_UUID: &str = "22222222-2222-4222-8222-222222222222";

/// Both of an account's UUIDs are the same one here, for short.
fn id_of(uuid: &str) -> String {
    format!("claude:{uuid}:{uuid}")
}

/// Answers for the provider. The access token says whose login it is: what
/// the profile of `access-<uuid>` names is `<uuid>`.
struct Provider {
    url: String,
    /// `<path> <token>` of each request.
    seen: Arc<Mutex<Vec<String>>>,
}

impl Provider {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let mut sock = sock.unwrap();
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && sock.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let path = head.split(' ').nth(1).unwrap_or("").to_owned();
                let token = head
                    .lines()
                    .filter_map(|l| l.split_once(": "))
                    .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                    .map_or("", |(_, v)| v.trim_start_matches("Bearer "))
                    .to_owned();
                let uuid = token.trim_start_matches("access-");
                let body = if path.ends_with("/profile") {
                    format!(
                        r#"{{"account":{{"uuid":"{uuid}","email":"{}@example.com"}},"organization":{{"uuid":"{uuid}"}}}}"#,
                        &uuid[..1]
                    )
                } else {
                    r#"{"five_hour":{"utilization":10},"seven_day":{"utilization":20}}"#.into()
                };
                log.lock().unwrap().push(format!("{path} {token}"));
                let _ = write!(
                    sock,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { url, seen }
    }

    fn saw(&self, request: &str) -> bool {
        self.seen.lock().unwrap().iter().any(|r| r == request)
    }
}

struct Scratch {
    dir: tempfile::TempDir,
    provider: Provider,
}

impl Scratch {
    fn new() -> Self {
        // Under /tmp by name: a long $TMPDIR would push the socket's path past
        // what can be bound, and the daemon to a shared fallback.
        let dir = tempfile::Builder::new()
            .prefix("teiryod-acc-")
            .tempdir_in("/tmp")
            .unwrap();
        for sub in ["home/.claude", "run", "data", "config", "bin"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        // The user's own Claude Code login, which nothing here may touch.
        std::fs::write(dir.path().join("home/.claude/.credentials.json"), "theirs").unwrap();
        Self {
            dir,
            provider: Provider::start(),
        }
    }

    fn path(&self, sub: &str) -> PathBuf {
        self.dir.path().join(sub)
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(TEIRYOD);
        cmd.env_clear()
            .env("HOME", self.path("home"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("TEIRYO_CLAUDE_BASE_URL", &self.provider.url)
            .stdin(Stdio::null());
        cmd
    }

    fn account(&self, args: &[&str]) -> Output {
        self.command().arg("account").args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.account(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn refused(&self, args: &[&str]) -> String {
        let out = self.account(args);
        assert_eq!(out.status.code(), Some(1), "{args:?} was not refused");
        String::from_utf8(out.stderr).unwrap()
    }

    /// Have the stand-in `claude` sign in as `uuid` from now on.
    fn browser_is(&self, uuid: &str) {
        let path = self.path("bin/claude");
        let script = format!(
            "#!/bin/sh\nprintf '%s' '{{\"claudeAiOauth\":{{\"accessToken\":\"access-{uuid}\",\
             \"refreshToken\":\"refresh-{uuid}\",\"expiresAt\":99999999999999,\
             \"refreshTokenExpiresAt\":4102444800000}}}}' > \"$CLAUDE_CONFIG_DIR/.credentials.json\"\n"
        );
        // Through a child, so that no fork of a parallel test inherits the
        // script open for writing and makes running it fail with ETXTBSY.
        let status = Command::new("/bin/sh")
            .args(["-c", "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"", "_"])
            .arg(script)
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn data(&self) -> PathBuf {
        self.path("data").join(teiryo_core::paths::DATA_DIR_NAME)
    }

    fn start_daemon(&self) -> Daemon {
        let child = self
            .command()
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Daemon(child);
        let socket = self.path("run").join(teiryo_core::paths::SOCKET_NAME);
        wait_for("the socket", || socket.exists());
        daemon
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what} never came");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A backup folder: `polls` polls under the old `claude:default`, and an
/// identity. The returned storage keeps the polls in the write-ahead log, as a
/// killed daemon would.
fn backup(dir: &Path, uuid: &str, polls: usize) -> Storage {
    backup_of(dir, uuid, (0..polls).map(|_| (Utc::now(), 5.0, None)))
}

/// As [`backup`], of polls that found `used` percent of a week ending at a
/// given time, with the rollovers the daemon would have recorded.
fn backup_of(
    dir: &Path,
    uuid: &str,
    polls: impl IntoIterator<Item = (DateTime<Utc>, f64, Option<DateTime<Utc>>)>,
) -> Storage {
    std::fs::create_dir_all(dir).unwrap();
    let mut storage = Storage::open(&dir.join("teiryo.db")).unwrap();
    let account = Account {
        id: AccountId::from("claude:default"),
        provider: "claude".into(),
        label: "default".into(),
    };
    storage.upsert_account(&account).unwrap();
    let mut prev: Option<(DateTime<Utc>, Vec<QuotaWindow>)> = None;
    for (ts, used, reset_at) in polls {
        let windows = vec![QuotaWindow {
            id: WindowId::from("weekly"),
            label: "Weekly".into(),
            scope: WindowScope::AccountWide,
            reset_kind: ResetKind::Rolling(Duration::from_secs(7 * 86_400)),
            unit: QuotaUnit::Percent,
            used,
            limit: Some(100.0),
            reset_at,
        }];
        let event = PollEvent {
            id: PollId::generate(),
            ts,
            provider: "claude".into(),
            account: account.id.clone(),
            trigger: PollTrigger::Scheduled,
            outcome: PollOutcome::Success {
                windows: windows.clone(),
            },
            latency_ms: 1,
        };
        let rollovers = prev.as_ref().map_or_else(Vec::new, |(before, old)| {
            detect(&account.id, old, &windows, event.id, Some(*before), ts)
        });
        storage.record_poll(&event, &windows, &rollovers).unwrap();
        prev = Some((ts, windows));
        // Ids are in the order of time only across milliseconds.
        std::thread::sleep(Duration::from_millis(2));
    }
    std::fs::write(
        dir.join("identity.json"),
        format!(
            r#"{{"accountUuid":"{uuid}","organizationUuid":"{uuid}","emailAddress":"{}@example.com"}}"#,
            &uuid[..1]
        ),
    )
    .unwrap();
    storage
}

/// The migration, start to finish: two histories imported, one account signed
/// in to and one left archived, and the daemon polling the first.
#[test]
fn histories_are_imported_and_a_sign_in_goes_on_from_its_own() {
    let scratch = Scratch::new();
    let (home, work) = (scratch.path("home-backup"), scratch.path("work-backup"));
    let _open = (backup(&home, HOME_UUID, 3), backup(&work, WORK_UUID, 2));
    let files = ["teiryo.db", "teiryo.db-wal", "identity.json"];
    let before = files.map(|f| std::fs::read(home.join(f)).unwrap());

    let home_arg = home.to_str().unwrap();
    let out = scratch.ok(&["import", home_arg, "--dry-run"]);
    assert!(
        out.starts_with("Would import 3 polls (3 readings)"),
        "{out}"
    );
    assert!(scratch.ok(&["ls"]).contains("No accounts yet"));

    let out = scratch.ok(&["import", home_arg]);
    assert!(out.starts_with("Imported 3 polls"), "{out}");
    assert!(out.contains(&id_of(HOME_UUID)), "{out}");
    let out = scratch.ok(&["import", home_arg]);
    assert!(out.starts_with("Already had 3 polls"), "{out}");
    assert!(out.contains("teiryod is still stopped"), "{out}");
    let out = scratch.ok(&["import", home_arg, "--dry-run"]);
    assert!(out.starts_with("Already had 3 polls"), "{out}");
    scratch.ok(&["import", work.to_str().unwrap(), "--label", "work"]);
    assert_eq!(
        files.map(|f| std::fs::read(home.join(f)).unwrap()),
        before,
        "the backup was changed"
    );

    scratch.browser_is(HOME_UUID);
    let out = scratch.ok(&["add"]);
    assert!(out.starts_with("Added 1@example.com"), "{out}");
    assert!(out.contains("Goes on from its 3 polls"), "{out}");
    assert!(
        !out.contains("access-") && !out.contains("refresh-"),
        "{out}"
    );

    let list = scratch.ok(&["ls"]);
    assert!(
        list.contains("login ends on 20") || list.contains("login ends on 21"),
        "{list}"
    );
    assert!(
        list.contains("work\n") && list.contains("archived"),
        "{list}"
    );

    let _daemon = scratch.start_daemon();
    let usage = |uuid| format!("/api/oauth/usage access-{uuid}");
    wait_for("the first poll", || scratch.provider.saw(&usage(HOME_UUID)));
    let extent = |uuid: &str| {
        Storage::open(&scratch.data().join("teiryo.db"))
            .unwrap()
            .extent(&AccountId(id_of(uuid)))
            .unwrap()
            .polls
    };
    wait_for("the poll's record", || extent(HOME_UUID) == 4);
    assert_eq!(extent(WORK_UUID), 2);

    assert_eq!(
        std::fs::read_to_string(scratch.path("home/.claude/.credentials.json")).unwrap(),
        "theirs"
    );
    let log = std::fs::read_to_string(scratch.data().join("teiryo.log")).unwrap();
    assert!(
        !log.contains("access-") && !log.contains("refresh-"),
        "{log}"
    );
}

#[test]
fn moving_history_needs_the_daemon_stopped_and_signing_in_does_not() {
    let scratch = Scratch::new();
    std::fs::create_dir_all(scratch.path("config/teiryo")).unwrap();
    // The shortest cadence, so the daemon looks for accounts every 10 s.
    std::fs::write(
        scratch.path("config/teiryo/config.toml"),
        "poll_interval_secs = 10\n",
    )
    .unwrap();
    let dir = scratch.path("backup");
    drop(backup(&dir, HOME_UUID, 1));
    let daemon = scratch.start_daemon();
    let dir = dir.to_str().unwrap();
    assert!(scratch
        .refused(&["import", dir])
        .contains("teiryod is running"));
    assert!(scratch
        .refused(&["merge", "a", "b"])
        .contains("teiryod is running"));

    scratch.browser_is(WORK_UUID);
    scratch.ok(&["add", "--label", "work"]);
    let usage = format!("/api/oauth/usage access-{WORK_UUID}");
    wait_for("the new account's poll", || scratch.provider.saw(&usage));

    drop(daemon);
    scratch.ok(&["import", dir]);
}

#[test]
fn the_wrong_account_in_the_browser_changes_nothing() {
    let scratch = Scratch::new();
    scratch.browser_is(HOME_UUID);
    scratch.ok(&["add", "--label", "home"]);
    scratch.browser_is(WORK_UUID);
    let err = scratch.refused(&["add", "--account", "home"]);
    assert!(err.contains("signed in as 2@example.com"), "{err}");
    assert!(!scratch.ok(&["ls"]).contains(WORK_UUID));

    scratch.browser_is(HOME_UUID);
    let out = scratch.ok(&["add", "--account", "home"]);
    assert!(out.starts_with("Renewed home"), "{out}");
}

#[test]
fn a_removed_account_keeps_its_name_and_can_then_be_merged() {
    let scratch = Scratch::new();
    let dir = scratch.path("backup");
    drop(backup(&dir, HOME_UUID, 2));
    scratch.ok(&["import", dir.to_str().unwrap(), "--into", "claude:old"]);
    for (uuid, name) in [(HOME_UUID, "home"), (WORK_UUID, "work")] {
        scratch.browser_is(uuid);
        scratch.ok(&["add", "--label", name]);
    }
    let store = scratch.data().join("accounts/claude");
    let mode = std::fs::metadata(&store).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);

    // No stand-in browser is needed: it is refused before one opens.
    let err = scratch.refused(&["add", "--account", "claude:old"]);
    assert!(err.contains("no sign-in can match"), "{err}");

    scratch.ok(&["label", "work", "office"]);
    assert!(scratch
        .refused(&["merge", "office", "home"])
        .contains("still has a login"));
    scratch.ok(&["rm", "office"]);
    let list = scratch.ok(&["ls"]);
    assert!(list.contains("office\n"), "{list}");
    let logins = std::fs::read_dir(&store)
        .unwrap()
        .filter(|e| {
            let path = e.as_ref().unwrap().path();
            path.extension().is_some_and(|x| x == "json")
        })
        .count();
    assert_eq!(logins, 1);

    let out = scratch.ok(&["merge", "claude:old", "home"]);
    assert!(out.starts_with("Moved 2 polls"), "{out}");
    assert!(!scratch.ok(&["ls"]).contains("claude:old"));
}

/// Which instance lock a process looks at depends on its runtime directory,
/// which a shell from `su` does not have. The history's own lock is the same.
#[test]
fn a_daemon_is_noticed_from_a_shell_with_another_runtime_directory() {
    let scratch = Scratch::new();
    let dir = scratch.path("backup");
    drop(backup(&dir, HOME_UUID, 1));
    std::fs::create_dir(scratch.path("elsewhere")).unwrap();
    let import = || {
        scratch
            .command()
            .env("XDG_RUNTIME_DIR", scratch.path("elsewhere"))
            .args(["account", "import"])
            .arg(&dir)
            .output()
            .unwrap()
    };
    let daemon = scratch.start_daemon();
    // Taken just after the socket appears.
    wait_for("the refusal", || {
        let out = import();
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("teiryod is running")
    });
    drop(daemon);
    assert!(import().status.success());
}

/// A server that has granted a renewal has ended the old login, so a daemon
/// told to stop meanwhile stores the new one first.
#[test]
fn stopping_during_a_renewal_keeps_the_login() {
    let scratch = Scratch::new();
    let store = scratch.data().join("accounts/claude");
    std::fs::create_dir_all(&store).unwrap();
    let login = store.join(format!("{HOME_UUID}_{HOME_UUID}.json"));
    std::fs::write(
        &login,
        r#"{"claudeAiOauth":{"accessToken":"old","refreshToken":"spent","expiresAt":1}}"#,
    )
    .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/token", listener.local_addr().unwrap());
    let (asked, was_asked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let _ = sock.read(&mut [0u8; 4096]);
        asked.send(()).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        let body = r#"{"access_token":"new","refresh_token":"rotated","expires_in":3600}"#;
        let _ = write!(
            sock,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    let mut daemon = Daemon(
        scratch
            .command()
            .env("TEIRYO_CLAUDE_TOKEN_URL", url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    was_asked.recv_timeout(Duration::from_secs(20)).unwrap();
    let pid = daemon.0.id().to_string();
    // Twice, as from two clients replacing the same daemon.
    for _ in 0..2 {
        let killed = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
        assert!(killed.success());
        std::thread::sleep(Duration::from_millis(100));
    }
    wait_for("the daemon's end", || {
        daemon.0.try_wait().unwrap().is_some()
    });
    assert!(daemon.0.wait().unwrap().success());
    let stored = std::fs::read_to_string(&login).unwrap();
    assert!(stored.contains("rotated"), "{stored}");
}

/// A copy of teiryo's own data directory is a backup too, accounts and all.
#[test]
fn a_database_of_several_accounts_is_restored_as_it_was() {
    let scratch = Scratch::new();
    for (uuid, name) in [(HOME_UUID, "home"), (WORK_UUID, "work")] {
        let dir = scratch.path(name);
        drop(backup(&dir, uuid, 2));
        let out = scratch.ok(&["import", dir.to_str().unwrap(), "--label", name]);
        assert!(out.contains("(new here)"), "{out}");
    }
    let before = scratch.ok(&["ls"]);
    let copy = scratch.path("copy");
    std::fs::rename(scratch.data(), &copy).unwrap();
    assert!(scratch.ok(&["ls"]).contains("No accounts yet"));
    let copy = copy.to_str().unwrap();
    let out = scratch.ok(&["import", copy]);
    assert_eq!(out.matches("Imported 2 polls").count(), 2, "{out}");
    assert_eq!(scratch.ok(&["ls"]), before);
    let out = scratch.ok(&["import", copy]);
    assert_eq!(out.matches("Already had 2 polls").count(), 2, "{out}");
    assert!(!out.contains("new here"), "{out}");
}

/// What `teiryod account export` is for: a history from before accounts had
/// ids, taken from under the daemon that is recording it.
#[test]
fn a_history_is_exported_beside_a_running_daemon_and_imported_elsewhere() {
    let theirs = Scratch::new();
    // Open, so that the polls stay in the write-ahead log.
    let _open = backup(&theirs.data(), HOME_UUID, 3);
    std::fs::remove_file(theirs.data().join("identity.json")).unwrap();
    let claude_json = format!(
        r#"{{"oauthAccount":{{"accountUuid":"{HOME_UUID}","organizationUuid":"{HOME_UUID}",
            "emailAddress":"1@example.com","displayName":"private"}},"other":"private"}}"#
    );
    std::fs::write(theirs.path("home/.claude.json"), claude_json).unwrap();
    let _daemon = theirs.start_daemon();

    let dir = theirs.path("new/export");
    let arg = dir.to_str().unwrap();
    let out = theirs.ok(&["export", arg]);
    assert!(out.contains("3 polls (3 readings)"), "{out}");
    assert!(out.contains(&id_of(HOME_UUID)), "{out}");
    let mode = dir.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    assert_eq!(files, ["identity.json", "teiryo.db"]);
    let identity = std::fs::read_to_string(dir.join("identity.json")).unwrap();
    assert!(!identity.contains("private"), "{identity}");

    let ours = Scratch::new();
    let out = ours.ok(&["import", arg]);
    assert!(out.starts_with("Imported 3 polls (3 readings)"), "{out}");
    assert!(out.contains("as 1@example.com"), "{out}");
    assert!(out.contains(&id_of(HOME_UUID)), "{out}");

    // Neither an earlier export nor teiryo's own data is written over.
    let err = theirs.refused(&["export", arg]);
    assert!(err.contains("exists already"), "{err}");
    let data = theirs.data();
    let err = theirs.refused(&["export", data.to_str().unwrap()]);
    assert!(err.contains("exists already"), "{err}");
}

#[test]
fn an_export_without_an_identity_is_imported_with_into() {
    let scratch = Scratch::new();
    let dir = scratch.path("export");
    let arg = dir.to_str().unwrap();
    let err = scratch.refused(&["export", arg]);
    assert!(err.contains("no database"), "{err}");
    assert!(!scratch.data().exists(), "an export created a database");

    drop(backup(&scratch.data(), HOME_UUID, 2));
    std::fs::remove_file(scratch.data().join("identity.json")).unwrap();
    // As after logging out.
    std::fs::write(scratch.path("home/.claude.json"), "{}").unwrap();
    let out = scratch.ok(&["export", arg]);
    assert!(
        out.contains("--into") && out.contains("names no account"),
        "{out}"
    );
    assert!(!dir.join("identity.json").exists());

    let ours = Scratch::new();
    assert!(ours.refused(&["import", arg]).contains("--into"));
    let out = ours.ok(&["import", arg, "--into", "claude:old"]);
    assert!(out.starts_with("Imported 2 polls"), "{out}");

    // Under ids of their own, accounts need no identity.
    let dir = ours.path("export");
    let out = ours.ok(&["export", dir.to_str().unwrap()]);
    assert!(
        out.contains("claude:old") && !out.contains("--into"),
        "{out}"
    );
}

/// Claude Code was switched to another account and back: the switches are
/// pointed out, and the times given split the history as they are.
#[test]
fn a_history_of_two_accounts_is_warned_about_and_imported_in_parts() {
    let scratch = Scratch::new();
    let dir = scratch.path("backup");
    let at = |hour| {
        Utc.with_ymd_and_hms(2026, 1, 5, 0, 0, 0).unwrap()
            + chrono::Duration::hours(hour)
            + chrono::Duration::milliseconds(123)
    };
    let (home, work) = (Some(at(100)), Some(at(60)));
    let polls = [
        (at(0), 40.0, home),
        (at(1), 41.0, home),
        (at(2), 5.0, work),
        (at(3), 42.0, home),
        (at(4), 43.0, home),
    ];
    drop(backup_of(&dir, HOME_UUID, polls));
    let dir = dir.to_str().unwrap();
    let work_id = id_of(WORK_UUID);

    let out = scratch.ok(&["import", dir, "--dry-run"]);
    assert!(out.starts_with("Would import 5 polls"), "{out}");
    assert!(out.contains("Warning:"), "{out}");
    assert!(out.contains("used 41% -> 5%"), "{out}");
    assert!(!out.contains("restore a copy"), "{out}");
    // Each switch is on a line of its own that starts with its time.
    let times: Vec<&str> = out
        .lines()
        .filter(|line| line.contains("(the reading before:"))
        .map(|line| line.split_whitespace().next().unwrap())
        .collect();
    let [away, back] = times[..] else {
        panic!("not two switches: {out}");
    };
    for (time, hour) in [(away, 2), (back, 3)] {
        assert_eq!(DateTime::parse_from_rfc3339(time).unwrap(), at(hour));
    }

    // Whole, it is what identity.json says it is.
    let err = scratch.refused(&["import", dir, "--into", &work_id]);
    assert!(err.contains("--from"), "{err}");

    let out = scratch.ok(&["import", dir, "--until", away]);
    assert!(out.starts_with("Imported 2 polls"), "{out}");
    assert!(out.contains(&id_of(HOME_UUID)), "{out}");
    assert!(!out.contains("Warning:"), "{out}");
    let part = ["--from", away, "--until", back, "--into", &work_id];
    let out = scratch.ok(&[&["import", dir][..], &part].concat());
    assert!(out.starts_with("Imported 1 polls"), "{out}");
    assert!(out.contains("before --from: 1"), "{out}");
    let out = scratch.ok(&["import", dir, "--from", back]);
    assert!(out.starts_with("Imported 2 polls"), "{out}");
    let err = scratch.refused(&["import", dir, "--from", "2027-01-01"]);
    assert!(err.contains("no polls in that time range"), "{err}");

    let storage = Storage::open(&scratch.data().join("teiryo.db")).unwrap();
    for (uuid, polls) in [(HOME_UUID, 4), (WORK_UUID, 1)] {
        let id = AccountId(id_of(uuid));
        assert_eq!(storage.extent(&id).unwrap().polls, polls);
        let resets = storage.rollovers(&id, None, at(-1), at(1000)).unwrap();
        assert!(resets.is_empty(), "{resets:?}");
    }
}

/// The other account shows no weekly reset at first. The warning also gives
/// the first poll without one, and a split there leaves no false reset.
#[test]
fn a_switch_to_an_account_without_a_reset_yet_can_be_split_at_its_first_poll() {
    let scratch = Scratch::new();
    let dir = scratch.path("backup");
    let at = |hour| Utc.with_ymd_and_hms(2026, 1, 5, hour, 0, 0).unwrap();
    let week = |hours| Some(at(0) + chrono::Duration::hours(hours));
    let polls = [
        (at(0), 40.0, week(100)),
        (at(1), 0.0, None),
        (at(2), 1.0, week(170)),
    ];
    drop(backup_of(&dir, HOME_UUID, polls));
    let dir = dir.to_str().unwrap();

    let out = scratch.ok(&["import", dir, "--dry-run"]);
    assert!(
        out.contains("(the last reading with a reset before: "),
        "{out}"
    );
    let (_, early) = out.split_once("or as early as ").expect(&out);
    let (early, rest) = early.split_once(',').unwrap();
    assert!(rest.contains("show no weekly reset: 1\n"), "{out}");
    assert_eq!(DateTime::parse_from_rfc3339(early).unwrap(), at(1));

    let out = scratch.ok(&["import", dir, "--until", early]);
    assert!(out.starts_with("Imported 1 polls"), "{out}");
    let work_id = id_of(WORK_UUID);
    let out = scratch.ok(&["import", dir, "--from", early, "--into", &work_id]);
    assert!(out.starts_with("Imported 2 polls"), "{out}");
    assert!(out.contains("before --from: 1"), "{out}");
    let storage = Storage::open(&scratch.data().join("teiryo.db")).unwrap();
    for uuid in [HOME_UUID, WORK_UUID] {
        let id = AccountId(id_of(uuid));
        let resets = storage.rollovers(&id, None, at(0), at(23)).unwrap();
        assert!(resets.is_empty(), "{resets:?}");
    }
}

/// Of a database of several accounts, a part is reported only for those with
/// polls in it.
#[test]
fn a_part_does_not_mention_accounts_without_polls_in_it() {
    let scratch = Scratch::new();
    let at = |hour| Utc.with_ymd_and_hms(2026, 1, 5, hour, 0, 0).unwrap();
    for (uuid, name, hour) in [(HOME_UUID, "home", 0), (WORK_UUID, "work", 10)] {
        let dir = scratch.path(name);
        drop(backup_of(&dir, uuid, [(at(hour), 5.0, None)]));
        scratch.ok(&["import", dir.to_str().unwrap()]);
    }
    let copy = scratch.path("copy");
    std::fs::rename(scratch.data(), &copy).unwrap();
    let until = at(5).to_rfc3339();
    let out = scratch.ok(&["import", copy.to_str().unwrap(), "--until", &until]);
    assert!(out.starts_with("Imported 1 polls"), "{out}");
    assert!(out.contains(&id_of(HOME_UUID)), "{out}");
    assert!(!out.contains(&id_of(WORK_UUID)), "{out}");
    assert!(!out.contains("Already had"), "{out}");
}

/// The warning does not stop an import, and says that it is done. One whose
/// owner a sign-in named is not doubted.
#[test]
fn a_whole_import_only_warns_and_a_known_account_is_not_doubted() {
    let scratch = Scratch::new();
    let dir = scratch.path("backup");
    let at = |hour| Utc::now() + chrono::Duration::hours(hour);
    let polls = [(at(0), 40.0, Some(at(100))), (at(1), 5.0, Some(at(60)))];
    drop(backup_of(&dir, HOME_UUID, polls));
    let out = scratch.ok(&["import", dir.to_str().unwrap()]);
    assert!(out.starts_with("Imported 2 polls"), "{out}");
    assert!(out.contains("Warning:"), "{out}");
    assert!(out.contains("restore a copy"), "{out}");

    let copy = scratch.path("copy");
    std::fs::rename(scratch.data(), &copy).unwrap();
    let out = scratch.ok(&["import", copy.to_str().unwrap()]);
    assert!(out.starts_with("Imported 2 polls"), "{out}");
    assert!(!out.contains("Warning:"), "{out}");
}

/// What the user's shell sets for Claude Code must not decide which login a
/// sign-in makes, or where it is put.
#[test]
fn a_sign_in_does_not_pass_on_variables_that_hide_it() {
    let scratch = Scratch::new();
    scratch.browser_is(HOME_UUID);
    let env = scratch.path("env");
    let script = std::fs::read_to_string(scratch.path("bin/claude")).unwrap();
    let recording = script.replacen('\n', &format!("\nenv > '{}'\n", env.display()), 1);
    let status = Command::new("/bin/sh")
        .args(["-c", "printf '%s' \"$1\" > \"$2\"", "_"])
        .arg(recording)
        .arg(scratch.path("bin/claude"))
        .status()
        .unwrap();
    assert!(status.success());
    let out = scratch
        .command()
        .env("ANTHROPIC_API_KEY", "hidden")
        .env("CLAUDE_CODE_OAUTH_TOKEN", "hidden")
        .env("CLAUDE_SECURESTORAGE_CONFIG_DIR", "hidden")
        .env("KEPT", "kept")
        .args(["account", "add"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let env = std::fs::read_to_string(env).unwrap();
    assert!(env.contains("KEPT=kept"), "{env}");
    assert!(!env.contains("hidden"), "{env}");
}

#[test]
fn a_usage_error_exits_with_2_and_help_with_0() {
    let scratch = Scratch::new();
    assert_eq!(scratch.account(&["frobnicate"]).status.code(), Some(2));
    assert!(scratch
        .ok(&["--help"])
        .contains("teiryod account <COMMAND>"));
    let help = scratch.command().arg("--help").output().unwrap();
    assert!(String::from_utf8_lossy(&help.stdout).contains("account"));
}
