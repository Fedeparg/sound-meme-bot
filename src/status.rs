//! Live status messages ("⏳ Queued…" → "⬇️ Downloading…" → "✅ Saved").
//!
//! A job owns one status message and edits it as it goes. If the user has
//! written something since that message was posted, it's no longer at the
//! bottom of the chat, so we post a fresh one and delete the old one instead.
//! Only *user* messages count: if two jobs run at once, their statuses don't
//! keep re-posting past each other.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use teloxide::{
    ApiError, RequestError,
    prelude::*,
    types::{ChatId, LinkPreviewOptions, MessageId, ReplyParameters},
};

use crate::TgBot;

/// Newest message id the user sent, per chat. Shared by all handlers.
///
/// `Arc<Mutex<...>>` is the usual "shared mutable state" combo: `Arc` lets many
/// tasks own it, `Mutex` makes access one-at-a-time. A std (not tokio) Mutex is
/// fine because we never hold it across an `.await`.
#[derive(Clone, Default)]
pub struct ChatActivity(Arc<Mutex<HashMap<ChatId, MessageId>>>);

impl ChatActivity {
    pub fn user_wrote(&self, chat: ChatId, id: MessageId) {
        let mut map = self.0.lock().unwrap();
        let latest = map.entry(chat).or_insert(id);
        if id.0 > latest.0 {
            *latest = id;
        }
    }

    pub fn latest_user_message(&self, chat: ChatId) -> Option<MessageId> {
        self.0.lock().unwrap().get(&chat).copied()
    }
}

/// Reply to a message, but still send if the user deleted it meanwhile
/// (otherwise Telegram rejects the whole message with "message to be replied not found").
pub fn reply_params(id: MessageId) -> ReplyParameters {
    ReplyParameters::new(id).allow_sending_without_reply()
}

/// No link preview card under our messages. The help text has an example
/// YouTube link, and none of the bot's replies needs a preview.
pub fn no_preview() -> LinkPreviewOptions {
    LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    }
}

/// Telegram message ids grow over time within a chat, so "newer" is just "bigger".
pub fn is_buried(status: MessageId, latest_user: Option<MessageId>) -> bool {
    latest_user.is_some_and(|u| u.0 > status.0)
}

pub struct Status {
    bot: TgBot,
    chat: ChatId,
    /// The user's message this job is about; fresh statuses reply to it.
    about: MessageId,
    current: MessageId,
    activity: ChatActivity,
}

impl Status {
    pub async fn post(
        bot: TgBot,
        chat: ChatId,
        about: MessageId,
        activity: ChatActivity,
        text: &str,
    ) -> Result<Self, RequestError> {
        let msg = bot
            .send_message(chat, text)
            .reply_parameters(reply_params(about))
            .link_preview_options(no_preview())
            .await?;
        Ok(Status {
            bot,
            chat,
            about,
            current: msg.id,
            activity,
        })
    }

    /// Show new text. Status updates are best-effort: errors are logged, not returned,
    /// so a hiccup editing a message never fails the actual work.
    pub async fn set(&mut self, text: &str) {
        if is_buried(self.current, self.activity.latest_user_message(self.chat)) {
            match self
                .bot
                .send_message(self.chat, text)
                .reply_parameters(reply_params(self.about))
                .link_preview_options(no_preview())
                .await
            {
                Ok(fresh) => {
                    let old = std::mem::replace(&mut self.current, fresh.id);
                    let _ = self.bot.delete_message(self.chat, old).await;
                }
                Err(e) => log::warn!("could not post status: {e}"),
            }
            return;
        }
        match self
            .bot
            .edit_message_text(self.chat, self.current, text)
            .link_preview_options(no_preview())
            .await
        {
            Ok(_) | Err(RequestError::Api(ApiError::MessageNotModified)) => {}
            Err(e) => log::warn!("could not edit status: {e}"),
        }
    }

