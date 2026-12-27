//! Claude (subscription) adapter.
//!
//! Usage is exposed as *headroom percentages*, not raw counts: a rolling
//! 5-hour session window and rolling weekly windows (separate Opus/Sonnet
//! buckets on Max plans, plus per-model weekly caps such as Fable's that the
//! server reports only through its `limits[]` rows). Hitting a cap
//! hard-blocks new prompts.

mod credentials;
pub mod login;
mod parser;
pub mod profile;
mod refresh;
pub mod store;
#[cfg(test)]
mod test_server;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret, SecretString};
use teiryo_core::{
    Account, AccountId, AuthError, BarStyle, Credential, ParseError, ProbeError, Prober,
    ProviderAdapter, ProviderId, QuotaParser, QuotaWindow, RawResponse, RenderHint, WindowId,
    WindowPresenter,
};
use tokio::sync::{Mutex, RwLock};

pub use parser::ASSUMED_SCHEMA;
pub use refresh::DEFAULT_TOKEN_URL;
use store::{lock_path, AccountStore, FileLock};

/// Stable provider id.
pub const PROVIDER_ID: &str = "claude";

/// Default API base URL (the host Claude Code itself talks to).
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Usage endpoint path, relative to the base URL.
pub const USAGE_PATH: &str = "/api/oauth/usage";

/// OAuth beta header required by the usage endpoint.
const OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";

/// User agent mirroring the real Claude Code CLI.
const USER_AGENT: &str = "claude-cli/1.0.0 (external, cli)";

/// Env var overriding the directory the logins are stored in (mainly for
/// tests).
pub const ENV_ACCOUNTS_DIR: &str = "TEIRYO_CLAUDE_ACCOUNTS";

/// Env var overriding the API base URL (mainly for tests/config).
pub const ENV_BASE_URL: &str = "TEIRYO_CLAUDE_BASE_URL";

/// Env var overriding the OAuth token endpoint (mainly for tests).
pub const ENV_TOKEN_URL: &str = "TEIRYO_CLAUDE_TOKEN_URL";

/// Claude subscription adapter: polls every account in teiryo's own
/// [`AccountStore`], renewing each login when its access token has expired,
/// and parses the usage endpoint's headroom percentages.
pub struct ClaudeAdapter {
    store: AccountStore,
    base_url: String,
    /// Where expired tokens are renewed.
    token_url: String,
    /// What is remembered of each account's renewals. The lock inside
    /// serializes one account's: a manual poll racing a scheduled one must not
    /// spend the same refresh token twice. Accounts do not wait for each
    /// other. Across processes the lock file does the same job.
    refreshes: Mutex<HashMap<AccountId, Arc<Mutex<RefreshState>>>>,
    /// One persistent HTTP client per account — separate accounts must not
    /// share a connection pool; reuse across probes keeps connection fidelity.
    clients: Mutex<HashMap<AccountId, reqwest::Client>>,
    /// Whether the process is about to end. Read-locked for the length of a
    /// renewal, so that taking it for writing waits for those under way, and
    /// keeps any more from starting.
    stopping: RwLock<bool>,
}

/// What the adapter remembers between refreshes.
#[derive(Default)]
struct RefreshState {
    /// The refresh token the OAuth server last refused. Asking again with it
    /// can never succeed, so it is not sent again; a new login replaces the
    /// token in the file and lifts this by no longer matching it.
    rejected: Option<SecretString>,
    /// The access token teiryo itself was last issued. A provider that
    /// refuses even that one is not answered by rotating again — that would
    /// spend a refresh token on every poll.
    issued: Option<SecretString>,
    /// A renewal the server granted but that could not be written back. The
    /// refresh token it spent is dead, so this pair is the login now: it is
    /// polled with, and written back as soon as the file can be written.
    unsaved: Option<Unsaved>,
    /// No renewal before this: the token endpoint's own `Retry-After`. Kept
    /// here so that a poll asked for by hand honors it too.
    wait_until: Option<DateTime<Utc>>,
}

/// A granted renewal not yet written into the login's file.
struct Unsaved {
    renewed: credentials::Renewed,
    /// The refresh token the renewal spent, which the file still holds.
    spent: SecretString,
}

/// Where the logins are stored: `accounts/claude` in teiryo's data directory,
/// or [`ENV_ACCOUNTS_DIR`]. A debug build's data directory is its own, so it
/// never shares a login with the installed daemon.
fn default_accounts_dir() -> PathBuf {
    std::env::var_os(ENV_ACCOUNTS_DIR).map_or_else(
        || {
            teiryo_core::paths::data_dir()
                .unwrap_or_default()
                .join("accounts")
                .join(PROVIDER_ID)
        },
        PathBuf::from,
    )
}

impl Default for ClaudeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeAdapter {
    /// Adapter with default paths, honoring the `TEIRYO_CLAUDE_*` env
    /// overrides.
    pub fn new() -> Self {
        let base_url = std::env::var(ENV_BASE_URL).unwrap_or_else(|_| DEFAULT_BASE_URL.to_owned());
        let token_url =
            std::env::var(ENV_TOKEN_URL).unwrap_or_else(|_| DEFAULT_TOKEN_URL.to_owned());
        Self::with_config(default_accounts_dir(), base_url).with_token_url(token_url)
    }

