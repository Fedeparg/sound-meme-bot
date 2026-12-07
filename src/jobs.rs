//! Background processing of one incoming sound.
//!
//! The message handler builds a `Job` and calls `spawn`, which returns
//! immediately, so the bot keeps answering everyone else. A `Semaphore` with
//! `MAX_JOBS` permits is the queue: at most that many jobs download/convert at
//! once, the rest wait their turn (and the user sees their place in line).

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result};
use teloxide::{
    net::Download,
    prelude::*,
    types::{FileId, InputFile, MessageId},
};

use crate::{
    AppState,
    db::{self, NewSound},
    media,
    status::Status,
    storage,
    text::{self, Labels},
};

/// An error whose message is meant for the user ("too long", "storage full").
/// Anything else is an internal error: logged, and the user gets a generic reply.
#[derive(Debug)]
pub struct UserError(pub String);

impl std::fmt::Display for UserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for UserError {}

fn user_err(msg: impl Into<String>) -> anyhow::Error {
    UserError(msg.into()).into()
}

/// Shared queue state: the semaphore plus a counter of waiting jobs.
#[derive(Clone)]
pub struct Queue {
    permits: Arc<tokio::sync::Semaphore>,
    waiting: Arc<AtomicUsize>,
}

impl Queue {
    pub fn new(max_jobs: usize) -> Self {
        Queue {
            permits: Arc::new(tokio::sync::Semaphore::new(max_jobs)),
            waiting: Arc::new(AtomicUsize::new(0)),
        }
    }
}

/// What the user sent us, already validated by the handler.
pub struct Job {
    pub chat: ChatId,
    pub user: UserId,
    /// The user's message with the file; statuses and results reply to it.
    pub message: MessageId,
    pub file_id: FileId,
    pub source_unique_id: String,
    /// Voice messages are already OGG/Opus: reuse them instead of re-encoding.
    pub is_voice: bool,
    pub labels: Option<Labels>,
    /// Fallback title (audio title / file name) when there's no caption.
    pub fallback_title: Option<String>,
}

/// Start processing in the background and return right away.
pub fn spawn(bot: Bot, state: AppState, job: Job) {
    tokio::spawn(async move {
        let (chat, message) = (job.chat, job.message);
        let mut status = match Status::post(
            bot.clone(),
            chat,
            message,
            state.activity.clone(),
            "⏳ Got it…",
        )
        .await
        {
            Ok(s) => s,
            Err(e) => return log::error!("could not post status: {e}"),
        };

        if let Err(e) = run(&bot, &state, &job, &mut status).await {
            let text = match e.downcast_ref::<UserError>() {
                Some(user_error) => format!("❌ {user_error}"),
                None => {
                    log::error!("job for chat {chat} failed: {e:#}");
                    "❌ Something went wrong processing that file. Try again later.".to_string()
                }
            };
            status.set(&text).await;
        }
    });
}

