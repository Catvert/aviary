//! Reduces list, open, search, and conversation events.

use super::super::app::AviaryApp;
use super::super::compose::ComposeInit;
use super::super::state::{MailSearchState, SenderHistoryState, ThreadBodyState, ViewerTab};
use super::super::util;
use crate::model::{AccountId, Message, MessageHeader, MessageRef};
use crate::runtime::SearchPhase;
use gpui_kit::component::notification::Notification;
use gpui_kit::{Context, Window};
use std::collections::HashMap;
use std::rc::Rc;

/// The Graph delta stream does not carry extended properties: a
/// `last_action: None` means unavailable information, not a cleared action.
fn preserve_last_action(old: &[MessageHeader], new: &mut [MessageHeader]) {
    // Keyed by account as well: a unified listing mixes accounts, and IMAP
    // ids repeat from one to the next.
    let known: std::collections::HashMap<(&AccountId, &str), _> = old
        .iter()
        .filter(|message| message.last_action.is_some())
        .map(|message| {
            (
                (&message.account_id, message.id.as_str()),
                (message.last_action, message.last_action_at),
            )
        })
        .collect();
    for message in new
        .iter_mut()
        .filter(|message| message.last_action.is_none())
    {
        if let Some((action, at)) = known.get(&(&message.account_id, message.id.as_str())) {
            message.last_action = *action;
            message.last_action_at = *at;
        }
    }
}

impl AviaryApp {
    /// Restores the last provider-confirmed header after a permanent failure.
    /// The following refresh reconciles folder/search membership in full.
    ///
    /// A header still on screen is simply replaced. One that the optimistic
    /// move or deletion took out is only put back into the listing it was
    /// taken from: the user may have opened another folder — or started
    /// another search — since, and the confirmed header says nothing about
    /// folder membership.
    pub(super) fn restore_confirmed_header(
        &mut self,
        account_id: AccountId,
        header: MessageHeader,
    ) {
        let reference = MessageRef {
            account_id: account_id.clone(),
            id: header.id.clone(),
        };
        let origin = self.optimistic_removal_origins.remove(&reference);
        if !self.event_relevant(&account_id) {
            return;
        }
        let same = |message: &MessageHeader| {
            message.account_id == reference.account_id && message.id == reference.id
        };
        if let Some(existing) = self
            .mailbox
            .messages
            .iter_mut()
            .find(|message| same(message))
        {
            *existing = header.clone();
        } else if origin
            .as_ref()
            .and_then(|origin| origin.folder.as_ref())
            .is_some_and(|folder| folder == &self.listing_scope())
        {
            self.mailbox.messages.push(header.clone());
        }
        let search_request = self.mailbox.search.request_id;
        let mut reinserted_in_search = false;
        if let Some(messages) = &mut self.mailbox.search.results {
            if let Some(existing) = messages.iter_mut().find(|message| same(message)) {
                *existing = header.clone();
            } else if origin
                .as_ref()
                .is_some_and(|origin| origin.search_request == Some(search_request))
            {
                messages.push(header.clone());
                reinserted_in_search = true;
            }
        }
        if reinserted_in_search {
            self.sort_search_results();
        }
        if let Some(selected) = self.mailbox.selected_mut() {
            if selected.header.account_id == account_id && selected.header.id == header.id {
                selected.header = header;
            }
        }
        self.mailbox
            .messages
            .sort_by_key(|message| std::cmp::Reverse(message.received));
        self.update_tray_unread();
        self.invalidate_message_list();
    }

