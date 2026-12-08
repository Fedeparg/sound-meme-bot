//! Background processing of one incoming sound.
//!
//! The message handler builds a `Job` and calls `spawn`, which returns
//! immediately, so the bot keeps answering everyone else. A `Semaphore` with
//! `MAX_JOBS` permits is the queue: at most that many jobs download/convert at
//! once, the rest wait their turn (and the user sees their place in line).

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use teloxide::{
    net::Download,
    prelude::*,
    types::{FileId, InputFile, MessageId},
};
use tokio::{io::AsyncWriteExt, sync::watch, task::JoinHandle};

use crate::{
    AppState, TgBot,
    config::Config,
    db::{self, NewSound},
    fingerprint::{self, Landmark},
    health, media, offer, persist, similar,
    status::{Status, reply_params},
    storage,
    text::{self, Labels},
    usage::{self, Event, Kind},
    youtube::{self, Span},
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

/// The bot is shutting down and this job had not started yet. Not a failure:
/// its row stays in the database and the next start runs it (see persist.rs).
#[derive(Debug)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted by shutdown")
    }
}
impl std::error::Error for Interrupted {}

/// How long a shutdown waits for running jobs, counted from the signal.
/// Docker kills the container 10 s after the signal; this leaves room for the
/// rest of the shutdown. A job still running then is simply run again on the
/// next start, so the wait is a nicety, not what keeps jobs safe.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(6);

pub(crate) fn user_err(msg: impl Into<String>) -> anyhow::Error {
    UserError(msg.into()).into()
}

/// Most files one user can have in the queue at once. The bot is public:
/// this stops one person from flooding it with 200 uploads.
pub const MAX_JOBS_PER_USER: usize = 3;

/// The admin (`ADMIN_ID`) can drop a whole folder of sounds on the bot at
/// once: extra files wait in the queue instead of being refused. Still capped,
/// so a mistake (dragging in a folder of 5,000 files) can't pile up forever.
/// Queued jobs hold no files: each downloads only once it gets a turn.
pub const MAX_JOBS_PER_ADMIN: usize = 200;
// Checked when compiling: the admin limit must be the bigger one.
const _: () = assert!(MAX_JOBS_PER_ADMIN > MAX_JOBS_PER_USER);

/// How many files `user` may have in the queue at once.
pub fn job_limit(cfg: &Config, user: UserId) -> usize {
    if cfg.admin_id == Some(user) {
        MAX_JOBS_PER_ADMIN
    } else {
        MAX_JOBS_PER_USER
    }
}

/// Shared queue state: the semaphore, a counter of waiting jobs, how many
/// jobs each user has in flight, and whether the bot is shutting down.
#[derive(Clone)]
pub struct Queue {
    permits: Arc<tokio::sync::Semaphore>,
    /// YouTube imports run one at a time, whatever `MAX_JOBS` says: one can
    /// need ~300 MB (yt-dlp, plus QuickJS if it falls back to JavaScript; see
    /// `youtube::Js`), and two at once went over the container's 512 MB.
    youtube: Arc<tokio::sync::Semaphore>,
    waiting: Arc<AtomicUsize>,
    per_user: Arc<Mutex<HashMap<UserId, usize>>>,
    /// `true` once shutdown starts. A `watch` channel holds one value that
    /// tasks can wait on: queued jobs wait for "a permit OR shutdown".
    stop: Arc<watch::Sender<bool>>,
    stopped_at: Arc<OnceLock<Instant>>,
}

impl Queue {
    pub fn new(max_jobs: usize) -> Self {
        Queue {
            permits: Arc::new(tokio::sync::Semaphore::new(max_jobs)),
            youtube: Arc::new(tokio::sync::Semaphore::new(1)),
            waiting: Arc::new(AtomicUsize::new(0)),
            per_user: Arc::default(),
            stop: Arc::new(watch::Sender::new(false)),
            stopped_at: Arc::default(),
        }
    }

    /// Stop starting jobs: queued ones give up their place (keeping their
    /// database row), running ones carry on. Safe to call more than once;
    /// the first call starts the [`drain`](Self::drain) clock.
    ///
    /// Not done by closing the semaphore: the fingerprint backfill shares it.
    pub fn shut_down(&self) {
        let _ = self.stopped_at.set(Instant::now());
        self.stop.send_replace(true);
    }

    /// Resolves once [`shut_down`](Self::shut_down) has been called.
    async fn stopping(&self) {
        let mut rx = self.stop.subscribe();
        // Only fails if the sender is gone, and `self` holds it.
        let _ = rx.wait_for(|stopping| *stopping).await;
    }

    /// Resolves `grace` after the shutdown started (never, if it doesn't).
    pub async fn grace_over(&self, grace: Duration) {
        self.stopping().await;
        // Set before the flag flips, so it's there once `stopping` resolves.
        let since = self.stopped_at.get().copied().unwrap_or_else(Instant::now);
        tokio::time::sleep_until((since + grace).into()).await;
    }

