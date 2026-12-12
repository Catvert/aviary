use crate::auth::{self, ImapConfig, Tokens};
use crate::model::{Account, AccountId, Provider};
use crate::providers::{ImapAuth, Session};
use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex, OwnedSemaphorePermit, RwLock, Semaphore};
use tokio::task::JoinHandle;

mod ai;
mod auth_flow;
mod calendar;
mod contacts;
mod folders;
mod ical;
mod languagetool;
mod mail_cache;
mod mailbox;
mod operation_store;
mod operations;
mod protocol;
mod retry;
mod send;
mod sender_history;
mod shared_mailbox;
mod tags;

pub use protocol::{
    AiEditRequest, Cmd, EventDraft, Evt, MessageMutationKind, OutgoingMail, QuickActionExecution,
    QuickActionStep, RecipientUsage, SearchPhase, SearchScope, SharedMailboxProgress,
    UnifiedAccountPage,
};

/// Handle for the background Tokio runtime, published for tasks outside that
/// runtime which must issue an occasional network request (remote images in
/// Blitz rendering; see `ui/blitz_body.rs`). Empty until `spawn` has started.
pub static TOKIO_HANDLE: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();

pub fn spawn(
    mail_cache_limit_mb: u64,
    languagetool_settings: crate::proofreading::LanguageToolSettings,
) -> (mpsc::UnboundedSender<Cmd>, mpsc::UnboundedReceiver<Evt>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (evt_tx, evt_rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let _ = TOKIO_HANDLE.set(rt.handle().clone());
        rt.block_on(run(
            cmd_rx,
            evt_tx,
            mail_cache_limit_mb,
            languagetool_settings,
        ));
    });
    (cmd_tx, evt_rx)
}

pub(super) struct BgGlobal {
    pub http: reqwest::Client,
    pub evt_tx: mpsc::UnboundedSender<Evt>,
    pub accounts: RwLock<HashMap<AccountId, Arc<BgAccount>>>,
    pub cache: mail_cache::MailCache,
    pub operations: operation_store::OperationStore,
    languagetool: Arc<languagetool::LanguageToolManager>,
    ical: Arc<ical::IcalManager>,
    unified_mailbox: Mutex<Option<mailbox::UnifiedPagination>>,
    unified_request_id: AtomicU64,
    /// Only one open request feeds the main reader. Replacing this handle also
    /// cancels a provider request that is already running or waiting on the
    /// mailbox semaphore.
    message_open_task: Mutex<Option<JoinHandle<()>>>,
    /// Conversation load associated with the same main reader.
    message_thread_task: Mutex<Option<JoinHandle<()>>>,
}

impl BgGlobal {
    pub(super) fn emit(&self, e: Evt) {
        let _ = self.evt_tx.send(e);
    }

    pub(super) async fn account(&self, id: &AccountId) -> Option<Arc<BgAccount>> {
        self.accounts.read().await.get(id).cloned()
    }

    pub(super) async fn record_recipient_usage(&self, emails: Vec<String>) {
        match self.cache.record_recipient_usage(emails).await {
            Ok(entries) if !entries.is_empty() => self.emit(Evt::RecipientUsage { entries }),
            Ok(_) => {}
            Err(error) => log::warn!("recipient usage cache write failed: {error:#}"),
        }
    }

    /// Spawns `task` for the targeted account if connected; commands for an
    /// account that has disappeared are silently ignored.
    async fn spawn_on<Fut>(&self, id: &AccountId, task: impl FnOnce(Arc<BgAccount>) -> Fut)
    where
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Some(acc) = self.account(id).await {
            tokio::spawn(task(acc));
        }
    }

    async fn cancel_open_message(&self) {
        if let Some(task) = self.message_thread_task.lock().await.take() {
            task.abort();
        }
        if let Some(task) = self.message_open_task.lock().await.take() {
            task.abort();
        }
    }

    async fn replace_open_message(&self, account_id: &AccountId, id: String) {
        let account = self.account(account_id).await;
        if let Some(task) = self.message_thread_task.lock().await.take() {
            task.abort();
        }
        let mut current = self.message_open_task.lock().await;
        if let Some(task) = current.take() {
            task.abort();
        }
        if let Some(account) = account {
            *current = Some(tokio::spawn(mailbox::open_message(account, id)));
        }
    }

    async fn replace_message_thread(&self, account_id: &AccountId, conversation_id: String) {
        let account = self.account(account_id).await;
        let mut current = self.message_thread_task.lock().await;
        if let Some(task) = current.take() {
            task.abort();
        }
        if let Some(account) = account {
            *current = Some(tokio::spawn(mailbox::load_thread(account, conversation_id)));
        }
    }
}