    /// Adapter with an explicit login directory and API base URL.
    pub fn with_config(accounts_dir: PathBuf, base_url: String) -> Self {
        Self {
            store: AccountStore::new(accounts_dir),
            base_url,
            token_url: DEFAULT_TOKEN_URL.to_owned(),
            refreshes: Mutex::new(HashMap::new()),
            clients: Mutex::new(HashMap::new()),
            stopping: RwLock::new(false),
        }
    }

    /// The same adapter, renewing expired tokens at `token_url` instead.
    #[must_use]
    pub fn with_token_url(mut self, token_url: String) -> Self {
        self.token_url = token_url;
        self
    }

    /// The logins this adapter polls with.
    pub fn store(&self) -> &AccountStore {
        &self.store
    }

    /// Sign in to an account and store its login; see [`login::sign_in`].
    pub async fn sign_in(&self, request: login::SignIn) -> Result<login::SignedIn, AuthError> {
        let client = http_client().map_err(AuthError::Store)?;
        login::sign_in(&self.store, &client, &self.base_url, request).await
    }

    /// The file holding `account`'s login.
    fn login_path(&self, account: &Account) -> Result<PathBuf, AuthError> {
        self.store
            .path(&account.id)
            .ok_or_else(|| AuthError::NotLoggedIn(format!("{} is not a login's id", account.id)))
    }

    /// What is remembered of `account`'s renewals.
    async fn refresh_state(&self, account: &AccountId) -> Arc<Mutex<RefreshState>> {
        let mut states = self.refreshes.lock().await;
        states.entry(account.clone()).or_default().clone()
    }

    /// The persistent client for `account`, built on first use.
    async fn client_for(&self, account: &AccountId) -> Result<reqwest::Client, ProbeError> {
        let mut clients = self.clients.lock().await;
        if let Some(client) = clients.get(account) {
            return Ok(client.clone());
        }
        let client = http_client().map_err(ProbeError::Network)?;
        clients.insert(account.clone(), client.clone());
        Ok(client)
    }
}

/// How long one request may take, start to finish.
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|e| format!("building http client: {e}"))
}

#[async_trait]
impl teiryo_core::Authenticator for ClaudeAdapter {
    async fn discover_accounts(&self) -> Result<Vec<Account>, AuthError> {
        let accounts = self.store.list()?;
        if accounts.is_empty() {
            return Err(AuthError::NotLoggedIn(
                "no Claude account yet; run `teiryod account add`".into(),
            ));
        }
        Ok(accounts)
    }

    fn login_ends_at(&self, account: &Account) -> Option<DateTime<Utc>> {
        self.store.login_ends_at(&account.id)
    }

    async fn credential_for(&self, account: &Account) -> Result<Credential, AuthError> {
        let creds = credentials::load(&self.login_path(account)?)?;
        if creds.is_expired() {
            return Err(AuthError::Expired(
                "the Claude access token is past its expiry".into(),
            ));
        }
        Ok(Credential::OAuthToken(creds.access_token))
    }

    async fn refresh_credential(
        &self,
        account: &Account,
        rejected: Option<&Credential>,
    ) -> Result<Credential, AuthError> {
        let path = self.login_path(account)?;
        let rejected = match rejected {
            Some(Credential::OAuthToken(token)) => Some(token),
            _ => None,
        };
        let state = self.refresh_state(&account.id).await;
        let mut state = state.lock().await;
        // A login removed meanwhile takes a held renewal of it along.
        if store::is_gone(&path) {
            state.unsaved = None;
            return Err(AuthError::NotLoggedIn(format!(
                "the login of {} was removed",
                account.id
            )));
        }
        let _flock = FileLock::acquire(&lock_path(&path)).await?;

        // Read under the lock: `teiryod account add` may have replaced the
        // login since the caller's read. Using that is free; rotating again
        // would be a second spend of a token for nothing.
        if let Some(cred) = flush_unsaved(&path, &mut state)? {
            return Ok(cred);
        }
        let current = credentials::load(&path)?;
        let was_rejected =
            rejected.is_some_and(|r| r.expose_secret() == current.access_token.expose_secret());
        if !current.is_expired() && !was_rejected {
            return Ok(Credential::OAuthToken(current.access_token));
        }
        if let (Some(refused), Some(issued)) = (rejected, &state.issued) {
            if refused.expose_secret() == issued.expose_secret() {
                return Err(AuthError::Expired(
                    "the provider refused the access token teiryo last renewed, so renewing \
                     again would not help; run `teiryod account add` to sign in again"
                        .into(),
                ));
            }
        }
        if let Some(until) = state.wait_until.filter(|until| Utc::now() < *until) {
            return Err(rate_limited(until));
        }
        let Some(refresh_token) = current.refresh_token else {
            return Err(AuthError::Expired(
                "the Claude access token is past its expiry and the login has no refresh \
                 token; run `teiryod account add` to sign in again"
                    .into(),
            ));
        };
        if state
            .rejected
            .as_ref()
            .is_some_and(|r| r.expose_secret() == refresh_token.expose_secret())
        {
            return Err(AuthError::Expired(
                "the Claude login could not be renewed earlier and has not changed since; \
                 run `teiryod account add` to sign in again"
                    .into(),
            ));
        }
        // The account's own client, as its probes use: accounts never share a
        // connection.
        let client = self
            .client_for(&account.id)
            .await
            .map_err(|e| AuthError::Store(e.to_string()))?;
        // Held until the renewed pair is stored; see `settle`.
        let stopping = self.stopping.read().await;
        if *stopping {
            return Err(AuthError::Store(
                "teiryod is stopping; the login is renewed after it starts again".into(),
            ));
        }
        let renewed = match refresh::exchange(&client, &self.token_url, &refresh_token).await {
            Ok(renewed) => renewed,
            Err(refresh::Failure::Rejected(message)) => {
                state.rejected = Some(refresh_token);
                return Err(AuthError::Expired(message));
            }
            Err(refresh::Failure::RateLimited(Some(wait))) => {
                let until = Utc::now() + wait;
                state.wait_until = Some(until);
                return Err(rate_limited(until));
            }
            Err(refresh::Failure::RateLimited(None)) => {
                return Err(AuthError::Store(
                    "the token endpoint is rate limiting".into(),
                ))
            }
            Err(refresh::Failure::Transient(message)) => return Err(AuthError::Store(message)),
        };
        state.issued = Some(renewed.access_token.clone());
        let access = renewed.access_token.clone();
        match credentials::store_renewed(&path, &renewed, &refresh_token) {
            Ok(credentials::Stored::Written) => tracing::info!(
                account = %account.id,
                expires_in_secs = (renewed.expires_at_ms - Utc::now().timestamp_millis()) / 1000,
                "renewed the Claude access token"
            ),
            // The token we hold is valid either way; the newer login's is the
            // one to go on with.
            Ok(credentials::Stored::Superseded) => tracing::warn!(
                account = %account.id,
                "the Claude login was replaced while teiryo renewed it; kept the new one"
            ),
            // The server already spent the old refresh token: dropping this
            // pair would leave nobody holding a working login. Keep it, poll
            // with it, and write it back on the next renewal attempt.
            Err(e) => {
                tracing::error!(
                    account = %account.id,
                    error = %e,
                    "renewed the Claude login but could not store it; holding it until the file can be written"
                );
                state.unsaved = Some(Unsaved {
                    renewed,
                    spent: refresh_token,
                });
            }
        }
        Ok(Credential::OAuthToken(access))
    }