async fn run(bot: &Bot, state: &AppState, job: &Job, status: &mut Status) -> Result<()> {
    let cfg = &state.cfg;

    // 1. Wait for a free slot. `waiting` is only for the "N ahead of you" message.
    let ahead = state.queue.waiting.fetch_add(1, Ordering::SeqCst);
    let permits = state.queue.permits.available_permits();
    if permits == 0 {
        status
            .set(&format!("⏳ Queued, {ahead} ahead of you…"))
            .await;
    }
    let _permit = state.queue.permits.acquire().await?; // released when dropped
    state.queue.waiting.fetch_sub(1, Ordering::SeqCst);

    // 2. Download into a private scratch folder (deleted automatically on drop).
    status.set("⬇️ Downloading your audio…").await;
    tokio::fs::create_dir_all(cfg.work_dir()).await?;
    let work = tempfile::tempdir_in(cfg.work_dir())?;
    let input = work.path().join("input");
    download(bot, &job.file_id, &input).await?;

    // 3. Inspect and keep the original audio.
    status.set("🎛️ Processing…").await;
    let probe = media::probe(&input).await.map_err(|e| {
        log::info!("probe failed: {e:#}");
        user_err("I couldn't find any audio in that file.")
    })?;
    if probe.duration_secs > cfg.max_clip_seconds as f64 {
        return Err(user_err(format!(
            "That's {:.0} s long; the limit is {} s. Trim it and send it again.",
            probe.duration_secs, cfg.max_clip_seconds
        )));
    }
    let original = work.path().join("original.mka");
    media::extract_original(&input, &original, &probe.audio_codec).await?;
    let original_bytes = tokio::fs::metadata(&original).await?.len();

    // (Next feature: compute the acoustic fingerprint here and check for near-duplicates.)

    // Cheap early budget check, so we don't upload something we can't keep.
    // The real check happens again under the save lock below.
    let used = db::total_bytes(&state.pool).await?;
    if !storage::fits(used, original_bytes, cfg.storage_limit_bytes) {
        return Err(user_err(
            "The sound library is full. Ask the bot owner to make room.",
        ));
    }

    // 4. Get a voice version on Telegram. A voice message is resent by file_id
    //    (no upload); anything else is converted to OGG/Opus and uploaded.
    let voice_input = if job.is_voice {
        InputFile::file_id(job.file_id.clone())
    } else {
        status.set("🎛️ Converting to a voice message…").await;
        let ogg = work.path().join("voice.ogg");
        media::to_voice(&original, &ogg).await?;
        status.set("📤 Uploading…").await;
        InputFile::file(ogg)
    };
    let sent = bot
        .send_voice(job.chat, voice_input)
        .caption("💾 Saving…")
        .reply_parameters(teloxide::types::ReplyParameters::new(job.message))
        .await?;
    let voice = sent.voice().context("Telegram didn't return a voice")?;

    // 5. Save: budget check + move file + insert, under one lock so two jobs
    //    can't both squeeze into the last few MB.
    let labels = job.labels.clone().unwrap_or_else(|| Labels {
        title: text::truncate_chars(
            job.fallback_title.as_deref().unwrap_or("untitled"),
            text::MAX_TITLE_CHARS,
        ),
        tags: vec![],
    });
    let saved = save(
        state,
        job,
        &original,
        original_bytes,
        probe.duration_secs,
        &labels,
        voice,
    )
    .await;
    let (id, used_before) = match saved {
        Ok(ok) => ok,
        Err(e) => {
            let _ = bot.delete_message(job.chat, sent.id).await;
            return Err(e);
        }
    };

    // 6. Final caption on the voice itself; the status message is no longer needed.
    //    The sound is already saved, so from here on failures are only logged:
    //    reporting "something went wrong" now would be wrong.
    let caption = text::saved_caption(id, &labels.title, &labels.tags.join(" "));
    match bot
        .edit_message_caption(job.chat, sent.id)
        .caption(caption.clone())
        .await
    {
        Ok(_) => {
            let _ = bot.delete_message(job.chat, status.message_id()).await;
        }
        Err(e) => {
            log::warn!("could not set caption on sound #{id}: {e}");
            status.set(&caption).await;
        }
    }

    let used_after = used_before + original_bytes;
    if storage::crossed_warning(used_before, used_after, cfg.storage_warn_bytes) {
        let text = format!(
            "🔊 Sound-meme bot storage is at {} of {}.",
            storage::mb(used_after),
            storage::mb(cfg.storage_limit_bytes)
        );
        storage::notify_owner(cfg, &text).await;
    }
    Ok(())
}

/// Returns the new sound id and the storage used before it was added.
async fn save(
    state: &AppState,
    job: &Job,
    original: &Path,
    original_bytes: u64,
    duration_secs: f64,
    labels: &Labels,
    voice: &teloxide::types::Voice,
) -> Result<(i64, u64)> {
    let cfg = &state.cfg;
    let _guard = state.save_lock.lock().await;

    let used = db::total_bytes(&state.pool).await?;
    if !storage::fits(used, original_bytes, cfg.storage_limit_bytes) {
        return Err(user_err(
            "The sound library is full. Ask the bot owner to make room.",
        ));
    }

    // file_unique_id is URL-safe base64, so it's a safe file name.
    let relative = format!("originals/{}.mka", job.source_unique_id);
    let dest = cfg.data_dir.join(&relative);
    tokio::fs::create_dir_all(cfg.originals_dir()).await?;
    tokio::fs::rename(original, &dest).await?;

    let new = NewSound {
        labels: labels.clone(),
        voice_file_id: voice.file.id.0.clone(),
        voice_unique_id: voice.file.unique_id.0.clone(),
        source_unique_id: job.source_unique_id.clone(),
        original_path: relative,
        original_bytes: original_bytes as i64,
        duration_secs,
        added_by: job.user.0 as i64,
    };
    match db::insert(&state.pool, &new).await {
        Ok(id) => Ok((id, used)),
        Err(e) => {
            let _ = tokio::fs::remove_file(&dest).await;
            // Same file sent twice at the same time: the UNIQUE constraint caught it.
            if let Some(existing) =
                db::find_by_unique_id(&state.pool, &job.source_unique_id).await?
            {
                return Err(user_err(format!(
                    "Already saved as sound #{}: {}",
                    existing.id, existing.title
                )));
            }
            Err(e)
        }
    }
}

async fn download(bot: &Bot, file_id: &FileId, dest: &Path) -> Result<()> {
    let file = bot.get_file(file_id.clone()).await?;
    let mut out = tokio::fs::File::create(dest).await?;
    bot.download_file(&file.path, &mut out).await?;
    Ok(())
}
