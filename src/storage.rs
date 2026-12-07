//! Storage budget for the original audio files kept on the NAS.
//!
//! The DB knows the size of every stored original, so "used" is a SUM query.
//! The budget math is pure functions (easy to test); `notify_owner` sends the
//! warning through the separate NAS bot.

use teloxide::{Bot, prelude::Requester};

use crate::config::Config;

/// Would adding `incoming` bytes go over the limit?
pub fn fits(used: u64, incoming: u64, limit: u64) -> bool {
    // Overflow means "far too big", never "fits" (saturating would clamp to the limit).
    used.checked_add(incoming)
        .is_some_and(|total| total <= limit)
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
    fn fits_with_zero_sizes() {
        assert!(fits(0, 0, 1000));
        assert!(fits(0, 0, 0), "nothing added to nothing fits in nothing");
        assert!(
            fits(1000, 0, 1000),
            "adding zero bytes at the limit is fine"
        );
        assert!(fits(0, 1000, 1000));
        assert!(!fits(0, 1001, 1000));
    }

    #[test]
    fn fits_with_a_zero_limit_accepts_only_empty_files() {
        assert!(!fits(0, 1, 0));
        assert!(!fits(1, 0, 0), "already over a limit of 0");
    }

    #[test]
    fn fits_when_already_over_the_limit_rejects_anything_nonzero() {
        assert!(!fits(1500, 1, 1000));
        assert!(!fits(1500, 0, 1000), "used alone already exceeds the limit");
    }

    #[test]
    fn fits_does_not_overflow_at_the_extremes() {
        assert!(!fits(u64::MAX, u64::MAX, u64::MAX - 1));
        assert!(fits(u64::MAX - 1, 1, u64::MAX));
        assert!(fits(u64::MAX, 0, u64::MAX));
        assert!(
            !fits(1, u64::MAX, u64::MAX),
            "1 + MAX overflows, so it cannot fit even under a limit of MAX"
        );
    }

    #[test]
    fn warns_only_when_crossing() {
        assert!(crossed_warning(799, 800, 800));
        assert!(crossed_warning(100, 950, 800));
        assert!(!crossed_warning(800, 900, 800), "already above: no repeat");
        assert!(!crossed_warning(100, 799, 800));
    }

    #[test]
    fn warning_threshold_of_zero_never_fires() {
        // Nothing is below 0, so a warn level of 0 effectively disables warnings.
        assert!(!crossed_warning(0, 0, 0));
        assert!(!crossed_warning(0, 1000, 0));
    }

    #[test]
    fn no_change_in_usage_never_warns() {
        assert!(!crossed_warning(0, 0, 800));
        assert!(!crossed_warning(799, 799, 800));
        assert!(!crossed_warning(800, 800, 800));
        assert!(!crossed_warning(900, 900, 800));
    }

    #[test]
    fn decreasing_usage_never_warns() {
        assert!(
            !crossed_warning(900, 100, 800),
            "falling back below is not a crossing"
        );
        assert!(!crossed_warning(800, 799, 800));
        assert!(!crossed_warning(900, 850, 800));
    }

    #[test]
    fn warning_fires_when_landing_exactly_on_the_threshold() {
        assert!(crossed_warning(0, 800, 800));
        assert!(!crossed_warning(0, 799, 800));
    }

    #[test]
    fn warning_fires_again_after_dropping_below_and_crossing_anew() {
        assert!(crossed_warning(700, 900, 800));
        assert!(!crossed_warning(900, 950, 800));
        // Files deleted, then new uploads: that is a fresh crossing.
        assert!(crossed_warning(700, 810, 800));
    }

    #[test]
    fn warning_with_extreme_values() {
        assert!(crossed_warning(0, u64::MAX, u64::MAX));
        assert!(crossed_warning(u64::MAX - 1, u64::MAX, u64::MAX));
        assert!(!crossed_warning(u64::MAX, u64::MAX, u64::MAX));
    }

    #[test]
    fn formats_megabytes() {
        assert_eq!(mb(1024 * 1024 * 3 / 2), "1.5 MB");
    }

    #[test]
    fn mb_of_zero_and_tiny_sizes() {
        assert_eq!(mb(0), "0.0 MB");
        assert_eq!(mb(1), "0.0 MB");
        assert_eq!(mb(1024), "0.0 MB");
    }

    #[test]
    fn mb_rounds_to_one_decimal() {
        // 0.05 MB = 52428.8 bytes: below rounds down, above rounds up.
        assert_eq!(mb(52_428), "0.0 MB");
        assert_eq!(mb(52_429), "0.1 MB");
        assert_eq!(mb(1024 * 1024), "1.0 MB");
        assert_eq!(mb(1024 * 1024 - 1), "1.0 MB");
    }

    #[test]
    fn mb_of_large_sizes_uses_binary_megabytes() {
        assert_eq!(mb(1024 * 1024 * 1024), "1024.0 MB");
        assert_eq!(mb(10 * 1024 * 1024 * 1024), "10240.0 MB");
        assert_eq!(mb(u64::MAX), "17592186044416.0 MB");
    }
}
