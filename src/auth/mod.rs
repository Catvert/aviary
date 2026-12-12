use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::model::{AccountId, Provider};

pub mod google;
pub mod imap;
pub mod microsoft;

pub use google::{DEFAULT_GOOGLE_CLIENT_ID, DEFAULT_GOOGLE_CLIENT_SECRET};
pub use imap::{ImapConfig, NetSecurity};
pub use microsoft::{DEFAULT_CLIENT_ID, DEFAULT_TENANT};

/// Loads the token file of one account, if any.
pub fn load_tokens(id: &AccountId) -> Option<Tokens> {
    let path = account_token_path(id).ok()?;
    let s = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&s).ok()
}

/// Tokens persisted on disk per account. Provider-specific strings are empty
/// when they do not apply; `imap_config` is only populated for IMAP.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tokens {
    pub provider: Provider,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: DateTime<Utc>,
    /// OAuth client_id used when these tokens were issued. Persisted alongside
    /// the tokens so refresh continues to work even if the user later changes
    /// the override in settings. Empty for IMAP.
    pub client_id: String,
    /// Google-only: the OAuth client_secret. Required for Google's "Desktop app"
    /// token endpoint even with PKCE; Google itself treats it as non-secret
    /// since it's bundled with installed apps. Empty for other providers.
    pub client_secret: String,
    /// Microsoft-only: the tenant authority the tokens were issued against.
    pub tenant: String,
    /// IMAP-only: server settings for the account. Password lives in the
    /// keyring, not here. None for OAuth providers.
    pub imap_config: Option<ImapConfig>,
    /// Microsoft-only: the scope these tokens were granted, sent back on
    /// every refresh. Empty means the base scope, which is what tokens issued
    /// before shared mailboxes existed carry: refreshing *them* with a broader
    /// scope would fail for want of consent and sign the account out.
    #[serde(default)]
    pub scope: String,
    /// Microsoft-only: the shared mailboxes this user opens through their
    /// delegated rights. Kept with the owner's credentials because that is
    /// what they are opened with — each becomes an account of its own at
    /// restore time, borrowing these tokens rather than copying them
    /// (Microsoft rotates the refresh token, so two copies would invalidate
    /// each other).
    #[serde(default)]
    pub shared_mailboxes: Vec<SharedMailbox>,
}

/// A Microsoft 365 shared mailbox opened through its owner's credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedMailbox {
    pub address: String,
    /// Best-effort display name, looked up when the mailbox was added; the
    /// address when nothing better was found.
    #[serde(default)]
    pub display_name: String,
}

impl SharedMailbox {
    /// Account id of the mailbox opened by `owner`. It names the owner too:
    /// two signed-in users may open the same shared mailbox, and they are two
    /// accounts with two caches and two outboxes.
    pub fn account_id(&self, owner: &AccountId) -> AccountId {
        AccountId(format!("{}#{}", owner.0, self.address.to_lowercase()))
    }
}

impl Tokens {
    /// Carries what a refresh does not return — the shared mailboxes — from
    /// the token set it replaces. Every refresh path must go through it, or
    /// the next save would forget the user's shared mailboxes.
    pub fn carry_over_from(&mut self, previous: &Tokens) {
        // A refresh need not rotate the refresh token.
        if self.refresh_token.is_none() {
            self.refresh_token.clone_from(&previous.refresh_token);
        }
        self.shared_mailboxes.clone_from(&previous.shared_mailboxes);
    }
}

fn config_dir() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("be", "acetics", "aviary")
        .context("could not determine project directory")?;
    let dir = dirs.config_dir().to_path_buf();
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn accounts_dir() -> Result<PathBuf> {
    let dir = config_dir()?.join("accounts");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn pending_token_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("pending_tokens.json"))
}

fn account_token_path(id: &AccountId) -> Result<PathBuf> {
    Ok(accounts_dir()?.join(format!("{}.json", sanitize_id(&id.0))))
}

fn sanitize_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Tokens that haven't been bound to an account yet because `/me` has not
/// completed. Persisting them lets a fresh authentication survive a crash.
pub fn save_pending_tokens(tokens: &Tokens) -> Result<()> {
    let path = pending_token_path()?;
    let s = serde_json::to_string_pretty(tokens)?;
    write_private_atomic(&path, s.as_bytes())
}

pub fn load_pending_tokens() -> Option<Tokens> {
    let path = pending_token_path().ok()?;
    let s = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&s).ok()
}

