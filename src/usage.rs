//! Usage events and what's built on them: the inline suggestions shown before
//! you type anything (your recent sounds, then the popular ones) and the
//! admin's `/stats`.
//!
//! Recording never fails the caller: a lost event is logged, never an error
//! the user sees. Every event is also logged at `info`, so `docker logs`
//! shows the same story.
//!
//! Functions take `now` (unix seconds) instead of reading the clock, so tests
//! can place events in time.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use sqlx::SqlitePool;

use crate::{db::Sound, storage, text::truncate_chars};

/// How many of your own recently sent sounds come first in inline mode.
pub const RECENT_FIRST: i64 = 10;
const DAY: i64 = 24 * 60 * 60;
/// Longest `detail` kept (a failure reason is short; this guards the DB).
const MAX_DETAIL_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Sent,
    Added,
    Failed,
    Refused,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Sent => "sent",
            Kind::Added => "added",
            Kind::Failed => "failed",
            Kind::Refused => "refused",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Event<'a> {
    pub kind: Kind,
    pub user: i64,
    pub sound: Option<i64>,
    pub ms: Option<i64>,
    pub detail: Option<&'a str>,
}

impl<'a> Event<'a> {
    pub fn new(kind: Kind, user: i64) -> Self {
        Event {
            kind,
            user,
            sound: None,
            ms: None,
            detail: None,
        }
    }
    pub fn sound(mut self, id: i64) -> Self {
        self.sound = Some(id);
        self
    }
    pub fn ms(mut self, ms: i64) -> Self {
        self.ms = Some(ms);
        self
    }
    pub fn detail(mut self, detail: &'a str) -> Self {
        self.detail = Some(detail);
        self
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Store one event (and log it). Errors are logged, never returned.
pub async fn record(pool: &SqlitePool, e: Event<'_>, at: i64) {
    let detail = e.detail.map(|d| truncate_chars(d, MAX_DETAIL_CHARS));
    log::info!(
        "event {} user={} sound={:?} ms={:?} detail={:?}",
        e.kind.as_str(),
        e.user,
        e.sound,
        e.ms,
        detail
    );
    let res = sqlx::query(
        "INSERT INTO events (at, kind, user_id, sound_id, ms, detail) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(at)
    .bind(e.kind.as_str())
    .bind(e.user)
    .bind(e.sound)
    .bind(e.ms)
    .bind(detail)
    .execute(pool)
    .await;
    if let Err(err) = res {
        log::warn!("could not record event: {err}");
    }
}

/// What inline mode shows before anything is typed, one page at a time:
/// 1. the sounds *you* sent most recently (up to [`RECENT_FIRST`]),
/// 2. then the most sent sounds by everyone,
/// 3. then the rest, newest first.
///
/// Sounds you sent long ago and deleted sounds drop to their natural place
/// (deleted ones vanish: this reads from `sounds`).
pub async fn suggestions(
    pool: &SqlitePool,
    user: i64,
    limit: i64,
    offset: i64,
) -> Result<Vec<Sound>> {
    Ok(sqlx::query_as(
        "WITH mine AS (
             SELECT sound_id, MAX(at) AS last FROM events
             WHERE kind = 'sent' AND user_id = ?
             GROUP BY sound_id ORDER BY last DESC, sound_id DESC LIMIT ?
         ),
         popular AS (
             SELECT sound_id, COUNT(*) AS n FROM events
             WHERE kind = 'sent' GROUP BY sound_id
         )
         SELECT s.* FROM sounds s
         LEFT JOIN mine m ON m.sound_id = s.id
         LEFT JOIN popular p ON p.sound_id = s.id
         ORDER BY (m.last IS NULL), m.last DESC, COALESCE(p.n, 0) DESC, s.id DESC
         LIMIT ? OFFSET ?",
    )
    .bind(user)
    .bind(RECENT_FIRST)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?)
}

/// Counts for one kind of event over the last day, week and all time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    pub day: i64,
    pub week: i64,
    pub all: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    pub sounds: i64,
    pub bytes: u64,
    /// Distinct people who added at least one sound that still exists.
    pub contributors: i64,
    pub added: Counts,
    pub sent: Counts,
    /// Distinct people who sent a sound in the last 7 days.
    pub senders_week: i64,
    /// Most sent sounds in the last 7 days: (id, title, sends).
    pub top_week: Vec<(i64, String, i64)>,
    pub failed_week: i64,
    /// Most common failure reasons in the last 7 days: (reason, count).
    pub failure_reasons: Vec<(String, i64)>,
    pub refused_week: i64,
    /// Average and slowest processing time of sounds added in the last 7 days.
    pub avg_ms_week: Option<f64>,
    pub max_ms_week: Option<i64>,
}

async fn counts(pool: &SqlitePool, kind: Kind, now: i64) -> Result<Counts> {
    let (day, week, all): (i64, i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(at > ?), 0), COALESCE(SUM(at > ?), 0), COUNT(*)
         FROM events WHERE kind = ?",
    )
    .bind(now - DAY)
    .bind(now - 7 * DAY)
    .bind(kind.as_str())
    .fetch_one(pool)
    .await?;
    Ok(Counts { day, week, all })
}

