//! Teiryo's own store of Claude logins: one file per account.
//!
//! `<data dir>/accounts/claude/<account uuid>_<organization uuid>.json`, mode
//! 0600 in a 0700 directory. A file keeps the `{"claudeAiOauth": {...}}`
//! layout Claude Code writes, so one parser reads both, and adds a `teiryo`
//! section saying whose login it is. These logins are teiryo's alone: Claude
//! Code never reads them, and teiryo never reads Claude Code's.
//!
//! The file's *name* is the account's identity, not its contents, so a file
//! damaged by hand is still an account with a problem to report rather than
//! one that vanished.

use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use teiryo_core::{Account, AccountId, AuthError};

use super::credentials::write_atomically;
use super::PROVIDER_ID;

/// How long to wait for another process to let go of a login's file. Longer
/// than the renewal request made while holding it can take: giving up sooner
/// would throw away a sign-in the user just completed.
const LOCK_WAIT: Duration = super::HTTP_TIMEOUT.saturating_add(Duration::from_secs(15));

/// Whether a login's file is definitely not there. One that cannot be looked
/// at (no permission, a disk error) is not gone, and must not be treated so.
pub(crate) fn is_gone(path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}

/// Who a login belongs to, as Anthropic reports it.
///
/// Both ids are part of the identity: one person can belong to several
/// organizations, and quota is counted per organization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    account_uuid: String,
    organization_uuid: String,
    /// The account's email address, when known. A label, not an identity.
    pub email: Option<String>,
}

impl Identity {
    /// An identity from its two UUIDs. `None` when either is not one: they
    /// become a file name, so nothing else may pass.
    pub fn new(account: &str, organization: &str, email: Option<String>) -> Option<Self> {
        (is_uuid(account) && is_uuid(organization)).then(|| Self {
            account_uuid: account.to_ascii_lowercase(),
            organization_uuid: organization.to_ascii_lowercase(),
            email: email.filter(|e| !e.is_empty()),
        })
    }

    /// The account id history is recorded under:
    /// `claude:<account uuid>:<organization uuid>`.
    pub fn account_id(&self) -> AccountId {
        AccountId(format!(
            "{PROVIDER_ID}:{}:{}",
            self.account_uuid, self.organization_uuid
        ))
    }

    /// The identity an [`Self::account_id`] names, without its email.
    pub fn from_account_id(id: &AccountId) -> Option<Self> {
        let mut parts = id.0.split(':');
        let identity = match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(PROVIDER_ID), Some(account), Some(organization), None) => {
                Self::new(account, organization, None)?
            }
            _ => return None,
        };
        // Only the canonical spelling: two ids must never share a file.
        (identity.account_id() == *id).then_some(identity)
    }

    fn file_name(&self) -> String {
        format!("{}_{}.json", self.account_uuid, self.organization_uuid)
    }

    fn from_file_name(name: &str) -> Option<Self> {
        let (account, organization) = name.strip_suffix(".json")?.split_once('_')?;
        let identity = Self::new(account, organization, None)?;
        (identity.file_name() == name).then_some(identity)
    }
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// The stored logins, in one directory.
#[derive(Debug, Clone)]
pub struct AccountStore {
    dir: PathBuf,
}

