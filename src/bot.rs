//! Telegram handlers: commands, incoming files, rename-by-reply, inline search.
//!
//! Handlers stay quick. Heavy work (download, ffmpeg, upload) goes to
//! `jobs::spawn`, which runs in the background. The decisions ("what file is in
//! this message?", "is it too big?", "which page of results?") are pure
//! functions at the bottom so they can be unit-tested without Telegram.

use teloxide::{
    prelude::*,
    types::{FileId, InlineQueryResult, InlineQueryResultCachedVoice, InputFile, Me},
};

use crate::{
    AppState,
    commands::Command,
    db,
    jobs::{self, Job, MAX_JOBS_PER_USER, Source},
    status::reply_params,
    storage,
    text::{self, parse_labels},
    youtube,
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
    bot: Bot,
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
    };
    bot.send_message(msg.chat.id, reply)
        .reply_parameters(reply_params(msg.id))
        .await?;
    Ok(())
}

/// Any non-command message in a private chat.
pub async fn on_message(bot: Bot, msg: Message, me: Me, state: AppState) -> HandlerResult {
    let Some(user) = msg.from.as_ref().map(|u| u.id) else {
        return Ok(());
    };

    // 1. A file with audio in it: check it, then process it in the background.
    if let Some(media) = media_of(&msg) {
        if let Err(why) = precheck(&media, state.cfg.max_clip_seconds) {
            bot.send_message(msg.chat.id, format!("❌ {why}"))
                .reply_parameters(reply_params(msg.id))
                .await?;
            return Ok(());
        }
        let labels = msg.caption().and_then(parse_labels);
        let job = Job {
            chat: msg.chat.id,
            user,
            message: msg.id,
            source: Source::Telegram {
                file_id: media.file_id,
                is_voice: media.is_voice,
            },
            source_unique_id: media.unique_id,
            labels,
            fallback_title: media.fallback_title,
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
                .await?;
            return Ok(());
        }
    }

    // 3. A YouTube link with times.
    let max = state.cfg.max_clip_seconds;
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
                    .await?;
                return Ok(());
            }
        }
    }

    // 4. Anything else.
    bot.send_message(msg.chat.id, fallback_text(max))
        .reply_parameters(reply_params(msg.id))
        .await?;
    Ok(())
}

/// Shared by files and YouTube links: show the existing sound if it's a
/// duplicate, enforce the per-user limit, then process in the background.
async fn enqueue(bot: Bot, state: AppState, job: Job) -> HandlerResult {
    // Exact duplicate (same Telegram file, or same video and times).
    if let Some(existing) = db::find_by_unique_id(&state.pool, &job.source_unique_id).await? {
        bot.send_voice(job.chat, InputFile::file_id(FileId(existing.voice_file_id)))
            .caption(format!(
                "This one is already saved as sound #{}: {}",
                existing.id, existing.title
            ))
            .reply_parameters(reply_params(job.message))
            .await?;
        return Ok(());
    }
    let Some(slot) = state.queue.try_reserve(job.user) else {
        bot.send_message(
            job.chat,
            format!("⏳ You already have {MAX_JOBS_PER_USER} files processing. Send this one again when they're done."),
        )
        .reply_parameters(reply_params(job.message))
        .await?;
        return Ok(());
    };
    jobs::spawn(bot, state, job, slot);
    Ok(())
}

pub async fn on_inline(bot: Bot, q: InlineQuery, state: AppState) -> HandlerResult {
    let offset = parse_offset(&q.offset);
    let sounds = db::search(&state.pool, &q.query, INLINE_PAGE, offset).await?;
    let next = next_offset(offset, sounds.len(), INLINE_PAGE);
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
        .next_offset(next)
        .await?;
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

/// Reject what we can before downloading anything.
pub fn precheck(media: &Media, max_clip_seconds: u32) -> Result<(), String> {
    if media.size > MAX_DOWNLOAD_BYTES {
        return Err(
            "That file is over 20 MB, which is more than Telegram lets bots download.".into(),
        );
    }
    if let Some(d) = media
        .duration
        .filter(|&d| crate::media::too_long(d as f64, max_clip_seconds))
    {
        return Err(format!(
            "That's {d} s long; the limit is {max_clip_seconds} s. Trim it and send it again."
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
        assert!(h.contains("youtu.be/ID 1:23"));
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
            precheck(&media(MAX_DOWNLOAD_BYTES, Some(120)), 120).is_ok(),
            "exactly at limits"
        );
        assert!(precheck(&media(MAX_DOWNLOAD_BYTES + 1, Some(1)), 120).is_err());
        assert!(precheck(&media(1, Some(121)), 120).is_err());
        assert!(
            precheck(&media(1, None), 120).is_ok(),
            "unknown duration is checked later by ffprobe"
        );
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
}
