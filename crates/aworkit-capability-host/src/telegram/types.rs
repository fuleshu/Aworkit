//! The subset of Telegram Bot API types Aworkit reads and writes.
//!
//! Every struct tolerates unknown fields: Telegram adds fields to existing
//! objects regularly, and a new field must never break polling.

use serde::Deserialize;

/// The bot identity returned by `getMe`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct BotUser {
    pub id: i64,
    pub is_bot: bool,
    pub first_name: String,
    #[serde(default)]
    pub username: Option<String>,
}

impl BotUser {
    /// The `@name` shown in Settings, or the numeric id when a bot has no username.
    pub fn display_name(&self) -> String {
        match self.username.as_deref() {
            Some(username) if !username.is_empty() => format!("@{username}"),
            _ => format!("bot {}", self.id),
        }
    }
}

/// One incoming update. At most one of the optional members is present.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Update {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<Message>,
}

/// One message, in either direction.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Message {
    pub message_id: i64,
    pub date: i64,
    pub chat: Chat,
    #[serde(default)]
    pub from: Option<User>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub photo: Option<Vec<PhotoSize>>,
    /// Telegram groups an album into several messages carrying one id. A single
    /// admission is built from the group, so the field must survive parsing.
    #[serde(default)]
    pub media_group_id: Option<String>,
}

impl Message {
    /// The text a pass should see: the message body, else the photo caption.
    pub fn prompt_text(&self) -> Option<&str> {
        match (self.text.as_deref(), self.caption.as_deref()) {
            (Some(text), _) if !text.trim().is_empty() => Some(text),
            (_, Some(caption)) if !caption.trim().is_empty() => Some(caption),
            _ => None,
        }
    }

    /// The largest photo size, which Telegram always appends last.
    pub fn largest_photo(&self) -> Option<&PhotoSize> {
        self.photo
            .as_deref()
            .and_then(|sizes| sizes.iter().max_by_key(|size| size.width * size.height))
    }
}

/// A chat identity. `kind` is Telegram's `type` field.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
}

impl Chat {
    pub fn is_private(&self) -> bool {
        self.kind == "private"
    }
}

/// A Telegram account, in a message's `from`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct User {
    pub id: i64,
    pub is_bot: bool,
    pub first_name: String,
    #[serde(default)]
    pub username: Option<String>,
}

/// One size of a photo. Telegram sends several, smallest first.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PhotoSize {
    pub file_id: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub file_size: Option<u64>,
}

/// The answer to `getFile`: where to download the bytes from.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct TelegramFile {
    pub file_id: String,
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}

/// The chat actions Aworkit uses. Telegram's `sendChatAction` takes the string.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChatAction {
    Typing,
}

impl ChatAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Typing => "typing",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_photo_message_keeps_its_group_and_largest_size() {
        let update: Update = serde_json::from_str(
            r#"{"update_id":7,"message":{"message_id":3,"date":1,
                "chat":{"id":42,"type":"private"},
                "from":{"id":42,"is_bot":false,"first_name":"Timo"},
                "caption":"look",
                "media_group_id":"g1",
                "photo":[{"file_id":"small","width":90,"height":90},
                         {"file_id":"large","width":1280,"height":1280,"file_size":2048}],
                "unknownFutureField":true}}"#,
        )
        .expect("a real update parses");
        let message = update.message.expect("message");
        assert_eq!(message.prompt_text(), Some("look"));
        assert_eq!(message.media_group_id.as_deref(), Some("g1"));
        assert_eq!(
            message.largest_photo().map(|size| size.file_id.as_str()),
            Some("large")
        );
        assert!(message.chat.is_private());
    }

    #[test]
    fn a_bot_without_a_username_still_has_a_name() {
        let bot: BotUser =
            serde_json::from_str(r#"{"id":5,"is_bot":true,"first_name":"Aworkit","unknown":1}"#)
                .expect("bot");
        assert_eq!(bot.display_name(), "bot 5");
    }
}