    /// Wait until no job is in flight, or until `grace` after the shutdown
    /// started. Returns how many were still in flight.
    ///
    /// "In flight" is the per-user slots, not the semaphore: a job hands its
    /// permit back before its last Telegram call, so free permits don't mean
    /// the jobs are done.
    pub async fn drain(&self, grace: Duration) -> usize {
        let since = self.stopped_at.get().copied().unwrap_or_else(Instant::now);
        let deadline = since + grace;
        loop {
            let left: usize = self.per_user.lock().unwrap().values().sum();
            if left == 0 || Instant::now() >= deadline {
                return left;
            }
            // Polling is fine here: it runs once, for a few seconds, at shutdown.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The processing slots themselves, for background work (the fingerprint
    /// backfill) that should wait its turn like any upload.
    pub fn semaphore(&self) -> &tokio::sync::Semaphore {
        &self.permits
    }

    /// Reserve one of the user's slots, or `None` if they already have `limit`
    /// (see [`job_limit`]). The slot is given back automatically when the
    /// returned guard is dropped.
    pub fn try_reserve(&self, user: UserId, limit: usize) -> Option<UserSlot> {
        let mut map = self.per_user.lock().unwrap();
        let count = map.entry(user).or_insert(0);
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(UserSlot {
            per_user: self.per_user.clone(),
            user,
        })
    }

    #[cfg(test)]
    fn in_flight(&self, user: UserId) -> usize {
        self.per_user
            .lock()
            .unwrap()
            .get(&user)
            .copied()
            .unwrap_or(0)
    }
}

/// RAII guard: "Resource Acquisition Is Initialization". Holding it means one
/// slot is taken; `Drop` runs when it goes out of scope (job finished, failed,
/// or even panicked) and frees the slot, so it can never leak.
pub struct UserSlot {
    per_user: Arc<Mutex<HashMap<UserId, usize>>>,
    user: UserId,
}

impl Drop for UserSlot {
    fn drop(&mut self) {
        let mut map = self.per_user.lock().unwrap();
        if let Some(count) = map.get_mut(&self.user) {
            *count -= 1;
            if *count == 0 {
                map.remove(&self.user); // don't keep an entry for every user forever
            }
        }
    }
}

/// Where the audio comes from.
#[derive(Debug, PartialEq)]
pub enum Source {
    /// A file the user sent to the bot.
    Telegram {
        file_id: FileId,
        /// Voice messages are already OGG/Opus: reuse them instead of re-encoding.
        is_voice: bool,
        /// Keep only this part (from a caption or reply with times).
        span: Option<Span>,
    },
    /// Part of a YouTube video, fetched with yt-dlp.
    YouTube(youtube::Clip),
}

impl Source {
    /// Short name for usage stats.
    pub fn kind(&self) -> &'static str {
        match self {
            Source::Telegram {
                is_voice: true,
                span: None,
                ..
            } => "voice",
            Source::Telegram { span: Some(_), .. } => "trimmed upload",
            Source::Telegram { .. } => "upload",
            Source::YouTube(_) => "youtube",
        }
    }
}

/// What the user sent us, already validated by the handler.
#[derive(Debug, PartialEq)]
pub struct Job {
    pub chat: ChatId,
    pub user: UserId,
    /// The user's message with the file or link; statuses and results reply to it.
    pub message: MessageId,
    pub source: Source,
    pub source_unique_id: String,
    pub labels: Option<Labels>,
    /// Fallback title (audio title / file name) when there's no caption.
    /// For YouTube clips the video's own title is used instead.
    pub fallback_title: Option<String>,
}

/// The job's row in the `jobs` table, and what a previous run left behind.
pub struct Tracked {
    pub id: i64,
    /// `Some` when the job is being run again after a restart.
    pub resume: Option<Resume>,
}

impl Tracked {
    /// A job that was just accepted.
    pub fn new(id: i64) -> Self {
        Tracked { id, resume: None }
    }
}

/// Messages the interrupted run had posted.
pub struct Resume {
    /// Its status message: edited to say the job resumes.
    pub status: Option<MessageId>,
    /// A voice it sent but never saved: deleted, a new one is sent.
    pub voice: Option<MessageId>,
}

/// Start processing in the background and return right away.
/// `slot` is held for the whole job and released when the task ends.
/// The job's row (`tracked`) is deleted when it ends, unless a shutdown
/// interrupted it before it started.
pub fn spawn(
    bot: TgBot,
    state: AppState,
    job: Job,
    slot: UserSlot,
    tracked: Tracked,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let _slot = slot;
        let (chat, message) = (job.chat, job.message);
        let activity = state.activity.clone();
        let status = match &tracked.resume {
            None => Status::post(bot.clone(), chat, message, activity, "⏳ Got it…").await,
            Some(r) => {
                let text = persist::RESUMING_TEXT;
                Status::resume(bot.clone(), chat, message, r.status, activity, text).await
            }
        };
        let mut status = match status {
            Ok(s) => s.track(state.pool.clone(), tracked.id),
            Err(e) => {
                log::error!("could not post status: {e}");
                forget(&state, tracked.id).await;
                return;
            }
        };
        if let Err(e) = persist::set_status(&state.pool, tracked.id, status.message_id()).await {
            log::warn!(
                "could not store the status message of job {}: {e:#}",
                tracked.id
            );
        }

        let started = std::time::Instant::now();
        let user = job.user.0 as i64;
        let result = run(&bot, &state, &job, &mut status, &tracked).await;
        if let Err(e) = &result
            && e.downcast_ref::<Interrupted>().is_some()
        {
            // Shutting down before it started: the row stays for the next run.
            // The status is left as it is: editing every queued job's status
            // would not fit in Docker's 10 s, and the next start edits it.
            return;
        }
        // Done one way or another. A saved sound already deleted its row (in
        // the save's transaction); this covers failures and "keep or discard".
        forget(&state, tracked.id).await;
        if matches!(job.source, Source::YouTube(_)) {
            track_ytdlp(&state, &result).await;
        }
        match result {
            // Waiting for an answer: nothing was added (yet).
            Ok(None) => {}
            Ok(Some(id)) => {
                let ms = started.elapsed().as_millis() as i64;
                let added = Event::new(Kind::Added, user).sound(id).ms(ms);
                let added = added.detail(job.source.kind());
                usage::record(&state.pool, added, usage::now()).await;
            }
            Err(e) => {
                let (text, reason) = match e.downcast_ref::<UserError>() {
                    Some(user_error) => (format!("❌ {user_error}"), user_error.0.clone()),
                    None => {
                        log::error!("job for chat {chat} failed: {e:#}");
                        let text = "❌ Something went wrong processing that file. Try again later.";
                        (text.to_string(), "internal error".to_string())
                    }
                };
                let failed = Event::new(Kind::Failed, user).detail(&reason);
                usage::record(&state.pool, failed, usage::now()).await;
                status.set(&text).await;
            }
        }
    })
}

async fn forget(state: &AppState, id: i64) {
    if let Err(e) = persist::delete(&state.pool, id).await {
        log::error!("could not delete job row {id}: {e:#}");
    }
}

/// Watch YouTube imports for signs that yt-dlp is outdated: alert the owner
/// on the 3rd unrecognised yt-dlp failure in a row; any success resets it.
/// Known failures ("private video", "too long") say nothing about yt-dlp.
async fn track_ytdlp(state: &AppState, result: &Result<Option<i64>>) {
    match result {
        Ok(_) => state.ytdlp_streak.ok(),
        Err(e) if e.downcast_ref::<youtube::YtdlpFailed>().is_some() => {
            if state.ytdlp_streak.failed() {
                let text = health::ytdlp_text(health::YTDLP_FAILURES_TO_ALERT);
                storage::notify_owner(&state.cfg, &text).await;
            }
        }
        Err(_) => {}
    }
}

