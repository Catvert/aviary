use super::{AuthOwned, BgAccount, BgAccountSpec, BgGlobal, Evt};
use crate::auth::{self, ImapConfig, Tokens};
use crate::model::{AccountId, Provider};
use crate::providers::{ImapAuth, Session};
use chrono::{Duration, Utc};
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Force-refresh `tokens` if the stored `access_token` is expired or close
/// to expiring. We do this proactively at resume time because cached access
/// tokens are short-lived (Microsoft: 1h, Google: 1h) and stale ones cause
/// `/me` to fail before we even get a chance to register the account.
async fn ensure_fresh_token(global: &BgGlobal, tokens: &mut Tokens) -> anyhow::Result<()> {
    if tokens.expires_at > Utc::now() + Duration::seconds(60) {
        return Ok(());
    }
    let rt = match tokens.refresh_token.clone() {
        Some(rt) => rt,
        None => return Ok(()), // no refresh possible — let /me fail with a clear error
    };
    let mut new = match tokens.provider {
        Provider::Microsoft => {
            auth::microsoft::refresh(
                &global.http,
                &tokens.client_id,
                &tokens.tenant,
                &rt,
                &tokens.scope,
            )
            .await?
        }
        Provider::Google => {
            auth::google::refresh(&global.http, &tokens.client_id, &tokens.client_secret, &rt)
                .await?
        }
        // IMAP has no refresh; the credentials never expire from our point of
        // view (a server-side password change is reported as a LOGIN failure
        // at the next call).
        Provider::Imap => return Ok(()),
    };
    new.carry_over_from(tokens);
    *tokens = new;
    Ok(())
}

pub(super) async fn login_flow(global: Arc<BgGlobal>, client_id: String, tenant: String) {
    let start = match auth::microsoft::start_device_code(
        &global.http,
        &client_id,
        &tenant,
        auth::microsoft::SCOPE,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            global.emit(Evt::Error(e.to_string()));
            return;
        }
    };
    global.emit(Evt::DeviceCode {
        user_code: start.user_code.clone(),
        verification_uri: start.verification_uri.clone(),
    });
    let _ = open::that(&start.verification_uri);

    let interval = std::time::Duration::from_secs(start.interval.max(1) as u64);
    let deadline = Utc::now() + Duration::seconds(start.expires_in);
    loop {
        tokio::time::sleep(interval).await;
        if Utc::now() >= deadline {
            global.emit(Evt::Error(
                tr!("auth-error-device-code-expired").to_string(),
            ));
            return;
        }
        match auth::microsoft::poll_device_code(
            &global.http,
            &client_id,
            &tenant,
            &start.device_code,
            auth::microsoft::SCOPE,
        )
        .await
        {
            Ok(Some(tokens)) => {
                // Persist as pending in case /me fails — next launch will retry resume.
                let _ = auth::save_pending_tokens(&tokens);
                global.emit(Evt::Authenticated);
                let g = global.clone();
                tokio::spawn(async move {
                    resume_session(g, tokens, None).await;
                });
                return;
            }
            Ok(None) => continue,
            Err(e) => {
                global.emit(Evt::Error(e.to_string()));
                return;
            }
        }
    }
}

pub(super) async fn google_login_flow(
    global: Arc<BgGlobal>,
    client_id: String,
    client_secret: String,
) {
    let session = match auth::google::start_authorize(&client_id).await {
        Ok(s) => s,
        Err(e) => {
            global.emit(Evt::Error(e.to_string()));
            return;
        }
    };
    global.emit(Evt::GoogleAuthOpening {
        auth_url: session.auth_url.clone(),
    });
    let _ = open::that(&session.auth_url);
    let tokens =
        match auth::google::await_redirect(&global.http, &client_id, &client_secret, session).await
        {
            Ok(t) => t,
            Err(e) => {
                global.emit(Evt::Error(e.to_string()));
                return;
            }
        };
    let _ = auth::save_pending_tokens(&tokens);
    global.emit(Evt::Authenticated);
    tokio::spawn(async move {
        resume_session(global, tokens, None).await;
    });
}

/// Why a session could not be brought up, and whether trying again can help.
struct RestoreFailure {
    message: String,
    /// The server was not reached or answered with a transient status: the
    /// same tokens may well work in a minute.
    retryable: bool,
}

impl RestoreFailure {
    fn permanent(message: String) -> Self {
        Self {
            message,
            retryable: false,
        }
    }

    fn classified(message: String, cause: &anyhow::Error) -> Self {
        Self {
            message,
            retryable: super::operations::mutation_is_retryable(cause),
        }
    }
}

