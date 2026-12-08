//! The job queue, kept in SQLite so a restart loses nothing.
//!
//! The queue itself (`jobs::Queue`) lives in memory, which is what makes it
//! fast and simple, but a deploy restarts the container and memory is gone.
//! So every accepted job is also written to the `jobs` table before it starts
//! (migration `0004_jobs.sql`) and deleted when it ends. On the next start,
//! [`resume_all`] runs whatever is left.
//!
//! **Why start over instead of resuming mid-way.** A job is download →
//! ffmpeg → upload a voice → save. Checkpointing after the download would mean
//! keeping the file outside the scratch folder, knowing whether it was
//! complete, and cleaning it up when the job is given up. What it would save
//! is small: the media step is 25-150 ms (docs/PERFORMANCE.md), a Telegram
//! download is at most 20 MB (Telegram's limit for bots) and a voice note is
//! usually tens of KB, and a YouTube clip is at most `MAX_CLIP_SECONDS` of
//! audio. Doing it all again costs a few seconds at worst; the one step that
//! matters, the save, is a transaction that deletes the job row too, so a
//! job is either saved or still queued, never both.
//!
//! **Safety rails:**
//! - `source_unique_id` is UNIQUE, so the same file can't be queued twice,
//!   and the save's own duplicate check still runs under the save lock;
//! - `attempts` counts how often a job got a processing slot: a job that
//!   keeps killing the bot is given up after [`MAX_ATTEMPTS`];
//! - resumed jobs take a per-user slot like new ones, before the bot accepts
//!   new messages, so the limits hold across a restart.

use anyhow::{Context, Result};
use sqlx::{FromRow, SqlitePool};
use teloxide::{
    prelude::*,
    types::{FileId, MessageId},
};
use tokio::task::JoinHandle;

use crate::{
    AppState, TgBot,
    jobs::{self, Job, Resume, Source, Tracked},
    status::Status,
    storage,
    text::Labels,
    usage::{self, Event, Kind},
    youtube::{self, Clip, Span},
};

/// Starts a job may have before it is given up. Only starts count (getting a
/// processing slot), not waiting in the queue, so a deploy while 200 files
/// wait costs them nothing.
pub const MAX_ATTEMPTS: u32 = 3;

/// Shown in place of the status when a job comes back after a restart.
pub const RESUMING_TEXT: &str = "🔄 The bot restarted. Picking your file up again…";

pub const GAVE_UP_TEXT: &str = "❌ The bot stopped while working on this file several times \
    in a row, so I gave up on it. Send it again later.";

pub fn over_limit_text(limit: usize) -> String {
    format!(
        "❌ The bot restarted and you had more than {limit} files queued. \
         Send this one again when the others are done."
    )
}

/// A job read back from the database.
pub struct SavedJob {
    pub id: i64,
    pub job: Job,
    pub status: Option<MessageId>,
    pub voice: Option<MessageId>,
    pub attempts: u32,
}

/// Write `job` before it starts. Returns its row id, or `None` if the same
/// source is already queued (sent twice, or Telegram delivered it again).
pub async fn insert(pool: &SqlitePool, job: &Job) -> Result<Option<i64>> {
    let (kind, file_id, is_voice, video_id, span) = match &job.source {
        Source::Telegram {
            file_id,
            is_voice,
            span,
        } => ("telegram", Some(file_id.0.as_str()), *is_voice, None, *span),
        Source::YouTube(clip) => (
            "youtube",
            None,
            false,
            Some(clip.video_id.as_str()),
            Some(Span {
                start_ms: clip.start_ms,
                end_ms: clip.end_ms,
            }),
        ),
    };
    let row: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO jobs (chat_id, user_id, message_id, kind, file_id, is_voice, video_id,
                           start_ms, end_ms, source_unique_id, title, tags, fallback_title)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (source_unique_id) DO NOTHING
         RETURNING id",
    )
    .bind(job.chat.0)
    .bind(job.user.0 as i64)
    .bind(job.message.0 as i64)
    .bind(kind)
    .bind(file_id)
    .bind(is_voice)
    .bind(video_id)
    .bind(span.map(|s| s.start_ms as i64))
    .bind(span.map(|s| s.end_ms as i64))
    .bind(&job.source_unique_id)
    .bind(job.labels.as_ref().map(|l| l.title.as_str()))
    .bind(
        job.labels
            .as_ref()
            .map_or(String::new(), |l| l.tags.join(" ")),
    )
    .bind(job.fallback_title.as_deref())
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id,)| id))
}