/// Process one job. Returns the new sound's id, or `None` when the sound is
/// waiting for its owner to say "keep" or "discard" (see offer.rs).
async fn run(
    bot: &TgBot,
    state: &AppState,
    job: &Job,
    status: &mut Status,
    tracked: &Tracked,
) -> Result<Option<i64>> {
    let cfg = &state.cfg;

    // 0. Back after a restart: tidy up what the interrupted run left.
    if let Some(resume) = &tracked.resume {
        // It got as far as asking "keep or discard?" and died before deleting
        // its row: the question stands (and holds the voice), nothing to redo.
        if similar::is_pending(&state.pool, &job.source_unique_id).await? {
            let _ = bot.delete_message(job.chat, status.message_id()).await;
            return Ok(None);
        }
        // A voice sent with "💾 Saving…" that was never saved: a new one comes.
        if let Some(voice) = resume.voice {
            let _ = bot.delete_message(job.chat, voice).await;
        }
    }

    // 1a. A YouTube import first waits for the YouTube slot (see `Queue`).
    //     Taken before the general slot, so a waiting import doesn't hold one
    //     that an upload could use. Held until the download is done.
    let youtube_permit = match &job.source {
        Source::YouTube(_) => {
            if state.queue.youtube.available_permits() == 0 {
                status.set(YOUTUBE_WAIT).await;
            }
            let permit = tokio::select! {
                biased;
                _ = state.queue.stopping() => None,
                p = state.queue.youtube.acquire() => Some(p),
            };
            let Some(permit) = permit else {
                return Err(Interrupted.into());
            };
            Some(permit?)
        }
        Source::Telegram { .. } => None,
    };

    // 1b. Wait for a free slot, or for a shutdown. `waiting` is only for the
    //    status message. `biased` checks shutdown first, so a job never starts
    //    once shutdown has begun.
    let ahead = state.queue.waiting.fetch_add(1, Ordering::SeqCst);
    if state.queue.permits.available_permits() == 0 {
        status.set(&queued_text(ahead)).await;
    }
    let permit = tokio::select! {
        biased;
        _ = state.queue.stopping() => None,
        p = state.queue.permits.acquire() => Some(p),
    };
    state.queue.waiting.fetch_sub(1, Ordering::SeqCst);
    let Some(permit) = permit else {
        return Err(Interrupted.into());
    };
    let permit = permit?; // released when dropped
    // Counted (and committed) before any work: a run that kills the bot counts.
    persist::started(&state.pool, tracked.id).await?;

    // Someone may have saved the same file while we waited.
    if let Some(existing) = db::find_by_unique_id(&state.pool, &job.source_unique_id).await? {
        return Err(already_saved(&existing));
    }

    // 2. Download into a private scratch folder (deleted automatically on drop).
    tokio::fs::create_dir_all(cfg.work_dir()).await?;
    let work = tempfile::tempdir_in(cfg.work_dir())?;
    let (input, title_from_source) = match &job.source {
        Source::Telegram { file_id, .. } => {
            status.set("⬇️ Downloading your audio…").await;
            let input = work.path().join("input");
            download(bot, file_id, &input).await?;
            (input, None)
        }
        Source::YouTube(clip) => {
            status.set("⬇️ Downloading the clip from YouTube…").await;
            let got = youtube::download(&cfg.ytdlp_path, clip, work.path()).await?;
            drop(youtube_permit); // the heavy part is over: the next import may start
            (got.path, Some(got.title))
        }
    };

    // 3. Inspect and keep the original audio.
    status.set("🎛️ Processing…").await;
    let probe = media::probe(&input).await.map_err(|e| {
        log::info!("probe failed: {e:#}");
        user_err("I couldn't find any audio in that file.")
    })?;
    // Only part of a Telegram file was asked for? Then it's the slice that
    // must fit the limit, not the whole file.
    let span = match &job.source {
        Source::Telegram { span, .. } => *span,
        Source::YouTube(_) => None,
    };
    let advice = match job.source {
        Source::Telegram { .. } => "Trim it and send it again.",
        Source::YouTube(_) => "Pick a shorter part of the video.",
    };
    let (cut, duration_secs) =
        plan_cut(span, probe.duration_secs, cfg.max_clip_seconds, advice).map_err(user_err)?;
    let original = work.path().join("original.mka");
    // A voice message is resent by file_id (no upload); anything else needs an
    // OGG/Opus version made. A slice is new audio, so it can't reuse the
    // voice's file_id; a YouTube clip is never "already a voice".
    let reuse_voice_id = match &job.source {
        Source::Telegram {
            file_id,
            is_voice: true,
            span: None,
        } => Some(file_id.clone()),
        _ => None,
    };
    let ogg = work.path().join("voice.ogg");
    // One ffmpeg run writes the original, the voice when needed, and the raw
    // samples the fingerprint is computed from: a separate run per output
    // cost a whole extra process each.
    let pcm_path = work.path().join("fingerprint.pcm");
    if reuse_voice_id.is_none() {
        status.set("🎛️ Converting to a voice message…").await;
    }
    let have_pcm = media::extract_for_job(
        &input,
        &original,
        reuse_voice_id.is_none().then_some(ogg.as_path()),
        &probe.audio_codec,
        cut,
        media::Pcm {
            path: &pcm_path,
            rate: fingerprint::SAMPLE_RATE as u32,
        },
    )
    .await?;
    let original_bytes = tokio::fs::metadata(&original).await?.len();

    // Fingerprint it and look for saved sounds that sound the same. A
    // near-duplicate is not refused: the user sees both and chooses (below).
    let checked = offer::check(state, &original, have_pcm.then_some(pcm_path.as_path())).await;
    // The heavy part (download, ffmpeg, fingerprint) is done. What's left is
    // Telegram calls and a DB insert, and Telegram's limit of about one
    // message per second per chat can make those wait a second or more each:
    // free the slot now so the next job's ffmpeg can run meanwhile. The big
    // files go first, so a job without a slot holds only its small outputs
    // (the original and the voice).
    let _ = tokio::fs::remove_file(&input).await;
    let _ = tokio::fs::remove_file(&pcm_path).await;
    drop(permit);
    if !checked.matches.is_empty() {
        offer::ensure_room(&state.pool, job.user).await?;
        offer::show_existing(bot, job.chat, job.message, &checked.matches).await;
    }

    // Cheap early budget check, so we don't upload something we can't keep.
    // The real check happens again under the save lock below.
    let used = used_bytes(&state.pool).await?;
    if !storage::fits(used, original_bytes, cfg.storage_limit_bytes) {
        return Err(user_err(
            "The sound library is full. Ask the bot owner to make room.",
        ));
    }

    // 4. Get a voice version on Telegram: resend by file_id, or upload the
    //    OGG/Opus made above.
    let voice_input = match reuse_voice_id {
        Some(file_id) => InputFile::file_id(file_id),
        None => {
            status.set("📤 Uploading…").await;
            InputFile::file(ogg)
        }
    };
    let sent = bot
        .send_voice(job.chat, voice_input)
        .caption("💾 Saving…")
        .reply_parameters(reply_params(job.message))
        .await?;
    if let Err(e) = persist::set_voice(&state.pool, tracked.id, sent.id).await {
        log::warn!("could not store the voice of job {}: {e:#}", tracked.id);
    }
    let voice = sent.voice().context("Telegram didn't return a voice")?;

    // Similar to something saved: park it and ask, instead of saving.
    if let (false, Some(fp)) = (checked.matches.is_empty(), &checked.fingerprint) {
        let labels = job.labels.clone().unwrap_or_else(|| {
            default_labels(job.fallback_title.as_deref(), title_from_source.as_deref())
        });
        offer::hold_and_ask(
            bot,
            state,
            &offer::Held {
                chat: job.chat,
                user: job.user,
                voice_message: sent.id,
                voice_file_id: &voice.file.id.0,
                voice_unique_id: &voice.file.unique_id.0,
                source_unique_id: &job.source_unique_id,
                labels: &labels,
                original: &original,
                original_bytes,
                duration_secs,
                fingerprint: fp,
                matches: &checked.matches,
            },
        )
        .await?;
        let _ = bot.delete_message(job.chat, status.message_id()).await;
        return Ok(None);
    }

    // 5. Save: budget check + move file + insert, under one lock so two jobs
    //    can't both squeeze into the last few MB.
    let labels = job.labels.clone().unwrap_or_else(|| {
        default_labels(job.fallback_title.as_deref(), title_from_source.as_deref())
    });
    let saved = save(
        state,
        &ToSave {
            source_unique_id: &job.source_unique_id,
            added_by: job.user.0 as i64,
            original: &original,
            original_bytes,
            duration_secs,
            labels: &labels,
            voice_file_id: &voice.file.id.0,
            voice_unique_id: &voice.file.unique_id.0,
            fingerprint: checked.fingerprint.as_deref(),
            job: Some(tracked.id),
        },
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

    warn_if_crossed(cfg, used_before, used_before + original_bytes).await;
    Ok(Some(id))
}

/// Tell the owner when storage first passes the warning level.
pub(crate) async fn warn_if_crossed(cfg: &Config, used_before: u64, used_after: u64) {
    if storage::crossed_warning(used_before, used_after, cfg.storage_warn_bytes) {
        let text = format!(
            "🔊 Sound-meme bot storage is at {} of {}.",
            storage::mb(used_after),
            storage::mb(cfg.storage_limit_bytes)
        );
        storage::notify_owner(cfg, &text).await;
    }
}

/// Bytes counted against the storage limit: saved originals plus audio that
/// is waiting for its owner's answer (see offer.rs).
async fn used_bytes(pool: &sqlx::SqlitePool) -> Result<u64> {
    Ok(db::total_bytes(pool).await? + similar::pending_bytes(pool).await?)
}

/// Everything needed to save one sound; built from a `Job` or from a waiting
/// sound whose owner chose "Keep mine".
pub(crate) struct ToSave<'a> {
    pub source_unique_id: &'a str,
    pub added_by: i64,
    pub original: &'a Path,
    pub original_bytes: u64,
    pub duration_secs: f64,
    pub labels: &'a Labels,
    pub voice_file_id: &'a str,
    pub voice_unique_id: &'a str,
    /// `None` if it could not be computed; the backfill does it later.
    pub fingerprint: Option<&'a [Landmark]>,
    /// The queued job this comes from (see persist.rs): its row is deleted
    /// in the same transaction, so a crash can't leave a saved sound queued.
    pub job: Option<i64>,
}

