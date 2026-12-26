//! Signing in, by running Claude Code's own `claude auth login`.
//!
//! Teiryo implements no sign-in of its own: the browser step belongs to
//! Anthropic's unmodified program. It runs with the user's terminal and with
//! `CLAUDE_CONFIG_DIR` set to a private temporary directory, so it neither
//! sees nor replaces the login the user's own Claude Code has. What it leaves
//! there is moved into teiryo's store, and the directory deleted: from then on
//! teiryo is the only holder of that login, which is what lets it renew the
//! tokens without signing anyone else out.

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use teiryo_core::{Account, AccountId, AuthError};

use super::store::AccountStore;
use super::{credentials, profile};

/// The program run when none is named.
pub const CLAUDE: &str = "claude";

/// How the temporary directories' names begin.
const STAGING_PREFIX: &str = ".signin-";

/// How old a temporary directory is before it is taken for one that a killed
/// sign-in left behind.
const STAGING_ABANDONED: Duration = Duration::from_secs(3600);

/// What to sign in to.
#[derive(Debug, Clone, Default)]
pub struct SignIn {
    /// The `claude` to run; [`CLAUDE`] from `$PATH` when `None`.
    pub program: Option<PathBuf>,
    /// Email address to fill in on the login page.
    pub email: Option<String>,
    /// The account this must turn out to be; anyone when `None`.
    pub expected: Option<AccountId>,
    /// The label to give it; see [`AccountStore::save`] for `None`.
    pub label: Option<String>,
}

/// A completed sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedIn {
    /// Whose login it is.
    pub account: Account,
    /// Whether it replaced a login the store already had.
    pub replaced: bool,
}

/// Whether a variable would have `claude` use some other credential than the
/// login being made, or think it runs inside another session.
fn hides_the_login(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    // The two exact names: where to keep credentials instead of in
    // `CLAUDE_CONFIG_DIR`, which would be the user's own login, and another
    // server to sign in to.
    [
        "CLAUDECODE",
        "CLAUDE_SECURESTORAGE_CONFIG_DIR",
        "CLAUDE_CODE_CUSTOM_OAUTH_URL",
    ]
    .contains(&name)
        || ["ANTHROPIC_", "CLAUDE_CODE_OAUTH_", "CLAUDE_CODE_USE_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Run the sign-in, find out whose it is by asking `base_url`, and store it.
/// Nothing is stored unless every step succeeds.
pub async fn sign_in(
    store: &AccountStore,
    client: &reqwest::Client,
    base_url: &str,
    request: SignIn,
) -> Result<SignedIn, AuthError> {
    store.create_dir()?;
    sweep_abandoned(store.dir());
    // Inside the store, which only the user can enter, rather than in /tmp.
    let staging = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(store.dir())
        .map_err(|e| AuthError::Store(format!("creating a temporary directory: {e}")))?;
    run_claude(&request, staging.path()).await?;
    let secret = collect(staging.path()).await?;
    drop(staging);

    // Parsed twice on purpose: once as what teiryo understands of a login, to
    // refuse one it could not use, and once whole, to keep the rest of it.
    let creds = credentials::parse(secret.expose_secret().as_bytes(), "the new login")?;
    if creds.refresh_token.is_none() {
        return Err(AuthError::Store(
            "the new login has no refresh token, so it could not be kept alive".into(),
        ));
    }
    let mut doc: serde_json::Value = serde_json::from_str(secret.expose_secret())
        .map_err(|e| AuthError::Store(format!("parsing the new login: {e}")))?;
    let identity = profile::identify(client, base_url, &creds.access_token).await?;
    let id = identity.account_id();
    if let Some(expected) = request.expected.filter(|expected| *expected != id) {
        let who = identity.email.unwrap_or_else(|| id.0.clone());
        return Err(AuthError::Store(format!(
            "that signed in as {who} ({id}), not {expected}; nothing was changed. \
             Use a private browser window to choose the account"
        )));
    }
    let replaced = store.contains(&id);
    let account = store
        .save(
            &identity,
            doc["claudeAiOauth"].take(),
            request.label.as_deref(),
        )
        .await?;
    Ok(SignedIn { account, replaced })
}

async fn run_claude(request: &SignIn, config_dir: &Path) -> Result<(), AuthError> {
    let program = request
        .program
        .clone()
        .unwrap_or_else(|| PathBuf::from(CLAUDE));
    let mut command = tokio::process::Command::new(&program);
    command
        .args(["auth", "login", "--claudeai"])
        .env("CLAUDE_CONFIG_DIR", config_dir);
    if let Some(email) = &request.email {
        command.arg("--email").arg(email);
    }
    for (name, _) in std::env::vars_os() {
        if hides_the_login(&name) {
            command.env_remove(name);
        }
    }
    // Ctrl-C reaches both processes. Catching it here lets `claude` end and
    // this one go on to delete the directory.
    let _interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
    let status = command.status().await.map_err(|e| {
        AuthError::Store(if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "{} was not found; signing in needs Claude Code installed \
                 (https://claude.com/claude-code)",
                program.display()
            )
        } else {
            format!("running {}: {e}", program.display())
        })
    })?;
    if !status.success() {
        return Err(AuthError::Store(format!(
            "`{} auth login` did not complete ({status}); nothing was changed",
            program.display()
        )));
    }
    Ok(())
}