    async fn settle(&self) {
        *self.stopping.write().await = true;
        // A renewal that could not be stored has its last chance now.
        let states: Vec<_> = self
            .refreshes
            .lock()
            .await
            .iter()
            .map(|(id, state)| (id.clone(), state.clone()))
            .collect();
        for (id, state) in states {
            let mut state = state.lock().await;
            let (true, Some(path)) = (state.unsaved.is_some(), self.store.path(&id)) else {
                continue;
            };
            let stored = match FileLock::acquire(&lock_path(&path)).await {
                Ok(_flock) => flush_unsaved(&path, &mut state).map(|_| ()),
                Err(e) => Err(e),
            };
            if state.unsaved.is_some() {
                let error = stored.err().map(|e| e.to_string());
                tracing::error!(
                    account = %id,
                    error,
                    "stopping with a renewed Claude login that cannot be stored; it needs a new sign-in"
                );
            }
        }
    }
}

/// What a renewal held back by the token endpoint's `Retry-After` reports. It
/// names the instant rather than the time left, so repeats read the same and
/// are logged once.
fn rate_limited(until: DateTime<Utc>) -> AuthError {
    AuthError::Store(format!(
        "the token endpoint is rate limiting; it asked for no renewal before {}",
        until.format("%Y-%m-%d %H:%M:%S UTC")
    ))
}

/// Retry storing a renewal that could not be saved. `Some` is the credential
/// to use now: the held pair, still unsaved but valid. `None` means nothing is
/// held any more (written, or superseded by a newer login in the file) and the
/// caller reads the file as usual.
fn flush_unsaved(
    path: &std::path::Path,
    state: &mut RefreshState,
) -> Result<Option<Credential>, AuthError> {
    let Some(unsaved) = state.unsaved.take() else {
        return Ok(None);
    };
    match credentials::store_renewed(path, &unsaved.renewed, &unsaved.spent) {
        Ok(credentials::Stored::Written) => {
            tracing::info!(path = %path.display(), "stored the Claude login renewed earlier");
            Ok(None)
        }
        Ok(credentials::Stored::Superseded) => Ok(None),
        // The login was removed: the held one goes with it, rather than
        // outliving it by hours.
        Err(AuthError::NotLoggedIn(_)) => Ok(None),
        Err(_) if store::is_gone(path) => Ok(None),
        Err(e) => {
            let usable = !unsaved.renewed.is_expired();
            let access = unsaved.renewed.access_token.clone();
            state.unsaved = Some(unsaved);
            if usable {
                Ok(Some(Credential::OAuthToken(access)))
            } else {
                Err(e)
            }
        }
    }
}

#[async_trait]
impl Prober for ClaudeAdapter {
    async fn probe(&self, account: &Account, cred: &Credential) -> Result<RawResponse, ProbeError> {
        let token = match cred {
            Credential::OAuthToken(token) => token,
            other => {
                return Err(ProbeError::Auth(format!(
                    "claude adapter needs an OAuth token, got {other:?}"
                )));
            }
        };
        let client = self.client_for(&account.id).await?;
        let url = format!("{}{}", self.base_url, USAGE_PATH);
        let response = client
            .get(&url)
            .bearer_auth(token.expose_secret())
            .header("anthropic-beta", OAUTH_BETA_HEADER)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| ProbeError::Network(e.to_string()))?;