/// Returns the new sound id and the storage used before it was added.
pub(crate) async fn save(state: &AppState, s: &ToSave<'_>) -> Result<(i64, u64)> {
    let cfg = &state.cfg;
    let _guard = state.save_lock.lock().await;

    // Under the lock, so no other job can save the same file between this
    // check and our insert. Checked before touching the disk: the file name
    // comes from source_unique_id, so a duplicate would overwrite the first
    // sound's original.
    if let Some(existing) = db::find_by_unique_id(&state.pool, s.source_unique_id).await? {
        return Err(already_saved(&existing));
    }

    let used = used_bytes(&state.pool).await?;
    if !storage::fits(used, s.original_bytes, cfg.storage_limit_bytes) {
        return Err(user_err(
            "The sound library is full. Ask the bot owner to make room.",
        ));
    }

    // file_unique_id is URL-safe base64 and YouTube ids are `yt-<id>-<ms>-<ms>`
    // (letters, digits, `-`, `_`), so both are safe file names.
    let relative = format!("originals/{}.mka", s.source_unique_id);
    let dest = cfg.data_dir.join(&relative);
    tokio::fs::create_dir_all(cfg.originals_dir()).await?;
    move_file(s.original, &dest).await?;

    let new = NewSound {
        labels: s.labels.clone(),
        voice_file_id: s.voice_file_id.to_string(),
        voice_unique_id: s.voice_unique_id.to_string(),
        source_unique_id: s.source_unique_id.to_string(),
        original_path: relative,
        original_bytes: s.original_bytes as i64,
        duration_secs: s.duration_secs,
        added_by: s.added_by,
    };
    // The sound and its fingerprint go in together: a saved sound is never
    // invisible to the similarity check.
    let inserted = async {
        let mut tx = state.pool.begin().await?;
        let id = db::insert(&mut *tx, &new).await?;
        if let Some(fp) = s.fingerprint {
            similar::store_fingerprint(&mut *tx, id, fp).await?;
        }
        if let Some(job) = s.job {
            persist::delete(&mut *tx, job).await?;
        }
        tx.commit().await?;
        anyhow::Ok(id)
    }
    .await;
    match inserted {
        Ok(id) => Ok((id, used)),
        Err(e) => {
            // Safe: the check above proved no saved sound owns this file name.
            let _ = tokio::fs::remove_file(&dest).await;
            Err(e)
        }
    }
}

fn already_saved(existing: &db::Sound) -> anyhow::Error {
    user_err(format!(
        "Already saved as sound #{}: {}",
        existing.id, existing.title
    ))
}

/// Decide what to keep of a file that is `media_secs` long: the cut to make
/// (if any) and how long the result will be. Errors are user-facing text.
///
/// - times given: the start must fall inside the file (the end is clamped
///   by ffmpeg, and the span was checked against the limit when parsing);
/// - no times: the whole file must fit the limit.
fn plan_cut(
    span: Option<Span>,
    media_secs: f64,
    max_clip_seconds: u32,
    advice: &str,
) -> Result<(Option<media::Cut>, f64), String> {
    let Some(span) = span else {
        if media::too_long(media_secs, max_clip_seconds) {
            return Err(format!(
                "That's {media_secs:.0} s long; the limit is {max_clip_seconds} s. {advice}"
            ));
        }
        return Ok((None, media_secs));
    };
    let start = span.start_ms as f64 / 1000.0;
    let end = (span.end_ms as f64 / 1000.0).min(media_secs);
    // Less than a tenth of a second left is no clip at all.
    if end - start < 0.1 {
        return Err(format!(
            "That only lasts {media_secs:.1} s, so starting at {start:.1} s is too late. Pick a start inside it."
        ));
    }
    let cut = media::Cut {
        start_secs: start,
        length_secs: end - start,
    };
    Ok((Some(cut), end - start))
}

/// Status text while waiting for a free processing slot.
/// Status while another YouTube import runs (they go one at a time).
pub const YOUTUBE_WAIT: &str = "⏳ Waiting for another YouTube import to finish…";

pub fn queued_text(waiting_ahead: usize) -> String {
    match waiting_ahead {
        0 => "⏳ Waiting for a free slot, you're next…".to_string(),
        1 => "⏳ Queued: 1 file ahead of yours…".to_string(),
        n => format!("⏳ Queued: {n} files ahead of yours…"),
    }
}

/// Empty the scratch folder. Called at startup: whatever an interrupted run
/// left there is useless, because resumed jobs start over in a fresh folder.
///
/// Only what's inside goes: the folder itself may be a mount point (a tmpfs),
/// which can't be removed.
pub async fn clear_scratch(cfg: &Config) {
    let dir = cfg.work_dir();
    let mut entries = match tokio::fs::read_dir(&dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => return log::warn!("could not empty {}: {e}", dir.display()),
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let removed = match entry.file_type().await {
            Ok(t) if t.is_dir() => tokio::fs::remove_dir_all(&path).await,
            _ => tokio::fs::remove_file(&path).await,
        };
        if let Err(e) = removed {
            log::warn!("could not remove {}: {e}", path.display());
        }
    }
}

/// Move a file, like `rename`, but also from one filesystem to another (the
/// work folder can be a RAM disk). Across filesystems it copies to a hidden
/// name next to `to` first and renames that, so `to` never exists half-written,
/// then deletes `from`.
pub(crate) async fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    match tokio::fs::rename(from, to).await {
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
        other => return other,
    }
    let name = to.file_name().unwrap_or_default().to_string_lossy();
    let partial = to.with_file_name(format!(".{name}.partial"));
    let copied = async {
        tokio::fs::copy(from, &partial).await?;
        tokio::fs::File::open(&partial).await?.sync_all().await?;
        tokio::fs::rename(&partial, to).await
    }
    .await;
    if let Err(e) = copied {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(e);
    }
    tokio::fs::remove_file(from).await
}

async fn download(bot: &TgBot, file_id: &FileId, dest: &Path) -> Result<()> {
    // Telegram refuses getFile for files over 20 MB. Usually the handler catches
    // that from the size, but Telegram doesn't always tell us the size.
    let file = bot.get_file(file_id.clone()).await.map_err(|e| {
        log::info!("getFile failed: {e}");
        user_err("Telegram won't let me download that file (bots can only get files up to 20 MB).")
    })?;
    let mut out = tokio::fs::File::create(dest).await?;
    bot.download_file(&file.path, &mut out).await?;
    // teloxide only calls write_all; tokio's File writes in the background, so
    // flush before ffprobe reads it or it may see a truncated file.
    out.flush().await?;
    Ok(())
}