    pub(super) fn on_messages(
        &mut self,
        account_id: AccountId,
        folder_id: Option<String>,
        mut messages: Vec<MessageHeader>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Same guard as `on_cached_messages`: a listing that lands after the
        // user switched folders must not replace the one on screen.
        if self.uses_unified_pagination()
            || !self.event_relevant(&account_id)
            || self.mailbox.selected_folder_id != folder_id
        {
            return;
        }
        preserve_last_action(&self.mailbox.messages, &mut messages);
        self.mailbox.pagination.loading_more = false;
        self.mailbox.pagination.last_request_len = None;
        self.mailbox.messages_loaded = true;
        let limit = self.fetch_limit(&account_id);
        let has_more = messages.len() >= limit;
        self.mailbox.pagination.extra_pins.clear();
        self.mailbox
            .messages
            .retain(|message| message.account_id != account_id);
        self.mailbox.messages.extend(messages);
        self.mailbox
            .messages
            .sort_by_key(|message| std::cmp::Reverse(message.received));
        self.mailbox.pagination.has_more = self.can_paginate_account(&account_id) && has_more;
        if self.mailbox.refresh_pending {
            self.mailbox.refresh_pending = false;
            self.toast(
                window,
                cx,
                Notification::success(tr!("toast-inbox-updated")),
            );
        }
        self.update_tray_unread();
    }

    /// Replaces this account's thread counts wholesale: the query behind them
    /// is an aggregate over the whole folder, so a partial merge could only
    /// keep counts for threads the cache no longer knows about.
    pub(super) fn on_conversation_totals(
        &mut self,
        account_id: AccountId,
        folder_id: Option<String>,
        totals: HashMap<String, usize>,
    ) {
        // In unified mode every account lists its inbox, which is also the
        // `None` the selection holds — so the same comparison covers both.
        if self.mailbox.selected_folder_id != folder_id {
            return;
        }
        self.mailbox
            .conversation_totals
            .retain(|(existing, _), _| existing != &account_id);
        self.mailbox.conversation_totals.extend(
            totals
                .into_iter()
                .map(|(conversation_id, total)| ((account_id.clone(), conversation_id), total)),
        );
    }

    pub(super) fn on_cached_messages(
        &mut self,
        account_id: AccountId,
        folder_id: Option<String>,
        mut messages: Vec<MessageHeader>,
    ) {
        if self.uses_unified_pagination()
            || !self.event_relevant(&account_id)
            || self.mailbox.selected_folder_id != folder_id
        {
            return;
        }
        preserve_last_action(&self.mailbox.messages, &mut messages);
        self.mailbox.messages_loaded = true;
        let limit = self.fetch_limit(&account_id);
        let has_more = messages.len() >= limit;
        self.mailbox.pagination.extra_pins.clear();
        self.mailbox
            .messages
            .retain(|message| message.account_id != account_id);
        self.mailbox.messages.extend(messages);
        self.mailbox
            .messages
            .sort_by_key(|message| std::cmp::Reverse(message.received));
        self.mailbox.pagination.has_more = self.can_paginate_account(&account_id) && has_more;
        self.update_tray_unread();
    }

    pub(super) fn on_more_messages(
        &mut self,
        account_id: AccountId,
        folder_id: Option<String>,
        messages: Vec<MessageHeader>,
        has_more: bool,
    ) {
        if !self.event_relevant(&account_id)
            || !self.can_paginate_account(&account_id)
            || self.mailbox.selected_folder_id != folder_id
        {
            return;
        }
        for header in &messages {
            self.mailbox.pagination.extra_pins.remove(&header.id);
        }
        util::dedup_append(&mut self.mailbox.messages, messages);
        self.mailbox.pagination.has_more = has_more;
        self.mailbox.pagination.loading_more = false;
    }

    pub(super) fn on_unified_messages(
        &mut self,
        request_id: u64,
        mut messages: Vec<MessageHeader>,
        has_more: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.uses_unified_pagination()
            || request_id != self.mailbox.pagination.unified_request_id
        {
            return;
        }
        preserve_last_action(&self.mailbox.messages, &mut messages);
        self.mailbox.messages = messages;
        self.mailbox.messages_loaded = true;
        self.mailbox.pagination.has_more = has_more;
        self.mailbox.pagination.loading_more = false;
        self.mailbox.pagination.last_request_len = None;
        if self.mailbox.refresh_pending {
            self.mailbox.refresh_pending = false;
            self.toast(
                window,
                cx,
                Notification::success(tr!("toast-inbox-updated")),
            );
        }
        self.update_tray_unread();
    }