        let status = response.status();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).into()))
            .collect();

        match status.as_u16() {
            401 | 403 => Err(ProbeError::Auth(format!(
                "usage endpoint returned {status}"
            ))),
            429 => {
                let retry_after = headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
                    .and_then(|(_, v)| v.parse::<u64>().ok())
                    .map(Duration::from_secs);
                Err(ProbeError::RateLimited { retry_after })
            }
            code if !status.is_success() => Err(ProbeError::Provider(format!(
                "usage endpoint returned {code}"
            ))),
            _ => {
                let body = response
                    .bytes()
                    .await
                    .map_err(|e| ProbeError::Network(e.to_string()))?
                    .to_vec();
                Ok(RawResponse {
                    status: status.as_u16(),
                    headers,
                    body,
                    fetched_at: chrono::Utc::now(),
                })
            }
        }
    }
}

impl QuotaParser for ClaudeAdapter {
    fn parse(&self, raw: &RawResponse) -> Result<Vec<QuotaWindow>, ParseError> {
        parser::parse(raw)
    }

    fn id_is_server_derived(&self, id: &WindowId) -> bool {
        parser::is_server_derived(id)
    }
}

impl WindowPresenter for ClaudeAdapter {
    fn render_hint(&self, _window: &QuotaWindow) -> RenderHint {
        RenderHint {
            style: BarStyle::Percent,
            warn_threshold: 0.8,
            critical_threshold: 0.95,
            note: Some("Blocks entirely at cap".to_owned()),
        }
    }
}

impl ProviderAdapter for ClaudeAdapter {
    fn id(&self) -> ProviderId {
        PROVIDER_ID.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_hint_flags_hard_block() {
        let adapter = ClaudeAdapter::with_config(PathBuf::from("/nonexistent"), String::new());
        let hint = adapter.render_hint(&parser::test_window());
        assert_eq!(hint.style, BarStyle::Percent);
        assert!((hint.warn_threshold - 0.8).abs() < f32::EPSILON);
        assert!((hint.critical_threshold - 0.95).abs() < f32::EPSILON);
        assert_eq!(hint.note.as_deref(), Some("Blocks entirely at cap"));
    }

    /// The ordering `group_order` used to declare, asserted where it is now
    /// the only one: the order `parse` emits windows in *is* the display
    /// order, because that is the order the daemon stores and the TUI draws.
    ///
    /// Kept rather than deleted with the method. The guarantee was real; what
    /// was wrong was expressing it through a second channel nothing read.
    #[test]
    fn windows_are_parsed_session_first_then_weekly_buckets() {
        let adapter = ClaudeAdapter::with_config(PathBuf::from("/nonexistent"), String::new());
        let windows = adapter
            .parse(&RawResponse {
                status: 200,
                headers: Vec::new(),
                body: br#"{"five_hour":{"utilization":10},
                           "seven_day":{"utilization":20},
                           "seven_day_opus":{"utilization":30},
                           "seven_day_sonnet":{"utilization":40}}"#
                    .to_vec(),
                fetched_at: chrono::Utc::now(),
            })
            .expect("parses");
        let ids: Vec<_> = windows.iter().map(|w| w.id.0.as_str()).collect();
        assert_eq!(
            ids,
            ["session_5h", "weekly", "weekly_opus", "weekly_sonnet"]
        );
    }
}