pub async fn stats(pool: &SqlitePool, now: i64) -> Result<Stats> {
    let week_ago = now - 7 * DAY;
    let (sounds, bytes, contributors): (i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(original_bytes), 0), COUNT(DISTINCT added_by) FROM sounds",
    )
    .fetch_one(pool)
    .await?;
    let senders_week: (i64,) =
        sqlx::query_as("SELECT COUNT(DISTINCT user_id) FROM events WHERE kind = 'sent' AND at > ?")
            .bind(week_ago)
            .fetch_one(pool)
            .await?;
    let top_week = sqlx::query_as(
        "SELECT s.id, s.title, COUNT(*) AS n FROM events e JOIN sounds s ON s.id = e.sound_id
         WHERE e.kind = 'sent' AND e.at > ?
         GROUP BY s.id ORDER BY n DESC, s.id DESC LIMIT 5",
    )
    .bind(week_ago)
    .fetch_all(pool)
    .await?;
    let failure_reasons = sqlx::query_as(
        "SELECT COALESCE(detail, '?'), COUNT(*) AS n FROM events
         WHERE kind = 'failed' AND at > ?
         GROUP BY detail ORDER BY n DESC, detail LIMIT 3",
    )
    .bind(week_ago)
    .fetch_all(pool)
    .await?;
    let (avg_ms_week, max_ms_week): (Option<f64>, Option<i64>) = sqlx::query_as(
        "SELECT AVG(ms), MAX(ms) FROM events WHERE kind = 'added' AND at > ? AND ms IS NOT NULL",
    )
    .bind(week_ago)
    .fetch_one(pool)
    .await?;
    Ok(Stats {
        sounds,
        bytes: bytes.max(0) as u64,
        contributors,
        added: counts(pool, Kind::Added, now).await?,
        sent: counts(pool, Kind::Sent, now).await?,
        senders_week: senders_week.0,
        top_week,
        failed_week: counts(pool, Kind::Failed, now).await?.week,
        failure_reasons,
        refused_week: counts(pool, Kind::Refused, now).await?.week,
        avg_ms_week,
        max_ms_week,
    })
}

fn seconds(ms: f64) -> String {
    format!("{:.1} s", ms / 1000.0)
}

