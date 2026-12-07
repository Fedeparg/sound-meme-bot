//! Telegram handlers: commands, incoming files, rename-by-reply, inline search.
//!
//! Handlers stay quick. Heavy work (download, ffmpeg, upload) goes to
//! `jobs::spawn`, which runs in the background. The decisions ("what file is in
//! this message?", "is it too big?", "which page of results?") are pure
//! functions at the bottom so they can be unit-tested without Telegram.

use teloxide::{
    prelude::*,
    types::{
        ChosenInlineResult, FileId, InlineQueryResult, InlineQueryResultCachedVoice, InputFile, Me,
    },
};

use crate::{
    AppState, TgBot,
    commands::Command,
    db,
    jobs::{self, Job, Source, Tracked},
    persist, similar,
    status::{no_preview, reply_params},
    storage,
    text::{self, parse_labels},
    usage::{self, Event, Kind},
    youtube::{self, ClipError, Span},
};

pub type HandlerResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// Telegram's Bot API only lets bots download files up to 20 MB.
pub const MAX_DOWNLOAD_BYTES: u32 = 20 * 1024 * 1024;
/// Telegram shows at most 50 inline results per page.
pub const INLINE_PAGE: i64 = 50;

/// The /help text. `bot_username` and the clip limit are filled in here.
pub fn help_text(bot_username: &str, max_clip_seconds: u32) -> String {
    format!(
        "🔊 Sound-meme bot

Add a sound: send me a voice message, an audio file or a video. Put the title and #tags in the caption, like:
  bruh moment #bruh #classic

{}

Use a sound: in any chat, type @{bot_username} and a few words, then tap a result.

/mine lists your sounds. /rename and /delete work on your own sounds.",
        youtube::howto(max_clip_seconds)
    )
}

/// Reply to a message that is none of the things we understand.
pub fn fallback_text(max_clip_seconds: u32) -> String {
    format!(
        "Send me a voice message, audio file or video to add a sound, or a YouTube link with a start time (up to {max_clip_seconds} s). /help for more."
    )
}

// ---------- handlers ----------

pub async fn on_command(
    bot: TgBot,
    msg: Message,
    me: Me,
    cmd: Command,
    state: AppState,
) -> HandlerResult {
    let Some(user) = msg.from.as_ref().map(|u| u.id) else {
        return Ok(());
    };
    let reply = match cmd {
        Command::Start | Command::Help => help_text(me.username(), state.cfg.max_clip_seconds),
        Command::Mine => {
            let sounds = db::list_by_user(&state.pool, user.0 as i64, 100).await?;
            if sounds.is_empty() {
                "You haven't added any sounds yet. Send me one!".to_string()
            } else {
                let lines: Vec<String> = sounds
                    .iter()
                    .map(|s| format!("#{} {}", s.id, s.title))
                    .collect();
                format!("Your sounds (newest first):\n{}", lines.join("\n"))
            }
        }
        Command::Rename(args) => match parse_id_and_rest(&args) {
            Some((id, rest)) => rename(&state, user, id, rest).await?,
            None => "Usage: /rename 12 new title #tags".to_string(),
        },
        Command::Delete(args) => match parse_id_and_rest(&args) {
            Some((id, "")) => delete(&state, user, id).await?,
            _ => "Usage: /delete 12".to_string(),
        },
        Command::Storage => {
            let used = db::total_bytes(&state.pool).await?;
            format!(
                "💾 {} of {} used.",
                storage::mb(used),
                storage::mb(state.cfg.storage_limit_bytes)
            )
        }
        Command::Stats if state.cfg.admin_id == Some(user) => {
            let stats = usage::stats(&state.pool, usage::now()).await?;
            usage::format_stats(&stats, state.cfg.storage_limit_bytes)
        }
        Command::Stats => "Only the bot's admin can see usage numbers.".to_string(),
    };
    bot.send_message(msg.chat.id, reply)
        .reply_parameters(reply_params(msg.id))
        .link_preview_options(no_preview())
        .await?;
    Ok(())
}