impl AccountStore {
    /// The store in `dir`, which is created when a login is first saved.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The directory the logins are in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Create the directory, readable by its owner alone.
    pub fn create_dir(&self) -> Result<(), AuthError> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .map_err(|e| AuthError::Store(format!("creating {}: {e}", self.dir.display())))
    }

    /// Every account with a stored login, in id order.
    pub fn list(&self) -> Result<Vec<Account>, AuthError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(AuthError::Store(format!(
                    "reading {}: {e}",
                    self.dir.display()
                )))
            }
        };
        let mut accounts = Vec::new();
        for entry in entries {
            let entry = entry
                .map_err(|e| AuthError::Store(format!("reading {}: {e}", self.dir.display())))?;
            let name = entry.file_name();
            let Some(identity) = name.to_str().and_then(Identity::from_file_name) else {
                continue;
            };
            let id = identity.account_id();
            accounts.push(Account {
                label: self.label(&id).unwrap_or_else(|| id.0.clone()),
                id,
                provider: PROVIDER_ID.to_owned(),
            });
        }
        accounts.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(accounts)
    }

    /// The file holding `account`'s login, which may not exist. `None` for an
    /// id that names no Claude account, such as the old `claude:default`.
    pub fn path(&self, account: &AccountId) -> Option<PathBuf> {
        Some(
            self.dir
                .join(Identity::from_account_id(account)?.file_name()),
        )
    }

    /// Whether `account` has a stored login.
    pub fn contains(&self, account: &AccountId) -> bool {
        self.path(account).is_some_and(|path| !is_gone(&path))
    }

    fn existing(&self, account: &AccountId) -> Result<PathBuf, AuthError> {
        self.path(account)
            .filter(|path| !is_gone(path))
            .ok_or_else(|| AuthError::NotLoggedIn(format!("no stored login for {account}")))
    }

    /// The label stored for `account`.
    pub fn label(&self, account: &AccountId) -> Option<String> {
        let doc = read(&self.path(account)?).ok()?;
        Some(doc.get("teiryo")?.get("label")?.as_str()?.to_owned())
    }

    /// When `account`'s login ends for good and a new sign-in is needed, if
    /// the login says so. Renewing the access token does not move it.
    pub fn login_ends_at(&self, account: &AccountId) -> Option<DateTime<Utc>> {
        let doc = read(&self.path(account)?).ok()?;
        let ms = doc
            .get("claudeAiOauth")?
            .get("refreshTokenExpiresAt")?
            .as_i64()?;
        Utc.timestamp_millis_opt(ms).single()
    }

    /// Store `oauth`, the `claudeAiOauth` section of a completed sign-in, as
    /// `identity`'s login, replacing any it had. Without a `label`, the one it
    /// had is kept, and a new account is labelled with its email.
    pub async fn save(
        &self,
        identity: &Identity,
        oauth: serde_json::Value,
        label: Option<&str>,
    ) -> Result<Account, AuthError> {
        self.create_dir()?;
        let id = identity.account_id();
        let path = self.dir.join(identity.file_name());
        let _lock = FileLock::acquire(&lock_path(&path)).await?;
        let label = label
            .map(str::to_owned)
            .or_else(|| self.label(&id))
            .or_else(|| identity.email.clone())
            .unwrap_or_else(|| id.0.clone());
        write(
            &path,
            &serde_json::json!({
                "claudeAiOauth": oauth,
                "teiryo": {
                    "label": label,
                    "email": identity.email,
                    "accountUuid": identity.account_uuid,
                    "organizationUuid": identity.organization_uuid,
                },
            }),
        )?;
        Ok(Account {
            id,
            provider: PROVIDER_ID.to_owned(),
            label,
        })
    }

    /// Rename `account`.
    pub async fn set_label(&self, account: &AccountId, label: &str) -> Result<(), AuthError> {
        let path = self.existing(account)?;
        let _lock = FileLock::acquire(&lock_path(&path)).await?;
        let mut doc = read(&path)?;
        let root = doc
            .as_object_mut()
            .ok_or_else(|| AuthError::Store(format!("{} is not an object", path.display())))?;
        let section = root
            .entry("teiryo")
            .or_insert_with(|| serde_json::json!({}));
        if !section.is_object() {
            *section = serde_json::json!({});
        }
        section["label"] = label.into();
        write(&path, &doc)
    }

    /// Delete `account`'s login. Its lock file stays, as an unlinked lock
    /// would let two holders in.
    pub async fn remove(&self, account: &AccountId) -> Result<(), AuthError> {
        let path = self.existing(account)?;
        let _lock = FileLock::acquire(&lock_path(&path)).await?;
        std::fs::remove_file(&path)
            .map_err(|e| AuthError::Store(format!("deleting {}: {e}", path.display())))
    }
}

/// The file's JSON. Errors name the file, never what is in it.
fn read(path: &Path) -> Result<serde_json::Value, AuthError> {
    let bytes = std::fs::read(path)
        .map_err(|e| AuthError::Store(format!("reading {}: {e}", path.display())))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| AuthError::Store(format!("parsing {}: {e}", path.display())))
}

fn write(path: &Path, doc: &serde_json::Value) -> Result<(), AuthError> {
    let bytes = serde_json::to_vec(doc)
        .map_err(|e| AuthError::Store(format!("serializing {}: {e}", path.display())))?;
    write_atomically(path, &bytes)
        .map_err(|e| AuthError::Store(format!("writing {}: {e}", path.display())))
}

/// The lock file serializing changes to the login at `path` across processes:
/// the daemon renews it while `teiryod account` may be replacing it.
pub(crate) fn lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".lock");
    path.with_file_name(name)
}

/// An exclusive `flock`, released when dropped.
pub(crate) struct FileLock {
    _file: std::fs::File,
}

