//! Asking Anthropic whose login a token is.
//!
//! A sign-in happens in a browser, where the wrong account is one click away,
//! so whose login came back is asked rather than assumed. `GET
//! /api/oauth/profile` is what Claude Code itself reads it from; like the
//! usage endpoint it is undocumented, so only the two ids are required of it.
//! It needs the same `user:profile` scope the usage endpoint does, which also
//! makes it the check that the token can read usage at all.

use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use teiryo_core::AuthError;

use super::store::Identity;
use super::OAUTH_BETA_HEADER;

/// Profile endpoint path, relative to the base URL.
pub const PROFILE_PATH: &str = "/api/oauth/profile";

#[derive(Deserialize)]
struct Profile {
    account: ProfileAccount,
    organization: ProfileOrganization,
}

#[derive(Deserialize)]
struct ProfileAccount {
    uuid: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_address: Option<String>,
}

#[derive(Deserialize)]
struct ProfileOrganization {
    uuid: String,
}

/// Waits before asking again. Failing costs the user another round through the
/// browser, so a hiccup is not taken for an answer.
const RETRY_AFTER: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(4)];

/// Longest `Retry-After` waited out, with the user looking on.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Why asking once gave no profile.
struct Failure {
    message: String,
    /// Whether asking again may help, and how long the server said to wait.
    retry: Option<Option<Duration>>,
}

/// The identity behind `token`.
pub async fn identify(
    client: &reqwest::Client,
    base_url: &str,
    token: &SecretString,
) -> Result<Identity, AuthError> {
    let mut waits = RETRY_AFTER.into_iter();
    let bytes = loop {
        let failure = match ask(client, base_url, token).await {
            Ok(bytes) => break bytes,
            Err(failure) => failure,
        };
        let (Some(asked), Some(wait)) = (failure.retry, waits.next()) else {
            return Err(AuthError::Store(format!(
                "asking whose login this is failed: {}",
                failure.message
            )));
        };
        let wait = wait.max(asked.unwrap_or_default().min(MAX_RETRY_AFTER));
        tokio::time::sleep(wait).await;
    };
    let profile: Profile = serde_json::from_slice(&bytes)
        .map_err(|e| AuthError::Store(format!("the login's profile is not as expected: {e}")))?;
    let email = profile.account.email.or(profile.account.email_address);
    Identity::new(&profile.account.uuid, &profile.organization.uuid, email).ok_or_else(|| {
        AuthError::Store("the login's profile names no account and organization UUID".into())
    })
}

/// Ask once, for the reply's body.
async fn ask(
    client: &reqwest::Client,
    base_url: &str,
    token: &SecretString,
) -> Result<Vec<u8>, Failure> {
    let passing = |e: reqwest::Error| Failure {
        message: e.to_string(),
        retry: Some(None),
    };
    let response = client
        .get(format!("{base_url}{PROFILE_PATH}"))
        .bearer_auth(token.expose_secret())
        .header("anthropic-beta", OAUTH_BETA_HEADER)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(passing)?;
    let status = response.status();
    if status.is_success() {
        return Ok(response.bytes().await.map_err(passing)?.to_vec());
    }
    let hint = match status.as_u16() {
        401 | 403 => "; the login may lack the user:profile scope, which reading usage needs",
        _ => "",
    };
    let retry = (status.is_server_error() || status.as_u16() == 429).then(|| {
        response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()?.trim().parse().ok())
            .map(Duration::from_secs)
    });
    Err(Failure {
        message: format!("the profile endpoint returned {status}{hint}"),
        retry,
    })
}

#[cfg(test)]
mod tests {
    use super::super::store::tests::{identity, ACCOUNT, ORG};
    use super::super::test_server::serve;
    use super::*;

