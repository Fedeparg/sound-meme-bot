//! The Telegram side of "this sounds like something we already have".
//!
//! When a new sound is very similar to saved ones, the job does not refuse it
//! and does not save it silently. It shows the user the existing sounds, puts
//! the new one under a question with two buttons, and waits:
//!
//! - **Keep mine**: saved like any other sound (the budget and exact-duplicate
//!   checks run again, under the save lock).
//! - **Discard**: the audio is deleted, and so is the voice message we sent
//!   for it (or, if Telegram refuses, its caption says it was discarded).
//!
//! The user can only ever keep or discard *their own* new sound. Nothing here
//! replaces or removes a saved sound, and only the user who sent the new
//! sound can press its buttons.
//!
//! The waiting sound lives in the database (`pending_sounds`) and its audio in
//! `DATA_DIR/pending/`, so a restart (every deploy is one) forgets nothing. A
//! question nobody answers is dropped after a day.

use std::{
    collections::HashSet,
    path::Path,
    time::{Duration, SystemTime},
};

use anyhow::Result;
use teloxide::{
    prelude::*,
    types::{
        CallbackQuery, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, InputFile, MessageId,
    },
};

use crate::{
    AppState, TgBot,
    bot::HandlerResult,
    fingerprint::{self, Landmark},
    jobs::{self, ToSave, user_err},
    similar::{self, Candidate, Choice, MAX_PENDING_PER_USER, NewPending, PENDING_TTL_SECS},
    status::reply_params,
    text::{self, Labels},
    usage::{self, Event, Kind},
};

// Checked when compiling: a question must outlive the orphan grace period,
// or a live one could be mistaken for garbage.
const _: () = assert!(PENDING_TTL_SECS > ORPHAN_GRACE.as_secs() as i64);
const _: () = assert!(MAX_PENDING_PER_USER >= 1);

/// How often expired questions are cleaned up.
const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);
/// A file in `pending/` with no database row is only deleted once it is this
/// old: a fresh one may belong to an offer that is being set up right now.
const ORPHAN_GRACE: Duration = Duration::from_secs(60 * 60);

pub const NOT_OPEN: &str = "This question is no longer open, or it isn't yours.";
const DISCARDED: &str = "🗑️ Discarded. Thanks for checking first!";
const EXPIRED: &str = "⌛ You didn't answer in time, so this one was discarded.";

/// The fingerprint of a new clip and the saved sounds it resembles.
pub struct Checked {
    /// `None` if it could not be computed (the sound is saved anyway and the
    /// backfill fills it in later).
    pub fingerprint: Option<Vec<Landmark>>,
    pub matches: Vec<Candidate>,
}

/// Fingerprint a new sound and look for similar saved sounds. `pcm` is the
/// decoded samples the job's ffmpeg run already wrote; without them (or if
/// they cannot be read) the stored `original` is decoded again. Never fails: if
/// anything goes wrong it is logged and the sound is treated as new, because
/// this check is a courtesy and must not stop anyone from adding sounds.
pub async fn check(state: &AppState, original: &Path, pcm: Option<&Path>) -> Checked {
    let from_pcm = match pcm {
        Some(pcm) => fingerprint::fingerprint_pcm(pcm)
            .await
            .map_err(|e| log::warn!("could not read the decoded samples: {e:#}"))
            .ok(),
        None => None,
    };
    let fp = match match from_pcm {
        Some(fp) => Ok(fp),
        None => fingerprint::fingerprint_file(original).await,
    } {
        Ok(fp) => fp,
        Err(e) => {
            log::warn!("could not fingerprint a new sound: {e:#}");
            return Checked {
                fingerprint: None,
                matches: Vec::new(),
            };
        }
    };
    let matches = similar::find_similar(&state.pool, &fp)
        .await
        .unwrap_or_else(|e| {
            log::warn!("similarity search failed: {e:#}");
            Vec::new()
        });
    Checked {
        fingerprint: Some(fp),
        matches,
    }
}

/// Refuse (politely) if the user already has too many questions open.
pub async fn ensure_room(pool: &sqlx::SqlitePool, user: UserId) -> Result<()> {
    if similar::pending_count(pool, user.0 as i64).await? >= MAX_PENDING_PER_USER {
        return Err(user_err(format!(
            "You already have {MAX_PENDING_PER_USER} sounds waiting for your answer. \
             Tap Keep mine or Discard on those first."
        )));
    }
    Ok(())
}