/// Pauses between attempts to restore a stored account, the last one
/// repeating. Slow on purpose: this runs for as long as the machine is
/// offline.
const RESTORE_RETRY_PAUSES: [std::time::Duration; 5] = [
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(15),
    std::time::Duration::from_secs(30),
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(300),
];

/// Bring up a `BgAccount` from a freshly issued token set (a sign-in that
/// just completed): one attempt, the failure reported as it is.
pub(super) async fn resume_session(
    global: Arc<BgGlobal>,
    tokens: Tokens,
    stored_id: Option<AccountId>,
) {
    let provider = tokens.provider;
    if let Err(failure) = try_resume_session(&global, tokens, None).await {
        emit_restore_error(&global, stored_id, provider, failure.message);
    }
}

/// Restores an account persisted by a previous run, **and keeps trying while
/// the failure is one that time can fix**.
///
/// This used to be a single attempt: Aviary started offline — or at login,
/// before the network was up — reported the account unavailable and never
/// looked again, so every command for it was dropped until a restart, outbox
/// included. The failure is still reported at once (the UI lists the account
/// as unavailable); `AccountReady` replaces it when an attempt gets through.
/// A refused credential is not retried: asking again would only hammer the
/// server with a password it has already rejected.
pub(super) async fn restore_stored_session(
    global: Arc<BgGlobal>,
    mut tokens: Tokens,
    stored_id: Option<AccountId>,
) {
    let provider = tokens.provider;
    let mut attempt = 0usize;
    loop {
        let failure = match try_resume_session(&global, tokens.clone(), stored_id.as_ref()).await {
            Ok(()) => return,
            Err(failure) => failure,
        };
        if attempt == 0 || !failure.retryable {
            emit_restore_error(
                &global,
                stored_id.clone(),
                provider,
                failure.message.clone(),
            );
            // The owner's shared mailboxes cannot come up without it; list
            // them as unavailable too, rather than have them vanish.
            if let Some(owner) = &stored_id {
                for mailbox in &tokens.shared_mailboxes {
                    emit_restore_error(
                        &global,
                        Some(mailbox.account_id(owner)),
                        provider,
                        failure.message.clone(),
                    );
                }
            }
        }
        if !failure.retryable {
            return;
        }
        let pause = RESTORE_RETRY_PAUSES[attempt.min(RESTORE_RETRY_PAUSES.len() - 1)];
        attempt += 1;
        log::info!(
            "account restore failed, retrying in {pause:?}: {}",
            failure.message
        );
        tokio::time::sleep(pause).await;
        // Signed out, or signed in again by hand, while we were waiting.
        if let Some(id) = &stored_id {
            if global.accounts.read().await.contains_key(id) {
                return;
            }
            // Retry with the file as it is now, not as it was at start-up:
            // a shared mailbox removed from Settings meanwhile is no longer
            // listed there, and the stale copy would bring it back (and save
            // it back) as soon as the owner comes up.
            match auth::load_tokens(id) {
                Some(current) => tokens = current,
                None => return,
            }
        }
    }
}