    pub fn message_id(&self) -> MessageId {
        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_survive_a_deleted_original() {
        let p = reply_params(MessageId(7));
        assert_eq!(p.message_id, MessageId(7));
        assert_eq!(p.allow_sending_without_reply, Some(true));
    }

    #[test]
    fn no_preview_tells_telegram_to_skip_the_preview() {
        let json = serde_json::to_value(no_preview()).unwrap();
        assert_eq!(json["is_disabled"], serde_json::json!(true), "{json}");
        assert!(json["url"].is_null(), "{json}");
    }
    use std::thread;

    #[test]
    fn activity_keeps_the_newest_id() {
        let a = ChatActivity::default();
        let chat = ChatId(1);
        assert_eq!(a.latest_user_message(chat), None);
        a.user_wrote(chat, MessageId(10));
        a.user_wrote(chat, MessageId(7)); // late/out-of-order update
        assert_eq!(a.latest_user_message(chat), Some(MessageId(10)));
        assert_eq!(a.latest_user_message(ChatId(2)), None);
    }

    #[test]
    fn first_message_in_a_chat_is_recorded_even_if_its_id_is_small_or_zero() {
        let a = ChatActivity::default();
        a.user_wrote(ChatId(1), MessageId(0));
        assert_eq!(a.latest_user_message(ChatId(1)), Some(MessageId(0)));
        a.user_wrote(ChatId(2), MessageId(1));
        assert_eq!(a.latest_user_message(ChatId(2)), Some(MessageId(1)));
    }

    #[test]
    fn same_id_twice_changes_nothing() {
        let a = ChatActivity::default();
        a.user_wrote(ChatId(1), MessageId(5));
        a.user_wrote(ChatId(1), MessageId(5));
        assert_eq!(a.latest_user_message(ChatId(1)), Some(MessageId(5)));
    }

    #[test]
    fn ids_only_ever_increase_over_a_shuffled_sequence() {
        let a = ChatActivity::default();
        let mut seen_max = 0;
        for id in [3, 9, 1, 9, 4, 12, 2, 12, 11] {
            a.user_wrote(ChatId(1), MessageId(id));
            seen_max = seen_max.max(id);
            assert_eq!(a.latest_user_message(ChatId(1)), Some(MessageId(seen_max)));
        }
    }

    #[test]
    fn chats_are_independent_including_negative_group_ids() {
        let a = ChatActivity::default();
        a.user_wrote(ChatId(1), MessageId(100));
        a.user_wrote(ChatId(-1001234567890), MessageId(5));
        a.user_wrote(ChatId(0), MessageId(7));
        assert_eq!(a.latest_user_message(ChatId(1)), Some(MessageId(100)));
        assert_eq!(
            a.latest_user_message(ChatId(-1001234567890)),
            Some(MessageId(5))
        );
        assert_eq!(a.latest_user_message(ChatId(0)), Some(MessageId(7)));
        assert_eq!(a.latest_user_message(ChatId(-1)), None);
    }

    #[test]
    fn many_chats_each_keep_their_own_latest() {
        let a = ChatActivity::default();
        for chat in 0..1000 {
            a.user_wrote(ChatId(chat), MessageId(chat as i32 + 1));
            a.user_wrote(ChatId(chat), MessageId(1)); // older: ignored
        }
        for chat in 0..1000 {
            assert_eq!(
                a.latest_user_message(ChatId(chat)),
                Some(MessageId(chat as i32 + 1))
            );
        }
        assert_eq!(a.latest_user_message(ChatId(1000)), None);
    }

    #[test]
    fn clones_share_the_same_state() {
        let a = ChatActivity::default();
        let b = a.clone();
        b.user_wrote(ChatId(1), MessageId(3));
        assert_eq!(a.latest_user_message(ChatId(1)), Some(MessageId(3)));
        a.user_wrote(ChatId(1), MessageId(4));
        assert_eq!(b.latest_user_message(ChatId(1)), Some(MessageId(4)));
    }

    #[test]
    fn separate_defaults_do_not_share_state() {
        let a = ChatActivity::default();
        let b = ChatActivity::default();
        a.user_wrote(ChatId(1), MessageId(3));
        assert_eq!(b.latest_user_message(ChatId(1)), None);
    }

    #[test]
    fn concurrent_writers_to_one_chat_end_with_the_global_max() {
        let a = ChatActivity::default();
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let a = a.clone();
                thread::spawn(move || {
                    // Each thread writes interleaved ids; thread 7 holds the largest.
                    for i in 0..500 {
                        a.user_wrote(ChatId(1), MessageId(i * 8 + t));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(
            a.latest_user_message(ChatId(1)),
            Some(MessageId(499 * 8 + 7))
        );
    }

    #[test]
    fn concurrent_writers_to_many_chats_do_not_lose_updates() {
        let a = ChatActivity::default();
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let a = a.clone();
                thread::spawn(move || {
                    for chat in 0..100 {
                        a.user_wrote(ChatId(chat), MessageId(t * 10 + chat as i32));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        for chat in 0..100 {
            assert_eq!(
                a.latest_user_message(ChatId(chat)),
                Some(MessageId(70 + chat as i32))
            );
        }
    }

    #[test]
    fn readers_and_writers_at_the_same_time_never_see_ids_go_backwards() {
        let a = ChatActivity::default();
        let writer = {
            let a = a.clone();
            thread::spawn(move || {
                for i in 1..=2000 {
                    a.user_wrote(ChatId(1), MessageId(i));
                }
            })
        };
        let reader = {
            let a = a.clone();
            thread::spawn(move || {
                let mut last = 0;
                for _ in 0..2000 {
                    if let Some(MessageId(id)) = a.latest_user_message(ChatId(1)) {
                        assert!(id >= last, "went from {last} back to {id}");
                        last = id;
                    }
                }
            })
        };
        writer.join().unwrap();
        reader.join().unwrap();
        assert_eq!(a.latest_user_message(ChatId(1)), Some(MessageId(2000)));
    }

    #[test]
    fn buried_only_by_newer_user_messages() {
        assert!(!is_buried(MessageId(5), None));
        assert!(!is_buried(MessageId(5), Some(MessageId(4))));
        assert!(is_buried(MessageId(5), Some(MessageId(6))));
    }

    #[test]
    fn same_id_is_not_buried() {
        assert!(!is_buried(MessageId(5), Some(MessageId(5))));
        assert!(!is_buried(MessageId(0), Some(MessageId(0))));
    }

    #[test]
    fn buried_at_the_edges_of_the_id_range() {
        assert!(is_buried(MessageId(0), Some(MessageId(1))));
        assert!(is_buried(
            MessageId(i32::MAX - 1),
            Some(MessageId(i32::MAX))
        ));
        assert!(!is_buried(MessageId(i32::MAX), Some(MessageId(i32::MAX))));
        assert!(!is_buried(MessageId(i32::MAX), Some(MessageId(0))));
    }

    #[test]
    fn buried_status_follows_the_activity_tracker() {
        let a = ChatActivity::default();
        let chat = ChatId(1);
        let status = MessageId(10);
        assert!(
            !is_buried(status, a.latest_user_message(chat)),
            "chat never seen"
        );
        a.user_wrote(chat, MessageId(9));
        assert!(
            !is_buried(status, a.latest_user_message(chat)),
            "user wrote before the status"
        );
        a.user_wrote(chat, MessageId(11));
        assert!(is_buried(status, a.latest_user_message(chat)));
        a.user_wrote(chat, MessageId(10)); // out-of-order older message: stays buried
        assert!(is_buried(status, a.latest_user_message(chat)));
    }
}