pub(super) struct BgAccount {
    pub id: AccountId,
    pub provider: Provider,
    pub tenant: String,
    pub info: RwLock<Account>,
    pub tokens: RwLock<Tokens>,
    /// Set before logout removes persisted credentials. In-flight tasks keep
    /// an `Arc<BgAccount>`, so they must not refresh and recreate the token
    /// file after the account disappeared from `BgGlobal::accounts`.
    pub logged_out: AtomicBool,
    /// IMAP keyring access is synchronous and may involve D-Bus. Load it once
    /// while restoring the account, then reuse it for provider calls.
    pub imap_password: RwLock<Option<String>>,
    pub seen_ids: Mutex<HashSet<String>>,
    pub auto_refresh: Mutex<Option<JoinHandle<()>>>,
    /// Discard a pin snapshot if a write completed during the provider read.
    pub pin_revision: AtomicU64,
    pub mail_sync: Mutex<()>,
    /// Serializes replay so a reconnect and a newly submitted command cannot
    /// execute the same durable operation concurrently.
    pub operation_drain: Mutex<()>,
    /// Wakes the outbox at the backoff deadline computed by `operations`.
    /// Without it, a deferred retry would only run the next time something else
    /// happened to drain the account.
    pub operation_retry: Mutex<Option<JoinHandle<()>>>,
    pub global: Arc<BgGlobal>,
    /// Caps actual in-flight Microsoft Graph requests for this account, and
    /// carries the account-wide 429 cooldown. Provider operations may issue
    /// several requests internally, so this transport-level gate is the
    /// authoritative MailboxConcurrency guard.
    pub graph_request_gate: Arc<crate::providers::graph::RequestGate>,
    /// Pending rescheduled folder refresh after a throttled sync. Replaced
    /// (and the previous one aborted) on every new throttle so retries never
    /// pile up.
    pub throttle_retry: Mutex<Option<JoinHandle<()>>>,
    /// Coarse per-account operation scheduler shared by every provider.
    /// This prevents large UI fan-outs (for example kanban columns) from
    /// starting an unbounded number of mailbox operations. For Graph, the
    /// transport-level `graph_request_gate` separately limits the HTTP
    /// requests hidden inside those operations.
    pub mailbox_gate: Arc<Semaphore>,
    /// Set on a Microsoft 365 shared mailbox: where it is reached and whose
    /// credentials open it. Such an account's own `tokens` are never read.
    pub shared: Option<SharedAccess>,
}

/// How a shared mailbox account reaches its mailbox.
pub(super) struct SharedAccess {
    /// SMTP address of the shared mailbox, the `{id}` of `/users/{id}`.
    pub address: String,
    /// The signed-in account whose delegated rights open it. Its tokens are
    /// borrowed, never copied: Microsoft rotates the refresh token on use,
    /// so a second copy would be invalidated by the first refresh of the
    /// other.
    pub owner: Arc<BgAccount>,
}

/// Owned credentials for one provider call. Constructed each time by
/// `BgAccount::ensure_auth` so we don't have to hold the tokens lock across
/// `.await`. Borrowed by `BgAccount::session` for dispatch.
pub(super) enum AuthOwned {
    Bearer(String),
    Imap {
        config: ImapConfig,
        password: String,
    },
}

/// What tells one `BgAccount` from another; the rest is runtime state that
/// starts out empty.
pub(super) struct BgAccountSpec {
    pub id: AccountId,
    pub provider: Provider,
    pub tenant: String,
    pub info: Account,
    pub tokens: Tokens,
    pub imap_password: Option<String>,
    pub shared: Option<SharedAccess>,
}

impl BgAccount {
    pub(super) fn new(global: Arc<BgGlobal>, spec: BgAccountSpec) -> Self {
        Self {
            id: spec.id,
            provider: spec.provider,
            tenant: spec.tenant,
            info: RwLock::new(spec.info),
            tokens: RwLock::new(spec.tokens),
            logged_out: AtomicBool::new(false),
            imap_password: RwLock::new(spec.imap_password),
            seen_ids: Mutex::new(HashSet::new()),
            auto_refresh: Mutex::new(None),
            pin_revision: AtomicU64::new(0),
            mail_sync: Mutex::new(()),
            operation_drain: Mutex::new(()),
            operation_retry: Mutex::new(None),
            global,
            // Stay below Graph's nominal four concurrent Outlook requests.
            // This gate is acquired by every actual HTTP attempt, including
            // fan-outs hidden inside one provider operation. Graph throttles
            // per app *and mailbox*, so a shared mailbox gets its own.
            graph_request_gate: Arc::new(crate::providers::graph::RequestGate::new(3)),
            throttle_retry: Mutex::new(None),
            // Coarsely bound concurrent provider operations as well as their
            // individual HTTP requests. Gmail and IMAP also benefit from
            // avoiding unbounded UI-triggered fan-outs.
            mailbox_gate: Arc::new(Semaphore::new(3)),
            shared: spec.shared,
        }
    }

