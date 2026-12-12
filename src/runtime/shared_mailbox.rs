//! Microsoft 365 shared mailboxes.
//!
//! A shared mailbox is an account of its own in Aviary — its own cache,
//! outbox, folders and request gate (Graph throttles per app *and mailbox*) —
//! that has no credentials: it borrows its owner's tokens through
//! `BgAccount::shared` and reaches the mailbox at `/users/{address}` instead
//! of `/me`. Its existence is recorded in the owner's token file
//! (`Tokens::shared_mailboxes`), since that is what it is opened with.
//!
//! Opening one needs the `.Shared` rights, which sign-in does not ask for.
//! They are requested here, incrementally: first silently (a refresh with the
//! extended scope succeeds whenever consent already exists — given earlier,
//! or tenant-wide by an admin), then through a device-code sign-in.

use super::protocol::SharedMailboxProgress;
use super::{AuthOwned, BgAccount, BgAccountSpec, BgGlobal, Evt, SharedAccess};
use crate::auth::{self, microsoft, SharedMailbox, Tokens};
use crate::model::{Account, AccountId, Provider};
use crate::providers::Session;
use anyhow::{bail, Context, Result};
use chrono::{Duration, Utc};
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub(super) async fn add(global: Arc<BgGlobal>, owner: AccountId, address: String) {
    let progress = match add_inner(&global, &owner, address.trim()).await {
        Ok(address) => SharedMailboxProgress::Added { address },
        Err(error) => SharedMailboxProgress::Failed {
            error: format!("{error:#}"),
        },
    };
    global.emit(Evt::SharedMailbox { owner, progress });
}

async fn add_inner(global: &Arc<BgGlobal>, owner_id: &AccountId, address: &str) -> Result<String> {
    if !looks_like_address(address) {
        bail!(tr!("shared-mailbox-error-address"));
    }
    let owner = global
        .account(owner_id)
        .await
        .filter(|owner| matches!(owner.provider, Provider::Microsoft) && owner.shared.is_none())
        .context(tr!("shared-mailbox-error-owner"))?;
    if address.eq_ignore_ascii_case(&owner.id.0)
        || address.eq_ignore_ascii_case(&owner.info.read().await.email)
    {
        bail!(tr!("shared-mailbox-error-own-address"));
    }
    let (already_listed, has_scope) = {
        let tokens = owner.tokens.read().await;
        let listed = tokens
            .shared_mailboxes
            .iter()
            .any(|mailbox| mailbox.address.eq_ignore_ascii_case(address));
        (listed, microsoft::has_shared_scope(&tokens.scope))
    };
    // A mailbox still listed while the owner lacks the shared rights is one a
    // fresh sign-in could not re-grant silently (`adopt_previous_sign_in`):
    // adding it again is how the user asks for the consent back.
    if already_listed && has_scope {
        bail!(tr!("shared-mailbox-error-duplicate", { address: address }));
    }

    ensure_shared_scope(global, &owner).await?;

    let AuthOwned::Bearer(token) = owner.ensure_auth().await? else {
        bail!(tr!("shared-mailbox-error-owner"));
    };
    let session = Session::Graph {
        client: crate::providers::graph::Client::without_gate(&global.http, &token)
            .with_mailbox(Some(address)),
        tenant: &owner.tenant,
    };
    let display_name = session.open_shared_mailbox(address).await?;
    let mailbox = SharedMailbox {
        address: address.to_string(),
        display_name,
    };

    {
        let mut tokens = owner.tokens.write().await;
        if owner.logged_out.load(Ordering::Acquire) {
            bail!(tr!("runtime-error-account-logged-out"));
        }
        if tokens
            .shared_mailboxes
            .iter()
            .any(|listed| listed.address.eq_ignore_ascii_case(address))
        {
            // Re-granted rather than added: it is registered already, and
            // `register` re-announces it.
            drop(tokens);
            register(global, &owner, &mailbox).await;
            return Ok(mailbox.address);
        }
        tokens.shared_mailboxes.push(mailbox.clone());
        if let Err(error) = auth::save_tokens(&owner.id, &tokens) {
            tokens.shared_mailboxes.pop();
            bail!(tr!("auth-error-save-tokens", { error: format!("{error:#}") }));
        }
    }
    register(global, &owner, &mailbox).await;
    Ok(mailbox.address)
}

