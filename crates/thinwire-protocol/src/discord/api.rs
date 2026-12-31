//! Bot HTTP seam for the guild inbox. Plain types, no twilight in the trait.
//!
//! The live backend is `twilight.rs` (feature `discord-bot`). Tests use a fake.
//! No method takes or returns a token.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;

/// Boxed future returned by [`DiscordApi`] calls. Runs on the tokio worker.
pub(crate) type ApiFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, DiscordApiError>> + Send + 'a>>;

/// A guild the bot is in, with the bot's base permissions (no channel overwrites).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuildSummary {
    pub id: u64,
    pub name: String,
    pub owner: bool,
    pub permissions: u64,
}

/// Channel kinds the inbox can show. Threads, voice, and forums are `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChannelKind {
    Text,
    Announcement,
    Other,
}

/// Target of a channel permission overwrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverwriteTarget {
    /// Role id. The `@everyone` role id is the guild id.
    Role(u64),
    Member(u64),
}

/// One channel permission overwrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Overwrite {
    pub target: OverwriteTarget,
    pub allow: u64,
    pub deny: u64,
}

/// A guild channel as the bot sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChannelSummary {
    pub id: u64,
    pub name: String,
    pub kind: ChannelKind,
    pub last_message_id: Option<u64>,
    pub overwrites: Vec<Overwrite>,
}

/// A guild channel message. Content is the REST field as Discord returned it.
/// The Message Content intent fills `content` for other users' messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MessageSummary {
    pub id: u64,
    pub author_id: u64,
    /// A webhook wrote the message. One webhook writes with many names.
    pub webhook: bool,
    pub author: String,
    pub content: String,
    /// Image attachments. A message that is only these is labeled `[image]`.
    pub images: usize,
    /// Attachments that are not images. A `.gif` file is one of these.
    pub files: usize,
    pub embeds: usize,
    pub stickers: usize,
    /// The first audio attachment: a voice message or an audio file.
    pub audio: Option<AudioSummary>,
    /// The CDN address of the first image attachment. The row shows it.
    pub image: Option<ImageSummary>,
    /// The first video attachment that the player can download, else the
    /// first `.gif` file of a message with no other image.
    pub video: Option<VideoSummary>,
    /// The first sticker. `stickers` counts all of them.
    pub sticker: Option<StickerSummary>,
    /// The Unicode emoji reactions. A custom emoji is not shown.
    pub reactions: Vec<crate::Reaction>,
    /// The message that this one replies to.
    pub reply_to: Option<u64>,
    /// The author changed the text after the send.
    pub edited: bool,
}

/// An image attachment of a message. `Debug` shows no URL.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ImageSummary {
    pub url: String,
}

impl std::fmt::Debug for ImageSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ImageSummary(..)")
    }
}

/// A video attachment of a message. `Debug` shows no URL.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct VideoSummary {
    /// The CDN address of the file.
    pub url: String,
    /// Zero when Discord does not say.
    pub duration_secs: u32,
    /// Pixel size. Zero when Discord does not say.
    pub width: u32,
    pub height: u32,
    /// A `.gif` file. It plays in its row.
    pub gif: bool,
}

impl std::fmt::Debug for VideoSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoSummary")
            .field("duration_secs", &self.duration_secs)
            .field("size", &(self.width, self.height))
            .field("gif", &self.gif)
            .finish_non_exhaustive()
    }
}

/// A sticker of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StickerSummary {
    pub id: u64,
    pub format: StickerFormat,
}

/// The file format of a Discord sticker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StickerFormat {
    Png,
    /// An animated PNG. The app shows its first frame.
    Apng,
    /// A vector animation. The app does not draw it.
    Lottie,
    /// The image decoder of this build does not read GIF.
    Gif,
    Other,
}

impl StickerSummary {
    /// The address of the sticker image on the Discord CDN. `None` for a
    /// format that the app does not draw.
    pub(crate) fn image_url(self) -> Option<String> {
        match self.format {
            StickerFormat::Png | StickerFormat::Apng => Some(format!(
                "https://cdn.discordapp.com/stickers/{}.png",
                self.id
            )),
            StickerFormat::Lottie | StickerFormat::Gif | StickerFormat::Other => None,
        }
    }
}

/// An audio attachment of a message. `Debug` shows no URL.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AudioSummary {
    /// The CDN address of the file.
    pub url: String,
    /// Zero when Discord does not say.
    pub duration_secs: u32,
    /// A voice message, not an audio file.
    pub voice: bool,
}

impl std::fmt::Debug for AudioSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioSummary")
            .field("duration_secs", &self.duration_secs)
            .field("voice", &self.voice)
            .finish_non_exhaustive()
    }
}