/// Send the saved sounds that resemble the new one, so the user can compare by
/// listening. Best effort: a voice Telegram no longer has is skipped.
pub async fn show_existing(bot: &TgBot, chat: ChatId, reply_to: MessageId, matches: &[Candidate]) {
    for c in matches {
        let sent = bot
            .send_voice(
                chat,
                InputFile::file_id(c.sound.voice_file_id.clone().into()),
            )
            .caption(similar::existing_caption(
                c.sound.id,
                &c.sound.title,
                &c.score,
            ))
            .reply_parameters(reply_params(reply_to))
            .await;
        if let Err(e) = sent {
            log::warn!("could not show sound #{}: {e}", c.sound.id);
        }
    }
}

/// Everything needed to park a new sound and ask about it.
pub struct Held<'a> {
    pub chat: ChatId,
    pub user: UserId,
    /// The voice message we already sent for the new sound; the question goes under it.
    pub voice_message: MessageId,
    pub voice_file_id: &'a str,
    pub voice_unique_id: &'a str,
    pub source_unique_id: &'a str,
    pub labels: &'a Labels,
    pub original: &'a Path,
    pub original_bytes: u64,
    pub duration_secs: f64,
    pub fingerprint: &'a [Landmark],
    pub matches: &'a [Candidate],
}

/// Park the new sound (audio into `pending/`, a row in the database) and put
/// the question with its two buttons under the voice message. On any failure
/// everything is undone and the voice message deleted.
pub async fn hold_and_ask(bot: &TgBot, state: &AppState, h: &Held<'_>) -> Result<()> {
    let cfg = &state.cfg;
    let dest = cfg.data_dir.join(similar::pending_path(h.source_unique_id));
    let undo_message = || async {
        let _ = bot.delete_message(h.chat, h.voice_message).await;
    };

    tokio::fs::create_dir_all(cfg.pending_dir()).await?;
    tokio::fs::rename(h.original, &dest).await?;
    let id = match similar::hold(
        &state.pool,
        &NewPending {
            chat_id: h.chat.0,
            message_id: h.voice_message.0 as i64,
            added_by: h.user.0 as i64,
            labels: h.labels,
            voice_file_id: h.voice_file_id,
            voice_unique_id: h.voice_unique_id,
            source_unique_id: h.source_unique_id,
            original_bytes: h.original_bytes as i64,
            duration_secs: h.duration_secs,
            fingerprint: h.fingerprint,
        },
    )
    .await
    {
        Ok(Some(id)) => id,
        Ok(None) => {
            // The same file is already waiting; `dest` is that other row's audio. Keep it.
            undo_message().await;
            return Err(user_err(
                "That one is already waiting for your answer. Tap Keep mine or Discard on it.",
            ));
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&dest).await;
            undo_message().await;
            return Err(e);
        }
    };

    let names: Vec<(i64, String)> = h
        .matches
        .iter()
        .map(|c| (c.sound.id, c.sound.title.clone()))
        .collect();
    let edited = bot
        .edit_message_caption(h.chat, h.voice_message)
        .caption(similar::question_caption(&names))
        .reply_markup(keyboard(id))
        .await;
    if let Err(e) = edited {
        // Without buttons nobody could ever answer: undo it all.
        let _ = similar::claim(&state.pool, id, h.user.0 as i64).await;
        let _ = tokio::fs::remove_file(&dest).await;
        undo_message().await;
        return Err(e.into());
    }
    Ok(())
}

fn keyboard(pending_id: i64) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new([[
        InlineKeyboardButton::callback(
            "✅ Keep mine",
            similar::callback_data(Choice::Keep, pending_id),
        ),
        InlineKeyboardButton::callback(
            "🗑️ Discard",
            similar::callback_data(Choice::Discard, pending_id),
        ),
    ]])
}