/// Deliberately loose: Graph is the judge of what a mailbox is. This only
/// spares a round trip — and a consent prompt — for an obvious typo.
fn looks_like_address(address: &str) -> bool {
    match address.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty()
                && domain.contains('.')
                && !domain.contains('@')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && !address.chars().any(|c| c.is_whitespace() || c == '#')
        }
        None => false,
    }
}

/// Makes sure the owner's tokens carry the shared-mailbox rights.
async fn ensure_shared_scope(global: &Arc<BgGlobal>, owner: &Arc<BgAccount>) -> Result<()> {
    {
        // Held across the refresh: the owner's own `ensure_auth` must not
        // spend the same refresh token concurrently.
        let mut guard = owner.tokens.write().await;
        if microsoft::has_shared_scope(&guard.scope) {
            return Ok(());
        }
        if let Some(refresh_token) = guard.refresh_token.clone() {
            match microsoft::refresh(
                &global.http,
                &guard.client_id,
                &guard.tenant,
                &refresh_token,
                microsoft::SHARED_SCOPE,
            )
            .await
            {
                Ok(new) => {
                    replace_tokens(owner, &mut guard, new)?;
                    if microsoft::has_shared_scope(&guard.scope) {
                        return Ok(());
                    }
                }
                Err(_) => log::info!("shared-mailbox consent required"),
            }
        }
    }

    let tokens = consent(global, owner).await?;
    if !microsoft::has_shared_scope(&tokens.scope) {
        bail!(tr!("shared-mailbox-error-consent"));
    }
    // Whoever completes the device-code page may sign in as someone else
    // than the account the mailbox is being added to.
    let signed_in = Session::Graph {
        client: crate::providers::graph::Client::without_gate(&global.http, &tokens.access_token),
        tenant: &owner.tenant,
    }
    .get_me()
    .await
    .map_err(|error| anyhow::anyhow!(tr!("auth-error-me", { error: format!("{error:#}") })))?;
    if signed_in.id != owner.id {
        bail!(tr!("shared-mailbox-error-wrong-user", {
            expected: owner.info.read().await.email.clone(),
            actual: signed_in.email,
        }));
    }
    let mut guard = owner.tokens.write().await;
    replace_tokens(owner, &mut guard, tokens)
}

fn replace_tokens(owner: &BgAccount, current: &mut Tokens, mut new: Tokens) -> Result<()> {
    if owner.logged_out.load(Ordering::Acquire) {
        bail!(tr!("runtime-error-account-logged-out"));
    }
    new.carry_over_from(current);
    auth::save_tokens(&owner.id, &new).map_err(|error| {
        anyhow::anyhow!(tr!("auth-error-save-tokens", { error: format!("{error:#}") }))
    })?;
    *current = new;
    Ok(())
}

/// Device-code sign-in for the extended scope, against the registration and
/// tenant the owner was authenticated with.
async fn consent(global: &Arc<BgGlobal>, owner: &Arc<BgAccount>) -> Result<Tokens> {
    let (client_id, tenant) = {
        let tokens = owner.tokens.read().await;
        (tokens.client_id.clone(), tokens.tenant.clone())
    };
    let start =
        microsoft::start_device_code(&global.http, &client_id, &tenant, microsoft::SHARED_SCOPE)
            .await?;
    global.emit(Evt::SharedMailbox {
        owner: owner.id.clone(),
        progress: SharedMailboxProgress::Consent {
            user_code: start.user_code.clone(),
            verification_uri: start.verification_uri.clone(),
        },
    });
    let _ = open::that(&start.verification_uri);

    let interval = std::time::Duration::from_secs(start.interval.max(1) as u64);
    let deadline = Utc::now() + Duration::seconds(start.expires_in);
    loop {
        tokio::time::sleep(interval).await;
        if owner.logged_out.load(Ordering::Acquire) {
            bail!(tr!("runtime-error-account-logged-out"));
        }
        if Utc::now() >= deadline {
            bail!(tr!("auth-error-device-code-expired"));
        }
        if let Some(tokens) = microsoft::poll_device_code(
            &global.http,
            &client_id,
            &tenant,
            &start.device_code,
            microsoft::SHARED_SCOPE,
        )
        .await?
        {
            return Ok(tokens);
        }
    }
}