/// Labels for a sound sent without a caption.
///
/// - A file's own name or song title (`fallback`) is read like a caption, so
///   `vine_boom #boom #classic.mp3` becomes "vine boom" tagged boom, classic.
///   That lets the admin drop a folder of well-named files with no typing.
///   Underscores become spaces, since file names rarely have real spaces.
/// - Otherwise the source's own title (a YouTube video's), taken as is: video
///   titles are full of `#shorts`-style hashtags that aren't our tags.
/// - Otherwise "untitled".
pub fn default_labels(fallback: Option<&str>, source_title: Option<&str>) -> Labels {
    if let Some(labels) = fallback.and_then(|f| text::parse_labels(&f.replace('_', " "))) {
        return labels;
    }
    Labels {
        title: text::truncate_chars(source_title.unwrap_or("untitled"), text::MAX_TITLE_CHARS)
            .trim_end()
            .to_string(),
        tags: vec![],
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn source_kinds_name_each_way_of_adding() {
        let tg = |is_voice, span| Source::Telegram {
            file_id: FileId("f".into()),
            is_voice,
            span,
        };
        let span = Some(Span {
            start_ms: 0,
            end_ms: 1000,
        });
        assert_eq!(tg(true, None).kind(), "voice");
        assert_eq!(tg(false, None).kind(), "upload");
        assert_eq!(tg(true, span).kind(), "trimmed upload");
        assert_eq!(tg(false, span).kind(), "trimmed upload");
    }

    fn labels(title: &str, tags: &[&str]) -> Labels {
        Labels {
            title: title.into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
        }
    }

    #[test]
    fn file_names_carry_title_and_tags() {
        assert_eq!(
            default_labels(Some("vine boom #boom #classic"), None),
            labels("vine boom", &["boom", "classic"])
        );
        assert_eq!(
            default_labels(Some("vine_boom_#boom"), None),
            labels("vine boom", &["boom"]),
            "underscores are spaces"
        );
        assert_eq!(
            default_labels(Some("Airhorn #LOUD #loud"), None),
            labels("Airhorn", &["loud"]),
            "tags are lowercased and deduplicated, the title keeps its case"
        );
    }

    #[test]
    fn a_plain_file_name_is_just_the_title() {
        assert_eq!(
            default_labels(Some("track01"), None),
            labels("track01", &[])
        );
        assert_eq!(
            default_labels(Some("bruh"), Some("video title")),
            labels("bruh", &[]),
            "the file name wins over the source title"
        );
    }

    #[test]
    fn only_tags_in_a_file_name_become_the_title() {
        assert_eq!(
            default_labels(Some("#wow #epic"), None),
            labels("wow epic", &["wow", "epic"])
        );
    }

    #[test]
    fn an_unusable_file_name_falls_back() {
        for name in ["", "   ", "___", "#", "# #"] {
            assert_eq!(
                default_labels(Some(name), Some("Video title")),
                labels("Video title", &[]),
                "{name:?}"
            );
            assert_eq!(
                default_labels(Some(name), None),
                labels("untitled", &[]),
                "{name:?}"
            );
        }
    }

    #[test]
    fn source_titles_keep_their_hashtags_as_text() {
        assert_eq!(
            default_labels(None, Some("Funny cat #shorts #viral")),
            labels("Funny cat #shorts #viral", &[])
        );
    }

    #[test]
    fn nothing_at_all_is_untitled() {
        assert_eq!(default_labels(None, None), labels("untitled", &[]));
    }

    #[test]
    fn long_names_are_cut_to_the_title_limit() {
        let long = "a".repeat(text::MAX_TITLE_CHARS + 50);
        let from_file = default_labels(Some(&format!("{long} #tag")), None);
        assert_eq!(from_file.title.chars().count(), text::MAX_TITLE_CHARS);
        assert_eq!(from_file.tags, vec!["tag".to_string()]);
        let from_source = default_labels(None, Some(&long));
        assert_eq!(from_source.title.chars().count(), text::MAX_TITLE_CHARS);
    }

    #[test]
    fn accents_and_emoji_in_file_names_survive() {
        assert_eq!(
            default_labels(Some("canción_épica 🔥 #españa"), None),
            labels("canción épica 🔥", &["españa"])
        );
    }

    /// A config with only `ADMIN_ID` set (or nothing), the rest defaults.
    fn cfg_with_admin(admin: Option<&str>) -> Config {
        let admin = admin.map(str::to_string);
        Config::from_lookup(|k| (k == "ADMIN_ID").then(|| admin.clone()).flatten()).unwrap()
    }

    #[test]
    fn admin_may_queue_a_whole_folder_others_three() {
        let cfg = cfg_with_admin(Some("42"));
        assert_eq!(job_limit(&cfg, UserId(42)), MAX_JOBS_PER_ADMIN);
        assert_eq!(job_limit(&cfg, UserId(7)), MAX_JOBS_PER_USER);
    }

    #[test]
    fn without_an_admin_everyone_gets_the_normal_limit() {
        let cfg = cfg_with_admin(None);
        assert_eq!(job_limit(&cfg, UserId(42)), MAX_JOBS_PER_USER);
        assert_eq!(job_limit(&cfg, UserId(0)), MAX_JOBS_PER_USER);
    }

    #[test]
    fn admin_queue_fills_to_its_own_limit_without_touching_others() {
        let q = Queue::new(2);
        let admin = UserId(42);
        let held: Vec<_> = (0..MAX_JOBS_PER_ADMIN)
            .map(|i| {
                q.try_reserve(admin, MAX_JOBS_PER_ADMIN)
                    .unwrap_or_else(|| panic!("slot {i} refused"))
            })
            .collect();
        assert!(
            q.try_reserve(admin, MAX_JOBS_PER_ADMIN).is_none(),
            "one past the admin limit"
        );
        assert_eq!(q.in_flight(admin), MAX_JOBS_PER_ADMIN);
        assert!(
            q.try_reserve(UserId(7), MAX_JOBS_PER_USER).is_some(),
            "a normal user is unaffected by the admin's queue"
        );
        drop(held);
        assert_eq!(q.in_flight(admin), 0, "every slot came back");
    }

    #[test]
    fn a_limit_of_zero_refuses_everything() {
        let q = Queue::new(2);
        assert!(q.try_reserve(UserId(1), 0).is_none());
        assert_eq!(
            q.in_flight(UserId(1)),
            0,
            "a refusal leaves no entry behind"
        );
    }

    #[test]
    fn users_get_at_most_max_slots() {
        let q = Queue::new(2);
        let me = UserId(1);
        let slots: Vec<_> = (0..MAX_JOBS_PER_USER)
            .map(|_| q.try_reserve(me, MAX_JOBS_PER_USER).unwrap())
            .collect();
        assert!(
            q.try_reserve(me, MAX_JOBS_PER_USER).is_none(),
            "one over the limit"
        );
        assert_eq!(q.in_flight(me), MAX_JOBS_PER_USER);
        drop(slots);
        assert_eq!(q.in_flight(me), 0);
        assert!(
            q.try_reserve(me, MAX_JOBS_PER_USER).is_some(),
            "slots come back after finishing"
        );
    }

    #[test]
    fn users_have_independent_limits() {
        let q = Queue::new(2);
        let _mine: Vec<_> = (0..MAX_JOBS_PER_USER)
            .map(|_| q.try_reserve(UserId(1), MAX_JOBS_PER_USER).unwrap())
            .collect();
        assert!(q.try_reserve(UserId(1), MAX_JOBS_PER_USER).is_none());
        assert!(
            q.try_reserve(UserId(2), MAX_JOBS_PER_USER).is_some(),
            "someone else isn't blocked"
        );
    }

    #[test]
    fn dropping_one_slot_frees_exactly_one() {
        let q = Queue::new(2);
        let a = q.try_reserve(UserId(1), MAX_JOBS_PER_USER).unwrap();
        let _b = q.try_reserve(UserId(1), MAX_JOBS_PER_USER).unwrap();
        drop(a);
        assert_eq!(q.in_flight(UserId(1)), 1);
    }

    #[test]
    fn slot_is_freed_even_if_the_job_panics() {
        let q = Queue::new(2);
        let q2 = q.clone();
        let result = std::thread::spawn(move || {
            let _slot = q2.try_reserve(UserId(1), MAX_JOBS_PER_USER).unwrap();
            panic!("job blew up");
        })
        .join();
        assert!(result.is_err());
        assert_eq!(q.in_flight(UserId(1)), 0);
    }

    #[test]
    fn slots_work_across_threads() {
        let q = Queue::new(2);
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let q = q.clone();
                std::thread::spawn(move || {
                    q.try_reserve(UserId(i % 2), MAX_JOBS_PER_USER).is_some()
                })
            })
            .collect();
        // Slots are dropped inside each thread right away, so every reserve succeeds.
        assert!(handles.into_iter().all(|h| h.join().unwrap()));
        assert_eq!(q.in_flight(UserId(0)), 0);
    }

    #[tokio::test]
    async fn draining_an_idle_queue_returns_at_once() {
        let q = Queue::new(2);
        let t = Instant::now();
        assert_eq!(q.drain(Duration::from_secs(10)).await, 0);
        assert!(t.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn draining_waits_for_running_jobs_but_not_past_the_grace() {
        let q = Queue::new(2);
        let slot = q.try_reserve(UserId(1), MAX_JOBS_PER_USER).unwrap();
        q.shut_down();
        let t = Instant::now();
        assert_eq!(
            q.drain(Duration::from_millis(200)).await,
            1,
            "still running at the deadline"
        );
        assert!(t.elapsed() >= Duration::from_millis(150));
        // The clock started at the first shut_down: calling it again (main
        // does, after the signal handler did) doesn't buy more time.
        q.shut_down();
        let t = Instant::now();
        assert_eq!(q.drain(Duration::from_millis(200)).await, 1);
        assert!(t.elapsed() < Duration::from_millis(100));
        // With time left, it returns as soon as the last job ends.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(slot);
        });
        let t = Instant::now();
        assert_eq!(q.drain(Duration::from_secs(10)).await, 0);
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn stopping_resolves_after_shut_down_even_if_called_before() {
        let q = Queue::new(2);
        let waiting = tokio::spawn({
            let q = q.clone();
            async move { q.stopping().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished());
        q.shut_down();
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap();
        // And a late waiter doesn't miss it.
        tokio::time::timeout(Duration::from_secs(1), q.stopping())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_grace_period_runs_from_the_first_shut_down() {
        let q = Queue::new(2);
        let grace = Duration::from_millis(200);
        let never = tokio::time::timeout(Duration::from_millis(300), q.grace_over(grace)).await;
        assert!(never.is_err(), "no shutdown, no deadline");
        let t = Instant::now();
        q.shut_down();
        tokio::time::sleep(Duration::from_millis(100)).await;
        q.shut_down(); // doesn't restart the clock
        tokio::time::timeout(Duration::from_secs(2), q.grace_over(grace))
            .await
            .unwrap();
        let took = t.elapsed();
        assert!(
            took >= Duration::from_millis(190) && took < Duration::from_millis(290),
            "{took:?}"
        );
    }

    #[tokio::test]
    async fn clearing_the_scratch_folder_removes_leftovers_and_tolerates_none() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_string_lossy().into_owned();
        let cfg = Config::from_lookup(|k| (k == "DATA_DIR").then(|| data.clone())).unwrap();
        clear_scratch(&cfg).await; // no folder yet: fine
        let stale = cfg.work_dir().join(".tmpX").join("deep");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("input"), b"half a file").unwrap();
        std::fs::write(cfg.work_dir().join("loose"), b"x").unwrap();
        clear_scratch(&cfg).await;
        // Emptied, not removed: on the NAS the folder is a tmpfs mount point.
        assert_eq!(std::fs::read_dir(cfg.work_dir()).unwrap().count(), 0);
        assert!(dir.path().exists(), "only the scratch folder's contents go");
    }

    #[tokio::test]
    async fn move_file_moves_within_a_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a"), dir.path().join("b.mka"));
        std::fs::write(&from, b"sound").unwrap();
        move_file(&from, &to).await.unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"sound");
        assert!(!from.exists());
        let missing = move_file(&from, &to).await.unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            std::fs::read(&to).unwrap(),
            b"sound",
            "a failed move changes nothing"
        );
    }

    /// The production case: from a tmpfs to the data volume. Runs where
    /// /dev/shm (a tmpfs on Linux, including CI) is on a different
    /// filesystem than the temp folder; skipped elsewhere (macOS).
    #[cfg(unix)]
    #[tokio::test]
    async fn move_file_copies_across_filesystems() {
        use std::os::unix::fs::MetadataExt;
        let disk = tempfile::tempdir().unwrap();
        let Ok(ram) = tempfile::tempdir_in("/dev/shm") else {
            eprintln!("no /dev/shm here: skipped");
            return;
        };
        let dev = |p: &Path| std::fs::metadata(p).unwrap().dev();
        if dev(ram.path()) == dev(disk.path()) {
            eprintln!("/dev/shm is on the same filesystem here: skipped");
            return;
        }
        let from = ram.path().join("original.mka");
        let to = disk.path().join("yt-abc.mka");
        let body: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        std::fs::write(&from, &body).unwrap();
        move_file(&from, &to).await.unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), body);
        assert!(!from.exists(), "the source is deleted");
        let left: Vec<_> = std::fs::read_dir(disk.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "no .partial left behind: {left:?}");
    }

    // ---- the whole pipeline, against a fake Telegram and the real ffmpeg ----

    use crate::fake_telegram::{bot_for, fake_telegram_with, state_in};

    /// Make a 3 s clip in the given container with ffmpeg's expression
    /// generator: a different pitch pattern for each `pattern`.
    pub(crate) fn make_clip(path: &Path, pattern: &str) {
        // A note with two overtones, so there are enough spectral peaks to fingerprint.
        let expr = format!(
            "0.25*(sin(2*PI*({pattern})*t)+0.6*sin(4*PI*({pattern})*t)+0.4*sin(6*PI*({pattern})*t))"
        );
        let out = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-v", "error", "-f", "lavfi", "-i"])
            .arg(format!("aevalsrc='{expr}':d=3:s=44100"))
            .arg(path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub(crate) fn convert(from: &Path, to: &Path) {
        let out = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-v", "error", "-i"])
            .arg(from)
            .arg(to)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn upload(file: &str, unique: &str, caption: &str) -> Job {
        Job {
            chat: ChatId(42),
            user: UserId(42),
            message: MessageId(1),
            source: Source::Telegram {
                file_id: FileId(file.to_string()),
                is_voice: false,
                span: None,
            },
            source_unique_id: unique.to_string(),
            labels: text::parse_labels(caption),
            fallback_title: None,
        }
    }

    fn pcm(path: &Path) -> media::Pcm<'_> {
        media::Pcm {
            path,
            rate: fingerprint::SAMPLE_RATE as u32,
        }
    }

    #[tokio::test]
    async fn the_jobs_own_samples_give_the_same_fingerprint_as_decoding_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let (original, ogg, raw) = (
            dir.path().join("o.mka"),
            dir.path().join("v.ogg"),
            dir.path().join("fp.pcm"),
        );
        let (wav, mp3) = (dir.path().join("in.wav"), dir.path().join("in.mp3"));
        make_clip(&wav, "300+150*mod(floor(t*7)*5,11)");
        convert(&wav, &mp3);
        // WAV: the original is the same samples, so the landmarks are identical.
        // MP3: the stored copy sits in another container whose encoder-delay
        // handling can shift the start by a frame or two: clearly alike (the shift is not a multiple of the 16 ms frame step), not equal.
        for (input, exact) in [(&wav, true), (&mp3, false)] {
            let p = media::probe(input).await.unwrap();
            for voice in [Some(ogg.as_path()), None] {
                let wrote = media::extract_for_job(
                    input,
                    &original,
                    voice,
                    &p.audio_codec,
                    None,
                    pcm(&raw),
                )
                .await
                .unwrap();
                assert!(wrote);
                let bytes = std::fs::metadata(&raw).unwrap().len() as f64;
                let secs = bytes / 4.0 / fingerprint::SAMPLE_RATE as f64;
                assert!((secs - 3.0).abs() < 0.1, "3 s of samples, got {secs}");
                let fast = fingerprint::fingerprint_pcm(&raw).await.unwrap();
                let slow = fingerprint::fingerprint_file(&original).await.unwrap();
                assert!(!fast.is_empty());
                if exact {
                    assert!(fast == slow, "same samples, same landmarks");
                } else {
                    let m = fingerprint::compare(&fast, &slow);
                    assert!(m.is_similar() && m.aligned > 100, "{m:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_cut_gives_samples_that_still_match_the_stored_original() {
        let dir = tempfile::tempdir().unwrap();
        let (wav, original, raw) = (
            dir.path().join("in.wav"),
            dir.path().join("o.mka"),
            dir.path().join("fp.pcm"),
        );
        make_clip(&wav, "300+150*mod(floor(t*7)*5,11)");
        let cut = media::Cut {
            start_secs: 0.5,
            length_secs: 2.0,
        };
        let p = media::probe(&wav).await.unwrap();
        assert!(
            media::extract_for_job(&wav, &original, None, &p.audio_codec, Some(cut), pcm(&raw))
                .await
                .unwrap()
        );
        let fast = fingerprint::fingerprint_pcm(&raw).await.unwrap();
        let slow = fingerprint::fingerprint_file(&original).await.unwrap();
        let m = fingerprint::compare(&fast, &slow);
        assert!(m.is_similar() && m.similarity > 0.8, "{m:?}");
    }

    #[tokio::test]
    async fn if_the_samples_output_fails_the_job_still_gets_its_original() {
        let dir = tempfile::tempdir().unwrap();
        let (wav, original) = (dir.path().join("in.wav"), dir.path().join("o.mka"));
        make_clip(&wav, "300+150*mod(floor(t*7)*5,11)");
        let p = media::probe(&wav).await.unwrap();
        // The samples can't be written (no such folder): ffmpeg fails, and the
        // job must be repeated without that output rather than lost.
        let nowhere = dir.path().join("no-such-folder").join("fp.pcm");
        let wrote =
            media::extract_for_job(&wav, &original, None, &p.audio_codec, None, pcm(&nowhere))
                .await
                .unwrap();
        assert!(!wrote, "told the caller there are no samples");
        assert!(original.metadata().unwrap().len() > 0);
        assert!(!nowhere.exists());
        // And an input that fails either way is still an error.
        let bad = dir.path().join("bad.wav");
        std::fs::write(&bad, b"not audio").unwrap();
        assert!(
            media::extract_for_job(&bad, &original, None, "pcm_s16le", None, pcm(&nowhere))
                .await
                .is_err()
        );
    }

    /// Two YouTube imports at once: the second waits for the first's download
    /// (they can need ~300 MB each), while an upload doesn't wait for either.
    #[cfg(unix)]
    #[tokio::test]
    async fn youtube_imports_download_one_at_a_time() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("a.wav");
        make_clip(&audio, "300+150*mod(floor(t*7)*5,11)");
        // A fake yt-dlp that notices if another copy is running (mkdir is atomic).
        let (lock, overlap) = (dir.path().join("running"), dir.path().join("overlap"));
        let ytdlp = dir.path().join("yt-dlp");
        std::fs::write(
            &ytdlp,
            format!(
                r#"#!/bin/sh
out=""; prev=""
for a in "$@"; do [ "$prev" = "-o" ] && out="$a"; prev="$a"; done
mkdir "{lock}" 2>/dev/null || touch "{overlap}"
sleep 0.3
cp "{audio}" "$(dirname "$out")/clip.wav"
echo "Clip"
rmdir "{lock}" 2>/dev/null
exit 0
"#,
                lock = lock.display(),
                overlap = overlap.display(),
                audio = audio.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fake = fake_telegram_with(&[], Default::default()).await;
        let bot = bot_for(&fake);
        let mut state = state_in(&dir.path().join("data"), "50").await;
        let data = dir.path().join("data").to_string_lossy().into_owned();
        let path = ytdlp.to_string_lossy().into_owned();
        state.cfg = Arc::new(
            Config::from_lookup(move |k| match k {
                "DATA_DIR" => Some(data.clone()),
                "STORAGE_LIMIT_MB" => Some("50".into()),
                "YTDLP_PATH" => Some(path.clone()),
                _ => None,
            })
            .unwrap(),
        );
        let go = |video: &'static str| {
            let (bot, state) = (bot.clone(), state.clone());
            async move {
                let clip = youtube::Clip {
                    video_id: video.to_string(),
                    start_ms: 0,
                    end_ms: 2_000,
                };
                let job = Job {
                    chat: ChatId(42),
                    user: UserId(42),
                    message: MessageId(1),
                    source_unique_id: clip.unique_id(),
                    source: Source::YouTube(clip),
                    labels: None,
                    fallback_title: None,
                };
                let mut status = Status::post(
                    bot.clone(),
                    job.chat,
                    job.message,
                    state.activity.clone(),
                    "⏳",
                )
                .await
                .unwrap();
                let id = persist::insert(&state.pool, &job).await.unwrap().unwrap();
                let result = run(&bot, &state, &job, &mut status, &Tracked::new(id)).await;
                persist::delete(&state.pool, id).await.unwrap();
                result
            }
        };
        let (a, b) = tokio::join!(go("aaaaaaaaaaa"), go("bbbbbbbbbbb"));
        a.unwrap();
        b.unwrap(); // the same audio: saved, then offered as similar
        assert!(!overlap.exists(), "two yt-dlp ran at the same time");
        let texts =
            fake.calls_to("editMessageText").join("\n") + &fake.calls_to("sendMessage").join("\n");
        assert!(
            texts.contains("another YouTube import"),
            "the second one said it waits: {texts}"
        );
    }

    #[tokio::test]
    async fn a_near_duplicate_is_offered_not_saved_and_a_new_sound_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let clips = dir.path().join("clips");
        std::fs::create_dir_all(&clips).unwrap();
        // Same sound twice (a WAV and an MP3 of it), plus an unrelated one.
        let pitch = "300+150*mod(floor(t*7)*5,11)";
        make_clip(&clips.join("a.wav"), pitch);
        convert(&clips.join("a.wav"), &clips.join("a.mp3"));
        make_clip(&clips.join("b.wav"), "2200-110*mod(floor(t*5)*3,13)");
        let silent = clips.join("silent.wav");
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=d=2",
            ])
            .arg(&silent)
            .output()
            .unwrap();
        assert!(out.status.success());
        let files = ["a.wav", "a.mp3", "b.wav", "silent.wav"]
            .iter()
            .map(|f| (format!("audio/{f}"), std::fs::read(clips.join(f)).unwrap()))
            .collect();
        let fake = fake_telegram_with(&[], files).await;
        let bot = bot_for(&fake);
        let state = state_in(&dir.path().join("data"), "50").await;
        let go = |file: &'static str, unique: &'static str, caption: &'static str| {
            let (bot, state) = (bot.clone(), state.clone());
            async move {
                let job = upload(file, unique, caption);
                let mut status = Status::post(
                    bot.clone(),
                    job.chat,
                    job.message,
                    state.activity.clone(),
                    "⏳",
                )
                .await
                .unwrap();
                // As `spawn` does: a row before, gone after.
                let id = persist::insert(&state.pool, &job).await.unwrap().unwrap();
                let result = run(&bot, &state, &job, &mut status, &Tracked::new(id)).await;
                persist::delete(&state.pool, id).await.unwrap();
                result
            }
        };
        let sounds = || async {
            let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sounds")
                .fetch_one(&state.pool)
                .await
                .unwrap();
            n
        };

        // 1. The first sound is just saved, with a fingerprint.
        go("a.wav", "ua", "airhorn #loud").await.unwrap();
        assert_eq!(sounds().await, 1);
        let (n,): (i64,) = sqlx::query_as("SELECT length(landmarks) FROM fingerprints")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert!(n >= 8 * 20, "it has landmarks ({n} bytes)");
        assert_eq!(fake.calls_to("sendVoice").len(), 1, "just its own voice");

        // 2. The same sound as an MP3: shown next to the old one, not saved.
        go("a.mp3", "ub", "my airhorn").await.unwrap();
        assert_eq!(sounds().await, 1, "waiting, not saved");
        assert_eq!(
            fake.calls_to("sendVoice").len(),
            3,
            "the saved one + the new one"
        );
        let shown = &fake.calls_to("sendVoice")[1];
        assert!(
            shown.contains("voice-1") && shown.contains("Already saved"),
            "{shown}"
        );
        let question = fake.calls_to("editMessageCaption");
        assert!(
            question[1].contains("sounds a lot like") && question[1].contains("keep:1"),
            "{question:?}"
        );
        assert!(state.cfg.data_dir.join("pending/ub.mka").is_file());
        assert!(!state.cfg.data_dir.join("originals/ub.mka").exists());
        assert_eq!(similar::pending_count(&state.pool, 42).await.unwrap(), 1);

        // 3. The same MP3 sent again while it waits is refused.
        let again = go("a.mp3", "ub", "my airhorn").await.unwrap_err();
        assert!(
            again.to_string().contains("already waiting")
                || again.downcast_ref::<UserError>().is_some()
        );
        assert!(
            state.cfg.data_dir.join("pending/ub.mka").is_file(),
            "the waiting audio survives"
        );

        // 4. An unrelated sound is saved normally, and so is silence.
        go("b.wav", "uc", "something else").await.unwrap();
        go("silent.wav", "ud", "nothing").await.unwrap();
        assert_eq!(sounds().await, 3);
        let (empty,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM fingerprints WHERE length(landmarks) = 0")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(empty, 1, "silence is stored as an empty fingerprint");
    }

    /// Run one upload job the way `spawn` does (row before, gone after).
    async fn run_upload(
        bot: &TgBot,
        state: &AppState,
        file: &str,
        unique: &str,
    ) -> Result<Option<i64>> {
        let job = upload(file, unique, "a title");
        let mut status = Status::post(
            bot.clone(),
            job.chat,
            job.message,
            state.activity.clone(),
            "⏳",
        )
        .await
        .unwrap();
        let id = persist::insert(&state.pool, &job).await.unwrap().unwrap();
        let result = run(bot, state, &job, &mut status, &Tracked::new(id)).await;
        persist::delete(&state.pool, id).await.unwrap();
        result
    }

    /// Wait (up to 10 s) until the fake has seen `n` calls to `method`.
    async fn wait_for_calls(fake: &crate::fake_telegram::Fake, method: &str, n: usize) {
        for _ in 0..1000 {
            if fake.calls_to(method).len() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{method} was not called {n} times");
    }

    #[tokio::test]
    async fn the_slot_is_free_while_the_job_waits_on_telegram() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("a.wav");
        make_clip(&clip, "300+150*mod(floor(t*7)*5,11)");
        let files = [("audio/a.wav".to_string(), std::fs::read(&clip).unwrap())].into();
        // sendVoice answers only when the test says so: the job is stuck
        // there, as it is behind Telegram's per-chat rate limit.
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let fake = crate::fake_telegram::fake_telegram_holding(
            &[],
            files,
            Some(("sendVoice", gate.clone())),
        )
        .await;
        let bot = bot_for(&fake);
        let state = state_in(&dir.path().join("data"), "50").await;
        let slots = state.queue.semaphore().available_permits();

        let job = tokio::spawn({
            let (bot, state) = (bot.clone(), state.clone());
            async move { run_upload(&bot, &state, "a.wav", "ua").await }
        });
        wait_for_calls(&fake, "sendVoice", 1).await;

        // Stuck on Telegram: its slot is already back for the next job, and
        // the big files are gone from the scratch folder.
        assert_eq!(state.queue.semaphore().available_permits(), slots);
        let mut left: Vec<String> = std::fs::read_dir(state.cfg.work_dir())
            .unwrap()
            .flat_map(|d| std::fs::read_dir(d.unwrap().path()).unwrap())
            .map(|f| f.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["original.mka", "voice.ogg"]);

        // Telegram answers: the job finishes and saves as usual.
        gate.add_permits(1);
        let id = job.await.unwrap().unwrap();
        assert!(id.is_some(), "saved");
        assert_eq!(state.queue.semaphore().available_permits(), slots);
    }

    #[tokio::test]
    async fn a_job_failing_after_freeing_its_slot_does_not_free_it_twice() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("a.wav");
        make_clip(&clip, "300+150*mod(floor(t*7)*5,11)");
        let files = [("audio/a.wav".to_string(), std::fs::read(&clip).unwrap())].into();
        // The upload fails, after the slot was given back.
        let fake = fake_telegram_with(&["sendVoice"], files).await;
        let bot = bot_for(&fake);
        let state = state_in(&dir.path().join("data"), "50").await;
        let slots = state.queue.semaphore().available_permits();

        assert!(run_upload(&bot, &state, "a.wav", "ua").await.is_err());
        assert_eq!(
            state.queue.semaphore().available_permits(),
            slots,
            "exactly the slots there were: none lost, none extra"
        );
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sounds")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(n, 0, "nothing saved");
    }

    fn span(start_ms: u32, end_ms: u32) -> Option<Span> {
        Some(Span { start_ms, end_ms })
    }

    #[test]
    fn no_times_keeps_the_whole_file_if_it_fits() {
        assert_eq!(plan_cut(None, 12.0, 20, "x"), Ok((None, 12.0)));
        assert_eq!(
            plan_cut(None, 20.5, 20, "x"),
            Ok((None, 20.5)),
            "half a second of slack"
        );
        let err = plan_cut(None, 45.0, 20, "Trim it.").unwrap_err();
        assert!(err.contains("45 s") && err.contains("limit is 20 s") && err.contains("Trim it."));
    }

    #[test]
    fn a_slice_of_a_long_file_is_fine() {
        let (cut, secs) = plan_cut(span(12_000, 20_000), 180.0, 20, "x").unwrap();
        assert_eq!(secs, 8.0);
        assert_eq!(
            cut,
            Some(media::Cut {
                start_secs: 12.0,
                length_secs: 8.0
            })
        );
    }

    #[test]
    fn the_end_is_clamped_to_the_media() {
        let (cut, secs) = plan_cut(span(8_000, 28_000), 10.0, 20, "x").unwrap();
        assert!((secs - 2.0).abs() < 1e-9);
        assert!((cut.unwrap().length_secs - 2.0).abs() < 1e-9);
    }

    #[test]
    fn a_start_past_the_end_is_a_friendly_error() {
        for start in [10_000, 10_050, 30_000] {
            let err = plan_cut(span(start, start + 5_000), 10.0, 20, "x").unwrap_err();
            assert!(err.contains("only lasts 10.0 s"), "{err}");
            assert!(err.contains("Pick a start inside it"));
        }
        assert!(plan_cut(span(9_000, 10_000), 10.0, 20, "x").is_ok());
    }

    #[test]
    fn queue_text_counts() {
        assert!(queued_text(0).contains("next"));
        assert!(queued_text(1).contains("1 file ahead"));
        assert!(queued_text(5).contains("5 files ahead"));
    }

    #[test]
    fn user_errors_are_recognisable_and_others_are_not() {
        let e = user_err("too long");
        assert_eq!(
            e.downcast_ref::<UserError>().unwrap().to_string(),
            "too long"
        );
        let internal = anyhow::anyhow!("disk on fire");
        assert!(internal.downcast_ref::<UserError>().is_none());
    }
}