    pub(super) fn on_unified_cached_messages(
        &mut self,
        request_id: u64,
        mut messages: Vec<MessageHeader>,
    ) {
        if !self.uses_unified_pagination()
            || request_id != self.mailbox.pagination.unified_request_id
        {
            return;
        }
        preserve_last_action(&self.mailbox.messages, &mut messages);
        self.mailbox.messages = messages;
        self.mailbox.messages_loaded = true;
        self.mailbox.pagination.has_more = false;
        self.update_tray_unread();
    }

    pub(super) fn on_unified_more_messages(
        &mut self,
        request_id: u64,
        messages: Vec<MessageHeader>,
        has_more: bool,
    ) {
        if !self.uses_unified_pagination()
            || request_id != self.mailbox.pagination.unified_request_id
        {
            return;
        }
        util::dedup_append(&mut self.mailbox.messages, messages);
        self.mailbox.messages.sort_by(|left, right| {
            right.received.cmp(&left.received).then_with(|| {
                left.account_id
                    .0
                    .cmp(&right.account_id.0)
                    .then_with(|| left.id.cmp(&right.id))
            })
        });
        self.mailbox.pagination.has_more = has_more;
        self.mailbox.pagination.loading_more = false;
    }

    pub(super) fn on_new_messages(
        &mut self,
        account_id: AccountId,
        folder_id: Option<String>,
        messages: Vec<MessageHeader>,
        cx: &mut Context<Self>,
    ) {
        // Before anything else, and before the relevance filter below: a
        // blocked sender must not raise a desktop notification, and mail
        // arriving on an account the user is not looking at is exactly the
        // case the block list exists for.
        let messages = self.junk_blocked_messages(messages, cx);
        if messages.is_empty() {
            return;
        }
        if self.settings.global.notifications_enabled {
            if messages.len() > 2 {
                crate::notify::new_message_aggregated(messages.len(), self.notification_tx.clone());
            } else {
                for message in &messages {
                    crate::notify::new_message(message, self.notification_tx.clone());
                }
            }
        }
        // Only the insertion into the displayed list depends on the folder:
        // new inbox mail must not appear inside another folder's listing.
        if !self.event_relevant(&account_id) || self.mailbox.selected_folder_id != folder_id {
            return;
        }
        let mut new = messages;
        new.extend(std::mem::take(&mut self.mailbox.messages));
        let mut seen = std::collections::HashSet::new();
        new.retain(|message| seen.insert((message.account_id.clone(), message.id.clone())));
        self.mailbox.messages = new;
        self.update_tray_unread();
    }

    pub(super) fn on_message_pins(
        &mut self,
        account_id: AccountId,
        folder_id: Option<String>,
        mut pins: crate::providers::MessagePins,
        pending: Vec<(String, bool)>,
    ) {
        self.merge_pins(&account_id, &mut pins, pending);
        if !self.event_relevant(&account_id) || self.mailbox.selected_folder_id != folder_id {
            return;
        }
        let single = !self.uses_unified_pagination();
        let before = self.mailbox.messages.len();
        pins.folder_headers.retain(|header| {
            !self.optimistic_removal_origins.contains_key(&MessageRef {
                account_id: account_id.clone(),
                id: header.id.clone(),
            })
        });
        util::dedup_append(&mut self.mailbox.messages, pins.folder_headers);
        if single {
            self.mailbox
                .pagination
                .extra_pins
                .extend(self.mailbox.messages[before..].iter().map(|m| m.id.clone()));
        }
        self.mailbox
            .messages
            .sort_by_key(|m| std::cmp::Reverse(m.received));
        self.update_tray_unread();
    }

    pub(super) fn on_message_changes(
        &mut self,
        account_id: AccountId,
        folder_id: Option<String>,
        upserts: Vec<MessageHeader>,
        deleted: Vec<String>,
    ) {
        if !self.event_relevant(&account_id) || self.mailbox.selected_folder_id != folder_id {
            return;
        }
        for id in deleted {
            self.remove_message_everywhere(&account_id, &id);
        }
        for mut header in upserts {
            if let Some(existing) = self
                .mailbox
                .messages
                .iter_mut()
                .find(|message| message.account_id == account_id && message.id == header.id)
            {
                if header.last_action.is_none() {
                    header.last_action = existing.last_action;
                    header.last_action_at = existing.last_action_at;
                }
                *existing = header;
            } else {
                self.mailbox.messages.push(header);
            }
        }
        self.mailbox
            .messages
            .sort_by_key(|message| std::cmp::Reverse(message.received));
        self.update_tray_unread();
    }