/// Discord HTTP failure. Never carries a token or a response body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiscordApiError {
    /// 401 or a revoked token.
    Unauthorized,
    /// 403. The bot lacks a permission.
    Forbidden,
    NotFound,
    /// 429. `retry_after` is how long to wait before another attempt.
    RateLimited {
        retry_after: Duration,
    },
    /// Discord or local validation rejected the request.
    Rejected,
    /// Network or decode failure.
    Transport,
}

impl DiscordApiError {
    #[must_use]
    pub(crate) const fn reason(self) -> &'static str {
        match self {
            Self::Unauthorized => {
                "Discord rejected the bot token. Replace discord.bot_token in the OS keychain."
            }
            Self::Forbidden => "the bot does not have permission for that channel",
            Self::NotFound => "Discord did not find that guild or channel",
            Self::RateLimited { .. } => "Discord rate limit. Try again later",
            Self::Rejected => "Discord rejected the request",
            Self::Transport => "network error while talking to Discord",
        }
    }
}

impl fmt::Display for DiscordApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

/// One file of a send: its name and its bytes. `Debug` shows the length only.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct UploadFile {
    pub name: String,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for UploadFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UploadFile({} bytes)", self.bytes.len())
    }
}

/// Bot-token HTTP calls the guild inbox needs. No user-account endpoints.
pub(crate) trait DiscordApi: Send + Sync {
    /// Id of the bot user that owns the token.
    fn bot_user_id(&self) -> ApiFuture<'_, u64>;
    /// Guilds the bot was installed into.
    fn guilds(&self) -> ApiFuture<'_, Vec<GuildSummary>>;
    /// Role ids of the bot member in one guild.
    fn member_roles(&self, guild_id: u64, user_id: u64) -> ApiFuture<'_, Vec<u64>>;
    /// Channels of one guild.
    fn channels(&self, guild_id: u64) -> ApiFuture<'_, Vec<ChannelSummary>>;
    /// Recent messages, newest first (Discord order).
    fn history(&self, channel_id: u64, limit: u16) -> ApiFuture<'_, Vec<MessageSummary>>;
    /// The messages older than `before`, newest first (Discord order).
    fn history_before(
        &self,
        channel_id: u64,
        before: u64,
        limit: u16,
    ) -> ApiFuture<'_, Vec<MessageSummary>>;
    /// Send plain text as the bot, as a reply to `reply_to` when it is set.
    fn send(
        &self,
        channel_id: u64,
        body: String,
        reply_to: Option<u64>,
    ) -> ApiFuture<'_, MessageSummary>;
    /// One message, with its reactions now.
    fn message(&self, channel_id: u64, message_id: u64) -> ApiFuture<'_, MessageSummary>;
    /// Put `body` in the place of the text of one message of the bot (#521).
    fn edit_message(
        &self,
        channel_id: u64,
        message_id: u64,
        body: String,
    ) -> ApiFuture<'_, MessageSummary>;
    /// Show the bot as typing in the channel for about 10 s (#526).
    fn typing(&self, channel_id: u64) -> ApiFuture<'_, ()>;
    /// Delete one message. The bot deletes its own messages.
    fn delete_message(&self, channel_id: u64, message_id: u64) -> ApiFuture<'_, ()>;
    /// Add or remove the Unicode reaction `emoji` of the bot.
    fn react(
        &self,
        channel_id: u64,
        message_id: u64,
        emoji: String,
        add: bool,
    ) -> ApiFuture<'_, ()>;
    /// Send files as the bot, with `body` as the text. `body` can be empty.
    fn send_files(
        &self,
        channel_id: u64,
        body: String,
        files: Vec<UploadFile>,
    ) -> ApiFuture<'_, MessageSummary>;

    /// Download one file from the Discord CDN. A body larger than
    /// `max_bytes` is an error. A client with no HTTP download refuses.
    fn download(&self, _url: String, _max_bytes: usize) -> ApiFuture<'_, Vec<u8>> {
        Box::pin(async { Err(DiscordApiError::Transport) })
    }

    /// Set by tests. The live client leaves this empty.
    ///
    /// Fired after this task has queued `SendAccepted` or `SendRejected` and
    /// released the session lock, so a 401 can settle without a second result.
    fn send_result_pause(&self) -> Option<Arc<SendResultPause>> {
        None
    }

    /// Set by tests. The live client leaves this empty.
    ///
    /// The owner waits here after its flag checks and before it registers the
    /// send on the account gate, so a connect can close the gate in that gap.
    fn register_pause(&self) -> Option<Arc<RegisterPause>> {
        None
    }

    /// Set by tests. The live client leaves this empty.
    ///
    /// The 401 step waits here after it has marked the generation revoked and
    /// before it queues `Unlinked`, so a send can reject itself first.
    fn unlink_pause(&self) -> Option<Arc<Notify>> {
        None
    }
}