impl FileLock {
    /// Take the lock at `path`, polling rather than blocking: the daemon runs
    /// on one thread, and a blocking `flock` would stall every client.
    pub(crate) async fn acquire(path: &Path) -> Result<Self, AuthError> {
        use std::os::fd::AsRawFd;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(|e| AuthError::Store(format!("opening {}: {e}", path.display())))?;
        let deadline = tokio::time::Instant::now() + LOCK_WAIT;
        loop {
            // SAFETY: `file` owns a valid descriptor for the whole call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { _file: file });
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::WouldBlock {
                return Err(AuthError::Store(format!(
                    "locking {}: {err}",
                    path.display()
                )));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(AuthError::Store(format!(
                    "another teiryod has been changing this Claude login for over {}s",
                    LOCK_WAIT.as_secs()
                )));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    pub(crate) const ACCOUNT: &str = "11111111-1111-4111-8111-111111111111";
    pub(crate) const ORG: &str = "22222222-2222-4222-8222-222222222222";
    const OTHER_ORG: &str = "33333333-3333-4333-8333-333333333333";

    pub(crate) fn identity() -> Identity {
        Identity::new(ACCOUNT, ORG, Some("me@example.com".into())).unwrap()
    }

    fn oauth(access: &str) -> serde_json::Value {
        serde_json::json!({
            "accessToken": access, "refreshToken": "r", "expiresAt": 1,
            "refreshTokenExpiresAt": 4_102_444_800_000_i64, "scopes": ["user:profile"],
        })
    }

    fn store(dir: &tempfile::TempDir) -> AccountStore {
        AccountStore::new(dir.path().join("accounts/claude"))
    }

    #[test]
    fn an_account_id_round_trips_and_only_in_its_canonical_form() {
        let id = identity().account_id();
        assert_eq!(id.0, format!("claude:{ACCOUNT}:{ORG}"));
        assert_eq!(Identity::from_account_id(&id).unwrap().account_id(), id);
        for bad in [
            "claude:default".to_owned(),
            format!("other:{ACCOUNT}:{ORG}"),
            format!("claude:{ACCOUNT}"),
            format!("claude:{ACCOUNT}:{ORG}:x"),
            format!(
                "claude:{ACCOUNT}:{}",
                "../../../../../../../etc/passwd-xxxx"
            ),
            format!("claude:{}:{ORG}", "AAAAAAAA-1111-4111-8111-111111111111"),
        ] {
            assert!(
                Identity::from_account_id(&AccountId(bad.clone())).is_none(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_missing_directory_is_no_accounts() {
        let dir = tempfile::tempdir().unwrap();
        assert!(store(&dir).list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_saved_login_is_private_listed_and_labelled_with_its_email() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let saved = store.save(&identity(), oauth("a"), None).await.unwrap();
        assert_eq!(saved.label, "me@example.com");
        assert_eq!(store.list().unwrap(), std::slice::from_ref(&saved));
        assert!(store.contains(&saved.id));
        assert_eq!(
            store.login_ends_at(&saved.id).unwrap().timestamp(),
            4_102_444_800
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.dir()), 0o700);
        assert_eq!(mode(&store.path(&saved.id).unwrap()), 0o600);
    }

    #[tokio::test]
    async fn the_same_person_in_two_organizations_is_two_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        store.save(&identity(), oauth("a"), None).await.unwrap();
        let other = Identity::new(ACCOUNT, OTHER_ORG, None).unwrap();
        store.save(&other, oauth("b"), Some("work")).await.unwrap();
        let labels: Vec<_> = store.list().unwrap().into_iter().map(|a| a.label).collect();
        assert_eq!(labels, ["me@example.com", "work"]);
    }

    #[tokio::test]
    async fn signing_in_again_replaces_the_login_and_keeps_the_label() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let id = store.save(&identity(), oauth("a"), None).await.unwrap().id;
        store.set_label(&id, "home").await.unwrap();
        let again = store.save(&identity(), oauth("b"), None).await.unwrap();
        assert_eq!(again.label, "home");
        let doc = read(&store.path(&id).unwrap()).unwrap();
        assert_eq!(doc["claudeAiOauth"]["accessToken"], "b");
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn renaming_leaves_the_login_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let id = store.save(&identity(), oauth("a"), None).await.unwrap().id;
        store.set_label(&id, "home").await.unwrap();
        let doc = read(&store.path(&id).unwrap()).unwrap();
        assert_eq!(doc["claudeAiOauth"], oauth("a"));
        assert_eq!(doc["teiryo"]["email"], "me@example.com");
        assert_eq!(doc["teiryo"]["label"], "home");
    }

    #[tokio::test]
    async fn a_removed_login_is_gone_and_removing_it_again_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let id = store.save(&identity(), oauth("a"), None).await.unwrap().id;
        store.remove(&id).await.unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(matches!(
            store.remove(&id).await,
            Err(AuthError::NotLoggedIn(_))
        ));
        assert!(matches!(
            store.set_label(&id, "x").await,
            Err(AuthError::NotLoggedIn(_))
        ));
    }

    /// Dropping it would end its polling, and show it as archived, with
    /// nothing saying why.
    #[tokio::test]
    async fn a_damaged_file_is_still_an_account() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let id = store.save(&identity(), oauth("a"), None).await.unwrap().id;
        std::fs::write(store.path(&id).unwrap(), "{").unwrap();
        std::fs::write(store.dir().join("notes.json"), "{}").unwrap();
        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!((&listed[0].id, &listed[0].label), (&id, &id.0));
    }

    #[test]
    fn the_lock_file_sits_beside_the_login_it_guards() {
        assert_eq!(
            lock_path(Path::new("/d/a_b.json")),
            PathBuf::from("/d/a_b.json.lock")
        );
    }
}
