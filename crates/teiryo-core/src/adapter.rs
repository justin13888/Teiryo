//! Provider adapter traits, split by concern so the TUI never needs
//! provider internals: authentication, probing, parsing, and presentation.

use std::fmt;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use crate::domain::{Account, ProviderId, QuotaWindow, WindowId};
use crate::error::{AuthError, ParseError, ProbeError};

/// A provider credential. Wraps [`SecretString`] so secrets are zeroized on
/// drop and never leak through `Debug`/`Display` — `Debug` prints only the
/// variant name.
pub enum Credential {
    /// OAuth access token.
    OAuthToken(SecretString),
    /// Plain API key.
    ApiKey(SecretString),
    /// Serialized cookie jar (e.g. a browser session).
    CookieJar(SecretString),
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Credential::OAuthToken(_) => "OAuthToken",
            Credential::ApiKey(_) => "ApiKey",
            Credential::CookieJar(_) => "CookieJar",
        };
        write!(f, "Credential::{name}([REDACTED])")
    }
}

/// Raw bytes of one usage probe, before provider-specific parsing.
#[derive(Debug, Clone)]
pub struct RawResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response headers (name, value), as received.
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Vec<u8>,
    /// When the probe completed.
    pub fetched_at: DateTime<Utc>,
}

/// Discovers accounts and resolves their credentials.
#[async_trait]
pub trait Authenticator: Send + Sync {
    /// Enumerate locally-available accounts; enables multi-account from day one.
    async fn discover_accounts(&self) -> Result<Vec<Account>, AuthError>;

    /// Resolve the credential for one discovered account.
    ///
    /// **Must be cheap, idempotent, and free of user-visible side effects.**
    /// The daemon calls this once per poll, and additionally on a short
    /// recheck cadence for as long as a previous call failed: a credential the
    /// adapter cannot resolve pauses probing entirely, and re-resolving it is
    /// how the daemon notices the user has logged in again. An implementation
    /// that cannot meet this — one that would prompt, spend a network
    /// round-trip, or rotate anything — must fail fast instead, because the
    /// cost is paid repeatedly and unattended. Renewing an expired credential
    /// is [`Self::refresh_credential`]'s job, not this method's: answer
    /// [`AuthError::Expired`] and the daemon calls it.
    async fn credential_for(&self, account: &Account) -> Result<Credential, AuthError>;

    /// When `account`'s login ends for good, after which nothing but the user
    /// signing in again helps. Subject to the same rules as
    /// [`Self::credential_for`]. The default does not know.
    fn login_ends_at(&self, _account: &Account) -> Option<DateTime<Utc>> {
        None
    }

    /// Mint a fresh credential for `account`, for when the stored one cannot
    /// be used: [`Self::credential_for`] answered [`AuthError::Expired`]
    /// (`rejected` is `None`), or the provider refused the credential it
    /// returned (`rejected` is that credential).
    ///
    /// Unlike `credential_for` this may spend a network round-trip and rotate
    /// tokens, so the daemon decides when to call it — only on one of those
    /// two events, and on a backed-off cadence while it keeps failing. An
    /// implementation must still never prompt. It should hand back a stored
    /// credential that has meanwhile become usable, rather than rotating again,
    /// whenever that credential is not `rejected`.
    ///
    /// The default cannot refresh, and says so as
    /// [`AuthError::RefreshUnsupported`]: the daemon then reports the error
    /// that prompted the refresh, with the adapter's own remedy in it, and
    /// keeps the account paused and re-checked as it always has.
    async fn refresh_credential(
        &self,
        account: &Account,
        rejected: Option<&Credential>,
    ) -> Result<Credential, AuthError> {
        let _ = (account, rejected);
        Err(AuthError::RefreshUnsupported)
    }

    /// Get ready for the process to end: start no more renewals, and return
    /// once those under way are stored. One cut off after the server granted
    /// it would lose the login, because the token it spent no longer works.
    ///
    /// The daemon bounds how long it waits. The default has nothing to finish.
    async fn settle(&self) {}
}