/// Any non-command message in a private chat.
pub async fn on_message(bot: TgBot, msg: Message, me: Me, state: AppState) -> HandlerResult {
    let Some(user) = msg.from.as_ref().map(|u| u.id) else {
        return Ok(());
    };

    let max = state.cfg.max_clip_seconds;

    // 1. A file with audio in it, or a reply to one (a forward the user wants to
    //    trim or title): check it, then process it in the background.
    if let Some(found) = upload_in(&msg, me.id, max) {
        let reply_error = |why: String| {
            bot.send_message(msg.chat.id, format!("❌ {why}"))
                .reply_parameters(reply_params(msg.id))
                .link_preview_options(no_preview())
        };
        let upload = match found {
            Ok(upload) => upload,
            Err(problem) => {
                // The problem already carries the how-to.
                bot.send_message(msg.chat.id, problem.reply(max))
                    .reply_parameters(reply_params(msg.id))
                    .link_preview_options(no_preview())
                    .await?;
                return Ok(());
            }
        };
        if let Err(why) = precheck(&upload.media, upload.span, max) {
            reply_error(why).await?;
            return Ok(());
        }
        let job = Job {
            chat: msg.chat.id,
            user,
            message: msg.id,
            source_unique_id: upload.unique_id(),
            source: Source::Telegram {
                file_id: upload.media.file_id,
                is_voice: upload.media.is_voice,
                span: upload.span,
            },
            labels: parse_labels(&upload.text),
            fallback_title: upload.media.fallback_title,
        };
        return enqueue(bot, state, job).await;
    }

    // 2. A text reply to one of our "Saved as sound #N" messages: rename it.
    if let (Some(new_text), Some(replied)) = (msg.text(), msg.reply_to_message()) {
        let from_us = replied.from.as_ref().is_some_and(|u| u.id == me.id);
        let id = replied
            .caption()
            .or(replied.text())
            .and_then(text::sound_id_in);
        if let (true, Some(id)) = (from_us, id) {
            let reply = rename(&state, user, id, new_text).await?;
            bot.send_message(msg.chat.id, reply)
                .reply_parameters(reply_params(msg.id))
                .link_preview_options(no_preview())
                .await?;
            return Ok(());
        }
    }

    // 3. A YouTube link with times.
    if let Some(parsed) = msg.text().and_then(|t| youtube::parse_message(t, max)) {
        match parsed {
            Ok(request) => {
                let job = Job {
                    chat: msg.chat.id,
                    user,
                    message: msg.id,
                    source_unique_id: request.clip.unique_id(),
                    source: Source::YouTube(request.clip),
                    labels: parse_labels(&request.rest),
                    // The job fills in the video's title if there's no caption.
                    fallback_title: None,
                };
                return enqueue(bot, state, job).await;
            }
            Err(problem) => {
                bot.send_message(msg.chat.id, problem.reply(max))
                    .reply_parameters(reply_params(msg.id))
                    .link_preview_options(no_preview())
                    .await?;
                return Ok(());
            }
        }
    }

    // 4. Anything else.
    bot.send_message(msg.chat.id, fallback_text(max))
        .reply_parameters(reply_params(msg.id))
        .link_preview_options(no_preview())
        .await?;
    Ok(())
}

/// Shared by files and YouTube links: show the existing sound if it's a
/// duplicate, enforce the per-user limit, then process in the background.
async fn enqueue(bot: TgBot, state: AppState, job: Job) -> HandlerResult {
    // Exact duplicate (same Telegram file, or same video and times).
    if let Some(existing) = db::find_by_unique_id(&state.pool, &job.source_unique_id).await? {
        let refused = Event::new(Kind::Refused, job.user.0 as i64).sound(existing.id);
        usage::record(&state.pool, refused.detail("duplicate"), usage::now()).await;
        bot.send_voice(job.chat, InputFile::file_id(FileId(existing.voice_file_id)))
            .caption(format!(
                "This one is already saved as sound #{}: {}",
                existing.id, existing.title
            ))
            .reply_parameters(reply_params(job.message))
            .await?;
        return Ok(());
    }
    // The same file is already waiting for its owner's "keep or discard".
    if similar::is_pending(&state.pool, &job.source_unique_id).await? {
        bot.send_message(
            job.chat,
            "⏳ That one is already waiting for your answer. Tap Keep mine or Discard on it.",
        )
        .reply_parameters(reply_params(job.message))
        .await?;
        return Ok(());
    }
    let limit = jobs::job_limit(&state.cfg, job.user);
    let Some(slot) = state.queue.try_reserve(job.user, limit) else {
        let refused = Event::new(Kind::Refused, job.user.0 as i64).detail("limit");
        usage::record(&state.pool, refused, usage::now()).await;
        bot.send_message(
            job.chat,
            format!("⏳ You already have {limit} files processing. Send this one again when they're done."),
        )
        .reply_parameters(reply_params(job.message)).link_preview_options(no_preview())
        .await?;
        return Ok(());
    };
    // Written down before it starts, so a restart doesn't lose it.
    let Some(id) = persist::insert(&state.pool, &job).await? else {
        let refused = Event::new(Kind::Refused, job.user.0 as i64).detail("already queued");
        usage::record(&state.pool, refused, usage::now()).await;
        bot.send_message(
            job.chat,
            "⏳ That one is already in the queue. I'll reply on it when it's done.",
        )
        .reply_parameters(reply_params(job.message))
        .await?;
        return Ok(());
    };
    // Dropping the handle doesn't stop the job (only tests wait on it).
    drop(jobs::spawn(bot, state, job, slot, Tracked::new(id)));
    Ok(())
}

