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
    /// Longest clip we accept, in seconds (default 20: plenty for a meme, keeps storage small).
    pub max_clip_seconds: u32,
    /// How many downloads/conversions run at once; the rest wait in a queue.
    pub max_jobs: usize,
    /// The `yt-dlp` program used for YouTube imports (`YTDLP_PATH`, default: found on PATH).
    pub ytdlp_path: PathBuf,
    /// Scratch space for jobs (`WORK_DIR`, default `DATA_DIR/tmp`). Production
    /// points it at a RAM disk (tmpfs, see compose.yaml) so downloads and
    /// conversions never touch the NAS's disk; only the finished original is
    /// written there. See [`Config::work_dir`].
    work_dir: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct Notify {
    pub bot_token: String,
    pub chat_id: ChatId,
}

const MB: u64 = 1024 * 1024;

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Build the config from any key -> value lookup. `from_env` passes the real
    /// environment; tests pass a fake one, since env vars are shared by the
    /// whole process and tests run in parallel.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let limit_mb: u64 = parse_or(&get, "STORAGE_LIMIT_MB", 1024)?;
        let warn_mb: u64 = parse_or(&get, "STORAGE_WARN_MB", 800)?;

        // Both NAS-bot variables must be set for notifications to be on.
        let notify = match (
            non_empty(&get, "NOTIFY_BOT_TOKEN"),
            non_empty(&get, "NOTIFY_CHAT_ID"),
        ) {
            (Some(bot_token), Some(chat)) => Some(Notify {
                bot_token,
                chat_id: ChatId(
                    chat.trim()
                        .parse()
                        .context("NOTIFY_CHAT_ID must be a number")?,
                ),
            }),
            _ => None,
        };

        let admin_id = non_empty(&get, "ADMIN_ID")
            .map(|s| {
                s.trim()
                    .parse()
                    .map(UserId)
                    .context("ADMIN_ID must be a number")
            })
            .transpose()?; // Option<Result<T>> -> Result<Option<T>>

        Ok(Config {
            data_dir: non_empty(&get, "DATA_DIR")
                .unwrap_or_else(|| "./data".into())
                .into(),
            storage_limit_bytes: mb_to_bytes("STORAGE_LIMIT_MB", limit_mb)?,
            storage_warn_bytes: mb_to_bytes("STORAGE_WARN_MB", warn_mb)?,
            notify,
            admin_id,
            max_clip_seconds: parse_or(&get, "MAX_CLIP_SECONDS", 20)?,
            max_jobs: parse_or(&get, "MAX_JOBS", 2)?.max(1),
            ytdlp_path: non_empty(&get, "YTDLP_PATH")
                .unwrap_or_else(|| "yt-dlp".into())
                .into(),
            work_dir: non_empty(&get, "WORK_DIR").map(PathBuf::from),
        })
    }

    pub fn originals_dir(&self) -> PathBuf {
        self.data_dir.join("originals")
    }

    /// New sounds waiting for their owner to say "keep" or "discard" (see offer.rs).
    pub fn pending_dir(&self) -> PathBuf {
        self.data_dir.join("pending")
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("sounds.db")
    }

    /// Scratch space for jobs: `WORK_DIR`, or `DATA_DIR/tmp`. Files leave it
    /// with [`crate::jobs::move_file`], which also works across filesystems.
    pub fn work_dir(&self) -> PathBuf {
        self.work_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("tmp"))
    }

    /// May `user` rename/delete a sound added by `added_by`? Owner or admin only.
    pub fn can_manage(&self, added_by: i64, user: UserId) -> bool {
        added_by as u64 == user.0 || self.admin_id == Some(user)
    }
}

/// A setting, treating "set but empty" the same as "not set".
fn non_empty(get: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    get(key).filter(|v| !v.trim().is_empty())
}

/// Parse a setting into any `FromStr` type, or fall back to a default.
fn parse_or<T>(get: &impl Fn(&str) -> Option<String>, key: &str, default: T) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match non_empty(get, key) {
        Some(v) => v
            .trim()
            .parse()
            .with_context(|| format!("{key} is not valid: {v:?}")),
        None => Ok(default),
    }
}