/// Brings up every shared mailbox recorded with `owner`.
pub(super) async fn register_all(global: &Arc<BgGlobal>, owner: &Arc<BgAccount>) {
    let mailboxes = owner.tokens.read().await.shared_mailboxes.clone();
    for mailbox in &mailboxes {
        register(global, owner, mailbox).await;
    }
}

/// Registers one shared mailbox as an account and announces it. Needs no
/// network: the mailbox was checked when it was added, and a right revoked
/// since surfaces as the provider's error at the first listing.
async fn register(global: &Arc<BgGlobal>, owner: &Arc<BgAccount>, mailbox: &SharedMailbox) {
    let id = mailbox.account_id(&owner.id);
    let info = Account {
        id: id.clone(),
        email: mailbox.address.clone(),
        display_name: if mailbox.display_name.trim().is_empty() {
            mailbox.address.clone()
        } else {
            mailbox.display_name.clone()
        },
        tenant: owner.tenant.clone(),
        provider: Provider::Microsoft,
        shared_via: Some(owner.id.clone()),
    };

    let mut accounts = global.accounts.write().await;
    if owner.logged_out.load(Ordering::Acquire) {
        return;
    }
    if let Some(existing) = accounts.get(&id).cloned().filter(|existing| {
        existing
            .shared
            .as_ref()
            .is_some_and(|shared| Arc::ptr_eq(&shared.owner, owner))
    }) {
        // The owner was re-bound (signed in again): same account, same state.
        global.emit(Evt::AccountReady(info));
        tokio::spawn(super::operations::drain_account(existing));
        return;
    }

    let bg = Arc::new(BgAccount::new(
        global.clone(),
        BgAccountSpec {
            id: id.clone(),
            provider: Provider::Microsoft,
            tenant: owner.tenant.clone(),
            info: info.clone(),
            // Never read: `ensure_auth` hands over to the owner first.
            tokens: Tokens {
                provider: Provider::Microsoft,
                access_token: String::new(),
                refresh_token: None,
                expires_at: Utc::now(),
                client_id: String::new(),
                client_secret: String::new(),
                tenant: owner.tenant.clone(),
                imap_config: None,
                scope: String::new(),
                shared_mailboxes: Vec::new(),
            },
            imap_password: None,
            shared: Some(SharedAccess {
                address: mailbox.address.clone(),
                owner: owner.clone(),
            }),
        },
    ));
    accounts.insert(id, bg.clone());
    global.emit(Evt::AccountReady(info));
    tokio::spawn(super::operations::drain_account(bg));
}

/// A fresh sign-in returns tokens that know nothing of the shared mailboxes
/// the account opened before: take them over from the token file it
/// replaces, and the shared-mailbox rights with them. Consent outlives a
/// sign-out, so the silent refresh normally succeeds; when it does not, the
/// mailboxes stay listed and report the provider's refusal until added again.
pub(super) async fn adopt_previous_sign_in(global: &BgGlobal, id: &AccountId, tokens: &mut Tokens) {
    if tokens.shared_mailboxes.is_empty() {
        let previous = match global.account(id).await {
            Some(existing) if existing.shared.is_none() => {
                Some(existing.tokens.read().await.shared_mailboxes.clone())
            }
            _ => auth::load_tokens(id).map(|previous| previous.shared_mailboxes),
        };
        tokens.shared_mailboxes = previous.unwrap_or_default();
    }
    if tokens.shared_mailboxes.is_empty() || microsoft::has_shared_scope(&tokens.scope) {
        return;
    }
    let Some(refresh_token) = tokens.refresh_token.clone() else {
        return;
    };
    match microsoft::refresh(
        &global.http,
        &tokens.client_id,
        &tokens.tenant,
        &refresh_token,
        microsoft::SHARED_SCOPE,
    )
    .await
    {
        Ok(mut upgraded) => {
            upgraded.carry_over_from(tokens);
            *tokens = upgraded;
        }
        Err(_) => log::info!("shared-mailbox scope not restored"),
    }
}