/// A tap on "Keep mine" or "Discard".
pub async fn on_callback(bot: TgBot, q: CallbackQuery, state: AppState) -> HandlerResult {
    let toast = |text: &'static str| {
        let req = bot.answer_callback_query(q.id.clone());
        async move {
            if let Err(e) = req.text(text).await {
                log::debug!("could not answer callback: {e}");
            }
        }
    };
    let Some((choice, id)) = q.data.as_deref().and_then(similar::parse_callback) else {
        toast(NOT_OPEN).await;
        return Ok(());
    };
    // `claim` only hands the row to the user who added it, once.
    let Some(p) = similar::claim(&state.pool, id, q.from.id.0 as i64).await? else {
        toast(NOT_OPEN).await;
        return Ok(());
    };
    let (chat, message) = (ChatId(p.chat_id), MessageId(p.message_id as i32));
    let audio = state
        .cfg
        .data_dir
        .join(similar::pending_path(&p.source_unique_id));

    let reply = match choice {
        Choice::Discard => {
            let _ = tokio::fs::remove_file(&audio).await;
            toast(DISCARDED).await;
            // Leave nothing behind: the new sound's voice message goes too, so
            // the chat does not look as if it had been saved. If Telegram
            // refuses (bots can't delete messages older than 48 hours), the
            // caption says it was discarded instead.
            match bot.delete_message(chat, message).await {
                Ok(_) => return Ok(()),
                Err(e) => {
                    log::info!("could not delete discarded sound {id}'s message: {e}");
                    DISCARDED.to_string()
                }
            }
        }
        Choice::Keep => {
            let labels = p.labels();
            let fp = p.fingerprint().ok();
            let saved = jobs::save(
                &state,
                &ToSave {
                    source_unique_id: &p.source_unique_id,
                    added_by: p.added_by,
                    original: &audio,
                    original_bytes: p.original_bytes as u64,
                    duration_secs: p.duration_secs,
                    labels: &labels,
                    voice_file_id: &p.voice_file_id,
                    voice_unique_id: &p.voice_unique_id,
                    fingerprint: fp.as_deref(),
                    job: None,
                },
            )
            .await;
            // `save` moved the file on success; on failure it is still here.
            let _ = tokio::fs::remove_file(&audio).await;
            match saved {
                Ok((sound_id, used_before)) => {
                    let added = Event::new(Kind::Added, p.added_by).sound(sound_id);
                    let added = added.detail("kept after similar");
                    usage::record(&state.pool, added, usage::now()).await;
                    jobs::warn_if_crossed(
                        &state.cfg,
                        used_before,
                        used_before + p.original_bytes as u64,
                    )
                    .await;
                    toast("Saved").await;
                    text::saved_caption(sound_id, &labels.title, &labels.tags.join(" "))
                }
                Err(e) => match e.downcast_ref::<jobs::UserError>() {
                    Some(user_error) => format!("❌ {user_error}"),
                    None => {
                        log::error!("keeping pending sound {id} failed: {e:#}");
                        "❌ Something went wrong saving that file. Try again later.".to_string()
                    }
                },
            }
        }
    };
    // Editing without a reply_markup also removes the buttons.
    if let Err(e) = bot.edit_message_caption(chat, message).caption(reply).await {
        log::warn!("could not update the question for pending sound {id}: {e}");
    }
    Ok(())
}

// ---------- background work ----------

/// Start the background jobs: fingerprint every saved sound that has none (one
/// at a time, behind the same queue as uploads), and clean up questions
/// nobody answered. Returns immediately; the bot is not blocked.
pub fn spawn_background(bot: TgBot, state: AppState) {
    let backfill_state = state.clone();
    tokio::spawn(async move {
        let s = &backfill_state;
        match similar::backfill(&s.pool, &s.cfg.data_dir, s.queue.semaphore()).await {
            Ok(done) => log::info!("fingerprint backfill finished: {done:?}"),
            Err(e) => log::error!("fingerprint backfill failed: {e:#}"),
        }
    });
    tokio::spawn(async move {
        loop {
            if let Err(e) = sweep(&bot, &state).await {
                log::warn!("sweeping pending sounds failed: {e:#}");
            }
            tokio::time::sleep(SWEEP_EVERY).await;
        }
    });
}