pub async fn on_inline(bot: TgBot, q: InlineQuery, state: AppState) -> HandlerResult {
    let offset = parse_offset(&q.offset);
    // Nothing typed yet: one short list of your recent sounds, then the
    // popular ones (no further pages). It differs per person, so Telegram
    // must not cache it for everyone.
    let personal = q.query.trim().is_empty();
    let (sounds, next) = if personal {
        let first_page = offset == 0;
        let sounds = if first_page {
            usage::suggestions(&state.pool, &state.popular, q.from.id.0 as i64).await?
        } else {
            vec![]
        };
        (sounds, String::new())
    } else {
        let sounds = db::search(&state.pool, &q.query, INLINE_PAGE, offset).await?;
        let next = next_offset(offset, sounds.len(), INLINE_PAGE);
        (sounds, next)
    };
    let results = sounds.into_iter().map(|s| {
        InlineQueryResult::CachedVoice(InlineQueryResultCachedVoice::new(
            s.id.to_string(),
            FileId(s.voice_file_id),
            s.title,
        ))
    });
    bot.answer_inline_query(q.id, results)
        // Short cache so newly added sounds show up within seconds.
        .cache_time(5)
        .is_personal(personal)
        .next_offset(next)
        .await?;
    Ok(())
}

/// Someone sent one of our sounds from inline mode: remember it for their
/// "recent" list, the popularity ranking and /stats.
pub async fn on_chosen(r: ChosenInlineResult, state: AppState) -> HandlerResult {
    // Result ids are sound ids (see on_inline); anything else isn't ours.
    if let Ok(id) = r.result_id.parse::<i64>() {
        let sent = Event::new(Kind::Sent, r.from.id.0 as i64).sound(id);
        usage::record(&state.pool, sent, usage::now()).await;
    }
    Ok(())
}

async fn rename(state: &AppState, user: UserId, id: i64, new_text: &str) -> anyhow::Result<String> {
    let Some(sound) = db::get(&state.pool, id).await? else {
        return Ok(format!("There's no sound #{id}."));
    };
    if !state.cfg.can_manage(sound.added_by, user) {
        return Ok("You can only rename sounds you added.".to_string());
    }
    let Some(labels) = parse_labels(new_text) else {
        return Ok("Give me a title, optionally with #tags.".to_string());
    };
    db::rename(&state.pool, id, &labels).await?;
    Ok(format!("✏️ Sound #{id} is now: {}", labels.title))
}

async fn delete(state: &AppState, user: UserId, id: i64) -> anyhow::Result<String> {
    let Some(sound) = db::get(&state.pool, id).await? else {
        return Ok(format!("There's no sound #{id}."));
    };
    if !state.cfg.can_manage(sound.added_by, user) {
        return Ok("You can only delete sounds you added.".to_string());
    }
    if let Some(gone) = db::delete(&state.pool, id).await? {
        let path = state.cfg.data_dir.join(&gone.original_path);
        if let Err(e) = tokio::fs::remove_file(&path).await {
            log::warn!("could not remove {}: {e}", path.display());
        }
    }
    Ok(format!("🗑️ Deleted sound #{id}: {}", sound.title))
}

// ---------- pure helpers (unit-tested below) ----------

/// The audio-carrying file in a message, whatever kind it is.
#[derive(Debug, PartialEq)]
pub struct Media {
    pub file_id: FileId,
    pub unique_id: String,
    pub size: u32,
    /// Telegram tells us the length for voice/audio/video; documents don't have one.
    pub duration: Option<u32>,
    pub is_voice: bool,
    pub fallback_title: Option<String>,
}