    async fn answered(status: u16, body: String) -> (Result<Identity, AuthError>, String) {
        let server = serve(move |_| (status, "", body.clone())).await;
        let token = SecretString::from("the-token");
        let result = identify(&reqwest::Client::new(), &server.url, &token).await;
        let request = server.requests()[0].clone();
        assert_eq!(request.body, "", "a GET sends no body");
        (result, request.head)
    }

    #[tokio::test]
    async fn a_profile_names_the_account_and_organization() {
        for field in ["email", "email_address"] {
            let (result, head) = answered(
                200,
                format!(
                    r#"{{"account":{{"uuid":"{ACCOUNT}","{field}":"me@example.com","x":1}},
                        "organization":{{"uuid":"{ORG}","name":"n"}}}}"#
                ),
            )
            .await;
            assert_eq!(result.unwrap(), identity());
            assert!(head.starts_with("GET /api/oauth/profile "), "{head}");
            assert!(
                head.to_lowercase()
                    .contains("authorization: bearer the-token"),
                "{head}"
            );
        }
    }

    #[tokio::test]
    async fn a_passing_failure_is_asked_again_and_a_refusal_is_not() {
        let asked = std::sync::atomic::AtomicU32::new(0);
        let server = serve(move |_| {
            if asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return (503, "", String::new());
            }
            let body = format!(
                r#"{{"account":{{"uuid":"{ACCOUNT}"}},"organization":{{"uuid":"{ORG}"}}}}"#
            );
            (200, "", body)
        })
        .await;
        let token = SecretString::from("the-token");
        let who = identify(&reqwest::Client::new(), &server.url, &token).await;
        assert_eq!(who.unwrap().account_id(), identity().account_id());
        assert_eq!(server.requests().len(), 2);

        let server = serve(|_| (401, "", String::new())).await;
        let who = identify(&reqwest::Client::new(), &server.url, &token).await;
        assert!(who.is_err());
        assert_eq!(server.requests().len(), 1);
    }

    /// A reply cut off halfway, then a 429 with a `Retry-After`, then a good one.
    #[tokio::test]
    async fn a_broken_reply_is_asked_again_and_a_retry_after_is_waited_out() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let good =
            format!(r#"{{"account":{{"uuid":"{ACCOUNT}"}},"organization":{{"uuid":"{ORG}"}}}}"#);
        let replies = [
            "HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{".to_owned(),
            "HTTP/1.1 429 X\r\nRetry-After: 5\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_owned(),
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{good}",
                good.len()
            ),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = tokio::spawn(async move {
            let mut at = Vec::new();
            for reply in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                at.push(std::time::Instant::now());
                let _ = sock.read(&mut [0u8; 4096]).await;
                sock.write_all(reply.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
            at
        });
        let token = SecretString::from("the-token");
        let who = identify(&reqwest::Client::new(), &url, &token).await;
        assert_eq!(who.unwrap().account_id(), identity().account_id());
        let at = served.await.unwrap();
        // The second wait is 4 s unless the server's own is honored.
        assert!(at[2] - at[1] >= Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_lasting_failure_is_given_up_on() {
        let server = serve(|_| (503, "", String::new())).await;
        let token = SecretString::from("the-token");
        let who = identify(&reqwest::Client::new(), &server.url, &token).await;
        assert!(who.unwrap_err().to_string().contains("503"));
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn a_reply_without_both_uuids_is_refused() {
        for body in [
            "{}".to_owned(),
            format!(r#"{{"account":{{"uuid":"{ACCOUNT}"}}}}"#),
            format!(r#"{{"account":{{"uuid":"../x"}},"organization":{{"uuid":"{ORG}"}}}}"#),
        ] {
            assert!(answered(200, body.clone()).await.0.is_err(), "{body}");
        }
    }

    #[tokio::test]
    async fn a_refused_token_names_the_scope_and_not_the_token() {
        let message = answered(403, "{}".into()).await.0.unwrap_err().to_string();
        assert!(message.contains("user:profile"), "{message}");
        assert!(!message.contains("the-token"), "{message}");
    }
}
