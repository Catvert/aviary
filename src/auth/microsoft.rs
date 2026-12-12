use super::Tokens;
use crate::model::Provider;
use anyhow::{bail, Result};
use chrono::{Duration, Utc};
use serde::Deserialize;

/// Scope requested at sign-in. Deliberately without the `.Shared` variants:
/// they are only needed to open a shared mailbox, and asking every user for
/// them would put one more permission on every consent screen — and in front
/// of the admin of a tenant that pre-approved the app with the base set.
pub const SCOPE: &str =
    "offline_access Mail.ReadWrite Mail.Send Calendars.ReadWrite People.Read User.Read";

/// Scope of an account that opens shared mailboxes: the base set plus the
/// delegated rights on mailboxes and calendars other users granted. Requested
/// incrementally, when the first shared mailbox is added.
pub const SHARED_SCOPE: &str = "offline_access Mail.ReadWrite Mail.Send Calendars.ReadWrite \
     People.Read User.Read Mail.ReadWrite.Shared Mail.Send.Shared Calendars.ReadWrite.Shared";

/// Whether a token set already carries the shared-mailbox rights.
pub fn has_shared_scope(scope: &str) -> bool {
    scope
        .split_whitespace()
        .any(|s| s == "Mail.ReadWrite.Shared")
}

/// The scope to send back on refresh: what was granted, the base scope for
/// tokens that predate the field.
pub fn effective_scope(scope: &str) -> &str {
    if scope.trim().is_empty() {
        SCOPE
    } else {
        scope
    }
}

/// Default Aviary Azure AD app registration (multi-tenant + MSA, public client flows enabled).
/// Users may override via Settings → Comptes → Configuration Azure when their tenant blocks
/// unverified third-party apps, or when self-hosting the registration.
pub const DEFAULT_CLIENT_ID: &str = "37b9d14c-2880-4360-b1d7-948f3eac48bf";
pub const DEFAULT_TENANT: &str = "common";

fn authority(tenant: &str) -> String {
    format!("https://login.microsoftonline.com/{tenant}")
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCodeStart {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: i64,
    pub interval: i64,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: i64,
    scope: Option<String>,
}

impl TokenResponse {
    // A successful response may grant only a subset of the requested rights.
    fn granted_scope(&self, requested: &str) -> String {
        self.scope.as_deref().unwrap_or(requested).to_owned()
    }
}

#[derive(Debug, Deserialize)]
struct ErrorResponse {
    error: String,
    error_description: Option<String>,
}

pub async fn start_device_code(
    client: &reqwest::Client,
    client_id: &str,
    tenant: &str,
    scope: &str,
) -> Result<DeviceCodeStart> {
    let url = format!("{}/oauth2/v2.0/devicecode", authority(tenant));
    let resp = client
        .post(&url)
        .form(&[("client_id", client_id), ("scope", scope)])
        .send()
        .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("device code request failed ({status}): {body}");
    }
    Ok(resp.json().await?)
}

pub async fn poll_device_code(
    client: &reqwest::Client,
    client_id: &str,
    tenant: &str,
    device_code: &str,
    scope: &str,
) -> Result<Option<Tokens>> {
    let url = format!("{}/oauth2/v2.0/token", authority(tenant));
    let resp = match client
        .post(&url)
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("client_id", client_id),
            ("device_code", device_code),
        ])
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(error) => {
            log::warn!("transient device-code polling error: {error:#}");
            return Ok(None);
        }
    };

    if resp.status().is_success() {
        let tr: TokenResponse = match resp.json().await {
            Ok(tokens) => tokens,
            Err(error) => {
                log::warn!("transient device-code token response error: {error:#}");
                return Ok(None);
            }
        };
        return Ok(Some(Tokens {
            provider: Provider::Microsoft,
            scope: tr.granted_scope(scope),
            access_token: tr.access_token,
            refresh_token: tr.refresh_token,
            expires_at: Utc::now() + Duration::seconds(tr.expires_in - 60),
            client_id: client_id.to_string(),
            client_secret: String::new(),
            tenant: tenant.to_string(),
            imap_config: None,
            shared_mailboxes: Vec::new(),
        }));
    }
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let err: ErrorResponse = match serde_json::from_str(&body) {
        Ok(error) => error,
        Err(error) => {
            log::warn!("transient device-code polling response ({status}): {error:#}");
            return Ok(None);
        }
    };
    match err.error.as_str() {
        "authorization_pending" | "slow_down" => Ok(None),
        // Explicit OAuth terminal states. Everything else (including a
        // proxy-generated JSON error) is treated as transient until the
        // device-code deadline expires.
        "expired_token" | "access_denied" | "authorization_declined" => bail!(
            "auth error: {} ({})",
            err.error,
            err.error_description.unwrap_or_default()
        ),
        _ => {
            log::warn!("transient device-code OAuth error: {}", err.error);
            Ok(None)
        }
    }
}

pub async fn refresh(
    client: &reqwest::Client,
    client_id: &str,
    tenant: &str,
    refresh_token: &str,
    scope: &str,
) -> Result<Tokens> {
    let scope = effective_scope(scope);
    let url = format!("{}/oauth2/v2.0/token", authority(tenant));
    let resp = client
        .post(&url)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("scope", scope),
        ])
        .send()
        .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        // Carries the status as data: as bare text a 503 from the token
        // endpoint read as a permanent failure, and the mutation being
        // drained was dropped from the outbox instead of being deferred.
        return Err(crate::providers::error::ProviderError::new(
            status,
            format!("refresh failed ({status}): {body}"),
        )
        .into());
    }
    let tr: TokenResponse = resp.json().await?;
    Ok(Tokens {
        provider: Provider::Microsoft,
        scope: tr.granted_scope(scope),
        access_token: tr.access_token,
        refresh_token: tr.refresh_token,
        expires_at: Utc::now() + Duration::seconds(tr.expires_in - 60),
        client_id: client_id.to_string(),
        client_secret: String::new(),
        tenant: tenant.to_string(),
        imap_config: None,
        shared_mailboxes: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_scope_takes_precedence_over_the_requested_scope() {
        let mut response = TokenResponse {
            access_token: String::new(),
            refresh_token: None,
            expires_in: 3600,
            scope: Some(SCOPE.to_owned()),
        };
        assert!(!has_shared_scope(&response.granted_scope(SHARED_SCOPE)));
        response.scope = None;
        assert!(has_shared_scope(&response.granted_scope(SHARED_SCOPE)));
    }
}