/// The `/stats` message.
pub fn format_stats(s: &Stats, limit_bytes: u64) -> String {
    let mut out = format!(
        "📊 Usage\n\n\
         Sounds: {} ({} of {}), from {} people\n\
         Added: {} today · {} this week · {} in total\n\
         Sent: {} today · {} this week · {} in total\n\
         People sending this week: {}",
        s.sounds,
        storage::mb(s.bytes),
        storage::mb(limit_bytes),
        s.contributors,
        s.added.day,
        s.added.week,
        s.added.all,
        s.sent.day,
        s.sent.week,
        s.sent.all,
        s.senders_week,
    );
    if !s.top_week.is_empty() {
        out.push_str("\n\nTop this week:");
        for (i, (id, title, n)) in s.top_week.iter().enumerate() {
            out.push_str(&format!("\n{}. #{id} {title}: {n}", i + 1));
        }
    }
    if let (Some(avg), Some(max)) = (s.avg_ms_week, s.max_ms_week) {
        out.push_str(&format!(
            "\n\nProcessing this week: {} on average, {} slowest",
            seconds(avg),
            seconds(max as f64)
        ));
    }
    out.push_str(&format!(
        "\nFailed this week: {} · turned away: {}",
        s.failed_week, s.refused_week
    ));
    for (reason, n) in &s.failure_reasons {
        out.push_str(&format!("\n- {reason} ({n})"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::{self, NewSound, connect_memory},
        text::parse_labels,
    };

    const NOW: i64 = 1_800_000_000;
    const ME: i64 = 1;
    const YOU: i64 = 2;

    /// A DB with sounds titled `s1`, `s2`, ... (ids 1, 2, ... in that order).
    async fn with_sounds(n: usize) -> SqlitePool {
        let pool = connect_memory().await.unwrap();
        for i in 1..=n {
            let s = NewSound {
                labels: parse_labels(&format!("s{i}")).unwrap(),
                voice_file_id: format!("v{i}"),
                voice_unique_id: format!("vu{i}"),
                source_unique_id: format!("u{i}"),
                original_path: format!("originals/u{i}.mka"),
                original_bytes: 1000,
                duration_secs: 2.0,
                added_by: 42 + (i as i64 % 2),
            };
            db::insert(&pool, &s).await.unwrap();
        }
        pool
    }

    async fn send(pool: &SqlitePool, user: i64, sound: i64, at: i64) {
        record(pool, Event::new(Kind::Sent, user).sound(sound), at).await;
    }

    async fn suggested(pool: &SqlitePool, user: i64) -> Vec<String> {
        titles(suggestions(pool, user, 100, 0).await.unwrap())
    }

    fn titles(v: Vec<Sound>) -> Vec<String> {
        v.into_iter().map(|s| s.title).collect()
    }

    #[tokio::test]
    async fn with_no_history_suggestions_are_newest_first() {
        let pool = with_sounds(3).await;
        assert_eq!(suggested(&pool, ME).await, ["s3", "s2", "s1"]);
    }

    #[tokio::test]
    async fn your_most_recent_sends_come_first() {
        let pool = with_sounds(4).await;
        send(&pool, ME, 1, NOW - 10).await;
        send(&pool, ME, 2, NOW - 5).await;
        send(&pool, ME, 1, NOW - 1).await; // s1 again, now the most recent
        let got = suggested(&pool, ME).await;
        assert_eq!(&got[..2], ["s1", "s2"]);
    }

    #[tokio::test]
    async fn popular_sounds_follow_your_recent_ones() {
        let pool = with_sounds(5).await;
        send(&pool, ME, 1, NOW).await;
        // Everyone else: s3 three times, s2 twice, s4 once.
        for (sound, times) in [(3, 3), (2, 2), (4, 1)] {
            for t in 0..times {
                send(&pool, YOU, sound, NOW - 100 - t).await;
            }
        }
        assert_eq!(suggested(&pool, ME).await, ["s1", "s3", "s2", "s4", "s5"]);
    }

    #[tokio::test]
    async fn someone_elses_recent_sends_are_only_popularity_for_you() {
        let pool = with_sounds(3).await;
        send(&pool, YOU, 1, NOW).await;
        assert_eq!(suggested(&pool, YOU).await[0], "s1");
        // For me, s1 is popular (1 send) so it beats the unsent ones.
        assert_eq!(suggested(&pool, ME).await, ["s1", "s3", "s2"]);
    }

    #[tokio::test]
    async fn your_sends_count_toward_popularity_too() {
        let pool = with_sounds(3).await;
        send(&pool, ME, 2, NOW).await;
        assert_eq!(suggested(&pool, YOU).await[0], "s2");
    }

    #[tokio::test]
    async fn only_your_latest_recent_first_sounds_jump_the_queue() {
        let n = RECENT_FIRST as usize + 3;
        let pool = with_sounds(n + 2).await;
        // I sent s1..=sN, one after another: sN is the most recent.
        for i in 1..=n as i64 {
            send(&pool, ME, i, NOW - 1000 + i).await;
        }
        // s1 is also very popular with someone else.
        for t in 0..5 {
            send(&pool, YOU, 1, NOW - 5000 - t).await;
        }
        let got = suggested(&pool, ME).await;
        let recent: Vec<String> = (n - RECENT_FIRST as usize + 1..=n)
            .rev()
            .map(|i| format!("s{i}"))
            .collect();
        assert_eq!(got[..RECENT_FIRST as usize], recent[..]);
        assert_eq!(
            got[RECENT_FIRST as usize], "s1",
            "then the most popular of the rest"
        );
        assert_eq!(got.len(), n + 2, "every sound still shows up once");
    }

    #[tokio::test]
    async fn deleted_sounds_drop_out_of_suggestions() {
        let pool = with_sounds(3).await;
        send(&pool, ME, 2, NOW).await;
        db::delete(&pool, 2).await.unwrap();
        assert_eq!(suggested(&pool, ME).await, ["s3", "s1"]);
    }

    #[tokio::test]
    async fn suggestion_pages_cover_everything_once() {
        let pool = with_sounds(7).await;
        send(&pool, ME, 3, NOW).await;
        send(&pool, YOU, 5, NOW).await;
        let mut seen = Vec::new();
        for offset in (0..10).step_by(3) {
            seen.extend(titles(suggestions(&pool, ME, 3, offset).await.unwrap()));
        }
        assert_eq!(seen, suggested(&pool, ME).await);
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 7);
    }

    #[tokio::test]
    async fn suggestions_on_an_empty_library_are_empty() {
        let pool = with_sounds(0).await;
        assert!(suggested(&pool, ME).await.is_empty());
    }

    #[tokio::test]
    async fn record_stores_every_field_and_cuts_long_details() {
        let pool = with_sounds(1).await;
        let long = "x".repeat(MAX_DETAIL_CHARS + 50);
        let e = Event::new(Kind::Failed, ME).sound(1).ms(1234).detail(&long);
        record(&pool, e, NOW).await;
        let row: (i64, String, i64, Option<i64>, Option<i64>, Option<String>) =
            sqlx::query_as("SELECT at, kind, user_id, sound_id, ms, detail FROM events")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((row.0, row.1.as_str(), row.2), (NOW, "failed", ME));
        assert_eq!((row.3, row.4), (Some(1), Some(1234)));
        assert_eq!(row.5.unwrap().chars().count(), MAX_DETAIL_CHARS);
    }

    #[tokio::test]
    async fn record_keeps_missing_fields_empty() {
        let pool = with_sounds(0).await;
        record(&pool, Event::new(Kind::Refused, ME), NOW).await;
        let row: (Option<i64>, Option<i64>, Option<String>) =
            sqlx::query_as("SELECT sound_id, ms, detail FROM events")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row, (None, None, None));
    }

    #[tokio::test]
    async fn record_never_fails_the_caller() {
        let pool = with_sounds(0).await;
        pool.close().await;
        // A closed pool makes the insert fail: it must only log.
        record(&pool, Event::new(Kind::Sent, ME), NOW).await;
    }

    #[test]
    fn kinds_have_stable_names() {
        // These strings are stored in the DB: changing one loses history.
        let names: Vec<_> = [Kind::Sent, Kind::Added, Kind::Failed, Kind::Refused]
            .iter()
            .map(|k| k.as_str())
            .collect();
        assert_eq!(names, ["sent", "added", "failed", "refused"]);
    }

    #[tokio::test]
    async fn stats_of_an_empty_bot_are_zero() {
        let pool = with_sounds(0).await;
        let s = stats(&pool, NOW).await.unwrap();
        assert_eq!(s, Stats::default());
        let text = format_stats(&s, 1024 * 1024 * 1024);
        assert!(
            text.contains("Sounds: 0 (0.0 MB of 1024.0 MB), from 0 people"),
            "{text}"
        );
        assert!(!text.contains("Top this week"), "{text}");
        assert!(!text.contains("Processing"), "{text}");
    }

    #[tokio::test]
    async fn stats_count_by_day_week_and_all_time() {
        let pool = with_sounds(3).await;
        let hour = 60 * 60;
        send(&pool, ME, 1, NOW - hour).await; // today
        send(&pool, YOU, 1, NOW - 3 * DAY).await; // this week
        send(&pool, YOU, 2, NOW - 30 * DAY).await; // long ago
        record(
            &pool,
            Event::new(Kind::Added, ME).sound(3).ms(1000),
            NOW - hour,
        )
        .await;
        record(
            &pool,
            Event::new(Kind::Added, ME).sound(2).ms(3000),
            NOW - 2 * DAY,
        )
        .await;
        let s = stats(&pool, NOW).await.unwrap();
        assert_eq!(
            s.sent,
            Counts {
                day: 1,
                week: 2,
                all: 3
            }
        );
        assert_eq!(
            s.added,
            Counts {
                day: 1,
                week: 2,
                all: 2
            }
        );
        assert_eq!(s.senders_week, 2);
        assert_eq!((s.sounds, s.bytes, s.contributors), (3, 3000, 2));
        assert_eq!(s.avg_ms_week, Some(2000.0));
        assert_eq!(s.max_ms_week, Some(3000));
    }

    #[tokio::test]
    async fn top_sounds_are_this_weeks_most_sent_and_skip_deleted_ones() {
        let pool = with_sounds(7).await;
        for (sound, times) in [(1, 1), (2, 4), (3, 2), (4, 3), (5, 5), (6, 6), (7, 1)] {
            for t in 0..times {
                send(&pool, YOU, sound, NOW - 10 - t).await;
            }
        }
        send(&pool, YOU, 1, NOW - 30 * DAY).await; // too old to count
        db::delete(&pool, 6).await.unwrap();
        let s = stats(&pool, NOW).await.unwrap();
        let top: Vec<(i64, i64)> = s.top_week.iter().map(|(id, _, n)| (*id, *n)).collect();
        assert_eq!(top, [(5, 5), (2, 4), (4, 3), (3, 2), (7, 1)]);
    }

    #[tokio::test]
    async fn failures_are_counted_and_grouped_by_reason() {
        let pool = with_sounds(0).await;
        for reason in ["too long", "too long", "internal error", "too long"] {
            record(&pool, Event::new(Kind::Failed, ME).detail(reason), NOW - 10).await;
        }
        record(
            &pool,
            Event::new(Kind::Failed, ME).detail("old"),
            NOW - 8 * DAY,
        )
        .await;
        record(
            &pool,
            Event::new(Kind::Refused, ME).detail("limit"),
            NOW - 10,
        )
        .await;
        let s = stats(&pool, NOW).await.unwrap();
        assert_eq!(s.failed_week, 4);
        assert_eq!(s.refused_week, 1);
        assert_eq!(
            s.failure_reasons,
            [
                ("too long".to_string(), 3),
                ("internal error".to_string(), 1)
            ]
        );
        let text = format_stats(&s, 1);
        assert!(
            text.contains("Failed this week: 4 · turned away: 1"),
            "{text}"
        );
        assert!(text.contains("- too long (3)"), "{text}");
    }

    #[test]
    fn stats_message_lists_everything() {
        let s = Stats {
            sounds: 12,
            bytes: 3 * 1024 * 1024,
            contributors: 4,
            added: Counts {
                day: 1,
                week: 5,
                all: 12,
            },
            sent: Counts {
                day: 9,
                week: 40,
                all: 300,
            },
            senders_week: 6,
            top_week: vec![(3, "bruh".into(), 20), (8, "vine boom".into(), 7)],
            failed_week: 2,
            failure_reasons: vec![("too long".into(), 2)],
            refused_week: 3,
            avg_ms_week: Some(1534.0),
            max_ms_week: Some(4100),
        };
        let text = format_stats(&s, 1024 * 1024 * 1024);
        for line in [
            "Sounds: 12 (3.0 MB of 1024.0 MB), from 4 people",
            "Added: 1 today · 5 this week · 12 in total",
            "Sent: 9 today · 40 this week · 300 in total",
            "People sending this week: 6",
            "1. #3 bruh: 20",
            "2. #8 vine boom: 7",
            "Processing this week: 1.5 s on average, 4.1 s slowest",
            "Failed this week: 2 · turned away: 3",
            "- too long (2)",
        ] {
            assert!(text.contains(line), "missing {line:?} in:\n{text}");
        }
    }

    #[test]
    fn now_is_a_plausible_unix_time() {
        let t = now();
        assert!(t > 1_700_000_000 && t < 4_000_000_000, "{t}");
    }
}