/// Fetch `/me`, then register and announce the account. This is the single
/// entry point that guarantees `accounts` map keys equal `account.id` before
/// any other task runs against the account.
async fn try_resume_session(
    global: &Arc<BgGlobal>,
    mut tokens: Tokens,
    stored_id: Option<&AccountId>,
) -> Result<(), RestoreFailure> {
    let global = global.clone();
    let provider = tokens.provider;
    let tenant = tokens.tenant.clone();
    // Refresh stale access tokens before calling /me. Without this, restarting
    // after >1h fails with "InvalidAuthenticationToken" because the cached
    // access_token has expired.
    if let Err(e) = ensure_fresh_token(&global, &mut tokens).await {
        let error = tr!("auth-error-refresh", { error: format!("{e:#}") });
        return Err(RestoreFailure::classified(error.to_string(), &e));
    }

    // Build the auth context for the initial `/me` call. For IMAP this means
    // pulling the password from the keyring; for OAuth it's just the bearer.
    let imap_password = if matches!(provider, Provider::Imap) {
        let password_id = AccountId(
            tokens
                .imap_config
                .as_ref()
                .map(|c| c.email.clone())
                .unwrap_or_default(),
        );
        match tokio::task::spawn_blocking(move || auth::imap::load_password(&password_id)).await {
            Ok(Ok(p)) => Some(p),
            Ok(Err(e)) => {
                let error = tr!(
                    "auth-error-imap-password-missing",
                    { error: format!("{e:#}") }
                );
                return Err(RestoreFailure::permanent(error.to_string()));
            }
            Err(e) => {
                let error = tr!("auth-error-imap-password-missing", {
                    error: format!("{e:#}")
                });
                return Err(RestoreFailure::permanent(error.to_string()));
            }
        }
    } else {
        None
    };
    let access_token = tokens.access_token.clone();
    let session = match (provider, &tokens.imap_config, imap_password.as_deref()) {
        (Provider::Imap, Some(cfg), Some(pwd)) => Session::Imap(ImapAuth::from_config(cfg, pwd)),
        (Provider::Imap, _, _) => {
            return Err(RestoreFailure::permanent(
                tr!("auth-error-imap-config-incomplete").to_string(),
            ));
        }
        (Provider::Microsoft, _, _) => Session::Graph {
            client: crate::providers::graph::Client::without_gate(&global.http, &access_token),
            tenant: &tenant,
        },
        (Provider::Google, _, _) => Session::Gmail {
            client: &global.http,
            token: &access_token,
        },
    };
    let account = match session.get_me().await {
        Ok(a) => a,
        Err(e) => {
            let error = tr!("auth-error-me", { error: format!("{e:#}") });
            return Err(RestoreFailure::classified(error.to_string(), &e));
        }
    };
    let id = account.id.clone();
    if matches!(provider, Provider::Microsoft) {
        super::shared_mailbox::adopt_previous_sign_in(&global, &id, &mut tokens).await;
    }
    // A restore can spend several network round trips in flight. A manual
    // sign-in, logout or shared mailbox removal in that time must win.
    if let Some(stored_id) = stored_id {
        if global.account(&id).await.is_some() {
            return Ok(());
        }
        let Some(current) = auth::load_tokens(stored_id) else {
            return Ok(());
        };
        tokens.shared_mailboxes = current.shared_mailboxes;
    }
    if let Err(e) = auth::save_tokens(&id, &tokens) {
        log::warn!("save tokens for {id}: {e:#}");
    }
    let _ = auth::clear_pending_tokens();

    let already_registered = global.accounts.read().await.contains_key(&id);
    if already_registered {
        // Re-bind: refresh the info, replace tokens. Don't spawn duplicate loaders.
        if let Some(existing) = global.account(&id).await {
            *existing.info.write().await = account.clone();
            *existing.tokens.write().await = tokens;
            *existing.imap_password.write().await = imap_password;
            global.emit(Evt::AccountReady(account));
            tokio::spawn(super::operations::drain_account(existing.clone()));
            super::shared_mailbox::register_all(&global, &existing).await;
        }
        return Ok(());
    }

    let bg = Arc::new(BgAccount::new(
        global.clone(),
        BgAccountSpec {
            id: id.clone(),
            provider,
            tenant,
            info: account.clone(),
            tokens,
            imap_password,
            shared: None,
        },
    ));
    global.accounts.write().await.insert(id, bg.clone());
    global.emit(Evt::AccountReady(account));
    tokio::spawn(super::operations::drain_account(bg.clone()));
    super::shared_mailbox::register_all(&global, &bg).await;
    Ok(())
}

fn emit_restore_error(
    global: &BgGlobal,
    stored_id: Option<AccountId>,
    provider: Provider,
    error: String,
) {
    if let Some(account_id) = stored_id {
        global.emit(Evt::AccountRestoreFailed {
            account_id,
            provider,
            error,
        });
    } else {
        global.emit(Evt::Error(error));
    }
}