pub fn media_of(msg: &Message) -> Option<Media> {
    let media = |file: &teloxide::types::FileMeta, duration, is_voice, title| Media {
        file_id: file.id.clone(),
        unique_id: file.unique_id.0.clone(),
        size: file.size,
        duration,
        is_voice,
        fallback_title: title,
    };
    if let Some(v) = msg.voice() {
        return Some(media(&v.file, Some(v.duration.seconds()), true, None));
    }
    if let Some(a) = msg.audio() {
        let title = a
            .title
            .clone()
            .or_else(|| a.file_name.as_deref().map(file_stem));
        return Some(media(&a.file, Some(a.duration.seconds()), false, title));
    }
    if let Some(v) = msg.video() {
        let title = v.file_name.as_deref().map(file_stem);
        return Some(media(&v.file, Some(v.duration.seconds()), false, title));
    }
    if let Some(n) = msg.video_note() {
        return Some(media(&n.file, Some(n.duration.seconds()), false, None));
    }
    if let Some(d) = msg.document() {
        let title = d.file_name.as_deref().map(file_stem);
        return Some(media(&d.file, None, false, title));
    }
    None
}

/// What to do with a message that carries (or replies to) audio.
#[derive(Debug, PartialEq)]
pub struct Upload {
    pub media: Media,
    /// The part to keep, if the text started with times.
    pub span: Option<Span>,
    /// Title and `#tags` (what's left of the text after the times).
    pub text: String,
}

impl Upload {
    /// Duplicate-detection key. A whole upload keeps Telegram's plain
    /// `file_unique_id`; a slice adds its times, so two different slices of one
    /// voice note are different sounds and the same slice twice is a duplicate.
    /// Telegram's id is URL-safe base64 and the rest is digits and `-`, so it
    /// is a safe file name (`originals/<id>.mka`).
    pub fn unique_id(&self) -> String {
        match self.span {
            None => self.media.unique_id.clone(),
            Some(span) => format!("{}-{}-{}", self.media.unique_id, span.start_ms, span.end_ms),
        }
    }
}

/// Find the audio a message wants added, and the times and labels with it:
///
/// 1. the message has audio itself: the times come from its caption;
/// 2. the message is a text reply to someone else's audio (a forward: Telegram
///    can't add a caption when forwarding): the times come from the reply's
///    text and the audio from `reply_to_message`, so nothing needs storing.
///
/// Replies to the bot's own messages are not uploads (they rename), and text
/// containing a YouTube link goes to the YouTube path instead.
/// `None`: nothing to upload here.
pub fn upload_in(
    msg: &Message,
    me: UserId,
    max_clip_seconds: u32,
) -> Option<Result<Upload, ClipError>> {
    let (media, text) = match media_of(msg) {
        Some(media) => (media, msg.caption().unwrap_or("")),
        None => {
            let text = msg.text()?;
            let replied = msg.reply_to_message()?;
            if replied.from.as_ref().is_some_and(|u| u.id == me)
                || youtube::parse_message(text, max_clip_seconds).is_some()
            {
                return None;
            }
            (media_of(replied)?, text)
        }
    };
    Some(
        youtube::parse_upload_text(text, max_clip_seconds).map(|(span, text)| Upload {
            media,
            span,
            text,
        }),
    )
}

/// Reject what we can before downloading anything.
///
/// With times, the span was already checked against the limit when parsing, so
/// the file's own length doesn't matter (a 3-minute recording is fine if you
/// keep 12 s of it). Where the start falls inside the file is checked after
/// ffprobe, because Telegram rounds durations and documents have none.
pub fn precheck(media: &Media, span: Option<Span>, max_clip_seconds: u32) -> Result<(), String> {
    if media.size > MAX_DOWNLOAD_BYTES {
        return Err(
            "That file is over 20 MB, which is more than Telegram lets bots download.".into(),
        );
    }
    if span.is_none()
        && let Some(d) = media
            .duration
            .filter(|&d| crate::media::too_long(d as f64, max_clip_seconds))
    {
        return Err(format!(
            "That's {d} s; sounds are max {max_clip_seconds} s. Reply to your voice note with the part you want, e.g. 0:12 or 0:12 0:20 title #tags."
        ));
    }
    Ok(())
}

/// "funny.clip.mp3" -> "funny.clip"
fn file_stem(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_string(),
        _ => name.to_string(),
    }
}