    pub(super) fn emit(&self, e: Evt) {
        self.global.emit(e);
    }

    /// Provider session ready for one call. The provider/credentials pairing
    /// is guaranteed because `auth` always comes from `ensure_auth` on this
    /// same account.
    pub(super) fn session<'a>(&'a self, auth: &'a AuthOwned) -> Session<'a> {
        match (self.provider, auth) {
            (Provider::Microsoft, AuthOwned::Bearer(token)) => Session::Graph {
                client: crate::providers::graph::Client::new(
                    &self.global.http,
                    token,
                    &self.graph_request_gate,
                    self.shared.as_ref().map(|shared| shared.address.as_str()),
                ),
                tenant: &self.tenant,
            },
            (Provider::Google, AuthOwned::Bearer(token)) => Session::Gmail {
                client: &self.global.http,
                token,
            },
            (Provider::Imap, AuthOwned::Imap { config, password }) => {
                Session::Imap(ImapAuth::from_config(config, password))
            }
            _ => unreachable!("ensure_auth guarantees the provider/credentials pairing"),
        }
    }

    /// Runs `ensure_auth` with standard runtime-task error handling: emits
    /// `Evt::Error` and returns `None` on failure.
    pub(super) async fn auth_or_report(&self) -> Option<AuthOwned> {
        match self.ensure_auth().await {
            Ok(a) => Some(a),
            Err(e) => {
                self.emit(Evt::Error(e.to_string()));
                None
            }
        }
    }

    /// Reserve one of the provider calls that count against a mailbox's
    /// concurrency budget. Graph applies this limit across messages,
    /// folders and Outlook categories, so every runtime mailbox operation
    /// must use the same per-account gate.
    pub(super) async fn mailbox_permit(&self) -> OwnedSemaphorePermit {
        self.mailbox_gate
            .clone()
            .acquire_owned()
            .await
            .expect("mailbox semaphore is never closed")
    }

    /// Returns up-to-date credentials for one provider call. For OAuth
    /// providers this transparently refreshes the access token if it's
    /// within 30 seconds of expiry; for IMAP it pairs the cached keyring
    /// password with the persisted `ImapConfig`.
    pub(super) async fn ensure_auth(&self) -> Result<AuthOwned> {
        if self.logged_out.load(Ordering::Acquire) {
            anyhow::bail!(tr!("runtime-error-account-logged-out"));
        }
        if let Some(shared) = &self.shared {
            // Boxed: an async fn cannot recurse into itself unboxed. The
            // owner is never itself a shared mailbox, so this is one level.
            return Box::pin(shared.owner.ensure_auth()).await;
        }
        if matches!(self.provider, Provider::Imap) {
            let config = {
                let guard = self.tokens.read().await;
                guard
                    .imap_config
                    .clone()
                    .context(tr!("runtime-error-imap-config-missing"))?
            };
            let password = self
                .imap_password
                .read()
                .await
                .clone()
                .context(tr!("runtime-error-imap-password-missing"))?;
            return Ok(AuthOwned::Imap { config, password });
        }

        let mut guard = self.tokens.write().await;
        if guard.expires_at <= Utc::now() + Duration::seconds(30) {
            let rt = guard
                .refresh_token
                .clone()
                .context(tr!("auth-error-refresh-token-missing"))?;
            let mut new = match self.provider {
                Provider::Microsoft => {
                    auth::microsoft::refresh(
                        &self.global.http,
                        &guard.client_id,
                        &guard.tenant,
                        &rt,
                        &guard.scope,
                    )
                    .await?
                }
                Provider::Google => {
                    auth::google::refresh(
                        &self.global.http,
                        &guard.client_id,
                        &guard.client_secret,
                        &rt,
                    )
                    .await?
                }
                Provider::Imap => unreachable!("IMAP path handled above"),
            };
            if self.logged_out.load(Ordering::Acquire) {
                anyhow::bail!(tr!("runtime-error-account-logged-out"));
            }
            new.carry_over_from(&guard);
            auth::save_tokens(&self.id, &new)?;
            *guard = new;
        }
        Ok(AuthOwned::Bearer(guard.access_token.clone()))
    }
}

