//! Alerts for the owner, sent through the NAS bot (`NOTIFY_*`), for trouble the
//! users can't see or report:
//!
//! - **Out of memory:** the container's memory limit made the kernel kill a
//!   process (usually ffmpeg or yt-dlp on a big file). Read from the cgroup's
//!   `memory.events` every 30 s.
//! - **Unclean restart:** the previous run never shut down cleanly (crash,
//!   out of memory, the NAS lost power). Detected with a marker file that a
//!   clean shutdown removes. The bot can't report its own death, but it can
//!   report it on the next start.
//! - **yt-dlp looks broken:** several YouTube imports in a row failed with an
//!   error we don't recognise. That usually means YouTube changed something
//!   and yt-dlp needs updating.
//!
//! The decisions are pure functions; the tasks around them are thin.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use crate::{config::Config, storage::notify_owner};

/// cgroup v2 counters for this container (Docker gives each container its own
/// cgroup namespace, so this is the container's, not the host's).
const MEMORY_EVENTS: &str = "/sys/fs/cgroup/memory.events";
const OOM_CHECK_EVERY: Duration = Duration::from_secs(30);
/// Unknown yt-dlp failures in a row before alerting.
pub const YTDLP_FAILURES_TO_ALERT: u32 = 3;
const RUNNING_MARKER: &str = ".running";

// ---------- out of memory ----------

/// The `oom_kill` count from a cgroup v2 `memory.events` file: how many
/// processes the kernel killed for going over the memory limit.
pub fn parse_oom_kills(memory_events: &str) -> Option<u64> {
    memory_events.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        match (parts.next(), parts.next(), parts.next()) {
            (Some("oom_kill"), Some(n), None) => n.parse().ok(),
            _ => None,
        }
    })
}

/// New kills since the last check, if any. A smaller count (the counter was
/// reset) is not a kill.
pub fn new_oom_kills(before: u64, now: u64) -> Option<u64> {
    (now > before).then(|| now - before)
}

pub fn oom_text(kills: u64) -> String {
    let what = if kills == 1 {
        "a process".to_string()
    } else {
        format!("{kills} processes")
    };
    format!(
        "⚠️ Sound bot: the container ran out of memory and the system killed {what}. \
         Usually that's ffmpeg or yt-dlp on a big file: that job failed, but the bot \
         is still running. If it keeps happening, raise mem_limit in compose.yaml."
    )
}

/// Watch `memory.events` and alert on every new out-of-memory kill. Does
/// nothing (one log line) where the file doesn't exist, e.g. on a Mac.
pub fn spawn_oom_watch(cfg: Arc<Config>) {
    tokio::spawn(async move {
        let read = || async {
            let text = tokio::fs::read_to_string(MEMORY_EVENTS).await.ok()?;
            parse_oom_kills(&text)
        };
        let Some(mut seen) = read().await else {
            log::info!("no {MEMORY_EVENTS}: out-of-memory alerts are off");
            return;
        };
        if seen > 0 {
            log::warn!("{seen} out-of-memory kills already in this container");
        }
        let mut every = tokio::time::interval(OOM_CHECK_EVERY);
        loop {
            every.tick().await;
            let Some(now) = read().await else { continue };
            if let Some(kills) = new_oom_kills(seen, now) {
                log::error!("out of memory: {kills} process(es) killed");
                notify_owner(&cfg, &oom_text(kills)).await;
            }
            seen = now;
        }
    });
}

// ---------- unclean restart ----------

fn marker(data_dir: &Path) -> PathBuf {
    data_dir.join(RUNNING_MARKER)
}

/// Call at startup. Returns `true` when the previous run never called
/// [`mark_stopped`], i.e. it crashed, was killed, or lost power. Then leaves
/// a fresh marker for this run.
pub fn mark_running(data_dir: &Path) -> std::io::Result<bool> {
    let path = marker(data_dir);
    let unclean = path.exists();
    std::fs::write(&path, b"running\n")?;
    Ok(unclean)
}

/// Call after a clean shutdown.
pub fn mark_stopped(data_dir: &Path) {
    if let Err(e) = std::fs::remove_file(marker(data_dir)) {
        log::warn!("could not remove the running marker: {e}");
    }
}

pub const UNCLEAN_RESTART_TEXT: &str = "⚠️ Sound bot restarted after an unclean stop: it \
    crashed, ran out of memory, or the NAS lost power. It's running again. The previous \
    run's last log lines are in `docker logs` on the NAS.";

// ---------- yt-dlp failures ----------

/// Counts unrecognised yt-dlp failures in a row. Cheap to clone (shared).
#[derive(Clone, Default)]
pub struct YtdlpStreak(Arc<AtomicU32>);

impl YtdlpStreak {
    /// A YouTube import worked: yt-dlp is fine.
    pub fn ok(&self) {
        self.0.store(0, Ordering::Relaxed);
    }