    pub(super) fn on_message_opened(
        &mut self,
        account_id: AccountId,
        message: Box<Message>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut message = *message;
        if self.awaits_notification_open(&account_id, &message.header.id) {
            self.pending_notification_open = None;
        }
        let reference = MessageRef {
            account_id: account_id.clone(),
            id: message.header.id.clone(),
        };
        let pending_reply = self.pending_reply_id.as_ref() == Some(&reference);
        let pending_forward = self.pending_forward_id.as_ref() == Some(&reference);
        let explicitly_pending =
            self.pending_kanban_open
                .as_ref()
                .is_some_and(|(pending_account, pending_id)| {
                    pending_account == &account_id && pending_id == &message.header.id
                })
                || pending_reply
                || pending_forward;
        if !explicitly_pending && self.mailbox.selected_id.as_ref() != Some(&reference) {
            return;
        }
        if message.draft_id.is_some() {
            if self.mailbox.selected_id.as_ref() == Some(&reference) {
                // A draft opens a composer, never the reader: nothing will
                // replace the lingering message.
                self.mailbox.lingering_selected = None;
            }
            if self
                .kanban
                .preview
                .as_ref()
                .is_some_and(|(preview_account, preview_id)| {
                    preview_account == &account_id && preview_id == &message.header.id
                })
            {
                self.kanban.preview = None;
            }
            self.open_inline_compose(ComposeInit::draft(account_id, message), window, cx);
            return;
        }
        self.update_header_for(&reference, |header| header.is_read = true);
        // Usually already asked by the cached open; only a message the cache
        // did not hold, or one the provider moved to another thread, asks now.
        self.request_selection_thread(&account_id, &message.header);
        if self
            .pending_kanban_open
            .as_ref()
            .is_some_and(|(pending_account, pending_id)| {
                pending_account == &account_id && pending_id == &message.header.id
            })
        {
            self.pending_kanban_open = None;
            self.open_message_tab(message, cx);
            return;
        }
        if pending_reply {
            self.pending_reply_id = None;
            let init = self.reply_all_init(account_id.clone(), &message);
            self.open_compose_window(init, window, cx);
        }
        if pending_forward {
            self.pending_forward_id = None;
            self.open_inline_compose(ComposeInit::forward(account_id, &message), window, cx);
        }
        message.header.is_read = true;
        self.mailbox.selected_id = Some(reference);
        self.install_selection(message);
        if self.sender_history_expanded {
            self.refresh_sender_history_for_displayed();
        } else {
            self.sender_history = SenderHistoryState::Idle;
        }
    }

    pub(super) fn on_cached_message_opened(
        &mut self,
        account_id: AccountId,
        message: Box<Message>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut message = *message;
        let reference = MessageRef {
            account_id: account_id.clone(),
            id: message.header.id.clone(),
        };
        if self.mailbox.selected_id.as_ref() != Some(&reference) {
            return;
        }
        // Asked here rather than once the provider answers: the cache holds
        // the thread too, and its replies stacked above the body appearing
        // half a second after it pushed the whole message down.
        self.request_selection_thread(&account_id, &message.header);
        if self.pending_reply_id.as_ref() == Some(&reference) {
            self.pending_reply_id = None;
            let init = self.reply_all_init(account_id.clone(), &message);
            self.open_compose_window(init, window, cx);
        }
        if self.pending_forward_id.as_ref() == Some(&reference) {
            self.pending_forward_id = None;
            self.open_inline_compose(ComposeInit::forward(account_id, &message), window, cx);
        }
        message.header.is_read = true;
        self.update_header_for(&reference, |header| header.is_read = true);
        self.install_selection(message);
        self.sender_history = SenderHistoryState::Idle;
    }