pub fn clear_pending_tokens() -> Result<()> {
    let path = pending_token_path()?;
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

pub fn save_tokens(id: &AccountId, tokens: &Tokens) -> Result<()> {
    let path = account_token_path(id)?;
    let s = serde_json::to_string_pretty(tokens)?;
    write_private_atomic(&path, s.as_bytes())
}

pub fn clear_tokens(id: &AccountId) -> Result<()> {
    let path = account_token_path(id)?;
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

/// Synchronously deletes every per-account token file plus an unfinished
/// authentication. Used by the settings "danger zone" before restarting.
pub fn clear_all_tokens() -> Result<()> {
    if let Ok(dir) = accounts_dir() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) == Some("json") {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    clear_pending_tokens()?;
    Ok(())
}

/// Discover all accounts that already have a token file on disk.
/// Returns the parsed `(AccountId, Tokens)` pairs sorted by id.
pub fn list_persisted_accounts() -> Vec<(AccountId, Tokens)> {
    let Ok(dir) = accounts_dir() else {
        return Vec::new();
    };
    let mut out: Vec<(AccountId, Tokens)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(s) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(tokens) = serde_json::from_str::<Tokens>(&s) {
            out.push((AccountId(stem.to_string()), tokens));
        }
    }
    out.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));
    out
}

/// Writes credentials to `path` without ever exposing them.
///
/// The bytes go to a sibling temporary file created directly in `0600` — never
/// through the umask default, which would leave a refresh token world-readable
/// for the instant between `write` and a follow-up `chmod`. The final `rename`
/// then swaps the file in atomically, so a crash mid-write cannot leave a
/// truncated token file behind (the previous one stays intact).
fn write_private_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;

    let directory = path
        .parent()
        .context("credential path has no parent directory")?;
    let temporary = directory.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("credentials"),
        temporary_suffix()
    ));

    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    // The mode is set at creation, never by a follow-up `chmod`: a refresh
    // token must not exist under the umask default even for an instant.
    //
    // Windows has no equivalent here. The file inherits the ACL of the
    // per-user configuration directory, which keeps other *users* out but is
    // weaker than `0600` against anything running as this user. Tightening it
    // would mean building a DACL by hand; the tokens that matter most are the
    // IMAP/SMTP passwords, and those live in the OS credential store rather
    // than on disk on every platform.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }

    let write = (|| -> std::io::Result<()> {
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(error) = write {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("writing {}", temporary.display()));
    }

    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("replacing {}", path.display()));
    }
    Ok(())
}

/// Distinguishes the temporary files of two Aviary instances writing the same
/// account concurrently. Falls back to the pid when the OS entropy source is
/// unavailable — `create_new` still rejects a genuine collision.
fn temporary_suffix() -> String {
    let mut bytes = [0_u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        return std::process::id().to_string();
    }
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_files_from_before_shared_mailboxes_still_load_and_refresh_with_the_base_scope() {
        let legacy = r#"{
            "provider": "Microsoft",
            "access_token": "a",
            "refresh_token": "r",
            "expires_at": "2026-01-01T00:00:00Z",
            "client_id": "c",
            "client_secret": "",
            "tenant": "common",
            "imap_config": null
        }"#;
        let tokens: Tokens = serde_json::from_str(legacy).expect("legacy token file");
        assert!(tokens.shared_mailboxes.is_empty());
        assert_eq!(microsoft::effective_scope(&tokens.scope), microsoft::SCOPE);
        assert!(!microsoft::has_shared_scope(&tokens.scope));
        assert!(microsoft::has_shared_scope(microsoft::SHARED_SCOPE));
        assert!(!microsoft::has_shared_scope(microsoft::SCOPE));
    }

    #[test]
    fn a_refresh_keeps_the_shared_mailboxes_it_does_not_return() {
        let legacy = r#"{"provider":"Microsoft","access_token":"a","refresh_token":"r",
            "expires_at":"2026-01-01T00:00:00Z","client_id":"c","client_secret":"",
            "tenant":"common","imap_config":null}"#;
        let mut previous: Tokens = serde_json::from_str(legacy).unwrap();
        previous.shared_mailboxes.push(SharedMailbox {
            address: "equipe@example.com".into(),
            display_name: "Équipe".into(),
        });
        let mut refreshed: Tokens = serde_json::from_str(legacy).unwrap();
        refreshed.refresh_token = None;
        refreshed.carry_over_from(&previous);
        assert_eq!(refreshed.refresh_token, previous.refresh_token);
        assert_eq!(refreshed.shared_mailboxes, previous.shared_mailboxes);
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("aviary-auth-test-{name}-{}", temporary_suffix()));
        std::fs::create_dir_all(&dir).expect("scratch directory");
        dir
    }

    /// A refresh token must never exist on disk under the umask default, not
    /// even for the instant between `write` and a follow-up `chmod`.
    #[test]
    #[cfg(unix)]
    fn credentials_are_never_world_readable() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = scratch_dir("perms");
        let path = dir.join("account.json");
        write_private_atomic(&path, b"{\"refresh_token\":\"secret\"}").expect("write");

        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "unexpected mode {:o}", mode & 0o777);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rewriting_replaces_the_previous_content_and_leaves_no_temporary() {
        let dir = scratch_dir("replace");
        let path = dir.join("account.json");
        write_private_atomic(&path, b"first").expect("first write");
        write_private_atomic(&path, b"second").expect("second write");

        assert_eq!(std::fs::read_to_string(&path).expect("read"), "second");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("listing")
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| name != "account.json")
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files left behind: {leftovers:?}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
