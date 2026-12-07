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

use crate::{
    jobs::{Job, Source},
    text::Labels,
    youtube::{self, Clip, Span},
};

/// Starts a job may have before it is given up. Only starts count (getting a
/// processing slot), not waiting in the queue, so a deploy while 200 files
/// wait costs them nothing.
pub const MAX_ATTEMPTS: u32 = 3;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, text};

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
}