/// The credentials JSON the sign-in left for `config_dir`.
async fn collect(config_dir: &Path) -> Result<SecretString, AuthError> {
    match std::fs::read_to_string(config_dir.join(".credentials.json")) {
        Ok(text) => Ok(SecretString::from(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if cfg!(target_os = "macos") {
                credentials::take_from_keychain(&keychain_service(config_dir)).await
            } else {
                Err(AuthError::Store(
                    "`claude auth login` ended without leaving a login".into(),
                ))
            }
        }
        Err(e) => Err(AuthError::Store(format!("reading the new login: {e}"))),
    }
}

/// The Keychain item Claude Code uses for a config directory that is not the
/// default one: its usual name and the first 8 hex digits of the path's
/// SHA-256.
fn keychain_service(config_dir: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let digest = Sha256::digest(config_dir.as_os_str().as_bytes());
    let suffix: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{}-{suffix}", credentials::KEYCHAIN_SERVICE)
}

/// Delete temporary directories a killed sign-in left behind. They may hold a
/// login, so they are not left to the next cleanup of the disk.
fn sweep_abandoned(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(STAGING_PREFIX));
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STAGING_ABANDONED));
        if ours && old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::store::tests::{identity, ACCOUNT, ORG};
    use super::super::test_server::{serve, Server};
    use super::*;

    const LOGIN: &str = r#"{"claudeAiOauth":{"accessToken":"new-access","refreshToken":"new-refresh","expiresAt":99999999999999,"refreshTokenExpiresAt":4102444800000,"scopes":["user:profile"]},"mcpOAuth":{"unrelated":1}}"#;

    /// A stand-in `claude` that records how it was run into `dir`, then runs
    /// `body`. Written by a child process: a script this one had open for
    /// writing could fail to start with ETXTBSY when a parallel test forks.
    fn fake_claude(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("claude");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{0}/args'\nenv > '{0}/env'\n{body}\n",
            dir.display()
        );
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"", "_"])
            .arg(script)
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    fn leaves(login: &str) -> String {
        format!("printf '%s' '{login}' > \"$CLAUDE_CONFIG_DIR/.credentials.json\"")
    }

    async fn profile_server() -> Server {
        serve(|_| {
            (
                200,
                "",
                format!(
                    r#"{{"account":{{"uuid":"{ACCOUNT}","email":"me@example.com"}},"organization":{{"uuid":"{ORG}"}}}}"#
                ),
            )
        })
        .await
    }

    struct Setup {
        dir: tempfile::TempDir,
        store: AccountStore,
        server: Server,
    }

    impl Setup {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = AccountStore::new(dir.path().join("accounts"));
            Self {
                dir,
                store,
                server: profile_server().await,
            }
        }

        async fn run(&self, body: &str, request: SignIn) -> Result<SignedIn, AuthError> {
            let program = Some(fake_claude(self.dir.path(), body));
            let request = SignIn { program, ..request };
            sign_in(
                &self.store,
                &reqwest::Client::new(),
                &self.server.url,
                request,
            )
            .await
        }

        fn recorded(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(name)).unwrap()
        }

        /// Nothing stored, and no temporary directory left.
        fn assert_untouched(&self) {
            let left: Vec<_> = std::fs::read_dir(self.store.dir())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert!(left.is_empty(), "left behind: {left:?}");
        }
    }

    #[tokio::test]
    async fn a_sign_in_is_stored_under_whoever_it_turned_out_to_be() {
        let setup = Setup::new().await;
        let request = SignIn {
            email: Some("me@example.com".into()),
            ..SignIn::default()
        };
        let done = setup.run(&leaves(LOGIN), request).await.unwrap();

        assert_eq!(done.account.id, identity().account_id());
        assert_eq!(done.account.label, "me@example.com");
        assert!(!done.replaced);
        let path = setup.store.path(&done.account.id).unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(doc["claudeAiOauth"]["refreshToken"], "new-refresh");
        assert_eq!(doc["claudeAiOauth"]["scopes"][0], "user:profile");
        assert!(doc.get("mcpOAuth").is_none(), "only the login is taken");

        assert_eq!(
            setup.recorded("args").trim(),
            "auth login --claudeai --email me@example.com"
        );
        let env = setup.recorded("env");
        let config = env
            .lines()
            .find_map(|l| l.strip_prefix("CLAUDE_CONFIG_DIR="))
            .unwrap();
        assert!(Path::new(config).starts_with(setup.store.dir()));
        assert!(!Path::new(config).exists(), "the temporary login was left");
    }

    #[tokio::test]
    async fn signing_in_again_says_it_replaced_the_login() {
        let setup = Setup::new().await;
        setup.run(&leaves(LOGIN), SignIn::default()).await.unwrap();
        let request = SignIn {
            expected: Some(identity().account_id()),
            ..SignIn::default()
        };
        assert!(setup.run(&leaves(LOGIN), request).await.unwrap().replaced);
        assert_eq!(setup.store.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn someone_elses_login_is_refused_and_not_stored() {
        let setup = Setup::new().await;
        let request = SignIn {
            expected: Some(AccountId(format!("claude:{ORG}:{ORG}"))),
            ..SignIn::default()
        };
        let err = setup.run(&leaves(LOGIN), request).await.unwrap_err();
        let message = err.to_string();
        assert!(message.contains("signed in as me@example.com"), "{message}");
        assert!(!message.contains("new-access"), "{message}");
        setup.assert_untouched();
    }

    #[tokio::test]
    async fn a_sign_in_that_did_not_finish_stores_nothing() {
        let no_refresh = r#"{"claudeAiOauth":{"accessToken":"a","expiresAt":1}}"#;
        for (body, expected) in [
            (format!("{}; exit 1", leaves(LOGIN)), "did not complete"),
            (leaves(no_refresh), "no refresh token"),
            (leaves("{}"), "not logged in"),
        ] {
            let setup = Setup::new().await;
            let err = setup.run(&body, SignIn::default()).await.unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
            assert!(setup.server.requests().is_empty());
            setup.assert_untouched();
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn a_sign_in_that_left_no_login_is_an_error() {
        let setup = Setup::new().await;
        let err = setup.run("exit 0", SignIn::default()).await.unwrap_err();
        assert!(err.to_string().contains("without leaving a login"), "{err}");
        setup.assert_untouched();
    }

    #[tokio::test]
    async fn a_missing_claude_says_it_is_needed() {
        let setup = Setup::new().await;
        let request = SignIn {
            program: Some(PathBuf::from("/nonexistent/claude")),
            ..SignIn::default()
        };
        let err = sign_in(&setup.store, &reqwest::Client::new(), "", request)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("needs Claude Code"), "{err}");
        setup.assert_untouched();
    }

    #[test]
    fn variables_that_hide_the_login_are_dropped_and_others_kept() {
        for name in [
            "CLAUDECODE",
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
            "CLAUDE_CODE_CUSTOM_OAUTH_URL",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
        ] {
            assert!(hides_the_login(OsStr::new(name)), "{name}");
        }
        for name in ["PATH", "HOME", "HTTPS_PROXY", "NODE_EXTRA_CA_CERTS"] {
            assert!(!hides_the_login(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn only_old_temporary_directories_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, age_secs: u64| {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::File::open(&path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(age_secs))
                .unwrap();
            path
        };
        let old = make(".signin-old", 7200);
        let running = make(".signin-now", 60);
        let other = make("other", 7200);
        sweep_abandoned(dir.path());
        assert!(!old.exists() && running.exists() && other.exists());
    }

    /// Pinned against `printf %s /tmp/x | sha256sum`.
    #[test]
    fn the_keychain_item_is_named_after_the_config_directory() {
        assert_eq!(
            keychain_service(Path::new("/tmp/x")),
            "Claude Code-credentials-2e56aa36"
        );
    }
}