/// Where a shared mailbox account comes from: its owner and address, when
/// `id` names one of the mailboxes the owner records. Parsed rather than
/// trusted — an owner id may itself contain `#` (guest UPNs carry `#EXT#`).
pub(super) async fn owner_of(global: &BgGlobal, id: &AccountId) -> Option<(AccountId, String)> {
    if let Some(account) = global.account(id).await {
        let shared = account.shared.as_ref()?;
        return Some((shared.owner.id.clone(), shared.address.clone()));
    }
    let (owner, _) = id.0.rsplit_once('#')?;
    let owner = AccountId(owner.to_string());
    let mailboxes = match global.account(&owner).await {
        Some(account) => account.tokens.read().await.shared_mailboxes.clone(),
        None => auth::load_tokens(&owner)?.shared_mailboxes,
    };
    mailboxes
        .into_iter()
        .find(|mailbox| &mailbox.account_id(&owner) == id)
        .map(|mailbox| (owner, mailbox.address))
}

/// Removes `address` from the owner's recorded shared mailboxes, in memory
/// and on disk alike — the in-memory copy is what the next refresh saves.
pub(super) async fn forget(global: &BgGlobal, owner: &AccountId, address: &str) -> Result<()> {
    // Persist before unregistering the mailbox and purging its outbox. If
    // saving fails, the user's account and pending operations stay intact.
    let remove = |tokens: &mut Tokens| -> Result<()> {
        let Some(index) = tokens
            .shared_mailboxes
            .iter()
            .position(|mailbox| mailbox.address.eq_ignore_ascii_case(address))
        else {
            return Ok(());
        };
        let removed = tokens.shared_mailboxes.remove(index);
        if let Err(error) = auth::save_tokens(owner, tokens) {
            tokens.shared_mailboxes.insert(index, removed);
            return Err(error);
        }
        Ok(())
    };
    if let Some(account) = global.account(owner).await {
        let mut tokens = account.tokens.write().await;
        if !account.logged_out.load(Ordering::Acquire) {
            remove(&mut tokens)?;
        }
    } else {
        let mut tokens = auth::load_tokens(owner).context(tr!("shared-mailbox-error-owner"))?;
        remove(&mut tokens)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obvious_typos_are_not_addresses() {
        assert!(looks_like_address("partagee@example.com"));
        assert!(looks_like_address("support.equipe@sub.example.test"));
        assert!(!looks_like_address("partagee"));
        assert!(!looks_like_address("a@@example.test"));
        assert!(!looks_like_address("@example.com"));
        assert!(!looks_like_address("partagee@example"));
        assert!(!looks_like_address("partagee@example."));
        assert!(!looks_like_address("parta gee@example.com"));
        assert!(!looks_like_address("a#b@example.com"));
    }

    #[test]
    fn a_shared_mailbox_id_names_its_owner_and_survives_guest_upns() {
        let mailbox = SharedMailbox {
            address: "Equipe@Example.com".into(),
            display_name: String::new(),
        };
        let owner = AccountId("contact_example.test#EXT#@tenant.example.com".into());
        let id = mailbox.account_id(&owner);
        assert_eq!(
            id.0,
            "contact_example.test#EXT#@tenant.example.com#equipe@example.com"
        );
        let (parsed_owner, _) = id.0.rsplit_once('#').unwrap();
        assert_eq!(parsed_owner, owner.0);
    }
}