pub(super) async fn logout(global: Arc<BgGlobal>, account_id: AccountId) {
    // A shared mailbox has no credentials of its own: signing it out only
    // forgets it, its owner stays signed in.
    if let Some((owner, address)) = super::shared_mailbox::owner_of(&global, &account_id).await {
        if let Err(error) = super::shared_mailbox::forget(&global, &owner, &address).await {
            global.emit(Evt::Error(
                tr!("auth-error-save-tokens", { error: format!("{error:#}") }).to_string(),
            ));
            return;
        }
        drop_account(&global, &account_id).await;
        global.emit(Evt::LoggedOut { account_id });
        return;
    }
    // …whereas signing out an owner takes its shared mailboxes along: they
    // were opened with the credentials about to be deleted.
    let shared_mailboxes = match global.account(&account_id).await {
        Some(account) => {
            // Stop additions before taking the snapshot of mailboxes to close.
            account.logged_out.store(true, Ordering::Release);
            account.tokens.read().await.shared_mailboxes.clone()
        }
        None => auth::load_tokens(&account_id)
            .map(|tokens| tokens.shared_mailboxes)
            .unwrap_or_default(),
    };
    for mailbox in shared_mailboxes {
        let shared_id = mailbox.account_id(&account_id);
        drop_account(&global, &shared_id).await;
        global.emit(Evt::LoggedOut {
            account_id: shared_id,
        });
    }

    let removed = {
        let mut accounts = global.accounts.write().await;
        if let Some(account) = accounts.get(&account_id) {
            account.logged_out.store(true, Ordering::Release);
        }
        accounts.remove(&account_id)
    };
    let was_imap = removed
        .as_ref()
        .is_some_and(|a| matches!(a.provider, Provider::Imap));
    if let Some(acc) = removed {
        if let Some(handle) = acc.auto_refresh.lock().await.take() {
            handle.abort();
        }
        let imap_auth = if matches!(acc.provider, Provider::Imap) {
            let config = acc.tokens.read().await.imap_config.clone();
            let password = acc.imap_password.read().await.clone();
            config
                .zip(password)
                .map(|(config, password)| AuthOwned::Imap { config, password })
        } else {
            None
        };
        if let Some(auth) = imap_auth {
            if let Err(e) = acc.session(&auth).disconnect().await {
                log::warn!("closing session for account {account_id}: {e:#}");
            }
        }
        // Wait for a refresh that passed its first atomic check. It either
        // observes `logged_out` before saving, or finishes saving before this
        // guard is acquired; clearing under the same lock therefore wins.
        let _tokens = acc.tokens.write().await;
        let _ = auth::clear_tokens(&account_id);
    } else {
        let _ = auth::clear_tokens(&account_id);
    }
    global.cache.purge_account(account_id.clone());
    global.operations.purge_account(account_id.clone());
    if was_imap {
        // Best-effort: a missing keyring entry isn't a logout failure.
        if let Err(e) = auth::imap::delete_password(&account_id) {
            log::warn!("delete IMAP keyring entry for {account_id}: {e:#}");
        }
    }
    global.emit(Evt::LoggedOut { account_id });
}

/// Unregisters a shared mailbox account and drops its local state. Its
/// owner's credentials are left alone.
async fn drop_account(global: &BgGlobal, account_id: &AccountId) {
    let removed = {
        let mut accounts = global.accounts.write().await;
        if let Some(account) = accounts.get(account_id) {
            account.logged_out.store(true, Ordering::Release);
        }
        accounts.remove(account_id)
    };
    if let Some(account) = removed {
        if let Some(handle) = account.auto_refresh.lock().await.take() {
            handle.abort();
        }
        if let Some(handle) = account.operation_retry.lock().await.take() {
            handle.abort();
        }
    }
    global.cache.purge_account(account_id.clone());
    global.operations.purge_account(account_id.clone());
}

/// Drive the "Add IMAP account" flow. The UI hands us a fully-populated
/// `ImapConfig` plus a password; we (1) test the connection by issuing a
/// minimal `/me` against the IMAP server (which validates LOGIN) and only
/// then (2) persist the password to the keyring + the config to disk and
/// register the `BgAccount`. This ordering ensures we never persist
/// credentials that don't actually work.
pub(super) async fn imap_login_flow(global: Arc<BgGlobal>, config: ImapConfig, password: String) {
    let provisional_id = AccountId(config.email.clone());
    let session = Session::Imap(ImapAuth::from_config(&config, &password));
    let account = match session.get_me().await {
        Ok(a) => a,
        Err(e) => {
            global.emit(Evt::Error(
                tr!("auth-error-imap-login-failed", { error: format!("{e:#}") }).to_string(),
            ));
            return;
        }
    };
    let id = account.id.clone();
    if let Err(e) = auth::imap::save_password(&id, &password) {
        global.emit(Evt::Error(
            tr!("auth-error-keyring", { error: format!("{e:#}") }).to_string(),
        ));
        return;
    }
    // If the canonical id differs from the provisional one we used to test,
    // make sure we don't leave a stale keyring entry behind.
    if id != provisional_id {
        let _ = auth::imap::delete_password(&provisional_id);
    }
    let tokens = Tokens {
        provider: Provider::Imap,
        access_token: String::new(),
        refresh_token: None,
        // Far future — IMAP creds are valid until the server says otherwise.
        expires_at: Utc::now() + Duration::days(365 * 100),
        client_id: String::new(),
        client_secret: String::new(),
        tenant: String::new(),
        imap_config: Some(config),
        scope: String::new(),
        shared_mailboxes: Vec::new(),
    };
    if let Err(e) = auth::save_tokens(&id, &tokens) {
        global.emit(Evt::Error(
            tr!("auth-error-save-tokens", { error: format!("{e:#}") }).to_string(),
        ));
        return;
    }
    global.emit(Evt::Authenticated);
    tokio::spawn(async move {
        resume_session(global, tokens, None).await;
    });
}