/// "12 new title #tags" -> (12, "new title #tags")
pub fn parse_id_and_rest(args: &str) -> Option<(i64, &str)> {
    let args = args.trim();
    let (id, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    Some((id.trim_start_matches('#').parse().ok()?, rest.trim()))
}

/// Telegram echoes back the `next_offset` we gave; anything odd means "start".
pub fn parse_offset(offset: &str) -> i64 {
    offset.parse().ok().filter(|&o: &i64| o >= 0).unwrap_or(0)
}

/// Empty string tells Telegram there are no more pages.
pub fn next_offset(offset: i64, got: usize, page: i64) -> String {
    if got as i64 == page {
        (offset + page).to_string()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_mentions_the_bot_and_the_configured_limit() {
        let h = help_text("memebot", 20);
        assert!(h.contains("@memebot"));
        assert!(h.contains("at most 20 s"));
        assert!(h.contains("youtu.be/dQw4w9WgXcQ 0:43"));
        let h = help_text("memebot", 8);
        assert!(h.contains("at most 8 s"));
        assert!(!h.contains("20 s"));
    }

    #[test]
    fn help_still_explains_uploads_and_commands() {
        let h = help_text("b", 20);
        assert!(h.contains("voice message"));
        assert!(h.contains("/mine"));
        assert!(!h.contains('{'), "no unfilled placeholder: {h}");
    }

    #[test]
    fn fallback_text_mentions_youtube_and_the_limit() {
        let t = fallback_text(15);
        assert!(t.contains("YouTube"));
        assert!(t.contains("15 s"));
    }

    /// Build a Telegram `Message` from JSON, the same way teloxide parses real updates.
    fn message(extra: serde_json::Value) -> Message {
        let mut base = serde_json::json!({
            "message_id": 10,
            "date": 0,
            "chat": { "id": 1, "type": "private", "first_name": "A" },
            "from": { "id": 1, "is_bot": false, "first_name": "A" },
        });
        base.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let msg: Message = serde_json::from_value(base).expect("valid message JSON");
        // teloxide turns a message it can't fully parse into `Empty` instead of failing,
        // so make sure our fixtures are realistic enough to parse.
        assert!(
            !matches!(msg.kind, teloxide::types::MessageKind::Empty {}),
            "fixture didn't parse"
        );
        msg
    }

    fn file(id: &str) -> serde_json::Value {
        serde_json::json!({
            "file_id": format!("fid-{id}"),
            "file_unique_id": id,
            "file_size": 1000,
            "mime_type": "audio/ogg",
        })
    }

    fn with(mut base: serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
        base.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        base
    }

    #[test]
    fn voice_is_detected_as_voice() {
        let m = message(
            serde_json::json!({ "voice": with(file("v"), serde_json::json!({"duration": 3})) }),
        );
        let media = media_of(&m).unwrap();
        assert!(media.is_voice);
        assert_eq!(media.unique_id, "v");
        assert_eq!(media.duration, Some(3));
        assert_eq!(media.fallback_title, None);
    }

    #[test]
    fn audio_uses_its_title_then_file_name() {
        let titled = message(serde_json::json!({ "audio": with(file("a"),
            serde_json::json!({"duration": 5, "title": "Song", "file_name": "x.mp3"})) }));
        assert_eq!(
            media_of(&titled).unwrap().fallback_title.as_deref(),
            Some("Song")
        );

        let untitled = message(serde_json::json!({ "audio": with(file("a"),
            serde_json::json!({"duration": 5, "file_name": "funny.clip.mp3"})) }));
        let media = media_of(&untitled).unwrap();
        assert_eq!(media.fallback_title.as_deref(), Some("funny.clip"));
        assert!(!media.is_voice);
    }

    #[test]
    fn video_and_document_are_accepted() {
        let video = message(serde_json::json!({ "video": with(file("vid"),
            serde_json::json!({"duration": 7, "width": 1, "height": 1})) }));
        assert_eq!(media_of(&video).unwrap().duration, Some(7));

        let doc = message(
            serde_json::json!({ "document": with(file("d"), serde_json::json!({"file_name": "a.wav"})) }),
        );
        let media = media_of(&doc).unwrap();
        assert_eq!(media.duration, None, "documents have no duration");
        assert_eq!(media.fallback_title.as_deref(), Some("a"));
    }

    #[test]
    fn plain_text_has_no_media() {
        assert_eq!(
            media_of(&message(serde_json::json!({ "text": "hi" }))),
            None
        );
    }

    fn media(size: u32, duration: Option<u32>) -> Media {
        Media {
            file_id: FileId("f".into()),
            unique_id: "u".into(),
            size,
            duration,
            is_voice: false,
            fallback_title: None,
        }
    }

    #[test]
    fn precheck_limits() {
        assert!(
            precheck(&media(MAX_DOWNLOAD_BYTES, Some(120)), None, 120).is_ok(),
            "exactly at limits"
        );
        assert!(precheck(&media(MAX_DOWNLOAD_BYTES + 1, Some(1)), None, 120).is_err());
        assert!(precheck(&media(1, Some(121)), None, 120).is_err());
        assert!(
            precheck(&media(1, None), None, 120).is_ok(),
            "unknown duration is checked later by ffprobe"
        );
    }

    #[test]
    fn too_long_without_times_gets_a_hint_with_the_configured_limit() {
        let why = precheck(&media(1, Some(45)), None, 20).unwrap_err();
        assert!(why.contains("45 s"), "{why}");
        assert!(why.contains("max 20 s"), "{why}");
        assert!(why.contains("Reply to your voice note"), "{why}");
        assert!(why.contains("0:12 0:20 title #tags"), "{why}");
        assert!(
            precheck(&media(1, Some(45)), None, 8)
                .unwrap_err()
                .contains("max 8 s")
        );
    }

    #[test]
    fn precheck_with_times_ignores_the_files_length() {
        let span = Some(Span {
            start_ms: 12_000,
            end_ms: 20_000,
        });
        assert!(precheck(&media(1, Some(600)), span, 20).is_ok());
        assert!(
            precheck(&media(1, Some(3)), span, 20).is_ok(),
            "start vs length is checked after ffprobe"
        );
    }

    #[test]
    fn precheck_still_rejects_big_files_with_times() {
        let span = Some(Span {
            start_ms: 0,
            end_ms: 1_000,
        });
        assert!(precheck(&media(MAX_DOWNLOAD_BYTES + 1, Some(5)), span, 20).is_err());
    }

    // ---- uploads: captions, replies and forwards ----

    const ME: UserId = UserId(777);

    fn voice_json(id: &str, duration: u32) -> serde_json::Value {
        with(file(id), serde_json::json!({ "duration": duration }))
    }

    /// A message from the bot itself (id 777).
    fn from_bot(extra: serde_json::Value) -> serde_json::Value {
        with(
            serde_json::json!({
                "message_id": 5, "date": 0,
                "chat": { "id": 1, "type": "private", "first_name": "A" },
                "from": { "id": 777, "is_bot": true, "first_name": "Bot", "username": "bot" },
            }),
            extra,
        )
    }

    /// A message from the user (id 1).
    fn from_user(extra: serde_json::Value) -> serde_json::Value {
        with(
            serde_json::json!({
                "message_id": 4, "date": 0,
                "chat": { "id": 1, "type": "private", "first_name": "A" },
                "from": { "id": 1, "is_bot": false, "first_name": "A" },
            }),
            extra,
        )
    }

    fn upload(m: &Message) -> Upload {
        upload_in(m, ME, 20).expect("an upload").expect("valid")
    }

    fn span(start_ms: u32, end_ms: u32) -> Option<Span> {
        Some(Span { start_ms, end_ms })
    }

    #[test]
    fn caption_without_times_is_a_whole_upload() {
        let m = message(serde_json::json!({
            "voice": voice_json("v", 5), "caption": "bruh moment #bruh" }));
        let u = upload(&m);
        assert_eq!(u.span, None);
        assert_eq!(u.text, "bruh moment #bruh");
        assert_eq!(u.unique_id(), "v");
    }

    #[test]
    fn caption_with_times_trims() {
        let m = message(serde_json::json!({
            "voice": voice_json("v", 60), "caption": "0:05 0:12 bruh moment #bruh" }));
        let u = upload(&m);
        assert_eq!(u.span, span(5_000, 12_000));
        assert_eq!(u.text, "bruh moment #bruh");
        assert_eq!(u.unique_id(), "v-5000-12000");
    }

    #[test]
    fn caption_title_starting_with_a_number_is_not_trimmed() {
        let m = message(serde_json::json!({
            "audio": voice_json("a", 5), "caption": "300 spartans #epic" }));
        let u = upload(&m);
        assert_eq!(u.span, None);
        assert_eq!(u.text, "300 spartans #epic");
    }

    #[test]
    fn no_caption_is_a_whole_upload_with_no_text() {
        let m = message(serde_json::json!({ "voice": voice_json("v", 5) }));
        let u = upload(&m);
        assert_eq!((u.span, u.text.as_str()), (None, ""));
    }

    #[test]
    fn bad_times_in_a_caption_are_reported() {
        let m = message(serde_json::json!({
            "voice": voice_json("v", 5), "caption": "1:5 title" }));
        assert!(matches!(
            upload_in(&m, ME, 20).unwrap(),
            Err(ClipError::BadTime(_))
        ));
        let m = message(serde_json::json!({
            "voice": voice_json("v", 99), "caption": "0:00 1:00" }));
        assert!(matches!(
            upload_in(&m, ME, 20).unwrap(),
            Err(ClipError::TooLong { .. })
        ));
    }

    #[test]
    fn replying_to_a_forwarded_voice_with_times_trims_it() {
        let m = message(serde_json::json!({
            "text": "0:05 0:12 bruh #bruh",
            "reply_to_message": from_user(serde_json::json!({
                "voice": voice_json("fwd", 60), "forward_origin": {
                    "type": "user", "date": 0,
                    "sender_user": { "id": 9, "is_bot": false, "first_name": "B" } } })),
        }));
        let u = upload(&m);
        assert_eq!(u.media.unique_id, "fwd");
        assert_eq!(u.media.file_id, FileId("fid-fwd".into()));
        assert!(u.media.is_voice);
        assert_eq!(u.span, span(5_000, 12_000));
        assert_eq!(u.text, "bruh #bruh");
        assert_eq!(u.unique_id(), "fwd-5000-12000");
    }

    #[test]
    fn replying_with_only_a_start_keeps_the_maximum() {
        let m = message(serde_json::json!({
            "text": "0:05",
            "reply_to_message": from_user(serde_json::json!({ "voice": voice_json("f", 60) })),
        }));
        assert_eq!(upload(&m).span, span(5_000, 25_000));
    }

    #[test]
    fn replying_with_just_a_title_titles_the_whole_media() {
        let m = message(serde_json::json!({
            "text": "bruh #bruh",
            "reply_to_message": from_user(serde_json::json!({ "voice": voice_json("f", 5) })),
        }));
        let u = upload(&m);
        assert_eq!((u.span, u.text.as_str()), (None, "bruh #bruh"));
        assert_eq!(u.unique_id(), "f");
    }

    #[test]
    fn reply_to_audio_and_video_work_too() {
        for field in ["audio", "video"] {
            let mut inner = voice_json("m", 60);
            inner.as_object_mut().unwrap().extend(
                serde_json::json!({ "width": 1, "height": 1 })
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            let m = message(serde_json::json!({
                "text": "0:05",
                "reply_to_message": from_user(serde_json::json!({ field: inner })),
            }));
            assert_eq!(upload(&m).media.unique_id, "m", "{field}");
        }
    }

    #[test]
    fn replying_to_the_bots_own_message_is_not_an_upload() {
        // The bot's "Saved as sound #N" voice: replying renames it instead.
        let m = message(serde_json::json!({
            "text": "new title",
            "reply_to_message": from_bot(serde_json::json!({
                "voice": voice_json("saved", 5),
                "caption": "✅ Saved as sound #3: old" })),
        }));
        assert!(upload_in(&m, ME, 20).is_none());
    }

    #[test]
    fn replying_to_a_message_without_media_falls_through() {
        let m = message(serde_json::json!({
            "text": "0:05",
            "reply_to_message": from_user(serde_json::json!({ "text": "just words" })),
        }));
        assert!(upload_in(&m, ME, 20).is_none());
        // and plain text without a reply
        assert!(upload_in(&message(serde_json::json!({ "text": "0:05" })), ME, 20).is_none());
    }

    #[test]
    fn a_youtube_link_in_a_reply_goes_to_the_youtube_path() {
        let m = message(serde_json::json!({
            "text": "youtu.be/dQw4w9WgXcQ 0:05",
            "reply_to_message": from_user(serde_json::json!({ "voice": voice_json("f", 5) })),
        }));
        assert!(upload_in(&m, ME, 20).is_none());
    }

    #[test]
    fn media_in_the_message_wins_over_media_in_the_reply() {
        let m = message(serde_json::json!({
            "voice": voice_json("new", 5), "caption": "0:01 0:02",
            "reply_to_message": from_user(serde_json::json!({ "voice": voice_json("old", 5) })),
        }));
        assert_eq!(upload(&m).media.unique_id, "new");
    }

    #[test]
    fn upload_limit_comes_from_the_argument() {
        let m = message(serde_json::json!({
            "voice": voice_json("v", 60), "caption": "0:00 0:30" }));
        assert!(upload_in(&m, ME, 20).unwrap().is_err());
        assert!(upload_in(&m, ME, 30).unwrap().is_ok());
    }

    // ---- unique ids ----

    fn upload_with(unique: &str, span: Option<Span>) -> Upload {
        Upload {
            media: Media {
                unique_id: unique.into(),
                ..media(1, None)
            },
            span,
            text: String::new(),
        }
    }

    #[test]
    fn whole_uploads_keep_the_plain_unique_id() {
        assert_eq!(upload_with("AgADabc-_", None).unique_id(), "AgADabc-_");
    }

    #[test]
    fn different_slices_are_different_sounds_and_the_same_slice_is_a_duplicate() {
        let a = upload_with("AgADabc", span(5_000, 12_000)).unique_id();
        let b = upload_with("AgADabc", span(5_000, 12_000)).unique_id();
        let c = upload_with("AgADabc", span(6_000, 12_000)).unique_id();
        let d = upload_with("AgADabc", span(5_000, 13_000)).unique_id();
        let whole = upload_with("AgADabc", None).unique_id();
        assert_eq!(a, b);
        for other in [&c, &d, &whole] {
            assert_ne!(&a, other);
        }
        assert_eq!(a, "AgADabc-5000-12000");
    }

    #[test]
    fn slice_ids_are_filesystem_safe() {
        let id = upload_with("AgADabc-_Z9", span(0, 86_400_000)).unique_id();
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "{id}"
        );
        let p = std::path::Path::new("/data/originals").join(format!("{id}.mka"));
        assert_eq!(p.parent(), Some(std::path::Path::new("/data/originals")));
    }

    #[test]
    fn same_slice_written_differently_has_the_same_id() {
        let a =
            message(serde_json::json!({ "voice": voice_json("v", 60), "caption": "0:05 0:12 x" }));
        let b =
            message(serde_json::json!({ "voice": voice_json("v", 60), "caption": "5-12.0 other" }));
        assert_eq!(upload(&a).unique_id(), upload(&b).unique_id());
    }

    #[test]
    fn file_stems() {
        assert_eq!(file_stem("a.mp3"), "a");
        assert_eq!(file_stem("a.b.mp3"), "a.b");
        assert_eq!(file_stem("noext"), "noext");
        assert_eq!(file_stem(".hidden"), ".hidden");
    }

    #[test]
    fn id_and_rest() {
        assert_eq!(
            parse_id_and_rest("12 new title #x"),
            Some((12, "new title #x"))
        );
        assert_eq!(parse_id_and_rest("  #12  "), Some((12, "")));
        assert_eq!(parse_id_and_rest("12"), Some((12, "")));
        assert_eq!(parse_id_and_rest(""), None);
        assert_eq!(parse_id_and_rest("abc def"), None);
    }

    #[test]
    fn inline_paging() {
        assert_eq!(parse_offset(""), 0);
        assert_eq!(parse_offset("50"), 50);
        assert_eq!(parse_offset("-5"), 0);
        assert_eq!(parse_offset("junk"), 0);
        assert_eq!(next_offset(0, 50, 50), "50");
        assert_eq!(next_offset(50, 3, 50), "");
        assert_eq!(next_offset(0, 0, 50), "");
    }

    // ---- enqueue, against a fake Telegram ----

    use teloxide::types::MessageId;

    use crate::fake_telegram::{bot_for, fake_telegram, restarted, state_in};

    fn queued_job(unique: &str) -> Job {
        Job {
            chat: ChatId(42),
            user: UserId(7),
            message: MessageId(1),
            source: Source::Telegram {
                file_id: FileId("f".into()),
                is_voice: false,
                span: None,
            },
            source_unique_id: unique.into(),
            labels: None,
            fallback_title: None,
        }
    }

    #[tokio::test]
    async fn a_file_already_in_the_queue_is_refused_and_frees_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let fake = fake_telegram(&[]).await;
        let bot = bot_for(&fake);
        let before = state_in(&dir.path().join("data"), "50").await;
        // A killed run left this file queued; after the restart it is sent again.
        persist::insert(&before.pool, &queued_job("same"))
            .await
            .unwrap();
        let state = restarted(&before);
        enqueue(bot, state.clone(), queued_job("same"))
            .await
            .unwrap();

        let replies = fake.calls_to("sendMessage");
        assert!(
            replies.len() == 1 && replies[0].contains("already in the queue"),
            "{replies:?}"
        );
        let (rows,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM jobs")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1, "still queued once");
        let (detail,): (String,) =
            sqlx::query_as("SELECT detail FROM events WHERE kind = 'refused'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(detail, "already queued");
        let slots: Vec<_> = (0..jobs::MAX_JOBS_PER_USER)
            .map(|_| state.queue.try_reserve(UserId(7), jobs::MAX_JOBS_PER_USER))
            .collect();
        assert!(
            slots.iter().all(Option::is_some),
            "the refused file gave its slot back"
        );
    }
}
