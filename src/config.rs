//! Settings read from environment variables (and `.env` in development).
//!
//! Everything lives in one plain struct that gets cloned into handlers.
//! `Clone` is cheap here: a few strings and numbers.

use std::path::PathBuf;

use anyhow::{Context, Result};
use teloxide::types::{ChatId, UserId};

#[derive(Clone, Debug)]
pub struct Config {
    /// Folder holding `sounds.db` and `originals/`. One Docker volume on the NAS.
    pub data_dir: PathBuf,
    /// Refuse new sounds once stored originals would exceed this many bytes.
    pub storage_limit_bytes: u64,
    /// Send one warning when usage crosses this many bytes.
    pub storage_warn_bytes: u64,
    /// Optional second bot (the NAS bot) used to ping the owner's phone.
    pub notify: Option<Notify>,
    /// Optional admin who can rename/delete any sound.
    pub admin_id: Option<UserId>,
    /// Longest clip we accept, in seconds.
    pub max_clip_seconds: u32,
}

#[derive(Clone, Debug)]
pub struct Notify {
    pub bot_token: String,
    pub chat_id: ChatId,
}

const MB: u64 = 1024 * 1024;

impl Config {
    pub fn from_env() -> Result<Self> {
        let limit_mb: u64 = parse_or("STORAGE_LIMIT_MB", 1024)?;
        let warn_mb: u64 = parse_or("STORAGE_WARN_MB", 800)?;

        // Both NAS-bot variables must be set for notifications to be on.
        let notify = match (non_empty("NOTIFY_BOT_TOKEN"), non_empty("NOTIFY_CHAT_ID")) {
            (Some(bot_token), Some(chat)) => Some(Notify {
                bot_token,
                chat_id: ChatId(chat.parse().context("NOTIFY_CHAT_ID must be a number")?),
            }),
            _ => None,
        };

        let admin_id = non_empty("ADMIN_ID")
            .map(|s| s.parse().map(UserId).context("ADMIN_ID must be a number"))
            .transpose()?; // Option<Result<T>> -> Result<Option<T>>

        Ok(Config {
            data_dir: non_empty("DATA_DIR").unwrap_or_else(|| "./data".into()).into(),
            storage_limit_bytes: limit_mb * MB,
            storage_warn_bytes: warn_mb * MB,
            notify,
            admin_id,
            max_clip_seconds: parse_or("MAX_CLIP_SECONDS", 120)?,
        })
    }

    pub fn originals_dir(&self) -> PathBuf {
        self.data_dir.join("originals")
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("sounds.db")
    }
}

/// An env var, treating "set but empty" the same as "not set".
fn non_empty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// Parse an env var into any `FromStr` type, or fall back to a default.
fn parse_or<T>(key: &str, default: T) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match non_empty(key) {
        Some(v) => v.trim().parse().with_context(|| format!("{key} is not valid: {v:?}")),
        None => Ok(default),
    }
}