/// Token refresh, end to end against a stand-in token endpoint: what is sent,
/// what is written back, and when nothing is sent at all.
#[cfg(test)]
mod refresh_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use teiryo_core::Authenticator;

    use super::store::tests::{identity, ACCOUNT, ORG};
    use super::test_server::serve;
    use super::*;

    /// An access token that expired long ago, a refresh token, and fields
    /// teiryo does not know about, inside the section and beside it.
    const EXPIRED: &str = r#"{"claudeAiOauth":{"accessToken":"old-access","refreshToken":"old-refresh","expiresAt":1,"scopes":["user:inference"],"subscriptionType":"max","refreshTokenExpiresAt":4102444800000},"other":{"keep":true}}"#;

    const RENEWED: &str =
        r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":28800}"#;

    fn account() -> Account {
        Account {
            id: identity().account_id(),
            provider: PROVIDER_ID.into(),
            label: "default".into(),
        }
    }

    /// Where `dir`, used as the store, keeps [`account`]'s login.
    fn login_in(dir: &tempfile::TempDir) -> PathBuf {
        AccountStore::new(dir.path().to_path_buf())
            .path(&account().id)
            .unwrap()
    }

    fn token(cred: &Credential) -> &str {
        match cred {
            Credential::OAuthToken(t) => t.expose_secret(),
            other => panic!("expected an OAuth token, got {other:?}"),
        }
    }

    fn expect_err(result: Result<Credential, AuthError>) -> AuthError {
        match result {
            Ok(cred) => panic!("expected an error, got {cred:?}"),
            Err(e) => e,
        }
    }

    /// A token endpoint answering every request with `status` and `body`,
    /// after running `before_reply` (which may tamper with the file). Returns
    /// its URL, a request counter, and the last request body seen.
    async fn endpoint(
        status: u16,
        body: &'static str,
        before_reply: impl Fn() + Send + Sync + 'static,
    ) -> (String, Arc<AtomicUsize>, Arc<std::sync::Mutex<String>>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let (h, s) = (hits.clone(), seen.clone());
        let server = serve(move |request| {
            h.fetch_add(1, Ordering::SeqCst);
            *s.lock().unwrap() = request.body.clone();
            before_reply();
            (status, "", body.to_owned())
        })
        .await;
        (format!("{}/v1/oauth/token", server.url), hits, seen)
    }

    fn adapter_for(path: &std::path::Path, token_url: String) -> ClaudeAdapter {
        ClaudeAdapter::with_config(path.parent().unwrap().to_path_buf(), String::new())
            .with_token_url(token_url)
    }

    fn written(path: &std::path::Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn an_expired_token_is_renewed_and_written_back_with_every_other_field_kept() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let inode_before = std::fs::metadata(&path).unwrap().ino();
        let (url, hits, seen) = endpoint(200, RENEWED, || {}).await;
        let adapter = adapter_for(&path, url);

        let cred = adapter.refresh_credential(&account(), None).await.unwrap();

        assert_eq!(token(&cred), "new-access");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let sent: serde_json::Value = serde_json::from_str(&seen.lock().unwrap()).unwrap();
        assert_eq!(sent["grant_type"], "refresh_token");
        assert_eq!(sent["refresh_token"], "old-refresh");
        assert_eq!(sent["client_id"], refresh::CLIENT_ID);

        let doc = written(&path);
        let oauth = &doc["claudeAiOauth"];
        assert_eq!(oauth["accessToken"], "new-access");
        assert_eq!(oauth["refreshToken"], "new-refresh");
        let expires = oauth["expiresAt"].as_i64().unwrap();
        let in_secs = (expires - chrono::Utc::now().timestamp_millis()) / 1000;
        assert!(
            (28_700..=28_800).contains(&in_secs),
            "expires in {in_secs}s"
        );
        assert_eq!(oauth["scopes"], serde_json::json!(["user:inference"]));
        assert_eq!(oauth["subscriptionType"], "max");
        assert_eq!(oauth["refreshTokenExpiresAt"], 4_102_444_800_000_i64);
        assert_eq!(doc["other"]["keep"], true);

        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_ne!(
            meta.ino(),
            inode_before,
            "replaced by rename, not rewritten in place"
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");

        // And the cheap path now resolves it without the network.
        let cred = adapter.credential_for(&account()).await.unwrap();
        assert_eq!(token(&cred), "new-access");
    }

    /// A server that does not rotate the refresh token keeps the old one.
    #[tokio::test]
    async fn a_reply_without_a_refresh_token_keeps_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let (url, _, _) = endpoint(
            200,
            r#"{"access_token":"new-access","expires_in":60}"#,
            || {},
        )
        .await;
        adapter_for(&path, url)
            .refresh_credential(&account(), None)
            .await
            .unwrap();
        assert_eq!(
            written(&path)["claudeAiOauth"]["refreshToken"],
            "old-refresh"
        );
    }

    /// The old refresh token is spent once a reply arrives, so a lifetime in a
    /// form nobody expected costs its date and not the tokens.
    #[tokio::test]
    async fn an_odd_lifetime_does_not_cost_the_renewed_tokens() {
        for (body, secs, ends) in [
            (
                r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":28800.0,"refresh_token_expires_in":2592000.5}"#,
                28_800,
                Some(2_592_000),
            ),
            (
                r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":"7200","refresh_token_expires_in":{"x":1}}"#,
                7_200,
                None,
            ),
            (
                r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":null,"refresh_token_expires_in":null}"#,
                3_600,
                None,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = login_in(&dir);
            std::fs::write(&path, EXPIRED).unwrap();
            let (url, _, _) = endpoint(200, body, || {}).await;
            adapter_for(&path, url)
                .refresh_credential(&account(), None)
                .await
                .unwrap_or_else(|e| panic!("{body}: {e}"));
            let doc = written(&path);
            let oauth = &doc["claudeAiOauth"];
            assert_eq!(oauth["refreshToken"], "new-refresh", "{body}");
            let now = chrono::Utc::now().timestamp_millis();
            let left = |field: &str| (oauth[field].as_i64().unwrap() - now) / 1000;
            assert!((secs - 60..=secs).contains(&left("expiresAt")), "{body}");
            match ends {
                Some(ends) => {
                    assert!((ends - 60..=ends).contains(&left("refreshTokenExpiresAt")));
                }
                None => assert_eq!(oauth["refreshTokenExpiresAt"], 4_102_444_800_000_i64),
            }
        }
    }

    /// Stopping waits for a renewal under way to be stored, and starts none.
    #[tokio::test]
    async fn settling_waits_for_a_renewal_and_allows_no_more() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let (url, hits, _) = endpoint(200, RENEWED, || {}).await;
        let adapter = adapter_for(&path, url);
        let account = account();
        let settle_once_asked = async {
            while hits.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            adapter.settle().await;
            written(&path)
        };
        let (renewed, stored) = tokio::join!(
            adapter.refresh_credential(&account, None),
            settle_once_asked
        );
        assert_eq!(stored["claudeAiOauth"]["refreshToken"], "new-refresh");
        assert_eq!(token(&renewed.unwrap()), "new-access");

        std::fs::write(&path, EXPIRED).unwrap();
        let err = expect_err(adapter.refresh_credential(&account, None).await);
        assert!(err.to_string().contains("stopping"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    /// A renewal held because it could not be written is written on the way
    /// out, if it can be by then.
    #[tokio::test]
    async fn settling_stores_a_held_renewal() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let adapter = adapter_for(&path, String::new());
        let state = adapter.refresh_state(&account().id).await;
        state.lock().await.unsaved = Some(Unsaved {
            renewed: credentials::Renewed {
                access_token: SecretString::from("held"),
                refresh_token: Some(SecretString::from("held-refresh")),
                expires_at_ms: i64::MAX,
                login_ends_at_ms: None,
            },
            spent: SecretString::from("old-refresh"),
        });
        adapter.settle().await;
        assert_eq!(
            written(&path)["claudeAiOauth"]["refreshToken"],
            "held-refresh"
        );
    }

    /// A login that became usable since the caller looked — signed in again —
    /// is handed back as is: refreshing it would spend a token for nothing.
    #[tokio::test]
    async fn a_usable_stored_token_is_returned_without_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(
            &path,
            r#"{"claudeAiOauth":{"accessToken":"fresh","refreshToken":"r","expiresAt":99999999999999}}"#,
        )
        .unwrap();
        let (url, hits, _) = endpoint(200, RENEWED, || {}).await;
        let cred = adapter_for(&path, url)
            .refresh_credential(&account(), None)
            .await
            .unwrap();
        assert_eq!(token(&cred), "fresh");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    /// Falsifier for the test above: an unexpired token the provider just
    /// refused is not handed back again; it is renewed.
    #[tokio::test]
    async fn a_token_the_provider_rejected_is_renewed_even_before_its_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(
            &path,
            r#"{"claudeAiOauth":{"accessToken":"refused","refreshToken":"old-refresh","expiresAt":99999999999999}}"#,
        )
        .unwrap();
        let (url, hits, _) = endpoint(200, RENEWED, || {}).await;
        let refused = Credential::OAuthToken(SecretString::from("refused"));
        let cred = adapter_for(&path, url)
            .refresh_credential(&account(), Some(&refused))
            .await
            .unwrap();
        assert_eq!(token(&cred), "new-access");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    /// A refused refresh token is asked about once: every later attempt with
    /// the same token fails without a request, until the login changes.
    #[tokio::test]
    async fn a_rejected_refresh_token_is_not_sent_again_until_the_login_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let (url, hits, _) = endpoint(400, r#"{"error":"invalid_grant"}"#, || {}).await;
        let adapter = adapter_for(&path, url);

        let first = expect_err(adapter.refresh_credential(&account(), None).await);
        let AuthError::Expired(message) = first else {
            panic!("a refused refresh token is an expired login, got {first:?}");
        };
        assert!(message.contains("invalid_grant"), "{message}");
        assert!(message.contains("teiryod account add"), "{message}");
        let again = expect_err(adapter.refresh_credential(&account(), None).await);
        assert!(matches!(again, AuthError::Expired(_)), "got {again:?}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "the dead token was sent again"
        );
        assert_eq!(written(&path)["claudeAiOauth"]["accessToken"], "old-access");

        // A re-login writes a different refresh token, which is tried.
        std::fs::write(&path, EXPIRED.replace("old-refresh", "relogin-refresh")).unwrap();
        let _ = adapter.refresh_credential(&account(), None).await;
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    /// An outage is not a verdict on the token: a store error, retried later.
    #[tokio::test]
    async fn a_server_error_is_transient_and_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let (url, hits, _) = endpoint(503, "{}", || {}).await;
        let adapter = adapter_for(&path, url);
        let err = expect_err(adapter.refresh_credential(&account(), None).await);
        assert!(matches!(err, AuthError::Store(_)), "got {err:?}");
        let _ = adapter.refresh_credential(&account(), None).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "a transient failure is retried"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), EXPIRED);
    }

    /// A sign-in that lands while a renewal is in flight wins: its pair stays in the file, and teiryo still polls with the token
    /// it was issued.
    #[tokio::test]
    async fn a_login_renewed_elsewhere_meanwhile_is_left_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let theirs = EXPIRED
            .replace("old-refresh", "relogin-refresh")
            .replace("old-access", "relogin-access");
        let (p, t) = (path.clone(), theirs.clone());
        let (url, _, _) = endpoint(200, RENEWED, move || std::fs::write(&p, &t).unwrap()).await;
        let cred = adapter_for(&path, url)
            .refresh_credential(&account(), None)
            .await
            .unwrap();
        assert_eq!(token(&cred), "new-access");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
    }

    #[tokio::test]
    async fn a_file_without_a_refresh_token_is_expired_without_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(
            &path,
            r#"{"claudeAiOauth":{"accessToken":"a","expiresAt":1}}"#,
        )
        .unwrap();
        let (url, hits, _) = endpoint(200, RENEWED, || {}).await;
        let err = expect_err(
            adapter_for(&path, url)
                .refresh_credential(&account(), None)
                .await,
        );
        assert!(matches!(err, AuthError::Expired(_)), "got {err:?}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    /// A provider that refuses even the token teiryo was just issued is not
    /// answered with another rotation: that would spend a refresh token on
    /// every poll, forever.
    #[tokio::test]
    async fn a_refused_freshly_issued_token_is_not_rotated_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let (url, hits, _) = endpoint(200, RENEWED, || {}).await;
        let adapter = adapter_for(&path, url);
        let issued = adapter.refresh_credential(&account(), None).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let err = expect_err(adapter.refresh_credential(&account(), Some(&issued)).await);
        assert!(matches!(err, AuthError::Expired(_)), "got {err:?}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "rotated again for a refusal"
        );
        assert_eq!(
            written(&path)["claudeAiOauth"]["refreshToken"],
            "new-refresh"
        );
    }

    /// Once the server has granted a renewal the old refresh token is dead,
    /// so a write-back that fails must not lose the new pair: it is used, and
    /// written as soon as the file can be — without a second exchange.
    #[tokio::test]
    async fn a_renewal_that_cannot_be_written_is_held_and_written_later() {
        use std::os::unix::fs::PermissionsExt;
        // A read-only directory is what makes the write fail, and root
        // writes through it.
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: running as root, a read-only directory does not stop the write");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let (url, hits, _) = endpoint(200, RENEWED, || {}).await;
        let adapter = adapter_for(&path, url);

        // The lock file must exist first, or the read-only directory would
        // refuse it before the write-back is ever reached.
        std::fs::write(lock_path(&path), "").unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let cred = adapter.refresh_credential(&account(), None).await;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let cred = cred.unwrap_or_else(|e| panic!("the granted pair was dropped: {e}"));
        assert_eq!(token(&cred), "new-access");
        assert_eq!(written(&path)["claudeAiOauth"]["accessToken"], "old-access");

        let cred = adapter.refresh_credential(&account(), None).await.unwrap();
        assert_eq!(token(&cred), "new-access");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "the dead refresh token was sent"
        );
        let doc = written(&path);
        assert_eq!(doc["claudeAiOauth"]["accessToken"], "new-access");
        assert_eq!(doc["claudeAiOauth"]["refreshToken"], "new-refresh");
    }

    /// A store that cannot be entered right now is not a removed login: the
    /// held pair is the only live one, and dropping it would end the login.
    #[tokio::test]
    async fn a_held_renewal_survives_an_inaccessible_store() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: running as root, no mode keeps it out");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let store_dir = path.parent().unwrap().to_owned();
        let mode = |mode| {
            std::fs::set_permissions(&store_dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let shut = store_dir.clone();
        let (url, hits, _) = endpoint(200, RENEWED, move || {
            std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
        })
        .await;
        let adapter = adapter_for(&path, url);
        let first = adapter.refresh_credential(&account(), None).await;
        let second = adapter.refresh_credential(&account(), None).await;
        mode(0o700);
        assert_eq!(token(&first.unwrap()), "new-access");
        assert!(matches!(expect_err(second), AuthError::Store(_)));

        let cred = adapter.refresh_credential(&account(), None).await.unwrap();
        assert_eq!(token(&cred), "new-access");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "the spent token was sent");
        assert_eq!(
            written(&path)["claudeAiOauth"]["refreshToken"],
            "new-refresh"
        );
    }

    /// A held renewal does not outlive its login: with the file gone, the
    /// adapter reports no login instead of polling on with the held token.
    #[tokio::test]
    async fn a_held_renewal_is_dropped_when_the_login_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        let adapter = adapter_for(&path, String::new());
        let state = adapter.refresh_state(&account().id).await;
        state.lock().await.unsaved = Some(Unsaved {
            renewed: credentials::Renewed {
                access_token: SecretString::from("held"),
                refresh_token: None,
                expires_at_ms: i64::MAX,
                login_ends_at_ms: None,
            },
            spent: SecretString::from("old-refresh"),
        });
        let err = expect_err(adapter.refresh_credential(&account(), None).await);
        assert!(matches!(err, AuthError::NotLoggedIn(_)), "got {err:?}");
        assert!(state.lock().await.unsaved.is_none());
    }

    /// The falsifier for the bare-403 case: a 403 the authorization server
    /// itself sends, with an OAuth error code, is still a dead token.
    #[tokio::test]
    async fn a_403_with_an_oauth_error_is_a_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let (url, hits, _) = endpoint(403, r#"{"error":"invalid_grant"}"#, || {}).await;
        let adapter = adapter_for(&path, url);
        let err = expect_err(adapter.refresh_credential(&account(), None).await);
        assert!(matches!(err, AuthError::Expired(_)), "got {err:?}");
        let _ = adapter.refresh_credential(&account(), None).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    /// A 403 with no OAuth error body is a proxy or firewall, not a verdict
    /// on the token: retried later, never remembered as dead.
    #[tokio::test]
    async fn a_bare_403_is_transient() {
        let dir = tempfile::tempdir().unwrap();
        let path = login_in(&dir);
        std::fs::write(&path, EXPIRED).unwrap();
        let (url, hits, _) = endpoint(403, "<html>blocked</html>", || {}).await;
        let adapter = adapter_for(&path, url);
        let err = expect_err(adapter.refresh_credential(&account(), None).await);
        assert!(matches!(err, AuthError::Store(_)), "got {err:?}");
        let _ = adapter.refresh_credential(&account(), None).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "a bare 403 marked the token dead"
        );
    }

    #[tokio::test]
    async fn a_store_without_logins_says_how_to_add_one() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = ClaudeAdapter::with_config(dir.path().join("none"), String::new());
        let Err(AuthError::NotLoggedIn(message)) = adapter.discover_accounts().await else {
            panic!("no logins is not logged in");
        };
        assert!(message.contains("teiryod account add"), "{message}");
    }

    /// An id from before accounts were told apart has no login to look for.
    #[tokio::test]
    async fn an_account_that_is_not_a_stored_login_is_not_logged_in() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = ClaudeAdapter::with_config(dir.path().to_path_buf(), String::new());
        let old = Account {
            id: AccountId::from("claude:default"),
            ..account()
        };
        for account in [old, account()] {
            let err = expect_err(adapter.credential_for(&account).await);
            assert!(matches!(err, AuthError::NotLoggedIn(_)), "got {err:?}");
            let err = expect_err(adapter.refresh_credential(&account, None).await);
            assert!(matches!(err, AuthError::NotLoggedIn(_)), "got {err:?}");
        }
    }

    /// Two logins, each asked about with its own token; the refusal of one's
    /// renewal says nothing about the other's.
    #[tokio::test]
    async fn accounts_are_polled_and_renewed_independently() {
        let dir = tempfile::tempdir().unwrap();
        let second = Account {
            id: AccountId(format!("claude:{ORG}:{ACCOUNT}")),
            ..account()
        };
        let server = serve(|request| match request.body.as_str() {
            body if body.contains("dead-refresh") => {
                (400, "", r#"{"error":"invalid_grant"}"#.into())
            }
            "" => (200, "", "{}".into()),
            _ => (200, "", RENEWED.into()),
        })
        .await;
        let adapter = ClaudeAdapter::with_config(dir.path().to_path_buf(), server.url.clone())
            .with_token_url(server.url.clone());
        std::fs::write(
            login_in(&dir),
            EXPIRED.replace("old-refresh", "dead-refresh"),
        )
        .unwrap();
        std::fs::write(adapter.store().path(&second.id).unwrap(), EXPIRED).unwrap();
        assert_eq!(adapter.discover_accounts().await.unwrap().len(), 2);

        let err = expect_err(adapter.refresh_credential(&account(), None).await);
        assert!(matches!(err, AuthError::Expired(_)), "got {err:?}");
        let cred = adapter.refresh_credential(&second, None).await.unwrap();
        adapter.probe(&second, &cred).await.unwrap();

        let probe = server.requests().pop().unwrap();
        assert!(
            probe.head.to_lowercase().contains("bearer new-access"),
            "{}",
            probe.head
        );
        assert_eq!(
            written(&login_in(&dir))["claudeAiOauth"]["accessToken"],
            "old-access",
            "one account's renewal touched the other's login"
        );
    }

    /// The token endpoint's own answer to "when?" holds for every caller, a
    /// poll asked for by hand included.
    #[tokio::test]
    async fn a_retry_after_from_the_token_endpoint_is_honored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(login_in(&dir), EXPIRED).unwrap();
        let server = serve(|_| (429, "Retry-After: 600\r\n", "{}".into())).await;
        let adapter = adapter_for(&login_in(&dir), server.url.clone());
        let first = expect_err(adapter.refresh_credential(&account(), None).await);
        let again = expect_err(adapter.refresh_credential(&account(), None).await);
        assert!(first.to_string().contains("no renewal before"), "{first}");
        assert_eq!(
            first.to_string(),
            again.to_string(),
            "logged once, so stable"
        );
        assert_eq!(server.requests().len(), 1, "asked again too early");

        // Once it has passed, the endpoint is asked again.
        let state = adapter.refresh_state(&account().id).await;
        state.lock().await.wait_until = Some(Utc::now());
        let _ = adapter.refresh_credential(&account(), None).await;
        assert_eq!(server.requests().len(), 2);
    }

    /// Falsifier for the test above: without a `Retry-After` there is no
    /// instant to wait for, and the daemon's own backoff decides.
    #[tokio::test]
    async fn a_rate_limit_without_a_retry_after_is_transient() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(login_in(&dir), EXPIRED).unwrap();
        let (url, hits, _) = endpoint(429, "{}", || {}).await;
        let adapter = adapter_for(&login_in(&dir), url);
        for _ in 0..2 {
            let err = expect_err(adapter.refresh_credential(&account(), None).await);
            assert!(matches!(err, AuthError::Store(_)), "got {err:?}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_login_end_date_the_server_sends_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(login_in(&dir), EXPIRED).unwrap();
        let (url, _, _) = endpoint(
            200,
            r#"{"access_token":"a","expires_in":28800,"refresh_token_expires_in":86400}"#,
            || {},
        )
        .await;
        let adapter = adapter_for(&login_in(&dir), url);
        adapter.refresh_credential(&account(), None).await.unwrap();
        let ends = adapter.store().login_ends_at(&account().id).unwrap();
        let hours = (ends - Utc::now()).num_minutes();
        assert!((1439..=1440).contains(&hours), "{hours}");
    }
}