/// Test barrier between the send's flag checks and its gate registration.
#[derive(Debug, Default)]
pub(crate) struct RegisterPause {
    /// The owner has passed its flag checks and is about to register the send.
    pub arrived: Notify,
    ready: Mutex<bool>,
    cv: Condvar,
}

impl RegisterPause {
    /// Lets the owner register the send.
    #[cfg(test)]
    pub(crate) fn release(&self) {
        let mut ready = self.ready.lock().unwrap_or_else(PoisonError::into_inner);
        *ready = true;
        self.cv.notify_one();
    }

    /// Blocks the owner until [`Self::release`].
    pub(crate) fn wait(&self) {
        let mut ready = self.ready.lock().unwrap_or_else(PoisonError::into_inner);
        while !*ready {
            ready = self.cv.wait(ready).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Test barrier between a queued send result and the task ending.
#[derive(Debug, Default)]
pub(crate) struct SendResultPause {
    /// The send task has queued its one result.
    pub arrived: Notify,
    /// The test has finished the 401 settle.
    pub release: Notify,
}

/// Discord returns at most this many guilds per `current_user_guilds` page.
pub(crate) const GUILD_PAGE_LIMIT: u16 = 200;

/// Stop after this many pages so a full page cannot loop forever.
const GUILD_PAGE_CAP: usize = 50;

/// Pages use `after` = the last guild id. A short page ends the list.
pub(crate) async fn collect_guild_pages<F, Fut>(
    mut fetch: F,
) -> Result<Vec<GuildSummary>, DiscordApiError>
where
    F: FnMut(Option<u64>) -> Fut,
    Fut: Future<Output = Result<Vec<GuildSummary>, DiscordApiError>>,
{
    let mut all = Vec::new();
    let mut after = None;
    for _ in 0..GUILD_PAGE_CAP {
        let page = fetch(after).await?;
        let full = page.len() == usize::from(GUILD_PAGE_LIMIT);
        let last = page.last().map(|guild| guild.id);
        all.extend(page);
        if !full {
            break;
        }
        after = last;
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::{
        DiscordApiError, GUILD_PAGE_CAP, GUILD_PAGE_LIMIT, GuildSummary, collect_guild_pages,
    };

    fn guild(id: u64) -> GuildSummary {
        GuildSummary {
            id,
            name: format!("g{id}"),
            owner: false,
            permissions: 0,
        }
    }

    #[test]
    fn error_reasons_are_short_and_carry_no_credentials() {
        for error in [
            DiscordApiError::Unauthorized,
            DiscordApiError::Forbidden,
            DiscordApiError::NotFound,
            DiscordApiError::RateLimited {
                retry_after: Duration::ZERO,
            },
            DiscordApiError::Rejected,
            DiscordApiError::Transport,
        ] {
            let text = error.to_string();
            assert!(!text.is_empty());
            assert!(!text.to_ascii_lowercase().contains("bearer"));
            assert!(!text.to_ascii_lowercase().contains("reliable"));
        }
        assert!(
            DiscordApiError::Unauthorized
                .reason()
                .contains("discord.bot_token")
        );
    }

    #[tokio::test]
    async fn guild_pages_follow_the_last_id_and_stop_on_a_short_page() {
        let calls = Mutex::new(Vec::new());
        let page = usize::from(GUILD_PAGE_LIMIT);
        let guilds = collect_guild_pages(|after| {
            calls.lock().expect("calls").push(after);
            let start = after.unwrap_or(0);
            let count = if start == 0 { page } else { 1 };
            async move { Ok(Vec::from_iter((1..=count).map(|n| guild(start + n as u64)))) }
        })
        .await
        .expect("pages");
        assert_eq!(
            calls.lock().expect("calls").as_slice(),
            &[None, Some(page as u64)]
        );
        assert_eq!(guilds.len(), page + 1);
        assert_eq!(guilds.last().expect("last").id, page as u64 + 1);
    }

    #[tokio::test]
    async fn guild_pages_stop_at_the_cap() {
        let calls = Mutex::new(0);
        let page = usize::from(GUILD_PAGE_LIMIT);
        let guilds = collect_guild_pages(|after| {
            *calls.lock().expect("calls") += 1;
            let start = after.unwrap_or(0);
            async move { Ok(Vec::from_iter((1..=page).map(|n| guild(start + n as u64)))) }
        })
        .await
        .expect("pages");
        assert_eq!(*calls.lock().expect("calls"), GUILD_PAGE_CAP);
        assert_eq!(guilds.len(), page * GUILD_PAGE_CAP);
    }
}