/// Performs one usage probe against the provider.
#[async_trait]
pub trait Prober: Send + Sync {
    /// Fetch the raw usage payload for `account` using `cred`.
    async fn probe(&self, account: &Account, cred: &Credential) -> Result<RawResponse, ProbeError>;
}

/// Parses a raw probe response into quota windows.
pub trait QuotaParser: Send + Sync {
    /// Parse all quota windows out of one raw response.
    fn parse(&self, raw: &RawResponse) -> Result<Vec<QuotaWindow>, ParseError>;

    /// Whether `id` was derived from text the provider's server controls,
    /// rather than compiled into the adapter.
    ///
    /// A [`WindowId`] is a durable storage key, so the distinction is not
    /// cosmetic. An id built from something the server names — a model's id or
    /// label — stops being reported the day the server renames it, and the
    /// series stored under it is then reachable under no id anyone will ask
    /// for again. A compiled-in id cannot do that: it is the same string on
    /// every poll, so a poll without it is that window being absent, not a new
    /// name for it. Only the parser that mints the ids knows which is which,
    /// which is why this is asked here rather than guessed from the id's shape.
    ///
    /// Defaults to `false`, the answer for an adapter whose ids are all
    /// constants. An adapter that derives ids must say so.
    fn id_is_server_derived(&self, _id: &WindowId) -> bool {
        false
    }
}

/// Provider-specific rendering rules, so the TUI stays provider-agnostic.
///
/// Deliberately only the per-window hint. A `group_order` sat here too, giving
/// providers a second channel for display order — declared, implemented, and
/// consumed by nothing: windows reach the client in the order the parser
/// emitted them and are drawn in that order. Two orderings with one enforced
/// is a trap for whoever tries to use the other, so the parser's order is the
/// only one, and a provider that wants a different display order emits its
/// windows in it.
pub trait WindowPresenter: Send + Sync {
    /// How one window should be rendered.
    fn render_hint(&self, window: &QuotaWindow) -> RenderHint;
}

/// A complete provider: all four concerns plus a stable id.
pub trait ProviderAdapter: Authenticator + Prober + QuotaParser + WindowPresenter {
    /// Stable provider id, e.g. `"claude"`.
    fn id(&self) -> ProviderId;
}

/// How the TUI should draw a quota window. Crosses the wire inside
/// [`crate::protocol::wire::WindowView`], so the TUI never hardcodes
/// provider-specific thresholds or caveats.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenderHint {
    /// Gauge style.
    pub style: BarStyle,
    /// Fraction (0.0–1.0) at which to warn.
    pub warn_threshold: f32,
    /// Fraction (0.0–1.0) at which to alarm.
    pub critical_threshold: f32,
    /// Provider UX quirk surfaced to the user, e.g. "blocks entirely at cap".
    pub note: Option<String>,
}

/// Gauge style for a quota window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BarStyle {
    /// Percentage bar (limit unpublished).
    Percent,
    /// `used / limit` fraction bar.
    FractionOfLimit,
    /// Plain count, no bar.
    CountOnly,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_debug_never_leaks_secret() {
        let cred = Credential::ApiKey(SecretString::from("sk-super-secret"));
        let debug = format!("{cred:?}");
        assert!(!debug.contains("super-secret"));
        assert!(debug.contains("REDACTED"));
    }

    struct CannotRefresh;

    #[async_trait]
    impl Authenticator for CannotRefresh {
        async fn discover_accounts(&self) -> Result<Vec<Account>, AuthError> {
            Ok(Vec::new())
        }
        async fn credential_for(&self, _: &Account) -> Result<Credential, AuthError> {
            Err(AuthError::Expired("old".into()))
        }
    }

    /// An adapter that never opted in keeps the pause it always had: the
    /// default refresh says it cannot, which the daemon treats as "still
    /// unusable", never as a credential.
    #[tokio::test]
    async fn the_default_refresh_says_it_cannot_refresh() {
        let account = Account {
            id: crate::domain::AccountId::from("x:default"),
            provider: "x".into(),
            label: "default".into(),
        };
        let result = CannotRefresh.refresh_credential(&account, None).await;
        assert!(matches!(result, Err(AuthError::RefreshUnsupported)));
    }
}
