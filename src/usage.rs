//! Usage events and what's built on them: the inline suggestions shown before
//! you type anything (your 5 recent sounds, then 5 popular ones, refreshed by
//! an hourly batch job) and the admin's `/stats`.
//!
//! Recording never fails the caller: a lost event is logged, never an error
//! the user sees. Every event is also logged at `info`, so `docker logs`
//! shows the same story.
//!
//! Functions take `now` (unix seconds) instead of reading the clock, so tests
//! can place events in time.

use std::{
    sync::{Arc, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use sqlx::SqlitePool;

use crate::{
    db::{self, Sound},
    storage,
    text::truncate_chars,
};

const DAY: i64 = 24 * 60 * 60;
/// Events are kept this long: enough for recents, popularity and /stats.
pub const KEEP_EVENTS_SECS: i64 = 30 * DAY;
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

/// How many of your own recently sent sounds inline mode shows first.
pub const RECENT: usize = 5;
/// How many popular sounds follow them.
pub const POPULAR: usize = 5;
/// Most suggestions shown with nothing typed (topped up with the newest).
pub const SUGGESTIONS: usize = RECENT + POPULAR;
/// Popularity counts the sends in this window, ending at the latest send.
pub const POPULAR_WINDOW_SECS: i64 = 8 * 60 * 60;
/// How often the popular list is recomputed.
pub const POPULAR_REFRESH: Duration = Duration::from_secs(60 * 60);

/// The popular sound ids, most sent first. Recomputed in the background once
/// an hour ([`spawn_hourly_jobs`]), so an inline query only reads a list
/// in memory. Cloning shares the same list.
#[derive(Clone, Default)]
pub struct Popular(Arc<RwLock<Vec<i64>>>);

impl Popular {
    pub fn get(&self) -> Vec<i64> {
        self.0.read().unwrap().clone()
    }
    fn set(&self, ids: Vec<i64>) {
        *self.0.write().unwrap() = ids;
    }
}

/// The most sent sounds in the `window` seconds up to the **latest send**
/// (not up to now). With no new sends the window doesn't move, so the list
/// stays as it was, and it comes back the same after a restart.
/// Deleted sounds are skipped.
pub async fn top_sent(pool: &SqlitePool, window: i64, limit: usize) -> Result<Vec<i64>> {
    let rows: Vec<(i64,)> = sqlx::query_as(
        "SELECT e.sound_id FROM events e
         JOIN sounds s ON s.id = e.sound_id
         WHERE e.kind = 'sent'
           AND e.at > (SELECT MAX(at) FROM events WHERE kind = 'sent') - ?
         GROUP BY e.sound_id
         ORDER BY COUNT(*) DESC, MAX(e.at) DESC
         LIMIT ?",
    )
    .bind(window)
    .bind(limit as i64)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// Recompute the popular list now. On a DB error the old list stays.
pub async fn refresh_popular(pool: &SqlitePool, popular: &Popular) {
    match top_sent(pool, POPULAR_WINDOW_SECS, POPULAR).await {
        Ok(ids) => {
            log::info!("popular sounds: {ids:?}");
            popular.set(ids);
        }
        Err(e) => log::warn!("could not refresh popular sounds: {e}"),
    }
}

/// Delete events older than [`KEEP_EVENTS_SECS`], so the table can't grow
/// forever. Returns how many were deleted.
pub async fn prune(pool: &SqlitePool, now: i64) -> Result<u64> {
    let gone = sqlx::query("DELETE FROM events WHERE at <= ?")
        .bind(now - KEEP_EVENTS_SECS)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(gone)
}

/// The hourly batch job, run right away and then every [`POPULAR_REFRESH`]:
/// prune old events, then recompute the popular list.
pub fn spawn_hourly_jobs(pool: SqlitePool, popular: Popular) {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(POPULAR_REFRESH);
        loop {
            every.tick().await; // the first tick is immediate
            match prune(&pool, now()).await {
                Ok(0) => {}
                Ok(n) => log::info!("pruned {n} events older than 30 days"),
                Err(e) => log::warn!("could not prune events: {e}"),
            }
            refresh_popular(&pool, &popular).await;
        }
    });
}

/// The sounds you sent most recently, newest first (sound ids). Reads only
/// your own rows, through the `(user_id, kind, at)` index.
async fn recent_sent(pool: &SqlitePool, user: i64, limit: usize) -> Result<Vec<i64>> {
    let rows: Vec<(i64,)> = sqlx::query_as(
        "SELECT sound_id FROM events
         WHERE kind = 'sent' AND user_id = ?
         GROUP BY sound_id ORDER BY MAX(at) DESC, sound_id DESC LIMIT ?",
    )
    .bind(user)
    .bind(limit as i64)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// The sounds with these ids, in the same order; deleted ones are skipped.
async fn sounds_by_ids(pool: &SqlitePool, ids: &[i64]) -> Result<Vec<Sound>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    // One query for all of them: the ids travel as a JSON array. They're
    // integers, so joining them can't inject anything.
    let json = format!(
        "[{}]",
        ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
    );
    let found: Vec<Sound> =
        sqlx::query_as("SELECT * FROM sounds WHERE id IN (SELECT value FROM json_each(?))")
            .bind(json)
            .fetch_all(pool)
            .await?;
    Ok(ids
        .iter()
        .filter_map(|id| found.iter().find(|s| s.id == *id).cloned())
        .collect())
}

/// What inline mode shows with nothing typed, in one short list:
/// 1. up to [`RECENT`] sounds you sent most recently,
/// 2. then up to [`POPULAR`] from the hourly popular list,
/// 3. topped up with the newest sounds to [`SUGGESTIONS`] if that's fewer.
///
/// Every sound appears once.
pub async fn suggestions(pool: &SqlitePool, popular: &Popular, user: i64) -> Result<Vec<Sound>> {
    // Ask for a few extra recents in case some were deleted since.
    let mut list = sounds_by_ids(pool, &recent_sent(pool, user, RECENT * 2).await?).await?;
    list.truncate(RECENT);

    let fresh: Vec<i64> = popular
        .get()
        .into_iter()
        .filter(|id| !list.iter().any(|s| s.id == *id))
        .take(POPULAR)
        .collect();
    list.extend(sounds_by_ids(pool, &fresh).await?);

    if list.len() < SUGGESTIONS {
        // Newest first; fetch enough to skip the ones already listed.
        for s in db::search(pool, "", (SUGGESTIONS * 2) as i64, 0).await? {
            if list.len() == SUGGESTIONS {
                break;
            }
            if !list.iter().any(|l| l.id == s.id) {
                list.push(s);
            }
        }
    }
    Ok(list)
}

/// Counts for one kind of event over the last day, week and 30 days (events
/// older than that are pruned).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    pub day: i64,
    pub week: i64,
    pub month: i64,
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
    let (day, week, month): (i64, i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(at > ?), 0), COALESCE(SUM(at > ?), 0), COUNT(*)
         FROM events WHERE kind = ? AND at > ?",
    )
    .bind(now - DAY)
    .bind(now - 7 * DAY)
    .bind(kind.as_str())
    .bind(now - KEEP_EVENTS_SECS)
    .fetch_one(pool)
    .await?;
    Ok(Counts { day, week, month })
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
         Added: {} today · {} this week · {} in 30 days\n\
         Sent: {} today · {} this week · {} in 30 days\n\
         People sending this week: {}",
        s.sounds,
        storage::mb(s.bytes),
        storage::mb(limit_bytes),
        s.contributors,
        s.added.day,
        s.added.week,
        s.added.month,
        s.sent.day,
        s.sent.week,
        s.sent.month,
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

    async fn suggested(pool: &SqlitePool, popular: &Popular, user: i64) -> Vec<String> {
        titles(suggestions(pool, popular, user).await.unwrap())
    }

    /// A popular list as the hourly job would compute it right now.
    async fn popular_now(pool: &SqlitePool) -> Popular {
        let p = Popular::default();
        refresh_popular(pool, &p).await;
        p
    }

    fn titles(v: Vec<Sound>) -> Vec<String> {
        v.into_iter().map(|s| s.title).collect()
    }

    fn names(ids: &[i64]) -> Vec<String> {
        ids.iter().map(|i| format!("s{i}")).collect()
    }

    #[tokio::test]
    async fn with_no_history_suggestions_are_the_newest_ten() {
        let pool = with_sounds(12).await;
        let got = suggested(&pool, &Popular::default(), ME).await;
        assert_eq!(got, names(&[12, 11, 10, 9, 8, 7, 6, 5, 4, 3]));
    }

    #[tokio::test]
    async fn a_small_library_shows_everything_once() {
        let pool = with_sounds(3).await;
        send(&pool, ME, 2, NOW).await;
        let got = suggested(&pool, &popular_now(&pool).await, ME).await;
        assert_eq!(
            got,
            names(&[2, 3, 1]),
            "s2 is recent (and popular: listed once)"
        );
    }

    #[tokio::test]
    async fn your_five_latest_sends_come_first() {
        let pool = with_sounds(20).await;
        for (i, sound) in [1, 2, 3, 4, 5, 6, 7].iter().enumerate() {
            send(&pool, ME, *sound, NOW + i as i64).await;
        }
        send(&pool, ME, 2, NOW + 100).await; // s2 again: now the latest
        let got = suggested(&pool, &Popular::default(), ME).await;
        assert_eq!(got[..RECENT], names(&[2, 7, 6, 5, 4]));
        assert_eq!(got.len(), SUGGESTIONS);
    }

    #[tokio::test]
    async fn popular_sounds_follow_and_the_rest_is_newest() {
        let pool = with_sounds(20).await;
        send(&pool, ME, 1, NOW).await;
        // Everyone else: s3 three times, s2 twice, s4 once, s1 four times.
        for (sound, times) in [(3, 3), (2, 2), (4, 1), (1, 4)] {
            for t in 0..times {
                send(&pool, YOU, sound, NOW - 100 - t).await;
            }
        }
        let got = suggested(&pool, &popular_now(&pool).await, ME).await;
        // s1 is recent, so it isn't repeated among the popular ones.
        assert_eq!(got, names(&[1, 3, 2, 4, 20, 19, 18, 17, 16, 15]));
    }

    #[tokio::test]
    async fn at_most_five_popular_sounds() {
        let pool = with_sounds(20).await;
        for sound in 1..=8 {
            for t in 0..sound {
                send(&pool, YOU, sound, NOW - t).await;
            }
        }
        let p = popular_now(&pool).await;
        assert_eq!(p.get(), [8, 7, 6, 5, 4]);
        let got = suggested(&pool, &p, ME).await;
        assert_eq!(got[..POPULAR], names(&[8, 7, 6, 5, 4]));
        assert_eq!(got[POPULAR..], names(&[20, 19, 18, 17, 16]));
    }

    #[tokio::test]
    async fn popular_is_a_snapshot_until_the_next_refresh() {
        let pool = with_sounds(5).await;
        send(&pool, YOU, 1, NOW).await;
        let p = popular_now(&pool).await;
        for t in 0..10 {
            send(&pool, YOU, 2, NOW + 1 + t).await;
        }
        assert_eq!(p.get(), [1], "new sends wait for the hourly job");
        refresh_popular(&pool, &p).await;
        assert_eq!(p.get(), [2, 1]);
    }

    #[tokio::test]
    async fn popularity_counts_only_eight_hours_before_the_latest_send() {
        let pool = with_sounds(5).await;
        let hour = 60 * 60;
        for t in 0..5 {
            send(&pool, YOU, 1, NOW - 9 * hour - t).await; // old favourite
        }
        send(&pool, YOU, 2, NOW - hour).await;
        send(&pool, YOU, 3, NOW).await;
        let top = top_sent(&pool, POPULAR_WINDOW_SECS, POPULAR).await.unwrap();
        assert_eq!(top, [3, 2], "s1's sends are outside the window");
    }

    #[tokio::test]
    async fn with_no_new_sends_the_popular_list_stays() {
        let pool = with_sounds(5).await;
        // The last sends were a week ago: the window ends there, not now.
        let week = 7 * DAY;
        send(&pool, YOU, 4, NOW - week).await;
        send(&pool, YOU, 4, NOW - week - 1).await;
        send(&pool, YOU, 5, NOW - week).await;
        let top = top_sent(&pool, POPULAR_WINDOW_SECS, POPULAR).await.unwrap();
        assert_eq!(top, [4, 5]);
    }

    #[tokio::test]
    async fn equal_counts_rank_the_most_recently_sent_first() {
        let pool = with_sounds(3).await;
        send(&pool, YOU, 1, NOW - 10).await;
        send(&pool, YOU, 2, NOW - 5).await;
        send(&pool, YOU, 3, NOW - 7).await;
        let top = top_sent(&pool, POPULAR_WINDOW_SECS, POPULAR).await.unwrap();
        assert_eq!(top, [2, 3, 1]);
    }

    #[tokio::test]
    async fn deleted_sounds_drop_out_of_everything() {
        let pool = with_sounds(3).await;
        send(&pool, ME, 2, NOW).await;
        send(&pool, YOU, 3, NOW).await;
        let p = popular_now(&pool).await;
        db::delete(&pool, 2).await.unwrap();
        db::delete(&pool, 3).await.unwrap();
        // Still in the old snapshot, but never shown.
        assert_eq!(suggested(&pool, &p, ME).await, ["s1"]);
        refresh_popular(&pool, &p).await;
        assert!(p.get().is_empty(), "the next refresh forgets them");
    }

    #[tokio::test]
    async fn a_deleted_recent_sound_makes_room_for_an_older_one() {
        let pool = with_sounds(10).await;
        for sound in 1..=6 {
            send(&pool, ME, sound, NOW + sound).await;
        }
        db::delete(&pool, 6).await.unwrap();
        let got = suggested(&pool, &Popular::default(), ME).await;
        assert_eq!(got[..RECENT], names(&[5, 4, 3, 2, 1]));
    }

    #[tokio::test]
    async fn suggestions_on_an_empty_library_are_empty() {
        let pool = with_sounds(0).await;
        assert!(
            suggested(&pool, &popular_now(&pool).await, ME)
                .await
                .is_empty()
        );
        assert!(
            top_sent(&pool, POPULAR_WINDOW_SECS, POPULAR)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_the_old_list() {
        let pool = with_sounds(2).await;
        send(&pool, YOU, 1, NOW).await;
        let p = popular_now(&pool).await;
        pool.close().await;
        refresh_popular(&pool, &p).await;
        assert_eq!(p.get(), [1]);
    }

    #[tokio::test]
    async fn sounds_by_ids_keeps_the_order_and_skips_missing() {
        let pool = with_sounds(4).await;
        let got = sounds_by_ids(&pool, &[3, 99, 1, 4]).await.unwrap();
        assert_eq!(titles(got), ["s3", "s1", "s4"]);
        assert!(sounds_by_ids(&pool, &[]).await.unwrap().is_empty());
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
        send(&pool, YOU, 2, NOW - 20 * DAY).await; // this month
        send(&pool, YOU, 2, NOW - 40 * DAY).await; // too old for any count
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
                month: 3
            }
        );
        assert_eq!(
            s.added,
            Counts {
                day: 1,
                week: 2,
                month: 2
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
                month: 12,
            },
            sent: Counts {
                day: 9,
                week: 40,
                month: 300,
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
            "Added: 1 today · 5 this week · 12 in 30 days",
            "Sent: 9 today · 40 this week · 300 in 30 days",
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

    #[tokio::test]
    async fn prune_deletes_only_events_older_than_30_days() {
        let pool = with_sounds(1).await;
        send(&pool, ME, 1, NOW - KEEP_EVENTS_SECS - 1).await; // too old
        send(&pool, ME, 1, NOW - KEEP_EVENTS_SECS).await; // exactly 30 days: goes
        send(&pool, ME, 1, NOW - KEEP_EVENTS_SECS + 1).await; // stays
        send(&pool, ME, 1, NOW).await; // stays
        assert_eq!(prune(&pool, NOW).await.unwrap(), 2);
        assert_eq!(prune(&pool, NOW).await.unwrap(), 0, "nothing left to prune");
        let (left,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 2);
    }

    #[tokio::test]
    async fn prune_never_touches_sounds() {
        let pool = with_sounds(2).await;
        send(&pool, ME, 1, NOW - 100 * DAY).await;
        prune(&pool, NOW).await.unwrap();
        assert!(db::get(&pool, 1).await.unwrap().is_some());
        assert!(db::get(&pool, 2).await.unwrap().is_some());
    }

    #[test]
    fn now_is_a_plausible_unix_time() {
        let t = now();
        assert!(t > 1_700_000_000 && t < 4_000_000_000, "{t}");
    }
}