    pub(super) fn on_sync_state_changed(
        &mut self,
        account_id: AccountId,
        online: bool,
        error: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if online {
            self.offline_accounts.remove(&account_id);
            self.throttled_accounts.remove(&account_id);
        } else if self.offline_accounts.insert(account_id) {
            let detail = error
                .as_deref()
                .map(super::super::app::compact_error)
                .unwrap_or_else(|| tr!("network-unavailable").to_string());
            self.toast(
                window,
                cx,
                Notification::warning(tr!("offline-local-copy", { detail: detail })),
            );
        }
    }

    /// The provider rate-limited a sync. Deliberately not `on_sync_state_changed`:
    /// the server answers, the cached view stays trustworthy and the runtime
    /// retries by itself, so the account is *not* flagged offline and the
    /// toast is informative, shown once per throttling episode.
    pub(super) fn on_sync_throttled(
        &mut self,
        account_id: AccountId,
        retry_after: std::time::Duration,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.offline_accounts.remove(&account_id);
        let now = std::time::Instant::now();
        let ongoing = self
            .throttled_accounts
            .get(&account_id)
            .is_some_and(|until| *until > now);
        self.throttled_accounts
            .insert(account_id, now + retry_after);
        if !ongoing {
            let secs = retry_after.as_secs().max(1).to_string();
            self.toast(
                window,
                cx,
                Notification::info(tr!("sync-throttled", { secs: secs })),
            );
        }
    }

    pub(super) fn on_thread_message_loaded(
        &mut self,
        account_id: AccountId,
        id: String,
        message: Box<Message>,
    ) {
        let reference = MessageRef {
            account_id,
            id: id.clone(),
        };
        self.update_header_for(&reference, |header| header.is_read = true);
        // Also refresh the selection and any tab displaying this message:
        // session.json stores only identities, reconstructed through this
        // cache-first event.
        if self.mailbox.selected_id.as_ref() == Some(&reference) {
            let mut refreshed = (*message).clone();
            refreshed.header.is_read = true;
            self.install_selection(refreshed);
        }
        for tab in &mut self.mailbox.open_tabs {
            match tab {
                ViewerTab::Message(existing)
                    if existing.header.id == id
                        && existing.header.account_id == message.header.account_id =>
                {
                    let mut refreshed = (*message).clone();
                    refreshed.header.is_read = true;
                    *existing = Rc::new(refreshed);
                }
                ViewerTab::Loading(reference)
                    if reference.id == id && reference.account_id == message.header.account_id =>
                {
                    let mut refreshed = (*message).clone();
                    refreshed.header.is_read = true;
                    *tab = ViewerTab::Message(Rc::new(refreshed));
                }
                _ => {}
            }
        }
        self.finish_session_rehydrate(&message);
        self.mailbox
            .thread_bodies
            .insert(reference, ThreadBodyState::Loaded(message));
    }

    pub(super) fn on_thread_message_error(
        &mut self,
        account_id: AccountId,
        id: String,
        error: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mailbox.thread_bodies.insert(
            MessageRef { account_id, id },
            ThreadBodyState::Error(error.clone()),
        );
        self.notify_error(error, window, cx);
    }

    /// Conversation ids are only comparable inside one account: the thread
    /// is kept only when it belongs to the displayed message's account too.
    /// Returns whether the reader needs a render: the cached thread and the
    /// provider's usually agree, and the second then changes nothing.
    pub(super) fn on_thread(
        &mut self,
        account_id: AccountId,
        conversation_id: String,
        messages: Vec<MessageHeader>,
    ) -> bool {
        let relevant = self.mailbox.selected.as_ref().is_some_and(|message| {
            message.header.account_id == account_id
                && message.header.conversation_id.as_deref() == Some(conversation_id.as_str())
        });
        relevant
            && self
                .mailbox
                .apply_thread(&account_id, conversation_id, messages)
    }

    pub(super) fn on_search_results(
        &mut self,
        request_id: u64,
        account_id: AccountId,
        query: String,
        messages: Vec<MessageHeader>,
        phase: SearchPhase,
    ) {
        if self.event_relevant(&account_id) {
            self.mailbox
                .search
                .apply_reply(request_id, account_id, &query, messages, phase);
        }
    }

