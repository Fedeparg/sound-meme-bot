//! Storage budget for the original audio files kept on the NAS.
//!
//! The DB knows the size of every stored original, so "used" is a SUM query.
//! The budget math is pure functions (easy to test); `notify_owner` sends the
//! warning through the separate NAS bot.

use teloxide::{Bot, prelude::Requester};

use crate::config::Config;

/// Would adding `incoming` bytes go over the limit?
pub fn fits(used: u64, incoming: u64, limit: u64) -> bool {
    used.saturating_add(incoming) <= limit
}

/// True exactly once: on the save that moves usage from below `warn` to at/above it.
/// No state to remember, so no repeated pings for every later upload.
pub fn crossed_warning(before: u64, after: u64, warn: u64) -> bool {
    before < warn && after >= warn
}

pub fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// Message the owner through the NAS bot. Never fails the caller: a broken
/// notification shouldn't break saving a sound, so errors are only logged.
pub async fn notify_owner(cfg: &Config, text: &str) {
    let Some(n) = &cfg.notify else {
        log::warn!("storage warning (no NAS bot configured): {text}");
        return;
    };
    if let Err(e) = Bot::new(&n.bot_token).send_message(n.chat_id, text).await {
        log::error!("could not send storage warning via NAS bot: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_up_to_the_limit() {
        assert!(fits(900, 100, 1000));
        assert!(!fits(900, 101, 1000));
        assert!(!fits(u64::MAX, 1, 1000), "no overflow panic");
    }

    #[test]
    fn warns_only_when_crossing() {
        assert!(crossed_warning(799, 800, 800));
        assert!(crossed_warning(100, 950, 800));
        assert!(!crossed_warning(800, 900, 800), "already above: no repeat");
        assert!(!crossed_warning(100, 799, 800));
    }

    #[test]
    fn formats_megabytes() {
        assert_eq!(mb(1024 * 1024 * 3 / 2), "1.5 MB");
    }
}