    /// An unrecognised yt-dlp failure. Returns `true` exactly once per streak:
    /// on the failure that reaches [`YTDLP_FAILURES_TO_ALERT`].
    pub fn failed(&self) -> bool {
        let now = self.0.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        now == YTDLP_FAILURES_TO_ALERT
    }
}

pub fn ytdlp_text(failures: u32) -> String {
    format!(
        "⚠️ Sound bot: the last {failures} YouTube imports failed with an error I don't \
         recognise. yt-dlp is probably outdated. The daily update check opens a PR when a \
         new version is out; merge it to deploy the fix."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVENTS: &str = "low 0\nhigh 0\nmax 12\noom 2\noom_kill 3\noom_group_kill 0\n";

    #[test]
    fn reads_the_oom_kill_counter() {
        assert_eq!(parse_oom_kills(EVENTS), Some(3));
        assert_eq!(parse_oom_kills("oom_kill 0\n"), Some(0));
    }

    #[test]
    fn oom_kill_is_not_oom_or_oom_group_kill() {
        assert_eq!(parse_oom_kills("oom 5\noom_group_kill 7\n"), None);
    }

    #[test]
    fn a_missing_or_garbled_counter_is_none() {
        for text in [
            "",
            "low 0\n",
            "oom_kill\n",
            "oom_kill lots\n",
            "oom_kill 1 2\n",
            "oom_kill -1\n",
        ] {
            assert_eq!(parse_oom_kills(text), None, "{text:?}");
        }
    }

    #[test]
    fn tolerates_extra_spacing() {
        assert_eq!(parse_oom_kills("  oom_kill   4  \r\n"), Some(4));
    }

    #[test]
    fn only_an_increase_is_a_new_kill() {
        assert_eq!(new_oom_kills(0, 0), None);
        assert_eq!(new_oom_kills(3, 3), None);
        assert_eq!(new_oom_kills(3, 4), Some(1));
        assert_eq!(new_oom_kills(0, 5), Some(5));
        assert_eq!(new_oom_kills(5, 0), None, "a reset counter is not a kill");
        assert_eq!(new_oom_kills(u64::MAX - 1, u64::MAX), Some(1));
    }

    #[test]
    fn oom_text_counts_processes() {
        assert!(oom_text(1).contains("killed a process."), "{}", oom_text(1));
        assert!(
            oom_text(3).contains("killed 3 processes."),
            "{}",
            oom_text(3)
        );
        assert!(oom_text(1).contains("mem_limit"));
    }

    #[test]
    fn first_start_is_clean_then_a_crash_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!mark_running(dir.path()).unwrap(), "first start ever");
        // No mark_stopped: the process died.
        assert!(mark_running(dir.path()).unwrap(), "unclean");
        assert!(
            dir.path().join(RUNNING_MARKER).exists(),
            "marked for this run"
        );
    }

    #[test]
    fn a_clean_stop_means_a_clean_next_start() {
        let dir = tempfile::tempdir().unwrap();
        mark_running(dir.path()).unwrap();
        mark_stopped(dir.path());
        assert!(!dir.path().join(RUNNING_MARKER).exists());
        assert!(!mark_running(dir.path()).unwrap());
    }

    #[test]
    fn stopping_twice_or_without_a_marker_is_harmless() {
        let dir = tempfile::tempdir().unwrap();
        mark_stopped(dir.path());
        mark_running(dir.path()).unwrap();
        mark_stopped(dir.path());
        mark_stopped(dir.path());
        assert!(!mark_running(dir.path()).unwrap());
    }

    #[test]
    fn marking_fails_loudly_when_the_data_dir_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(mark_running(&dir.path().join("nope")).is_err());
    }

    #[test]
    fn ytdlp_alerts_once_on_the_third_failure_in_a_row() {
        let s = YtdlpStreak::default();
        assert!(!s.failed());
        assert!(!s.failed());
        assert!(s.failed(), "third in a row");
        assert!(!s.failed(), "no repeat while it stays broken");
        assert!(!s.failed());
    }

    #[test]
    fn a_working_import_resets_the_ytdlp_streak() {
        let s = YtdlpStreak::default();
        s.failed();
        s.failed();
        s.ok();
        assert!(!s.failed());
        assert!(!s.failed());
        assert!(s.failed(), "a fresh streak alerts again");
    }

    #[test]
    fn clones_share_the_streak() {
        let a = YtdlpStreak::default();
        let b = a.clone();
        a.failed();
        b.failed();
        assert!(a.failed());
    }

    #[test]
    fn ytdlp_text_names_the_count_and_the_fix() {
        let t = ytdlp_text(3);
        assert!(t.contains("last 3 YouTube imports"), "{t}");
        assert!(t.contains("yt-dlp"), "{t}");
    }
}