async fn run(
    mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    evt_tx: mpsc::UnboundedSender<Evt>,
    mail_cache_limit_mb: u64,
    languagetool_settings: crate::proofreading::LanguageToolSettings,
) {
    let http = build_http_client();
    let languagetool = languagetool::LanguageToolManager::new(
        http.clone(),
        evt_tx.clone(),
        languagetool_settings.clone(),
    );
    let global = Arc::new(BgGlobal {
        http: http.clone(),
        evt_tx: evt_tx.clone(),
        accounts: RwLock::new(HashMap::new()),
        cache: mail_cache::MailCache::start(mail_cache_limit_mb),
        operations: operation_store::OperationStore::start(),
        languagetool: languagetool.clone(),
        ical: ical::IcalManager::new(http, evt_tx),
        unified_mailbox: Mutex::new(None),
        unified_request_id: AtomicU64::new(0),
        message_open_task: Mutex::new(None),
        message_thread_task: Mutex::new(None),
    });
    {
        let global = global.clone();
        tokio::spawn(async move {
            match global.cache.load_recipient_usage().await {
                Ok(entries) => global.emit(Evt::RecipientUsage { entries }),
                Err(error) => log::warn!("recipient usage cache read failed: {error:#}"),
            }
        });
    }
    tokio::spawn(async move {
        languagetool.configure(languagetool_settings).await;
    });

    let mut persisted = auth::list_persisted_accounts();
    // Resumes authentication interrupted before `/me` could associate the
    // tokens with their final account.
    if let Some(pending) = auth::load_pending_tokens() {
        persisted.push((crate::model::AccountId(String::new()), pending));
    }
    if !persisted.is_empty() {
        global.emit(Evt::Authenticated);
        for (stored_id, tokens) in persisted {
            let g = global.clone();
            tokio::spawn(async move {
                let stored_id = (!stored_id.0.is_empty()).then_some(stored_id);
                auth_flow::restore_stored_session(g, tokens, stored_id).await;
            });
        }
    }

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            Cmd::ConfigureLanguageTool(config) => {
                let manager = global.languagetool.clone();
                tokio::spawn(async move { manager.configure(config).await });
            }
            Cmd::InstallLanguageTool => {
                let manager = global.languagetool.clone();
                tokio::spawn(async move { manager.install().await });
            }
            Cmd::UninstallLanguageTool => {
                let manager = global.languagetool.clone();
                tokio::spawn(async move { manager.uninstall().await });
            }
            Cmd::TestLanguageTool(config) => {
                let manager = global.languagetool.clone();
                tokio::spawn(async move { manager.test_config(config).await });
            }
            Cmd::ResetLanguageTool => {
                let manager = global.languagetool.clone();
                tokio::spawn(async move { manager.reset().await });
            }
            Cmd::CheckLanguageTool {
                editor_id,
                block_id,
                revision,
                text,
                ui_language,
            } => {
                let manager = global.languagetool.clone();
                tokio::spawn(async move {
                    manager
                        .check(editor_id, block_id, revision, text, ui_language)
                        .await;
                });
            }
            Cmd::EditMailWithAi(request) => {
                tokio::spawn(ai::edit_mail(global.clone(), request));
            }
            Cmd::StartLogin { client_id, tenant } => {
                tokio::spawn(auth_flow::login_flow(global.clone(), client_id, tenant));
            }
            Cmd::StartGoogleLogin {
                client_id,
                client_secret,
            } => {
                tokio::spawn(auth_flow::google_login_flow(
                    global.clone(),
                    client_id,
                    client_secret,
                ));
            }
            Cmd::StartImapLogin { config, password } => {
                tokio::spawn(auth_flow::imap_login_flow(global.clone(), config, password));
            }
            Cmd::Logout(account_id) => {
                tokio::spawn(auth_flow::logout(global.clone(), account_id));
            }
            Cmd::AddSharedMailbox { owner, address } => {
                tokio::spawn(shared_mailbox::add(global.clone(), owner, address));
            }
            Cmd::SetMailCacheLimit { limit_mb } => {
                tokio::spawn(mail_cache::apply_limit(global.clone(), limit_mb));
            }
            Cmd::ClearMailCache => {
                tokio::spawn(mail_cache::clear_and_report(global.clone()));
            }
            Cmd::GetMailCacheStats => {
                tokio::spawn(mail_cache::report_stats(global.clone()));
            }
            Cmd::Refresh {
                account_id,
                folder_id,
                limit,
            } => {
                global
                    .spawn_on(&account_id, |acc| {
                        mailbox::refresh_inbox(acc, folder_id, limit)
                    })
                    .await;
            }
            Cmd::RefreshUnified {
                request_id,
                accounts,
                page_size,
            } => {
                global
                    .unified_request_id
                    .store(request_id, Ordering::Release);
                *global.unified_mailbox.lock().await = None;
                tokio::spawn(mailbox::refresh_unified(
                    global.clone(),
                    request_id,
                    accounts,
                    page_size,
                ));
            }
            Cmd::LoadMore {
                account_id,
                folder_id,
                skip,
                limit,
            } => {
                global
                    .spawn_on(&account_id, |acc| {
                        mailbox::load_more(acc, folder_id, skip, limit)
                    })
                    .await;
            }
            Cmd::LoadMoreUnified { request_id } => {
                tokio::spawn(mailbox::load_more_unified(global.clone(), request_id));
            }
            Cmd::OpenMessage { account_id, id } => {
                global.replace_open_message(&account_id, id).await;
            }
            Cmd::CancelOpenMessage => {
                global.cancel_open_message().await;
            }
            Cmd::LoadCachedMessage { account_id, id } => {
                tokio::spawn(mailbox::load_cached_message(global.clone(), account_id, id));
            }
            Cmd::LoadQuickActionMessage {
                request_id,
                account_id,
                id,
            } => {
                global
                    .spawn_on(&account_id, |account| {
                        mailbox::load_quick_action_message(account, request_id, id)
                    })
                    .await;
            }
            Cmd::FetchAttachment {
                account_id,
                message_id,
                attachment_id,
            } => {
                global
                    .spawn_on(&account_id, |account| {
                        mailbox::fetch_attachment(account, message_id, attachment_id)
                    })
                    .await;
            }
            Cmd::LoadThreadMessage { account_id, id } => {
                global
                    .spawn_on(&account_id, |acc| mailbox::load_thread_message(acc, id))
                    .await;
            }
            Cmd::DeleteMessage { account_id, id } => {
                tokio::spawn(operations::submit(
                    global.clone(),
                    account_id,
                    operation_store::OperationKind::Delete { id },
                ));
            }
            Cmd::LoadThread {
                account_id,
                conversation_id,
            } => {
                global
                    .replace_message_thread(&account_id, conversation_id)
                    .await;
            }
            Cmd::Search {
                request_id,
                account_id,
                query,
                parsed,
                scope,
                limit,
            } => {
                if let Some(account) = global.account(&account_id).await {
                    tokio::spawn(mailbox::search_messages(
                        account, request_id, query, parsed, scope, limit,
                    ));
                } else {
                    global.emit(Evt::SearchResults {
                        request_id,
                        account_id,
                        query,
                        messages: Vec::new(),
                        phase: SearchPhase::Unavailable,
                    });
                }
            }
            Cmd::SetPin {
                account_id,
                id,
                pinned,
            } => {
                tokio::spawn(operations::submit(
                    global.clone(),
                    account_id,
                    operation_store::OperationKind::SetPin { id, pinned },
                ));
            }
            Cmd::SetFlag {
                account_id,
                id,
                flagged,
            } => {
                tokio::spawn(operations::submit(
                    global.clone(),
                    account_id,
                    operation_store::OperationKind::SetFlag { id, flagged },
                ));
            }
            Cmd::MarkRead {
                account_id,
                id,
                read,
            } => {
                tokio::spawn(operations::submit(
                    global.clone(),
                    account_id,
                    operation_store::OperationKind::MarkRead {
                        id,
                        read,
                        silent: false,
                    },
                ));
            }
            // No spawn: schedules or cancels the account's periodic task.
            Cmd::SetAutoRefresh {
                account_id,
                folder_id,
                secs,
                limit,
            } => {
                if let Some(acc) = global.account(&account_id).await {
                    mailbox::set_auto_refresh(acc, folder_id, secs, limit).await;
                }
            }
            Cmd::LoadFolders { account_id } => {
                global.spawn_on(&account_id, folders::load).await;
            }
            Cmd::CreateFolder {
                account_id,
                name,
                parent_id,
            } => {
                global
                    .spawn_on(&account_id, |acc| folders::create(acc, name, parent_id))
                    .await;
            }
            Cmd::RenameFolder {
                account_id,
                id,
                new_name,
            } => {
                global
                    .spawn_on(&account_id, |acc| folders::rename(acc, id, new_name))
                    .await;
            }
            Cmd::DeleteFolder { account_id, id } => {
                global
                    .spawn_on(&account_id, |acc| folders::delete(acc, id))
                    .await;
            }
            Cmd::MoveMessage {
                account_id,
                message_id,
                source_folder_id,
                target_folder_id,
            } => {
                tokio::spawn(operations::submit(
                    global.clone(),
                    account_id,
                    operation_store::OperationKind::Move {
                        message_id,
                        source_folder_id,
                        target_folder_id,
                    },
                ));
            }
            Cmd::ScheduleQuickAction {
                account_id,
                execution,
                delay_secs,
            } => {
                operations::schedule_quick_action(
                    global.clone(),
                    account_id,
                    execution,
                    delay_secs,
                )
                .await;
            }
            Cmd::CancelQuickAction {
                account_id,
                execution_id,
            } => {
                operations::cancel_quick_action(global.clone(), account_id, execution_id).await;
            }
            // Awaited, not spawned: a cancel queued right behind must find the
            // rows already stored.
            Cmd::ScheduleOperations {
                schedule_id,
                delay_secs,
                commands,
            } => {
                operations::schedule_operations(global.clone(), schedule_id, delay_secs, commands)
                    .await;
            }
            Cmd::CancelScheduledOperations { schedule_id } => {
                operations::cancel_scheduled_operations(global.clone(), schedule_id).await;
            }
            Cmd::LoadTags { account_id } => {
                global.spawn_on(&account_id, tags::load).await;
            }
            Cmd::CreateTag {
                account_id,
                name,
                color,
            } => {
                global
                    .spawn_on(&account_id, |acc| tags::create(acc, name, color))
                    .await;
            }
            Cmd::RenameTag {
                account_id,
                id,
                new_name,
            } => {
                global
                    .spawn_on(&account_id, |acc| tags::rename(acc, id, new_name))
                    .await;
            }
            Cmd::SetTagColor {
                account_id,
                id,
                color,
            } => {
                global
                    .spawn_on(&account_id, |acc| tags::set_color(acc, id, color))
                    .await;
            }
            Cmd::DeleteTag { account_id, id } => {
                global
                    .spawn_on(&account_id, |acc| tags::delete(acc, id))
                    .await;
            }
            Cmd::AddTag {
                account_id,
                message_id,
                tag_id,
            } => {
                global
                    .spawn_on(&account_id, |acc| {
                        tags::add_to_message(acc, message_id, tag_id)
                    })
                    .await;
            }
            Cmd::RemoveTag {
                account_id,
                message_id,
                tag_id,
            } => {
                global
                    .spawn_on(&account_id, |acc| {
                        tags::remove_from_message(acc, message_id, tag_id)
                    })
                    .await;
            }
            Cmd::LoadTagListing {
                account_id,
                tag_id,
                limit,
            } => {
                global
                    .spawn_on(&account_id, |acc| tags::load_listing(acc, tag_id, limit))
                    .await;
            }
            Cmd::LoadCalendar {
                account_id,
                from,
                to,
            } => {
                global
                    .spawn_on(&account_id, |acc| calendar::load_calendar(acc, from, to))
                    .await;
            }
            Cmd::RespondToInvitation {
                account_id,
                message_id,
                event_id,
                response,
            } => {
                global
                    .spawn_on(&account_id, |account| {
                        calendar::respond_to_invitation(account, message_id, event_id, response)
                    })
                    .await;
            }
            Cmd::ConfigureIcalSubscriptions(subscriptions) => {
                global.ical.clone().configure(subscriptions).await;
            }
            Cmd::LoadIcalCalendar {
                subscription_id,
                from,
                to,
                force_refresh,
            } => {
                let manager = global.ical.clone();
                tokio::spawn(async move {
                    manager
                        .load_range(&subscription_id, from, to, force_refresh)
                        .await;
                });
            }
            Cmd::RefreshIcalSubscription { subscription_id } => {
                let manager = global.ical.clone();
                tokio::spawn(async move {
                    manager.refresh(&subscription_id, true).await;
                });
            }
            Cmd::DeleteIcalSubscriptionCache { subscription_id } => {
                let manager = global.ical.clone();
                tokio::spawn(async move {
                    manager.delete_cache(&subscription_id).await;
                });
            }
            Cmd::CreateEvent {
                request_id,
                account_id,
                event,
            } => {
                global
                    .spawn_on(&account_id, |acc| {
                        calendar::create_event(acc, request_id, event)
                    })
                    .await;
            }
            Cmd::UpdateCalendarEvent {
                request_id,
                account_id,
                event_id,
                event,
            } => {
                global
                    .spawn_on(&account_id, |acc| {
                        calendar::update_event(acc, request_id, event_id, event)
                    })
                    .await;
            }
            Cmd::DeleteCalendarEvent {
                account_id,
                event_id,
            } => {
                global
                    .spawn_on(&account_id, |acc| calendar::delete_event(acc, event_id))
                    .await;
            }
            Cmd::MoveCalendarEvent {
                account_id,
                event_id,
                start,
                end,
                previous_start,
                previous_end,
                all_day,
            } => {
                global
                    .spawn_on(&account_id, |acc| {
                        calendar::move_event(
                            acc,
                            event_id,
                            start,
                            end,
                            previous_start,
                            previous_end,
                            all_day,
                        )
                    })
                    .await;
            }
            Cmd::LoadContacts { account_id } => {
                global.spawn_on(&account_id, contacts::load_contacts).await;
            }
            Cmd::LoadSenderHistory {
                account_id,
                email,
                limit,
            } => {
                global
                    .spawn_on(&account_id, |acc| {
                        sender_history::load_sender_history(acc, email, limit)
                    })
                    .await;
            }
            Cmd::LoadMoreSenderHistory {
                account_id,
                email,
                next_link,
            } => {
                global
                    .spawn_on(&account_id, |acc| {
                        sender_history::load_more_sender_history(acc, email, next_link)
                    })
                    .await;
            }
            Cmd::SendMail {
                account_id,
                compose_id,
                reply_to,
                reply_all,
                forward_of,
                draft_id,
                mail,
            } => {
                tokio::spawn(operations::submit(
                    global.clone(),
                    account_id,
                    operation_store::OperationKind::Send {
                        compose_id,
                        reply_to,
                        reply_all,
                        forward_of,
                        draft_id,
                        mail,
                    },
                ));
            }
            Cmd::FetchSentCopy {
                account_id,
                related_to,
                snapshot_id,
                sent_id,
                internet_message_id,
            } => {
                global
                    .spawn_on(&account_id, |acc| {
                        send::fetch_sent_copy(
                            acc,
                            related_to,
                            snapshot_id,
                            sent_id,
                            internet_message_id,
                        )
                    })
                    .await;
            }
            Cmd::SaveDraft {
                account_id,
                compose_id,
                replace_id,
                mail,
                autosave,
            } => {
                global
                    .spawn_on(&account_id, |acc| {
                        send::save_draft(acc, compose_id, replace_id, mail, autosave)
                    })
                    .await;
            }
            Cmd::FetchInlineImage {
                editor_id,
                cid,
                url,
            } => {
                tokio::spawn(fetch_inline_image_for_editor(
                    global.clone(),
                    editor_id,
                    cid,
                    url,
                ));
            }
        }
    }
    global.languagetool.stop().await;
}