/// The job got a processing slot: count the attempt. Committed before any
/// work starts, so a run that kills the bot still counts. Returns the count.
pub async fn started(pool: &SqlitePool, id: i64) -> Result<u32> {
    let (n,): (i64,) =
        sqlx::query_as("UPDATE jobs SET attempts = attempts + 1 WHERE id = ? RETURNING attempts")
            .bind(id)
            .fetch_optional(pool)
            .await?
            .with_context(|| format!("job row {id} is gone"))?;
    Ok(n as u32)
}

/// Remember the status message, so a resumed job edits it instead of
/// leaving it stuck on "Downloading…".
pub async fn set_status(pool: &SqlitePool, id: i64, message: MessageId) -> Result<()> {
    sqlx::query("UPDATE jobs SET status_message_id = ? WHERE id = ?")
        .bind(message.0 as i64)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Remember the voice just sent with "💾 Saving…": if the bot dies before the
/// save, the resumed job deletes it instead of leaving it in the chat.
pub async fn set_voice(pool: &SqlitePool, id: i64, message: MessageId) -> Result<()> {
    sqlx::query("UPDATE jobs SET voice_message_id = ? WHERE id = ?")
        .bind(message.0 as i64)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Takes any executor, so `jobs::save` can delete the row in the same
/// transaction that inserts the sound.
pub async fn delete<'e>(db: impl sqlx::SqliteExecutor<'e>, id: i64) -> Result<()> {
    sqlx::query("DELETE FROM jobs WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(FromRow)]
struct Row {
    id: i64,
    chat_id: i64,
    user_id: i64,
    message_id: i64,
    kind: String,
    file_id: Option<String>,
    is_voice: bool,
    video_id: Option<String>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    source_unique_id: String,
    title: Option<String>,
    tags: String,
    fallback_title: Option<String>,
    status_message_id: Option<i64>,
    voice_message_id: Option<i64>,
    attempts: i64,
}

/// Turn a row back into a job, or say why it can't be. Rows are only ever
/// written by [`insert`], so a bad one means a bug or a hand-edited database;
/// it must not stop the bot from starting.
fn decode(r: Row) -> Result<SavedJob, String> {
    let user = u64::try_from(r.user_id).map_err(|_| format!("bad user {}", r.user_id))?;
    let message = i32::try_from(r.message_id).map_err(|_| "bad message id".to_string())?;
    let message_id = |v: Option<i64>| v.and_then(|v| i32::try_from(v).ok()).map(MessageId);
    let ms = |v: Option<i64>| v.and_then(|v| u32::try_from(v).ok());
    let span = match (ms(r.start_ms), ms(r.end_ms)) {
        (Some(start_ms), Some(end_ms)) if end_ms > start_ms => Some(Span { start_ms, end_ms }),
        (None, None) if r.start_ms.is_none() && r.end_ms.is_none() => None,
        _ => return Err(format!("bad times {:?}-{:?}", r.start_ms, r.end_ms)),
    };
    let source = match (r.kind.as_str(), r.file_id, r.video_id) {
        ("telegram", Some(file_id), None) if !file_id.is_empty() => Source::Telegram {
            file_id: FileId(file_id),
            is_voice: r.is_voice,
            span,
        },
        // The id goes into a URL and onto yt-dlp's command line: check it again.
        ("youtube", None, Some(video_id)) if youtube::is_valid_video_id(&video_id) => {
            let span = span.ok_or("a YouTube clip without times")?;
            Source::YouTube(Clip {
                video_id,
                start_ms: span.start_ms,
                end_ms: span.end_ms,
            })
        }
        (kind, ..) => return Err(format!("bad source of kind {kind:?}")),
    };
    let labels = r.title.map(|title| Labels {
        title,
        tags: r.tags.split_whitespace().map(str::to_string).collect(),
    });
    Ok(SavedJob {
        id: r.id,
        job: Job {
            chat: ChatId(r.chat_id),
            user: UserId(user),
            message: MessageId(message),
            source,
            source_unique_id: r.source_unique_id,
            labels,
            fallback_title: r.fallback_title,
        },
        status: message_id(r.status_message_id),
        voice: message_id(r.voice_message_id),
        attempts: u32::try_from(r.attempts).unwrap_or(u32::MAX),
    })
}

/// Every unfinished job, oldest first. Rows that can't be read are deleted
/// (and logged) so they don't come back on every start.
pub async fn load(pool: &SqlitePool) -> Result<Vec<SavedJob>> {
    let rows: Vec<Row> = sqlx::query_as("SELECT * FROM jobs ORDER BY id")
        .fetch_all(pool)
        .await?;
    let mut jobs = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row.id;
        match decode(row) {
            Ok(job) => jobs.push(job),
            Err(why) => {
                log::error!("dropping unreadable job row {id}: {why}");
                delete(pool, id).await?;
            }
        }
    }
    Ok(jobs)
}

/// What [`resume_all`] did, for the log and for tests.
#[derive(Default)]
pub struct Resumed {
    pub resumed: usize,
    pub gave_up: usize,
    pub over_limit: usize,
    /// One task per job: the resumed jobs and the "gave up" messages.
    pub tasks: Vec<JoinHandle<()>>,
}

/// Run every job a previous run left unfinished. Call it at startup, before
/// the bot takes new messages: resumed jobs take their users' slots first.
///
/// Nothing here waits on Telegram (the `Throttle` sends about one message per
/// second per chat): each job edits its status in its own task.
pub async fn resume_all(bot: &TgBot, state: &AppState) -> Result<Resumed> {
    let mut out = Resumed::default();
    for saved in load(&state.pool).await? {
        let user = saved.job.user;
        if saved.attempts >= MAX_ATTEMPTS {
            // Delete first: if telling the user fails or the bot dies again,
            // the job is still gone.
            delete(&state.pool, saved.id).await?;
            log::warn!(
                "giving up on job {} ({}) after {} attempts",
                saved.id,
                saved.job.source_unique_id,
                saved.attempts
            );
            let failed = Event::new(Kind::Failed, user.0 as i64).detail("gave up after restarts");
            usage::record(&state.pool, failed, usage::now()).await;
            let owner_text = format!(
                "⚠️ Sound bot: gave up on a job ({}) after it was interrupted {} times. \
                 If the bot crashed each time, that file may be the cause.",
                saved.job.source_unique_id, saved.attempts
            );
            storage::notify_owner(&state.cfg, &owner_text).await;
            out.tasks
                .push(tell(bot, state, &saved, GAVE_UP_TEXT.to_string()));
            out.gave_up += 1;
            continue;
        }
        // The limits hold across restarts. Normally nobody has more rows than
        // their limit, but the admin can change (ADMIN_ID), and 200 queued
        // files are not a normal user's to keep.
        let limit = jobs::job_limit(&state.cfg, user);
        let Some(slot) = state.queue.try_reserve(user, limit) else {
            delete(&state.pool, saved.id).await?;
            let refused = Event::new(Kind::Refused, user.0 as i64).detail("limit");
            usage::record(&state.pool, refused, usage::now()).await;
            out.tasks
                .push(tell(bot, state, &saved, over_limit_text(limit)));
            out.over_limit += 1;
            continue;
        };
        let tracked = Tracked {
            id: saved.id,
            resume: Some(Resume {
                status: saved.status,
                voice: saved.voice,
            }),
        };
        out.tasks.push(jobs::spawn(
            bot.clone(),
            state.clone(),
            saved.job,
            slot,
            tracked,
        ));
        out.resumed += 1;
    }
    Ok(out)
}

/// Put `text` on the job's status message (or a new one), in the background.
fn tell(bot: &TgBot, state: &AppState, saved: &SavedJob, text: String) -> JoinHandle<()> {
    let (bot, activity) = (bot.clone(), state.activity.clone());
    let (chat, about, status) = (saved.job.chat, saved.job.message, saved.status);
    tokio::spawn(async move {
        if let Err(e) = Status::resume(bot, chat, about, status, activity, &text).await {
            log::warn!("could not tell chat {chat} about its job: {e}");
        }
    })
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, path::Path, time::Duration};

    use super::*;
    use crate::{
        db,
        fake_telegram::{Fake, bot_for, fake_telegram, fake_telegram_with, restarted, state_in},
        jobs::{
            MAX_JOBS_PER_USER,
            tests::{convert, make_clip},
        },
        text,
    };

    fn tg(file: &str, unique: &str, user: u64) -> Job {
        Job {
            chat: ChatId(42),
            user: UserId(user),
            message: MessageId(1),
            source: Source::Telegram {
                file_id: FileId(file.into()),
                is_voice: false,
                span: None,
            },
            source_unique_id: unique.into(),
            labels: text::parse_labels("airhorn #loud"),
            fallback_title: None,
        }
    }

    async fn count(pool: &SqlitePool, table: &str) -> i64 {
        let sql = sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}"));
        let (n,): (i64,) = sqlx::query_as(sql).fetch_one(pool).await.unwrap();
        n
    }

    /// attempts, status message, voice message of job `id`, if it's there.
    async fn row(pool: &SqlitePool, id: i64) -> Option<(i64, Option<i64>, Option<i64>)> {
        sqlx::query_as(
            "SELECT attempts, status_message_id, voice_message_id FROM jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    /// Poll `check` until it holds (or fail after 10 s).
    async fn until<F, Fut>(what: &str, mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        for _ in 0..500 {
            if check().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for {what}");
    }

    /// A fake Telegram serving `a.wav` (and `a.mp3` if asked), and a fresh bot.
    async fn world(dir: &Path, with_mp3: bool) -> (Fake, TgBot, AppState) {
        let clips = dir.join("clips");
        std::fs::create_dir_all(&clips).unwrap();
        make_clip(&clips.join("a.wav"), "300+150*mod(floor(t*7)*5,11)");
        let mut names = vec!["a.wav"];
        if with_mp3 {
            convert(&clips.join("a.wav"), &clips.join("a.mp3"));
            names.push("a.mp3");
        }
        let files: HashMap<_, _> = names
            .iter()
            .map(|f| (format!("audio/{f}"), std::fs::read(clips.join(f)).unwrap()))
            .collect();
        let fake = fake_telegram_with(&[], files).await;
        let bot = bot_for(&fake);
        let state = state_in(&dir.join("data"), "50").await;
        (fake, bot, state)
    }

    /// What `bot::enqueue` does with an accepted file.
    async fn accept(bot: &TgBot, state: &AppState, job: Job) -> (i64, JoinHandle<()>) {
        let id = insert(&state.pool, &job).await.unwrap().unwrap();
        let slot = state
            .queue
            .try_reserve(job.user, MAX_JOBS_PER_USER)
            .unwrap();
        let task = jobs::spawn(bot.clone(), state.clone(), job, slot, Tracked::new(id));
        (id, task)
    }

    /// As if the process died: the task stops wherever it is.
    async fn kill(task: JoinHandle<()>) {
        task.abort();
        let _ = task.await;
    }

    async fn finish(r: Resumed) {
        for t in r.tasks {
            t.await.unwrap();
        }
    }

    fn any_call_contains(fake: &Fake, method: &str, needle: &str) -> bool {
        fake.calls_to(method).iter().any(|c| c.contains(needle))
    }

    // ---- the table on its own ----

    #[tokio::test]
    async fn every_kind_of_job_comes_back_as_it_was_saved() {
        let pool = db::connect_memory().await.unwrap();
        let voice_slice = Job {
            source: Source::Telegram {
                file_id: FileId("voice".into()),
                is_voice: true,
                span: Some(Span {
                    start_ms: 1_500,
                    end_ms: 4_000,
                }),
            },
            labels: None,
            fallback_title: Some("canción_épica #ñ".into()),
            ..tg("x", "u1", 7)
        };
        let youtube = Job {
            source: Source::YouTube(Clip {
                video_id: "dQw4w9WgXcQ".into(),
                start_ms: 0,
                end_ms: 20_000,
            }),
            labels: text::parse_labels("rick #roll #classic"),
            ..tg("x", "yt-dQw4w9WgXcQ-0-20000", u64::MAX >> 1)
        };
        let plain = tg("doc", "u3", 42);
        let jobs = [voice_slice, youtube, plain];
        for job in &jobs {
            insert(&pool, job).await.unwrap().expect("a new row");
        }
        let back = load(&pool).await.unwrap();
        assert_eq!(back.len(), 3);
        for (saved, job) in back.iter().zip(&jobs) {
            assert_eq!(&saved.job, job, "oldest first, every field kept");
            assert_eq!(saved.attempts, 0);
            assert_eq!((saved.status, saved.voice), (None, None));
        }
    }

    #[tokio::test]
    async fn the_same_source_cannot_be_queued_twice() {
        let pool = db::connect_memory().await.unwrap();
        let first = insert(&pool, &tg("a", "same", 7)).await.unwrap();
        assert!(first.is_some());
        assert_eq!(
            insert(&pool, &tg("b", "same", 8)).await.unwrap(),
            None,
            "even from someone else"
        );
        assert_eq!(count(&pool, "jobs").await, 1);
        delete(&pool, first.unwrap()).await.unwrap();
        assert!(
            insert(&pool, &tg("a", "same", 7)).await.unwrap().is_some(),
            "once it's done, it can be sent again"
        );
    }

    #[tokio::test]
    async fn attempts_count_up_and_a_missing_row_is_an_error() {
        let pool = db::connect_memory().await.unwrap();
        let id = insert(&pool, &tg("a", "u", 7)).await.unwrap().unwrap();
        assert_eq!(started(&pool, id).await.unwrap(), 1);
        assert_eq!(started(&pool, id).await.unwrap(), 2);
        assert_eq!(load(&pool).await.unwrap()[0].attempts, 2);
        assert!(started(&pool, id + 1).await.is_err());
    }

    #[tokio::test]
    async fn status_and_voice_messages_are_remembered() {
        let pool = db::connect_memory().await.unwrap();
        let id = insert(&pool, &tg("a", "u", 7)).await.unwrap().unwrap();
        set_status(&pool, id, MessageId(10)).await.unwrap();
        set_status(&pool, id, MessageId(11)).await.unwrap();
        set_voice(&pool, id, MessageId(12)).await.unwrap();
        let saved = &load(&pool).await.unwrap()[0];
        assert_eq!(saved.status, Some(MessageId(11)), "the latest status wins");
        assert_eq!(saved.voice, Some(MessageId(12)));
        // Rows that are gone are not an error: there is nothing to remember.
        set_status(&pool, id + 1, MessageId(1)).await.unwrap();
        set_voice(&pool, id + 1, MessageId(1)).await.unwrap();
    }

    #[tokio::test]
    async fn unreadable_rows_are_dropped_instead_of_stopping_the_bot() {
        let pool = db::connect_memory().await.unwrap();
        insert(&pool, &tg("good", "good", 7)).await.unwrap();
        let bad = [
            // (kind, file_id, video_id, start, end, user)
            ("telegram", None, None, None, None, 7),
            ("telegram", Some(""), None, None, None, 7),
            ("telegram", Some("f"), Some("dQw4w9WgXcQ"), None, None, 7),
            (
                "youtube",
                None,
                Some("../../etc/pw"),
                Some(0),
                Some(1000),
                7,
            ),
            ("youtube", None, Some("dQw4w9WgXcQ"), None, None, 7),
            ("telegram", Some("f"), None, Some(5000), Some(5000), 7),
            ("telegram", Some("f"), None, Some(5000), None, 7),
            ("telegram", Some("f"), None, Some(-1), Some(5), 7),
            ("telegram", Some("f"), None, None, None, -5),
        ];
        for (i, (kind, file_id, video_id, start, end, user)) in bad.into_iter().enumerate() {
            sqlx::query(
                "INSERT INTO jobs (chat_id, user_id, message_id, kind, file_id, video_id,
                                   start_ms, end_ms, source_unique_id)
                 VALUES (1, ?, 1, ?, ?, ?, ?, ?, ?)",
            )
            .bind(user)
            .bind(kind)
            .bind(file_id)
            .bind(video_id)
            .bind(start)
            .bind(end)
            .bind(format!("bad{i}"))
            .execute(&pool)
            .await
            .unwrap();
        }
        let back = load(&pool).await.unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].job.source_unique_id, "good");
        assert_eq!(
            count(&pool, "jobs").await,
            1,
            "the bad rows are gone for good"
        );
    }

    #[tokio::test]
    async fn a_delete_inside_a_rolled_back_save_keeps_the_job() {
        let pool = db::connect_memory().await.unwrap();
        let id = insert(&pool, &tg("a", "u", 7)).await.unwrap().unwrap();
        let mut tx = pool.begin().await.unwrap();
        delete(&mut *tx, id).await.unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(
            count(&pool, "jobs").await,
            1,
            "the save failed: still queued"
        );
        let mut tx = pool.begin().await.unwrap();
        delete(&mut *tx, id).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(count(&pool, "jobs").await, 0);
    }

    #[tokio::test]
    async fn saving_a_sound_deletes_its_job_in_the_same_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(&dir.path().join("data"), "50").await;
        let id = insert(&state.pool, &tg("a", "ua", 7))
            .await
            .unwrap()
            .unwrap();
        let original = dir.path().join("o.mka");
        let labels = text::parse_labels("airhorn").unwrap();
        let to_save = |job| jobs::ToSave {
            source_unique_id: "ua",
            added_by: 7,
            original: &original,
            original_bytes: 4,
            duration_secs: 1.0,
            labels: &labels,
            voice_file_id: "v",
            voice_unique_id: "vu",
            fingerprint: None,
            job,
        };
        std::fs::write(&original, b"fake").unwrap();
        jobs::save(&state, &to_save(Some(id))).await.unwrap();
        // No `persist::delete` after it: a kill right after the save can't
        // leave the sound both saved and queued.
        assert_eq!(count(&state.pool, "jobs").await, 0);

        // A save that fails (here: a duplicate) leaves the job alone.
        let id = insert(&state.pool, &tg("a", "ua", 7))
            .await
            .unwrap()
            .unwrap();
        std::fs::write(&original, b"fake").unwrap();
        assert!(jobs::save(&state, &to_save(Some(id))).await.is_err());
        assert_eq!(count(&state.pool, "jobs").await, 1);
    }

    // ---- restarts, against a fake Telegram and the real ffmpeg ----

    #[tokio::test]
    async fn a_job_killed_mid_way_runs_again_after_a_restart_and_is_saved_once() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, bot, before) = world(dir.path(), false).await;
        // Hold the save lock so the job stops right before saving: downloaded,
        // converted and its voice sent. Then kill it there.
        let lock = before.save_lock.clone().lock_owned().await;
        let (id, task) = accept(&bot, &before, tg("a.wav", "ua", 7)).await;
        until("the voice to be sent", || async {
            matches!(row(&before.pool, id).await, Some((_, _, Some(_))))
        })
        .await;
        kill(task).await;
        drop(lock);
        assert_eq!(
            row(&before.pool, id).await,
            Some((1, Some(7), Some(101))),
            "the row survives, with its attempt, status and voice"
        );
        // A real kill also leaves the scratch folder behind (abort cleaned this
        // one up): the next start must not need it, or trip over it.
        let stale = before.cfg.work_dir().join(".tmpOLD");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("input"), b"half a download").unwrap();

        let after = restarted(&before);
        jobs::clear_scratch(&after.cfg).await;
        assert_eq!(
            std::fs::read_dir(after.cfg.work_dir()).unwrap().count(),
            0,
            "leftovers are gone"
        );
        let resumed = resume_all(&bot, &after).await.unwrap();
        assert_eq!(
            (resumed.resumed, resumed.gave_up, resumed.over_limit),
            (1, 0, 0)
        );
        finish(resumed).await;

        assert_eq!(count(&after.pool, "sounds").await, 1, "saved once");
        assert_eq!(count(&after.pool, "jobs").await, 0, "and no longer queued");
        assert!(after.cfg.data_dir.join("originals/ua.mka").is_file());
        assert!(
            any_call_contains(&fake, "editMessageText", "restarted"),
            "the old status says it resumes"
        );
        assert!(
            any_call_contains(&fake, "deleteMessage", "\"message_id\":101"),
            "the unsaved voice from before is deleted"
        );
        assert_eq!(fake.calls_to("sendVoice").len(), 2, "one per run");
        assert!(any_call_contains(
            &fake,
            "editMessageCaption",
            "\"message_id\":102"
        ));
    }

    #[tokio::test]
    async fn a_job_that_keeps_killing_the_bot_is_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, bot, first) = world(dir.path(), false).await;
        let mut lock = first.save_lock.clone().lock_owned().await;
        let (id, mut task) = accept(&bot, &first, tg("a.wav", "ua", 7)).await;
        let mut state = first;
        for attempt in 1..=MAX_ATTEMPTS {
            // The attempt is committed before any work: dying right after counts.
            until("the attempt to be counted", || async {
                row(&state.pool, id).await.unwrap().0 == attempt as i64
            })
            .await;
            kill(task).await;
            drop(lock);
            state = restarted(&state);
            lock = state.save_lock.clone().lock_owned().await;
            let resumed = resume_all(&bot, &state).await.unwrap();
            if attempt < MAX_ATTEMPTS {
                assert_eq!((resumed.resumed, resumed.gave_up), (1, 0), "{attempt}");
                task = resumed.tasks.into_iter().next().unwrap();
            } else {
                assert_eq!((resumed.resumed, resumed.gave_up), (0, 1));
                finish(resumed).await;
                break;
            }
        }
        drop(lock);
        assert_eq!(
            count(&state.pool, "jobs").await,
            0,
            "gone, not retried forever"
        );
        assert_eq!(count(&state.pool, "sounds").await, 0);
        assert!(any_call_contains(&fake, "editMessageText", "gave up"));
        let (detail,): (String,) =
            sqlx::query_as("SELECT detail FROM events WHERE kind = 'failed'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(detail, "gave up after restarts");
        // And the next start has nothing left to do.
        let again = resume_all(&bot, &restarted(&state)).await.unwrap();
        assert_eq!((again.resumed, again.gave_up), (0, 0));
    }

    #[tokio::test]
    async fn a_job_that_fails_is_finished_and_never_retried() {
        let dir = tempfile::tempdir().unwrap();
        let fake = fake_telegram(&[]).await; // serves no files: the download fails
        let bot = bot_for(&fake);
        let state = state_in(&dir.path().join("data"), "50").await;
        let (_, task) = accept(&bot, &state, tg("missing.wav", "um", 7)).await;
        task.await.unwrap();
        assert_eq!(count(&state.pool, "jobs").await, 0);
        assert!(any_call_contains(&fake, "editMessageText", "❌"));
        let resumed = resume_all(&bot, &restarted(&state)).await.unwrap();
        assert_eq!(resumed.resumed, 0);
    }

    #[tokio::test]
    async fn a_resumed_job_whose_sound_was_saved_meanwhile_is_not_saved_twice() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, bot, state) = world(dir.path(), false).await;
        // Someone else saved this file...
        let (_, task) = accept(&bot, &state, tg("a.wav", "ua", 8)).await;
        task.await.unwrap();
        // ...and a killed run left the same file queued for user 7.
        let id = insert(&state.pool, &tg("a.wav", "ua", 7))
            .await
            .unwrap()
            .unwrap();
        started(&state.pool, id).await.unwrap();

        let after = restarted(&state);
        finish(resume_all(&bot, &after).await.unwrap()).await;
        assert_eq!(count(&after.pool, "sounds").await, 1);
        assert_eq!(count(&after.pool, "jobs").await, 0);
        assert!(any_call_contains(
            &fake,
            "editMessageText",
            "Already saved as sound #1"
        ));
    }

    #[tokio::test]
    async fn a_resumed_job_that_already_asked_keep_or_discard_stays_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, bot, state) = world(dir.path(), true).await;
        let (_, task) = accept(&bot, &state, tg("a.wav", "ua", 42)).await;
        task.await.unwrap();
        // The same sound as an MP3: held, and the user is asked.
        let (_, task) = accept(&bot, &state, tg("a.mp3", "ub", 42)).await;
        task.await.unwrap();
        let (question,): (i64,) = sqlx::query_as("SELECT message_id FROM pending_sounds")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        let voices = fake.calls_to("sendVoice").len();
        // As if the bot died between asking and deleting the job's row.
        let id = insert(&state.pool, &tg("a.mp3", "ub", 42))
            .await
            .unwrap()
            .unwrap();
        started(&state.pool, id).await.unwrap();
        set_voice(&state.pool, id, MessageId(question as i32))
            .await
            .unwrap();

        let after = restarted(&state);
        finish(resume_all(&bot, &after).await.unwrap()).await;
        assert_eq!(count(&after.pool, "jobs").await, 0);
        assert_eq!(
            count(&after.pool, "pending_sounds").await,
            1,
            "the question stands"
        );
        assert_eq!(count(&after.pool, "sounds").await, 1);
        assert_eq!(
            fake.calls_to("sendVoice").len(),
            voices,
            "nothing sent again"
        );
        let question = format!("\"message_id\":{question}");
        assert!(
            !any_call_contains(&fake, "deleteMessage", &question),
            "the voice with the buttons is kept"
        );
    }

    #[tokio::test]
    async fn after_a_restart_resumed_jobs_still_respect_the_per_user_limit() {
        let dir = tempfile::tempdir().unwrap();
        let fake = fake_telegram(&[]).await;
        let bot = bot_for(&fake);
        let state = state_in(&dir.path().join("data"), "50").await;
        // One more than a normal user may have (say ADMIN_ID changed).
        for i in 0..=MAX_JOBS_PER_USER {
            insert(&state.pool, &tg(&format!("f{i}"), &format!("u{i}"), 7))
                .await
                .unwrap();
        }
        let after = restarted(&state);
        // Keep the resumed jobs waiting in the queue.
        let held = after.queue.semaphore().acquire_many(2).await.unwrap();
        let resumed = resume_all(&bot, &after).await.unwrap();
        assert_eq!(
            (resumed.resumed, resumed.gave_up, resumed.over_limit),
            (MAX_JOBS_PER_USER, 0, 1)
        );
        assert!(
            after
                .queue
                .try_reserve(UserId(7), MAX_JOBS_PER_USER)
                .is_none(),
            "a new file from the same user is still refused"
        );
        assert!(
            after
                .queue
                .try_reserve(UserId(8), MAX_JOBS_PER_USER)
                .is_some()
        );
        let left: Vec<(String,)> = sqlx::query_as("SELECT source_unique_id FROM jobs ORDER BY id")
            .fetch_all(&after.pool)
            .await
            .unwrap();
        let left: Vec<_> = left.into_iter().map(|(u,)| u).collect();
        assert_eq!(left, ["u0", "u1", "u2"], "the oldest are kept");
        drop(held);
        finish(resumed).await;
        assert!(any_call_contains(
            &fake,
            "sendMessage",
            "more than 3 files queued"
        ));
        assert_eq!(count(&after.pool, "jobs").await, 0);
    }

    // ---- shutting down ----

    #[tokio::test]
    async fn a_queued_job_keeps_its_row_when_the_bot_shuts_down() {
        let dir = tempfile::tempdir().unwrap();
        let fake = fake_telegram(&[]).await;
        let bot = bot_for(&fake);
        let state = state_in(&dir.path().join("data"), "50").await;
        let held = state.queue.semaphore().acquire_many(2).await.unwrap();
        let (id, task) = accept(&bot, &state, tg("a.wav", "ua", 7)).await;
        until("the job to queue", || async {
            any_call_contains(&fake, "editMessageText", "Waiting for a free slot")
        })
        .await;
        state.queue.shut_down();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("it leaves the queue at once")
            .unwrap();
        assert_eq!(
            row(&state.pool, id).await,
            Some((0, Some(7), None)),
            "kept, and waiting didn't cost an attempt"
        );
        assert_eq!(
            state.queue.drain(Duration::ZERO).await,
            0,
            "its slot is back"
        );
        assert!(!any_call_contains(&fake, "editMessageText", "❌"));
        assert!(!any_call_contains(&fake, "sendMessage", "❌"));
        drop(held);
    }

    #[tokio::test]
    async fn no_job_starts_once_shutdown_has_begun_even_with_free_slots() {
        let dir = tempfile::tempdir().unwrap();
        let fake = fake_telegram(&[]).await;
        let bot = bot_for(&fake);
        let state = state_in(&dir.path().join("data"), "50").await;
        state.queue.shut_down();
        // Both "a free slot" and "shutting down" are ready at once: shutdown
        // must win every time, not half the time.
        let mut tasks = vec![];
        for user in 0..20 {
            let job = tg("a.wav", &format!("u{user}"), user);
            tasks.push(accept(&bot, &state, job).await.1);
        }
        for t in tasks {
            t.await.unwrap();
        }
        let (started,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE attempts > 0")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(started, 0);
        assert_eq!(
            count(&state.pool, "jobs").await,
            20,
            "all kept for the next run"
        );
        assert!(fake.calls_to("getFile").is_empty(), "nothing downloaded");
    }

    #[tokio::test]
    async fn a_job_already_running_at_shutdown_is_let_finish() {
        let dir = tempfile::tempdir().unwrap();
        let (_fake, bot, state) = world(dir.path(), false).await;
        let lock = state.save_lock.clone().lock_owned().await;
        let (id, task) = accept(&bot, &state, tg("a.wav", "ua", 7)).await;
        until("the voice to be sent", || async {
            matches!(row(&state.pool, id).await, Some((_, _, Some(_))))
        })
        .await;
        state.queue.shut_down();
        drop(lock);
        assert_eq!(state.queue.drain(Duration::from_secs(10)).await, 0);
        task.await.unwrap();
        assert_eq!(count(&state.pool, "sounds").await, 1);
        assert_eq!(count(&state.pool, "jobs").await, 0);
    }
}
