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
    sugar::request::RequestReplyExt,
    types::{ChatId, MessageId},
};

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

/// Telegram message ids grow over time within a chat, so "newer" is just "bigger".
pub fn is_buried(status: MessageId, latest_user: Option<MessageId>) -> bool {
    latest_user.is_some_and(|u| u.0 > status.0)
}

pub struct Status {
    bot: Bot,
    chat: ChatId,
    /// The user's message this job is about; fresh statuses reply to it.
    about: MessageId,
    current: MessageId,
    activity: ChatActivity,
}

impl Status {
    pub async fn post(
        bot: Bot,
        chat: ChatId,
        about: MessageId,
        activity: ChatActivity,
        text: &str,
    ) -> Result<Self, RequestError> {
        let msg = bot.send_message(chat, text).reply_to(about).await?;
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
                .reply_to(self.about)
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
    fn buried_only_by_newer_user_messages() {
        assert!(!is_buried(MessageId(5), None));
        assert!(!is_buried(MessageId(5), Some(MessageId(4))));
        assert!(is_buried(MessageId(5), Some(MessageId(6))));
    }
}
