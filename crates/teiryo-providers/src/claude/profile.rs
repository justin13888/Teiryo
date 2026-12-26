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

/// The identity behind `token`.
pub async fn identify(
    client: &reqwest::Client,
    base_url: &str,
    token: &SecretString,
) -> Result<Identity, AuthError> {
    let mut waits = RETRY_AFTER.into_iter();
    let sent = loop {
        let sent = client
            .get(format!("{base_url}{PROFILE_PATH}"))
            .bearer_auth(token.expose_secret())
            .header("anthropic-beta", OAUTH_BETA_HEADER)
            .header("Accept", "application/json")
            .send()
            .await;
        let transient = sent.as_ref().map_or(true, |response| {
            response.status().is_server_error() || response.status().as_u16() == 429
        });
        match waits.next() {
            Some(wait) if transient => tokio::time::sleep(wait).await,
            _ => break sent,
        }
    };
    let response =
        sent.map_err(|e| AuthError::Store(format!("asking whose login this is failed: {e}")))?;
    let status = response.status();
    if !status.is_success() {
        let hint = match status.as_u16() {
            401 | 403 => "; the login may lack the user:profile scope, which reading usage needs",
            _ => "",
        };
        return Err(AuthError::Store(format!(
            "asking whose login this is failed: the profile endpoint returned {status}{hint}"
        )));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| AuthError::Store(format!("reading the login's profile: {e}")))?;
    let profile: Profile = serde_json::from_slice(&bytes)
        .map_err(|e| AuthError::Store(format!("the login's profile is not as expected: {e}")))?;
    let email = profile.account.email.or(profile.account.email_address);
    Identity::new(&profile.account.uuid, &profile.organization.uuid, email).ok_or_else(|| {
        AuthError::Store("the login's profile names no account and organization UUID".into())
    })
}

#[cfg(test)]
mod tests {
    use super::super::store::tests::{identity, ACCOUNT, ORG};
    use super::super::test_server::serve;
    use super::*;

    async fn ask(status: u16, body: String) -> (Result<Identity, AuthError>, String) {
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
            let (result, head) = ask(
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

    #[tokio::test]
    async fn a_reply_without_both_uuids_is_refused() {
        for body in [
            "{}".to_owned(),
            format!(r#"{{"account":{{"uuid":"{ACCOUNT}"}}}}"#),
            format!(r#"{{"account":{{"uuid":"../x"}},"organization":{{"uuid":"{ORG}"}}}}"#),
        ] {
            assert!(ask(200, body.clone()).await.0.is_err(), "{body}");
        }
    }

    #[tokio::test]
    async fn a_refused_token_names_the_scope_and_not_the_token() {
        let message = ask(403, "{}".into()).await.0.unwrap_err().to_string();
        assert!(message.contains("user:profile"), "{message}");
        assert!(!message.contains("the-token"), "{message}");
    }
}