/// Megabytes to bytes without silently overflowing on absurd values.
fn mb_to_bytes(key: &str, mb: u64) -> Result<u64> {
    mb.checked_mul(MB)
        .with_context(|| format!("{key} is too large: {mb}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(admin: Option<u64>) -> Config {
        Config {
            data_dir: "./data".into(),
            storage_limit_bytes: 0,
            storage_warn_bytes: 0,
            notify: None,
            admin_id: admin.map(UserId),
            max_clip_seconds: 120,
            max_jobs: 2,
            ytdlp_path: "yt-dlp".into(),
            work_dir: None,
        }
    }

    /// A fake environment made of the given pairs.
    fn load(pairs: &[(&str, &str)]) -> Result<Config> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(move |k| map.get(k).cloned())
    }

    fn err(pairs: &[(&str, &str)]) -> String {
        format!("{:#}", load(pairs).unwrap_err())
    }

    // ---- can_manage ----

    #[test]
    fn only_owner_or_admin_can_manage() {
        assert!(cfg(None).can_manage(7, UserId(7)), "owner");
        assert!(!cfg(None).can_manage(7, UserId(8)), "someone else");
        assert!(cfg(Some(1)).can_manage(7, UserId(1)), "admin");
        assert!(!cfg(Some(1)).can_manage(7, UserId(8)));
    }

    #[test]
    fn admin_who_is_also_the_owner_can_manage() {
        assert!(cfg(Some(7)).can_manage(7, UserId(7)));
    }

    #[test]
    fn without_an_admin_nobody_gets_special_rights() {
        // None must not accidentally equal any user id (e.g. 0).
        assert!(!cfg(None).can_manage(7, UserId(0)));
        assert!(!cfg(None).can_manage(7, UserId(u64::MAX)));
    }

    #[test]
    fn admin_rights_do_not_leak_to_other_users() {
        let c = cfg(Some(1));
        assert!(!c.can_manage(7, UserId(2)));
        assert!(!c.can_manage(7, UserId(0)));
        assert!(c.can_manage(1, UserId(1)));
    }

    #[test]
    fn can_manage_with_large_telegram_ids() {
        // Telegram ids can exceed 32 bits.
        let big = 7_000_000_000_i64;
        assert!(cfg(None).can_manage(big, UserId(big as u64)));
        assert!(!cfg(None).can_manage(big, UserId(big as u64 + 1)));
        assert!(cfg(Some(big as u64)).can_manage(1, UserId(big as u64)));
    }

    #[test]
    fn user_zero_owning_a_sound_can_manage_it() {
        assert!(cfg(None).can_manage(0, UserId(0)));
    }

    // ---- defaults ----

    #[test]
    fn defaults_when_nothing_is_set() {
        let c = load(&[]).unwrap();
        assert_eq!(c.data_dir, PathBuf::from("./data"));
        assert_eq!(c.storage_limit_bytes, 1024 * MB);
        assert_eq!(c.storage_warn_bytes, 800 * MB);
        assert!(c.notify.is_none());
        assert_eq!(c.admin_id, None);
        assert_eq!(c.max_clip_seconds, 20);
        assert_eq!(c.max_jobs, 2);
        assert_eq!(c.ytdlp_path, PathBuf::from("yt-dlp"));
    }

    #[test]
    fn empty_and_blank_values_count_as_unset() {
        let c = load(&[
            ("STORAGE_LIMIT_MB", ""),
            ("STORAGE_WARN_MB", "   "),
            ("DATA_DIR", ""),
            ("ADMIN_ID", " \t"),
            ("MAX_CLIP_SECONDS", ""),
            ("MAX_JOBS", "\n"),
            ("YTDLP_PATH", " "),
            ("NOTIFY_BOT_TOKEN", ""),
            ("NOTIFY_CHAT_ID", ""),
        ])
        .unwrap();
        assert_eq!(c.storage_limit_bytes, 1024 * MB);
        assert_eq!(c.storage_warn_bytes, 800 * MB);
        assert_eq!(c.data_dir, PathBuf::from("./data"));
        assert_eq!(c.admin_id, None);
        assert_eq!(c.max_clip_seconds, 20);
        assert_eq!(c.max_jobs, 2);
        assert_eq!(c.ytdlp_path, PathBuf::from("yt-dlp"));
        assert!(c.notify.is_none());
    }

    #[test]
    fn all_values_can_be_overridden() {
        let c = load(&[
            ("DATA_DIR", "/mnt/nas/sounds"),
            ("STORAGE_LIMIT_MB", "10"),
            ("STORAGE_WARN_MB", "5"),
            ("ADMIN_ID", "99"),
            ("MAX_CLIP_SECONDS", "30"),
            ("MAX_JOBS", "6"),
            ("YTDLP_PATH", "/opt/bin/yt-dlp"),
            ("NOTIFY_BOT_TOKEN", "123:abc"),
            ("NOTIFY_CHAT_ID", "555"),
        ])
        .unwrap();
        assert_eq!(c.data_dir, PathBuf::from("/mnt/nas/sounds"));
        assert_eq!(c.storage_limit_bytes, 10 * MB);
        assert_eq!(c.storage_warn_bytes, 5 * MB);
        assert_eq!(c.admin_id, Some(UserId(99)));
        assert_eq!(c.max_clip_seconds, 30);
        assert_eq!(c.max_jobs, 6);
        assert_eq!(c.ytdlp_path, PathBuf::from("/opt/bin/yt-dlp"));
        let n = c.notify.unwrap();
        assert_eq!(n.bot_token, "123:abc");
        assert_eq!(n.chat_id, ChatId(555));
    }

    #[test]
    fn unrelated_variables_are_ignored() {
        assert!(load(&[("PATH", "/bin"), ("MAX_JOB", "5")]).is_ok());
    }

    // ---- numbers ----

    #[test]
    fn numbers_are_trimmed() {
        let c = load(&[("STORAGE_LIMIT_MB", " 20 "), ("MAX_JOBS", "\t3\n")]).unwrap();
        assert_eq!(c.storage_limit_bytes, 20 * MB);
        assert_eq!(c.max_jobs, 3);
    }

    #[test]
    fn invalid_numbers_are_errors_that_name_the_variable() {
        for (key, bad) in [
            ("STORAGE_LIMIT_MB", "lots"),
            ("STORAGE_LIMIT_MB", "1.5"),
            ("STORAGE_LIMIT_MB", "-1"),
            ("STORAGE_LIMIT_MB", "1e3"),
            ("STORAGE_LIMIT_MB", "10MB"),
            ("STORAGE_LIMIT_MB", "1 0"),
            ("STORAGE_WARN_MB", "abc"),
            ("MAX_CLIP_SECONDS", "two minutes"),
            ("MAX_CLIP_SECONDS", "-5"),
            ("MAX_CLIP_SECONDS", "4294967296"), // u32 overflow
            ("MAX_JOBS", "-1"),
            ("MAX_JOBS", "many"),
            ("ADMIN_ID", "@someone"),
            ("ADMIN_ID", "-5"),
            ("ADMIN_ID", "1.0"),
        ] {
            let e = err(&[(key, bad)]);
            assert!(e.contains(key), "{key}={bad:?} -> {e}");
        }
    }

    #[test]
    fn invalid_number_error_shows_the_bad_value() {
        assert!(err(&[("MAX_JOBS", "many")]).contains("many"));
    }

    #[test]
    fn plus_sign_is_accepted_by_integer_parsing() {
        assert_eq!(load(&[("MAX_JOBS", "+4")]).unwrap().max_jobs, 4);
    }

    #[test]
    fn absurdly_large_megabyte_values_error_instead_of_overflowing() {
        // 2^64 - 1 MB doesn't fit in bytes; this used to panic (debug) or wrap (release).
        let max = u64::MAX.to_string();
        assert!(err(&[("STORAGE_LIMIT_MB", &max)]).contains("STORAGE_LIMIT_MB"));
        assert!(err(&[("STORAGE_WARN_MB", &max)]).contains("STORAGE_WARN_MB"));
        let too_big = (u64::MAX / MB + 1).to_string();
        assert!(load(&[("STORAGE_LIMIT_MB", &too_big)]).is_err());
        let just_fits = (u64::MAX / MB).to_string();
        assert_eq!(
            load(&[("STORAGE_LIMIT_MB", &just_fits)])
                .unwrap()
                .storage_limit_bytes,
            (u64::MAX / MB) * MB
        );
    }

    #[test]
    fn zero_megabyte_limits_are_accepted() {
        let c = load(&[("STORAGE_LIMIT_MB", "0"), ("STORAGE_WARN_MB", "0")]).unwrap();
        assert_eq!(c.storage_limit_bytes, 0);
        assert_eq!(c.storage_warn_bytes, 0);
    }

    #[test]
    fn warn_above_limit_is_not_rejected() {
        // Odd, but harmless: the warning simply never fires before the limit blocks uploads.
        let c = load(&[("STORAGE_LIMIT_MB", "10"), ("STORAGE_WARN_MB", "20")]).unwrap();
        assert!(c.storage_warn_bytes > c.storage_limit_bytes);
    }

    #[test]
    fn a_bad_value_fails_even_when_everything_else_is_fine() {
        assert!(
            load(&[
                ("STORAGE_LIMIT_MB", "10"),
                ("MAX_JOBS", "x"),
                ("ADMIN_ID", "1")
            ])
            .is_err()
        );
    }

    // ---- MAX_JOBS ----

    #[test]
    fn zero_jobs_becomes_one_so_the_queue_can_make_progress() {
        assert_eq!(load(&[("MAX_JOBS", "0")]).unwrap().max_jobs, 1);
    }

    #[test]
    fn one_and_large_job_counts_are_kept() {
        assert_eq!(load(&[("MAX_JOBS", "1")]).unwrap().max_jobs, 1);
        assert_eq!(load(&[("MAX_JOBS", "64")]).unwrap().max_jobs, 64);
    }

    // ---- ADMIN_ID ----

    #[test]
    fn admin_id_is_parsed_and_trimmed() {
        assert_eq!(
            load(&[("ADMIN_ID", "123456789")]).unwrap().admin_id,
            Some(UserId(123456789))
        );
        assert_eq!(
            load(&[("ADMIN_ID", " 42 ")]).unwrap().admin_id,
            Some(UserId(42))
        );
    }

    #[test]
    fn admin_id_beyond_32_bits_is_fine() {
        assert_eq!(
            load(&[("ADMIN_ID", "7000000000")]).unwrap().admin_id,
            Some(UserId(7_000_000_000))
        );
    }

    #[test]
    fn admin_id_overflow_is_an_error() {
        assert!(load(&[("ADMIN_ID", "18446744073709551616")]).is_err());
    }

    #[test]
    fn loaded_admin_can_manage_other_peoples_sounds() {
        let c = load(&[("ADMIN_ID", "5")]).unwrap();
        assert!(c.can_manage(7, UserId(5)));
        assert!(!c.can_manage(7, UserId(6)));
    }

    // ---- NOTIFY ----

    #[test]
    fn notify_needs_both_variables() {
        assert!(load(&[("NOTIFY_BOT_TOKEN", "t")]).unwrap().notify.is_none());
        assert!(load(&[("NOTIFY_CHAT_ID", "1")]).unwrap().notify.is_none());
        assert!(
            load(&[("NOTIFY_BOT_TOKEN", "t"), ("NOTIFY_CHAT_ID", "")])
                .unwrap()
                .notify
                .is_none()
        );
        assert!(
            load(&[("NOTIFY_BOT_TOKEN", " "), ("NOTIFY_CHAT_ID", "1")])
                .unwrap()
                .notify
                .is_none()
        );
        assert!(
            load(&[("NOTIFY_BOT_TOKEN", "t"), ("NOTIFY_CHAT_ID", "1")])
                .unwrap()
                .notify
                .is_some()
        );
    }

    #[test]
    fn notify_chat_id_must_be_a_number_when_both_are_set() {
        let e = err(&[("NOTIFY_BOT_TOKEN", "t"), ("NOTIFY_CHAT_ID", "@me")]);
        assert!(e.contains("NOTIFY_CHAT_ID"), "{e}");
        assert!(load(&[("NOTIFY_BOT_TOKEN", "t"), ("NOTIFY_CHAT_ID", "1.5")]).is_err());
    }

    #[test]
    fn notify_chat_id_may_be_negative_for_groups_and_is_trimmed() {
        let c = load(&[
            ("NOTIFY_BOT_TOKEN", "t"),
            ("NOTIFY_CHAT_ID", " -1001234567890 "),
        ])
        .unwrap();
        assert_eq!(c.notify.unwrap().chat_id, ChatId(-1001234567890));
    }

    #[test]
    fn a_bad_chat_id_is_ignored_when_the_token_is_missing() {
        // Notifications are off anyway, so there's nothing to validate.
        assert!(
            load(&[("NOTIFY_CHAT_ID", "garbage")])
                .unwrap()
                .notify
                .is_none()
        );
    }

    // ---- DATA_DIR and derived paths ----

    #[test]
    fn data_dir_is_taken_verbatim() {
        assert_eq!(
            load(&[("DATA_DIR", "relative/dir")]).unwrap().data_dir,
            PathBuf::from("relative/dir")
        );
        assert_eq!(
            load(&[("DATA_DIR", "/with space/ñ")]).unwrap().data_dir,
            PathBuf::from("/with space/ñ")
        );
    }

    #[test]
    fn derived_paths_live_inside_the_data_dir() {
        let c = load(&[("DATA_DIR", "/d")]).unwrap();
        assert_eq!(c.originals_dir(), PathBuf::from("/d/originals"));
        assert_eq!(c.database_path(), PathBuf::from("/d/sounds.db"));
        assert_eq!(c.work_dir(), PathBuf::from("/d/tmp"));
    }

    #[test]
    fn derived_paths_handle_a_trailing_slash() {
        let c = load(&[("DATA_DIR", "/d/")]).unwrap();
        assert_eq!(c.originals_dir(), PathBuf::from("/d/originals"));
        assert_eq!(c.work_dir().parent(), Some(c.data_dir.as_path()));
    }

    #[test]
    fn work_dir_can_live_elsewhere() {
        let c = load(&[("DATA_DIR", "/d"), ("WORK_DIR", "/work")]).unwrap();
        assert_eq!(c.work_dir(), PathBuf::from("/work"));
        assert_eq!(
            c.originals_dir(),
            PathBuf::from("/d/originals"),
            "unchanged"
        );
        let blank = load(&[("DATA_DIR", "/d"), ("WORK_DIR", " ")]).unwrap();
        assert_eq!(
            blank.work_dir(),
            PathBuf::from("/d/tmp"),
            "blank means unset"
        );
    }
}