/// Shared client for every provider call.
///
/// Neither timeout is optional in practice: a stalled connection would hold one
/// of the account's `mailbox_gate` permits, and — for a send — the
/// `operation_drain` lock, freezing the whole outbox with no error surfaced.
/// `read_timeout` bounds the silence *between* chunks rather than the total
/// transfer, so a slow but progressing 30 MB attachment still completes.
fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()
        .unwrap_or_else(|error| {
            log::warn!("falling back to an untimed HTTP client: {error:#}");
            reqwest::Client::new()
        })
}

/// Server-directed pause when a provider call failed on HTTP 429, `None` for
/// every other failure. Falls back to a nominal pause when the header is
/// absent, and caps what a header may ask — the transport cooldown applies
/// the same cap, so both layers resume together.
pub(super) fn throttle_pause(error: &anyhow::Error) -> Option<std::time::Duration> {
    const DEFAULT_PAUSE: std::time::Duration = std::time::Duration::from_secs(30);
    (crate::providers::status_of(error)? == reqwest::StatusCode::TOO_MANY_REQUESTS).then(|| {
        crate::providers::retry_after_of(error)
            .unwrap_or(DEFAULT_PAUSE)
            .min(crate::providers::graph::MAX_COOLDOWN)
    })
}

/// Maps a failed sync to the event the UI should see. A 429 is not an
/// offline transition — the server answered — so it becomes `SyncThrottled`,
/// carrying the pause after which the runtime tries again, instead of
/// flagging the account offline until the next successful sync.
pub(super) fn sync_failure_evt(account_id: AccountId, error: &anyhow::Error) -> Evt {
    match throttle_pause(error) {
        Some(retry_after) => Evt::SyncThrottled {
            account_id,
            retry_after,
        },
        None => Evt::SyncStateChanged {
            account_id,
            online: false,
            error: Some(format!("{error:#}")),
        },
    }
}