    pub(crate) fn sort_search_results(&mut self) {
        self.mailbox.search.sort_hits();
    }

    /// The provider recorded that we replied to or forwarded this message. The
    /// listing row shows it as an arrow, and an open tab holds its own copy of
    /// the header, so both are updated.
    pub(super) fn on_message_action_noted(
        &mut self,
        account_id: AccountId,
        id: String,
        action: crate::model::LastAction,
        at: chrono::DateTime<chrono::Utc>,
    ) {
        let reference = MessageRef {
            account_id,
            id: id.clone(),
        };
        self.update_header_for(&reference, |header| {
            header.last_action = Some(action);
            header.last_action_at = Some(at);
        });
        for tab in &mut self.mailbox.open_tabs {
            if let Some(message) = tab.message_mut() {
                if message.header.id == id && message.header.account_id == reference.account_id {
                    message.header.last_action = Some(action);
                    message.header.last_action_at = Some(at);
                }
            }
        }
    }
}

impl MailSearchState {
    fn apply_reply(
        &mut self,
        request_id: u64,
        account: AccountId,
        query: &str,
        mut messages: Vec<MessageHeader>,
        phase: SearchPhase,
    ) {
        if !self.accepts_results(request_id, query) || !self.pending.contains(&account) {
            return;
        }
        let Some(results) = &mut self.results else {
            return;
        };
        let protected = |id: &str| {
            !self.changed.is_empty()
                && self.changed.contains(&MessageRef {
                    account_id: account.clone(),
                    id: id.to_owned(),
                })
        };
        messages.retain(|row| row.account_id == account && !protected(&row.id));
        if !matches!(phase, SearchPhase::Local) {
            self.pending.remove(&account);
        }
        match phase {
            SearchPhase::Unavailable => {
                self.unavailable.insert(account);
                return;
            }
            SearchPhase::Provider { rejected_ids } => {
                results.retain(|row| {
                    row.account_id != account
                        || !rejected_ids.contains(&row.id)
                        || protected(&row.id)
                });
                merge_search_results(results, messages, true);
            }
            SearchPhase::Local => merge_search_results(results, messages, false),
        }
        self.sort_hits();
    }

    /// Rank the combined set, independent of which account answered first.
    /// Calculate each score once, with stable ties even for identical timestamps.
    fn sort_hits(&mut self) {
        use std::cmp::Reverse;
        let Some(results) = self.results.as_mut() else {
            return;
        };
        results.sort_by(|a, b| {
            b.received
                .cmp(&a.received)
                .then_with(|| a.account_id.0.cmp(&b.account_id.0))
                .then_with(|| a.id.cmp(&b.id))
        });
        if self.sort == crate::ui::settings::MailSearchSort::Relevance && self.parsed.has_text() {
            results.sort_by_cached_key(|message| Reverse(self.parsed.relevance(message)));
        }
    }
}