/// Drop questions older than a day (telling the user) and delete audio files
/// in `pending/` that no row owns.
pub async fn sweep(bot: &TgBot, state: &AppState) -> Result<()> {
    let cfg = &state.cfg;
    for p in similar::take_expired(&state.pool, PENDING_TTL_SECS).await? {
        let _ = tokio::fs::remove_file(
            cfg.data_dir
                .join(similar::pending_path(&p.source_unique_id)),
        )
        .await;
        let _ = bot
            .edit_message_caption(ChatId(p.chat_id), MessageId(p.message_id as i32))
            .caption(EXPIRED)
            .await;
    }

    let owned: HashSet<String> = similar::pending_ids(&state.pool)
        .await?
        .into_iter()
        .collect();
    let Ok(mut dir) = tokio::fs::read_dir(cfg.pending_dir()).await else {
        return Ok(()); // no pending/ folder yet: nothing to sweep
    };
    while let Some(entry) = dir.next_entry().await? {
        let path = entry.path();
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let age = entry
            .metadata()
            .await
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| SystemTime::now().duration_since(t).ok());
        if is_orphan(&stem, &owned, age) {
            log::info!("removing stray pending file {}", path.display());
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
    Ok(())
}

/// Is a file in `pending/` garbage? It is if no row owns it and it is not
/// brand new. An unknown age (clock trouble) is treated as brand new: when
/// unsure, keep the file.
pub fn is_orphan(stem: &str, owned: &HashSet<String>, age: Option<Duration>) -> bool {
    !owned.contains(stem) && age.is_some_and(|a| a >= ORPHAN_GRACE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    const OLD: Option<Duration> = Some(Duration::from_secs(2 * 60 * 60));
    const NEW: Option<Duration> = Some(Duration::from_secs(5));

    #[test]
    fn a_file_with_a_row_is_never_garbage() {
        assert!(!is_orphan("abc", &owned(&["abc"]), OLD));
    }

    #[test]
    fn an_old_file_without_a_row_is_garbage() {
        assert!(is_orphan("abc", &owned(&["other"]), OLD));
        assert!(is_orphan("abc", &owned(&[]), OLD));
    }

    #[test]
    fn a_fresh_file_without_a_row_is_left_alone() {
        assert!(!is_orphan("abc", &owned(&[]), NEW));
    }

    #[test]
    fn when_the_age_is_unknown_keep_the_file() {
        assert!(!is_orphan("abc", &owned(&[]), None));
    }

    #[test]
    fn the_grace_period_is_inclusive() {
        assert!(is_orphan("abc", &owned(&[]), Some(ORPHAN_GRACE)));
        assert!(!is_orphan(
            "abc",
            &owned(&[]),
            Some(ORPHAN_GRACE - Duration::from_secs(1))
        ));
    }

    // ---- the Telegram flow, against a fake Telegram ----
    //
    // A tiny HTTP server that answers the few Bot API methods we use and
    // records every call. The real `TgBot` is pointed at it, so these tests
    // run the real handlers end to end (database and files included).

    use crate::{
        db,
        fake_telegram::{bot_for, fake_telegram, state_in},
        fingerprint,
        similar::{self, NewPending},
        text::parse_labels,
    };

    fn tap(user: u64, data: &str) -> CallbackQuery {
        serde_json::from_value(serde_json::json!({
            "id": "cb1",
            "from": {"id": user, "is_bot": false, "first_name": "A"},
            "chat_instance": "x",
            "data": data,
        }))
        .unwrap()
    }

    const OWNER: u64 = 42;

    /// A new sound waiting for `OWNER`, with its audio in `pending/`.
    async fn waiting(state: &AppState, uid: &str, bytes: i64) -> i64 {
        std::fs::create_dir_all(state.cfg.pending_dir()).unwrap();
        std::fs::write(
            state.cfg.data_dir.join(similar::pending_path(uid)),
            vec![1u8; bytes as usize],
        )
        .unwrap();
        let labels = parse_labels("my airhorn #loud").unwrap();
        similar::hold(
            &state.pool,
            &NewPending {
                chat_id: OWNER as i64,
                message_id: 7,
                added_by: OWNER as i64,
                labels: &labels,
                voice_file_id: "vf-new",
                voice_unique_id: "vu-new",
                source_unique_id: uid,
                original_bytes: bytes,
                duration_secs: 2.0,
                fingerprint: &[(5u64 << 32) | 1, (6u64 << 32) | 2],
            },
        )
        .await
        .unwrap()
        .unwrap()
    }

    fn pending_file(state: &AppState, uid: &str) -> std::path::PathBuf {
        state.cfg.data_dir.join(similar::pending_path(uid))
    }

    async fn sounds(state: &AppState) -> i64 {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sounds")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        n
    }

    #[tokio::test]
    async fn discard_deletes_the_audio_and_the_row() {
        let (dir, fake) = (tempfile::tempdir().unwrap(), fake_telegram(&[]).await);
        let state = state_in(dir.path(), "10").await;
        let id = waiting(&state, "u1", 100).await;
        on_callback(
            bot_for(&fake),
            tap(OWNER, &format!("drop:{id}")),
            state.clone(),
        )
        .await
        .unwrap();
        assert!(!pending_file(&state, "u1").exists());
        assert_eq!(
            similar::pending_count(&state.pool, OWNER as i64)
                .await
                .unwrap(),
            0
        );
        assert_eq!(sounds(&state).await, 0, "nothing was saved");
        let deleted = fake.calls_to("deleteMessage");
        assert_eq!(deleted.len(), 1, "its voice message is removed");
        assert!(deleted[0].contains("\"message_id\":7"), "{deleted:?}");
        assert!(
            fake.calls_to("editMessageCaption").is_empty(),
            "nothing left to edit"
        );
        let toasts = fake.calls_to("answerCallbackQuery");
        assert_eq!(toasts.len(), 1);
        assert!(toasts[0].contains("Discarded"), "{toasts:?}");
    }

    #[tokio::test]
    async fn discard_says_so_in_the_caption_if_the_message_cannot_be_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let fake = fake_telegram(&["deleteMessage"]).await;
        let state = state_in(dir.path(), "10").await;
        let id = waiting(&state, "u1", 100).await;
        on_callback(
            bot_for(&fake),
            tap(OWNER, &format!("drop:{id}")),
            state.clone(),
        )
        .await
        .unwrap();
        assert!(!pending_file(&state, "u1").exists(), "still deleted");
        assert_eq!(
            similar::pending_count(&state.pool, OWNER as i64)
                .await
                .unwrap(),
            0
        );
        let edits = fake.calls_to("editMessageCaption");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].contains("Discarded"), "{edits:?}");
    }

    #[tokio::test]
    async fn keep_saves_the_sound_with_its_fingerprint() {
        let (dir, fake) = (tempfile::tempdir().unwrap(), fake_telegram(&[]).await);
        let state = state_in(dir.path(), "10").await;
        let id = waiting(&state, "u1", 100).await;
        on_callback(
            bot_for(&fake),
            tap(OWNER, &format!("keep:{id}")),
            state.clone(),
        )
        .await
        .unwrap();

        let sound = db::find_by_unique_id(&state.pool, "u1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sound.title, "my airhorn");
        assert_eq!(sound.tags, "loud");
        assert_eq!((sound.added_by, sound.original_bytes), (OWNER as i64, 100));
        assert_eq!(sound.voice_file_id, "vf-new");
        assert!(
            state.cfg.data_dir.join(&sound.original_path).is_file(),
            "moved into originals/"
        );
        assert!(!pending_file(&state, "u1").exists());
        // Its fingerprint was stored with it.
        let (blob,): (Vec<u8>,) =
            sqlx::query_as("SELECT landmarks FROM fingerprints WHERE sound_id = ?")
                .bind(sound.id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(fingerprint::from_blob(&blob).unwrap().len(), 2);
        let edits = fake.calls_to("editMessageCaption");
        assert!(
            edits[0].contains(&format!("sound #{}", sound.id)),
            "{edits:?}"
        );
    }

    #[tokio::test]
    async fn someone_elses_tap_changes_nothing() {
        let (dir, fake) = (tempfile::tempdir().unwrap(), fake_telegram(&[]).await);
        let state = state_in(dir.path(), "10").await;
        let id = waiting(&state, "u1", 100).await;
        for data in [format!("keep:{id}"), format!("drop:{id}")] {
            on_callback(bot_for(&fake), tap(OWNER + 1, &data), state.clone())
                .await
                .unwrap();
        }
        assert!(pending_file(&state, "u1").is_file(), "audio untouched");
        assert_eq!(
            similar::pending_count(&state.pool, OWNER as i64)
                .await
                .unwrap(),
            1
        );
        assert_eq!(sounds(&state).await, 0);
        assert!(
            fake.calls_to("editMessageCaption").is_empty(),
            "the message is not edited"
        );
        assert_eq!(
            fake.calls_to("answerCallbackQuery").len(),
            2,
            "but they hear back"
        );
        assert!(fake.calls_to("answerCallbackQuery")[0].contains("no longer open"));
    }

    #[tokio::test]
    async fn a_second_tap_is_told_it_is_closed() {
        let (dir, fake) = (tempfile::tempdir().unwrap(), fake_telegram(&[]).await);
        let state = state_in(dir.path(), "10").await;
        let id = waiting(&state, "u1", 100).await;
        let data = format!("keep:{id}");
        on_callback(bot_for(&fake), tap(OWNER, &data), state.clone())
            .await
            .unwrap();
        on_callback(bot_for(&fake), tap(OWNER, &data), state.clone())
            .await
            .unwrap();
        assert_eq!(sounds(&state).await, 1, "saved once");
        assert_eq!(fake.calls_to("editMessageCaption").len(), 1);
        assert!(fake.calls_to("answerCallbackQuery")[1].contains("no longer open"));
    }

    #[tokio::test]
    async fn nonsense_or_missing_button_data_is_ignored() {
        let (dir, fake) = (tempfile::tempdir().unwrap(), fake_telegram(&[]).await);
        let state = state_in(dir.path(), "10").await;
        let id = waiting(&state, "u1", 100).await;
        for data in ["", "keep", "keep:abc", "drop:-1", &format!("delete:{id}")] {
            on_callback(bot_for(&fake), tap(OWNER, data), state.clone())
                .await
                .unwrap();
        }
        let mut no_data = serde_json::json!({"id":"c","from":{"id":42,"is_bot":false,"first_name":"A"},"chat_instance":"x"});
        no_data["data"] = serde_json::Value::Null;
        on_callback(
            bot_for(&fake),
            serde_json::from_value(no_data).unwrap(),
            state.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            similar::pending_count(&state.pool, OWNER as i64)
                .await
                .unwrap(),
            1
        );
        assert!(fake.calls_to("editMessageCaption").is_empty());
    }

    #[tokio::test]
    async fn keep_after_the_same_file_was_saved_meanwhile_is_refused() {
        let (dir, fake) = (tempfile::tempdir().unwrap(), fake_telegram(&[]).await);
        let state = state_in(dir.path(), "10").await;
        let id = waiting(&state, "u1", 100).await;
        // Someone saved the very same file while the question was open.
        db::insert(
            &state.pool,
            &db::NewSound {
                labels: parse_labels("first").unwrap(),
                voice_file_id: "x".into(),
                voice_unique_id: "y".into(),
                source_unique_id: "u1".into(),
                original_path: "originals/u1.mka".into(),
                original_bytes: 1,
                duration_secs: 1.0,
                added_by: 9,
            },
        )
        .await
        .unwrap();
        on_callback(
            bot_for(&fake),
            tap(OWNER, &format!("keep:{id}")),
            state.clone(),
        )
        .await
        .unwrap();
        assert_eq!(sounds(&state).await, 1, "no second copy");
        assert!(!pending_file(&state, "u1").exists(), "audio cleaned up");
        assert!(fake.calls_to("editMessageCaption")[0].contains("Already saved"));
    }

    #[tokio::test]
    async fn keep_on_a_full_library_is_refused_with_a_reason() {
        let (dir, fake) = (tempfile::tempdir().unwrap(), fake_telegram(&[]).await);
        let state = state_in(dir.path(), "1").await; // 1 MB
        let id = waiting(&state, "u1", 2 * 1024 * 1024).await; // 2 MB of audio
        on_callback(
            bot_for(&fake),
            tap(OWNER, &format!("keep:{id}")),
            state.clone(),
        )
        .await
        .unwrap();
        assert_eq!(sounds(&state).await, 0);
        assert!(!pending_file(&state, "u1").exists());
        assert!(fake.calls_to("editMessageCaption")[0].contains("library is full"));
    }

    #[tokio::test]
    async fn a_telegram_failure_after_keep_still_saves_the_sound() {
        let (dir, fake) = (
            tempfile::tempdir().unwrap(),
            fake_telegram(&["editMessageCaption"]).await,
        );
        let state = state_in(dir.path(), "10").await;
        let id = waiting(&state, "u1", 100).await;
        // The user deleted the message: editing fails, the sound is saved anyway.
        on_callback(
            bot_for(&fake),
            tap(OWNER, &format!("keep:{id}")),
            state.clone(),
        )
        .await
        .unwrap();
        assert_eq!(sounds(&state).await, 1);
    }

    fn held<'a>(
        original: &'a Path,
        fp: &'a [Landmark],
        labels: &'a Labels,
        matches: &'a [Candidate],
        uid: &'a str,
    ) -> Held<'a> {
        Held {
            chat: ChatId(OWNER as i64),
            user: UserId(OWNER),
            voice_message: MessageId(7),
            voice_file_id: "vf-new",
            voice_unique_id: "vu-new",
            source_unique_id: uid,
            labels,
            original,
            original_bytes: 100,
            duration_secs: 2.0,
            fingerprint: fp,
            matches,
        }
    }

    async fn candidate(state: &AppState) -> Vec<Candidate> {
        let id = db::insert(
            &state.pool,
            &db::NewSound {
                labels: parse_labels("Vine boom").unwrap(),
                voice_file_id: "vf-old".into(),
                voice_unique_id: "vu-old".into(),
                source_unique_id: "old".into(),
                original_path: "originals/old.mka".into(),
                original_bytes: 1,
                duration_secs: 1.0,
                added_by: 9,
            },
        )
        .await
        .unwrap();
        vec![Candidate {
            sound: db::get(&state.pool, id).await.unwrap().unwrap(),
            score: fingerprint::Match {
                aligned: 30,
                similarity: 0.7,
            },
        }]
    }

    #[tokio::test]
    async fn asking_parks_the_audio_and_puts_buttons_under_the_voice() {
        let (dir, fake) = (tempfile::tempdir().unwrap(), fake_telegram(&[]).await);
        let state = state_in(dir.path(), "10").await;
        let matches = candidate(&state).await;
        let original = dir.path().join("work.mka");
        std::fs::write(&original, "audio").unwrap();
        let labels = parse_labels("my one").unwrap();
        hold_and_ask(
            &bot_for(&fake),
            &state,
            &held(&original, &[1 << 32], &labels, &matches, "u1"),
        )
        .await
        .unwrap();
        assert!(!original.exists(), "moved");
        assert_eq!(
            std::fs::read_to_string(pending_file(&state, "u1")).unwrap(),
            "audio"
        );
        assert_eq!(
            similar::pending_count(&state.pool, OWNER as i64)
                .await
                .unwrap(),
            1
        );
        let edit = &fake.calls_to("editMessageCaption")[0];
        assert!(
            edit.contains("Vine boom") && edit.contains("one person runs this bot"),
            "{edit}"
        );
        assert!(
            edit.contains("keep:") && edit.contains("drop:"),
            "the buttons: {edit}"
        );
        assert!(fake.calls_to("deleteMessage").is_empty());
    }

    #[tokio::test]
    async fn the_same_file_asked_twice_keeps_the_first_and_refuses_the_second() {
        let (dir, fake) = (tempfile::tempdir().unwrap(), fake_telegram(&[]).await);
        let state = state_in(dir.path(), "10").await;
        let matches = candidate(&state).await;
        let labels = parse_labels("my one").unwrap();
        let first = dir.path().join("w1.mka");
        std::fs::write(&first, "audio").unwrap();
        hold_and_ask(
            &bot_for(&fake),
            &state,
            &held(&first, &[], &labels, &matches, "u1"),
        )
        .await
        .unwrap();
        let second = dir.path().join("w2.mka");
        std::fs::write(&second, "audio").unwrap();
        let err = hold_and_ask(
            &bot_for(&fake),
            &state,
            &held(&second, &[], &labels, &matches, "u1"),
        )
        .await
        .unwrap_err();
        assert!(err.downcast_ref::<jobs::UserError>().is_some(), "{err:#}");
        assert!(
            pending_file(&state, "u1").is_file(),
            "the first one's audio survives"
        );
        assert_eq!(
            similar::pending_count(&state.pool, OWNER as i64)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            fake.calls_to("deleteMessage").len(),
            1,
            "the extra voice is removed"
        );
    }

    #[tokio::test]
    async fn if_the_buttons_cannot_be_shown_everything_is_undone() {
        let (dir, fake) = (
            tempfile::tempdir().unwrap(),
            fake_telegram(&["editMessageCaption"]).await,
        );
        let state = state_in(dir.path(), "10").await;
        let matches = candidate(&state).await;
        let original = dir.path().join("work.mka");
        std::fs::write(&original, "audio").unwrap();
        let labels = parse_labels("my one").unwrap();
        assert!(
            hold_and_ask(
                &bot_for(&fake),
                &state,
                &held(&original, &[], &labels, &matches, "u1")
            )
            .await
            .is_err()
        );
        assert!(!pending_file(&state, "u1").exists());
        assert_eq!(
            similar::pending_count(&state.pool, OWNER as i64)
                .await
                .unwrap(),
            0
        );
        assert_eq!(fake.calls_to("deleteMessage").len(), 1);
    }

    #[tokio::test]
    async fn showing_existing_sounds_sends_each_and_survives_a_failure() {
        let (dir, fake) = (tempfile::tempdir().unwrap(), fake_telegram(&[]).await);
        let state = state_in(dir.path(), "10").await;
        let mut matches = candidate(&state).await;
        matches.push(matches[0].clone());
        show_existing(&bot_for(&fake), ChatId(1), MessageId(5), &matches).await;
        let sent = fake.calls_to("sendVoice");
        assert_eq!(sent.len(), 2);
        assert!(
            sent[0].contains("vf-old") && sent[0].contains("Vine boom"),
            "{}",
            sent[0]
        );

        let broken = fake_telegram(&["sendVoice"]).await;
        show_existing(&bot_for(&broken), ChatId(1), MessageId(5), &matches).await;
        assert_eq!(
            broken.calls_to("sendVoice").len(),
            2,
            "kept going after the first failure"
        );
    }

    #[tokio::test]
    async fn at_most_five_questions_per_user() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path(), "10").await;
        for i in 0..MAX_PENDING_PER_USER {
            ensure_room(&state.pool, UserId(OWNER)).await.unwrap();
            waiting(&state, &format!("u{i}"), 10).await;
        }
        let err = ensure_room(&state.pool, UserId(OWNER)).await.unwrap_err();
        assert!(err.downcast_ref::<jobs::UserError>().is_some());
        assert!(err.to_string().contains("waiting for your answer"));
        ensure_room(&state.pool, UserId(OWNER + 1)).await.unwrap();
    }

    #[tokio::test]
    async fn sweeping_drops_old_questions_and_stray_files_only() {
        let (dir, fake) = (tempfile::tempdir().unwrap(), fake_telegram(&[]).await);
        let state = state_in(dir.path(), "10").await;
        waiting(&state, "fresh", 10).await;
        waiting(&state, "stale", 10).await;
        sqlx::query("UPDATE pending_sounds SET created_at = datetime('now', '-25 hours') WHERE source_unique_id = 'stale'")
            .execute(&state.pool)
            .await
            .unwrap();
        // A stray file with no row, made to look two hours old, and a fresh stray.
        let stray = state.cfg.pending_dir().join("stray.mka");
        std::fs::write(&stray, "x").unwrap();
        let two_hours_ago = SystemTime::now() - Duration::from_secs(2 * 3600);
        std::fs::File::options()
            .write(true)
            .open(&stray)
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();
        let new_stray = state.cfg.pending_dir().join("new-stray.mka");
        std::fs::write(&new_stray, "x").unwrap();

        sweep(&bot_for(&fake), &state).await.unwrap();
        assert!(pending_file(&state, "fresh").is_file());
        assert!(!pending_file(&state, "stale").exists());
        assert!(!stray.exists(), "old stray removed");
        assert!(new_stray.exists(), "new stray left alone");
        let edits = fake.calls_to("editMessageCaption");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].contains("didn't answer in time"));
        // Sweeping when there is no pending/ folder at all is fine.
        let empty = tempfile::tempdir().unwrap();
        sweep(&bot_for(&fake), &state_in(empty.path(), "10").await)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn check_treats_an_unreadable_file_as_new() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path(), "10").await;
        let c = check(&state, &dir.path().join("missing.mka"), None).await;
        assert!(c.fingerprint.is_none() && c.matches.is_empty());
    }

    #[test]
    fn the_keyboard_has_both_answers_for_this_row() {
        let kb = keyboard(42);
        let data: Vec<String> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| match &b.kind {
                teloxide::types::InlineKeyboardButtonKind::CallbackData(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(data, vec!["keep:42", "drop:42"]);
        assert!(
            data.iter()
                .all(|d| similar::parse_callback(d).is_some_and(|(_, id)| id == 42))
        );
    }
}