/// Fetches one pasted image and reports it back to the editor that asked.
async fn fetch_inline_image_for_editor(
    global: Arc<BgGlobal>,
    editor_id: String,
    cid: String,
    url: String,
) {
    match fetch_inline_image(&url).await {
        Ok((bytes, mime)) => global.emit(Evt::InlineImageFetched {
            editor_id,
            cid,
            bytes,
            mime,
        }),
        Err(e) => global.emit(Evt::InlineImageFetchError {
            editor_id,
            cid,
            error: format!("{e:#}"),
        }),
    }
}

/// Fetch the bytes of an external image referenced by a pasted `<img src=...>`
/// tag.
///
/// The URL comes from pasted content, never from the user: whatever page the
/// fragment was copied from chose it, and the bytes fetched here are then
/// *sent* to the recipient as an inline part. Two things follow.
///
/// - **Only public hosts are contacted.** `<img src="http://127.0.0.1:…">` or
///   an intranet address would otherwise make Aviary read a resource only this
///   machine can reach and mail it out. Redirects are followed by hand so each
///   hop goes through the same check.
/// - **Only images are accepted.** The declared `Content-Type` must be an
///   image; without one, the bytes must at least start like an image. Anything
///   else used to be labelled `image/png` and attached.
///
/// The size cap is enforced *while* streaming: buffering the whole response
/// first would let a hostile source exhaust memory before the check ever ran.
async fn fetch_inline_image(url: &str) -> Result<(Vec<u8>, String)> {
    use futures::StreamExt as _;

    const MAX_BYTES: usize = 16 * 1024 * 1024;
    const MAX_REDIRECTS: usize = 5;
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let client = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default()
    });

    let mut target = reqwest::Url::parse(url).with_context(|| format!("GET {url}"))?;
    let mut redirects = 0;
    let resp = loop {
        ensure_public_http_url(&target).await?;
        let resp = client
            .get(target.clone())
            .send()
            .await
            .with_context(|| format!("GET {target}"))?;
        if !resp.status().is_redirection() {
            break resp.error_for_status()?;
        }
        let next = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|location| target.join(location).ok());
        match next {
            Some(next) if redirects < MAX_REDIRECTS => {
                redirects += 1;
                target = next;
            }
            _ => anyhow::bail!(tr!("runtime-error-inline-image-refused")),
        }
    };
    let declared = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase());
    // A declared type that is not an image is a refusal, not a hint.
    if declared
        .as_deref()
        .is_some_and(|mime| !mime.starts_with("image/") && mime != "application/octet-stream")
    {
        anyhow::bail!(tr!("runtime-error-inline-image-refused"));
    }
    let declared = declared.filter(|mime| mime.starts_with("image/"));

    // An advertised length above the cap fails before a single chunk is read.
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_BYTES as u64)
    {
        anyhow::bail!(tr!("runtime-error-inline-image-too-large", {
            max: MAX_BYTES / (1024 * 1024)
        }));
    }
    let mut bytes: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if bytes.len() + chunk.len() > MAX_BYTES {
            anyhow::bail!(tr!("runtime-error-inline-image-too-large", {
                max: MAX_BYTES / (1024 * 1024)
            }));
        }
        bytes.extend_from_slice(&chunk);
    }
    let mime = match declared {
        Some(mime) => mime,
        None => image::guess_format(&bytes)
            .map(|format| format.to_mime_type().to_string())
            .map_err(|_| anyhow::anyhow!(tr!("runtime-error-inline-image-refused")))?,
    };
    Ok((bytes, mime))
}