fn merge_search_results(
    results: &mut Vec<MessageHeader>,
    incoming: Vec<MessageHeader>,
    from_provider: bool,
) {
    let mut positions: HashMap<_, _> = results
        .iter()
        .enumerate()
        .map(|(index, row)| ((row.account_id.clone(), row.id.clone()), index))
        .collect();
    for message in incoming {
        let key = (message.account_id.clone(), message.id.clone());
        match positions.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) if from_provider => {
                results[*entry.get()] = message;
            }
            std::collections::hash_map::Entry::Occupied(_) => {}
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(results.len());
                results.push(message);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{merge_search_results, MailSearchState, MessageRef, SearchPhase};
    use crate::model::{AccountId, MessageHeader};
    use chrono::Utc;

    fn header(account: &str, id: &str, is_read: bool) -> MessageHeader {
        MessageHeader {
            id: id.to_string(),
            account_id: AccountId(account.into()),
            subject: String::new(),
            from: String::new(),
            received: Utc::now(),
            preview: String::new(),
            is_read,
            is_flagged: false,
            has_attachments: false,
            tags: Vec::new(),
            last_action: None,
            last_action_at: None,
            conversation_id: None,
            internet_message_id: None,
        }
    }

    #[test]
    fn a_pending_unpin_wins_over_a_late_pin_refresh() {
        let mut pins = crate::providers::MessagePins {
            ids: vec!["old".into(), "other".into()],
            folder_headers: vec![header("a", "old", false)],
            gmail_label: None,
        };
        pins.reconcile([("old".into(), false), ("new".into(), true)]);
        assert_eq!(pins.ids, ["new", "other"]);
        assert!(pins.folder_headers.is_empty());
    }

    #[test]
    fn ranking_is_independent_of_arrival_and_sort_switches_are_reversible() {
        use crate::ui::settings::MailSearchSort::{Date, Relevance};
        let mut subject = header("b", "1", false);
        subject.subject = "Réunion".into();
        let mut preview = header("a", "1", false);
        preview.received = subject.received + chrono::Duration::days(1);
        preview.preview = "Reunion".into();
        let mut body = header("c", "1", false);
        body.received = preview.received;
        let mut search = MailSearchState::default();
        search.begin("reunion".into());
        search.results = Some(vec![body, preview, subject]);
        search.sort_hits();
        let ranked = search.results.clone().unwrap();
        assert_eq!(
            ranked
                .iter()
                .map(|m| m.account_id.0.as_str())
                .collect::<Vec<_>>(),
            ["b", "a", "c"]
        );
        search.results.as_mut().unwrap().reverse();
        search.sort = Date;
        search.sort_hits();
        let rows = search.results.as_ref().unwrap();
        assert_eq!(rows[0].account_id.0, "a");
        assert_eq!(rows[2].account_id.0, "b");
        search.sort = Relevance;
        search.sort_hits();
        assert_eq!(search.results.unwrap(), ranked);
    }

    #[test]
    fn delayed_replies_respect_local_edits_and_reject_only_contradicted_hits() {
        let mut search = MailSearchState::default();
        search.begin("is:unread".into());
        let request = search.request_id;
        let a = AccountId("a".into());
        let b = AccountId("b".into());
        search.pending.extend([a.clone(), b.clone()]);
        for account in [&a, &b] {
            search.apply_reply(
                request,
                account.clone(),
                "is:unread",
                vec![header(&account.0, "1", false)],
                SearchPhase::Local,
            );
        }
        search.protect_hit(&MessageRef {
            account_id: a.clone(),
            id: "removed".into(),
        });
        search.apply_reply(
            request,
            a.clone(),
            "is:unread",
            vec![header("a", "removed", false)],
            SearchPhase::Provider {
                rejected_ids: ["1".into()].into(),
            },
        );
        assert_eq!(search.pending.len(), 1);
        // A late local phase cannot bring back a rejected hit.
        search.apply_reply(
            request,
            a,
            "is:unread",
            vec![header("a", "1", false)],
            SearchPhase::Local,
        );
        search.apply_reply(
            request,
            b.clone(),
            "is:unread",
            vec![],
            SearchPhase::Unavailable,
        );
        assert!(search.pending.is_empty());
        assert!(search.unavailable.contains(&b));
        let results = search.results.as_ref().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].account_id, b);
        search.begin("is:unread".into());
        assert!(search.changed.is_empty());
        assert!(search.unavailable.is_empty());
    }

    #[test]
    fn the_provider_copy_replaces_the_cached_hit_in_place() {
        let mut results = vec![header("a", "1", false), header("a", "2", false)];
        merge_search_results(
            &mut results,
            vec![header("a", "3", true), header("a", "1", true)],
            true,
        );

        let ids: Vec<_> = results.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["1", "2", "3"], "relevance order is kept");
        assert!(results[0].is_read, "the cached row took the fresh state");
    }

    #[test]
    fn a_local_reply_never_overwrites_and_ids_stay_per_account() {
        let mut results = vec![header("a", "1", true)];
        merge_search_results(
            &mut results,
            vec![header("a", "1", false), header("b", "1", false)],
            false,
        );

        assert_eq!(results.len(), 2, "the same id on another account is new");
        assert!(results[0].is_read);
    }
}
