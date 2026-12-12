//! Session persistence on a dedicated thread.
//!
//! `AviaryApp` used to serialize and write the whole session (inside
//! settings.json) directly on the gpui thread at every autosave tick, which
//! froze the UI for seconds once the file grew. This actor receives already
//! built [`AppSession`] snapshots, serializes them compactly, skips the write
//! when nothing changed (fingerprint = last serialized form), and writes
//! `session.json` atomically. Snapshots that pile up while a write is in
//! progress are coalesced: only the most recent one is kept.

// Pin reconciliation and preference edits both change settings.json. Keep
// their snapshots ordered on this same writer, with a separate latest value
// for each file and a single flush barrier at quit.
use super::settings::{AppSession, Settings};
use std::sync::mpsc;

enum Req {
    Save(Box<AppSession>),
    Settings(Box<Settings>),
    Flush(mpsc::Sender<()>),
}

#[derive(Debug, Clone)]
pub(crate) struct SessionStore {
    tx: mpsc::Sender<Req>,
}

impl SessionStore {
    /// `initial_fingerprint` is the serialized form of the session restored
    /// at startup, so an unchanged session is never rewritten.
    pub fn spawn(initial_fingerprint: String) -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("session-store".into())
            .spawn(move || run(rx, initial_fingerprint))
            .expect("failed to spawn session-store thread");
        Self { tx }
    }

    pub fn save(&self, session: AppSession) {
        let _ = self.tx.send(Req::Save(Box::new(session)));
    }

    pub(super) fn save_settings(&self, settings: &Settings) {
        let snapshot = Settings {
            global: settings.global.clone(),
            accounts: settings.accounts.clone(),
            store: None,
        };
        if self.tx.send(Req::Settings(Box::new(snapshot))).is_err() {
            log::error!("settings writer stopped");
        }
    }

    /// Blocks until every pending snapshot has been written. Only called on
    /// quit, where blocking the gpui thread briefly is acceptable.
    pub fn flush(&self) {
        let (ack_tx, ack_rx) = mpsc::channel();
        if self.tx.send(Req::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(std::time::Duration::from_secs(10));
        }
    }
}

fn run(rx: mpsc::Receiver<Req>, mut fingerprint: String) {
    while let Ok(first) = rx.recv() {
        let mut latest = None;
        let mut settings = None;
        let mut flushes: Vec<mpsc::Sender<()>> = Vec::new();
        let mut accept = |req: Req| match req {
            Req::Save(session) => latest = Some(session),
            Req::Settings(snapshot) => settings = Some(snapshot),
            Req::Flush(ack) => flushes.push(ack),
        };
        accept(first);
        while let Ok(req) = rx.try_recv() {
            accept(req);
        }
        if let Some(settings) = settings {
            settings.store_file();
        }
        if let Some(session) = latest {
            match serde_json::to_string(&session) {
                Ok(json) if json != fingerprint => {
                    AppSession::store(json.as_bytes());
                    fingerprint = json;
                }
                Ok(_) => {}
                Err(e) => log::warn!("failed to serialize session: {e:#}"),
            }
        }
        for ack in flushes {
            let _ = ack.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_snapshots_are_ordered_and_do_not_serialize_the_writer() {
        let (tx, rx) = mpsc::channel();
        let mut settings = Settings {
            store: Some(SessionStore { tx }),
            ..Settings::default()
        };
        let account = crate::model::AccountId("account-a".into());
        settings
            .account_mut(&account)
            .pinned_message_ids
            .push("message-1".into());
        settings.save();
        settings.account_mut(&account).pinned_message_ids.clear();
        settings.save();
        for expected in [1, 0] {
            let Req::Settings(snapshot) = rx.try_recv().unwrap() else {
                panic!("expected settings")
            };
            assert_eq!(
                snapshot.accounts[&account].pinned_message_ids.len(),
                expected
            );
            assert!(snapshot.store.is_none());
            assert!(serde_json::to_value(&settings)
                .unwrap()
                .get("store")
                .is_none());
        }
    }
}