/// Accepts an `http(s)` URL whose host resolves to public addresses only.
async fn ensure_public_http_url(url: &reqwest::Url) -> Result<()> {
    let refused = || anyhow::anyhow!(tr!("runtime-error-inline-image-refused"));
    if !matches!(url.scheme(), "http" | "https") {
        return Err(refused());
    }
    let host = url.host_str().ok_or_else(refused)?;
    let port = url.port_or_known_default().ok_or_else(refused)?;
    let mut resolved = false;
    for address in tokio::net::lookup_host((host.trim_matches(['[', ']']), port))
        .await
        .with_context(|| format!("resolving {host}"))?
    {
        resolved = true;
        if !is_public_address(address.ip()) {
            return Err(refused());
        }
    }
    if resolved {
        Ok(())
    } else {
        Err(refused())
    }
}

/// Whether an address is reachable from the public internet — as opposed to
/// this machine, its LAN or its link.
fn is_public_address(address: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match address {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                // Carrier-grade NAT, 100.64.0.0/10.
                || (a == 100 && (64..128).contains(&b)))
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_public_address(IpAddr::V4(v4)),
            None => {
                let first = v6.segments()[0];
                !(v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    // Unique local fc00::/7 and link-local fe80::/10.
                    || (first & 0xfe00) == 0xfc00
                    || (first & 0xffc0) == 0xfe80)
            }
        },
    }
}

#[cfg(test)]
mod inline_image_tests {
    use super::{ensure_public_http_url, is_public_address};

    #[test]
    fn only_public_addresses_pass() {
        for refused in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "::ffff:127.0.0.1",
            "fe80::1",
            "fd00::1",
        ] {
            assert!(!is_public_address(refused.parse().unwrap()), "{refused}");
        }
        for accepted in ["93.184.216.34", "2606:2800:220:1:248:1893:25c8:1946"] {
            assert!(is_public_address(accepted.parse().unwrap()), "{accepted}");
        }
    }

    #[tokio::test]
    async fn local_and_non_http_urls_are_refused_before_any_request() {
        for url in [
            "http://127.0.0.1:8080/secret.png",
            "http://[::1]/x.png",
            "http://localhost/x.png",
            "file:///etc/passwd",
            "ftp://192.0.2.1/x.png",
        ] {
            let url = reqwest::Url::parse(url).unwrap();
            assert!(ensure_public_http_url(&url).await.is_err(), "{url}");
        }
    }
}
