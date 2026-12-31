//! Live [`DiscordApi`] on `twilight-http`. Feature `discord-bot` only.
//!
//! Bot token only. Errors map to [`DiscordApiError`] and drop response bodies.

use std::fmt;
use std::time::Duration;

use twilight_http::Client;
use twilight_http::api_error::ApiError;
use twilight_http::error::{Error, ErrorType};
use twilight_model::channel::message::Message;
use twilight_model::channel::permission_overwrite::PermissionOverwriteType;
use twilight_model::channel::{Channel, ChannelType};
use twilight_model::id::Id;

use super::api::{
    ApiFuture, ChannelKind, ChannelSummary, DiscordApi, DiscordApiError, GuildSummary,
    MessageSummary, Overwrite, OverwriteTarget, UploadFile,
};

/// Used when a 429 body has no usable `retry_after`.
const RATE_LIMIT_FALLBACK: Duration = Duration::from_secs(1);

pub(crate) struct TwilightApi {
    client: Client,
}

impl TwilightApi {
    /// Stores the token. Sends no request. Call on the tokio worker.
    pub(crate) fn new(token: String) -> Self {
        // twilight-http 0.17 does not pick a rustls crypto provider.
        let _ = rustls::crypto::ring::default_provider().install_default();
        Self {
            client: Client::new(token),
        }
    }

    fn guild_page(&self, after: Option<u64>) -> ApiFuture<'_, Vec<GuildSummary>> {
        Box::pin(async move {
            let mut request = self
                .client
                .current_user_guilds()
                .limit(super::api::GUILD_PAGE_LIMIT);
            if let Some(raw) = after {
                request = request.after(id(raw)?);
            }
            let response = request.await.map_err(|e| map_error(&e))?;
            let guilds = response
                .models()
                .await
                .map_err(|_| DiscordApiError::Transport)?;
            Ok(guilds
                .into_iter()
                .map(|guild| GuildSummary {
                    id: guild.id.get(),
                    name: guild.name,
                    owner: guild.owner,
                    permissions: guild.permissions.bits(),
                })
                .collect())
        })
    }
}

impl fmt::Debug for TwilightApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TwilightApi { token: <redacted> }")
    }
}

fn id<T>(raw: u64) -> Result<Id<T>, DiscordApiError> {
    Id::new_checked(raw).ok_or(DiscordApiError::Rejected)
}

fn map_error(error: &Error) -> DiscordApiError {
    match error.kind() {
        ErrorType::Unauthorized => DiscordApiError::Unauthorized,
        ErrorType::Response {
            status,
            error: api_error,
            ..
        } => match status.get() {
            401 => DiscordApiError::Unauthorized,
            403 => DiscordApiError::Forbidden,
            404 => DiscordApiError::NotFound,
            429 => DiscordApiError::RateLimited {
                retry_after: retry_after_of(api_error),
            },
            _ => DiscordApiError::Rejected,
        },
        ErrorType::Validation | ErrorType::BuildingRequest => DiscordApiError::Rejected,
        _ => DiscordApiError::Transport,
    }
}

fn retry_after_of(error: &ApiError) -> Duration {
    let ApiError::Ratelimited(body) = error else {
        return RATE_LIMIT_FALLBACK;
    };
    let seconds = body.retry_after;
    if !seconds.is_finite() || seconds <= 0.0 {
        return RATE_LIMIT_FALLBACK;
    }
    Duration::try_from_secs_f64(seconds.min(30.0)).unwrap_or(RATE_LIMIT_FALLBACK)
}

fn channel_summary(channel: Channel) -> ChannelSummary {
    let kind = match channel.kind {
        ChannelType::GuildText => ChannelKind::Text,
        ChannelType::GuildAnnouncement => ChannelKind::Announcement,
        _ => ChannelKind::Other,
    };
    let overwrites = channel
        .permission_overwrites
        .unwrap_or_default()
        .into_iter()
        .filter_map(|overwrite| {
            let target = match overwrite.kind {
                PermissionOverwriteType::Role => OverwriteTarget::Role(overwrite.id.get()),
                PermissionOverwriteType::Member => OverwriteTarget::Member(overwrite.id.get()),
                _ => return None,
            };
            Some(Overwrite {
                target,
                allow: overwrite.allow.bits(),
                deny: overwrite.deny.bits(),
            })
        })
        .collect();
    ChannelSummary {
        id: channel.id.get(),
        name: channel.name.unwrap_or_default(),
        kind,
        last_message_id: channel.last_message_id.map(Id::get),
        overwrites,
    }
}

fn message_summary(message: Message) -> MessageSummary {
    let author = message.author.global_name.unwrap_or(message.author.name);
    let is_gif = |attachment: &twilight_model::channel::Attachment| {
        attachment
            .content_type
            .as_deref()
            .is_some_and(crate::media::is_gif_mime)
    };
    // The app draws a still image. A GIF file is a clip.
    let is_still = |attachment: &twilight_model::channel::Attachment| {
        !is_gif(attachment)
            && attachment
                .content_type
                .as_deref()
                .is_some_and(|kind| kind.starts_with("image/"))
    };
    let mut images = 0;
    let mut files = 0;
    let voice = message.flags.is_some_and(|flags| {
        flags.contains(twilight_model::channel::message::MessageFlags::IS_VOICE_MESSAGE)
    });
    let audio = message
        .attachments
        .iter()
        .find(|attachment| {
            attachment
                .content_type
                .as_deref()
                .is_some_and(|kind| kind.starts_with("audio/"))
        })
        .map(|attachment| super::api::AudioSummary {
            url: attachment.url.clone(),
            duration_secs: whole_seconds(attachment.duration_secs),
            voice,
        });
    let image = message
        .attachments
        .iter()
        .find(|attachment| {
            is_still(attachment)
                && usize::try_from(attachment.size)
                    .is_ok_and(|size| size <= crate::photo_resize::PHOTO_DOWNLOAD_MAX)
        })
        .map(|attachment| super::api::ImageSummary {
            url: attachment.url.clone(),
        });
    let side = |value: Option<u64>| {
        value
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0)
    };
    let clips = || {
        message.attachments.iter().filter(|attachment| {
            usize::try_from(attachment.size)
                .is_ok_and(|size| size <= crate::voice_files::VIDEO_MAX_BYTES)
        })
    };
    // The row has one place for a picture: a GIF plays only with no still
    // image beside it.
    let video = clips()
        .find(|attachment| {
            attachment
                .content_type
                .as_deref()
                .is_some_and(|kind| kind.starts_with("video/"))
        })
        .or_else(|| {
            clips()
                .find(|attachment| is_gif(attachment))
                .filter(|_| image.is_none())
        })
        .map(|attachment| super::api::VideoSummary {
            url: attachment.url.clone(),
            duration_secs: whole_seconds(attachment.duration_secs),
            width: side(attachment.width),
            height: side(attachment.height),
            gif: is_gif(attachment),
        });
    let sticker = message
        .sticker_items
        .first()
        .map(|sticker| super::api::StickerSummary {
            id: sticker.id.get(),
            format: sticker_format(sticker.format_type),
        });
    for attachment in &message.attachments {
        if is_still(attachment) {
            images += 1;
        } else {
            files += 1;
        }
    }
    let reactions = message
        .reactions
        .iter()
        .filter_map(|reaction| match &reaction.emoji {
            twilight_model::channel::message::EmojiReactionType::Unicode { name } => {
                Some(crate::Reaction {
                    emoji: name.clone(),
                    count: u32::try_from(reaction.count).unwrap_or(u32::MAX),
                    mine: reaction.me,
                    // The message gives a count only. The names need one
                    // request for each emoji.
                    names: Vec::new(),
                })
            }
            twilight_model::channel::message::EmojiReactionType::Custom { .. } => None,
        })
        .filter(|reaction| reaction.count > 0)
        .collect();
    let reply_to = if message.kind == twilight_model::channel::message::MessageType::Reply {
        message
            .reference
            .as_ref()
            .and_then(|reference| reference.message_id)
            .map(Id::get)
    } else {
        None
    };
    MessageSummary {
        id: message.id.get(),
        author_id: message.author.id.get(),
        webhook: message.webhook_id.is_some(),
        author,
        content: message.content,
        images,
        files,
        embeds: message.embeds.len(),
        stickers: message.sticker_items.len(),
        audio,
        image,
        video,
        sticker,
        reactions,
        reply_to,
        edited: message.edited_timestamp.is_some(),
    }
}

fn sticker_format(
    format: twilight_model::channel::message::sticker::StickerFormatType,
) -> super::api::StickerFormat {
    use twilight_model::channel::message::sticker::StickerFormatType;
    match format {
        StickerFormatType::Png => super::api::StickerFormat::Png,
        StickerFormatType::Apng => super::api::StickerFormat::Apng,
        StickerFormatType::Lottie => super::api::StickerFormat::Lottie,
        StickerFormatType::Gif => super::api::StickerFormat::Gif,
        _ => super::api::StickerFormat::Other,
    }
}

/// Whole seconds of a Discord duration. Zero when it is missing or not a
/// usable number.
fn whole_seconds(duration: Option<f64>) -> u32 {
    let Some(seconds) = duration.map(f64::round) else {
        return 0;
    };
    if seconds.is_finite() && (0.0..=f64::from(u32::MAX)).contains(&seconds) {
        // In range and whole: the cast keeps the value.
        seconds as u32
    } else {
        0
    }
}

impl DiscordApi for TwilightApi {
    fn bot_user_id(&self) -> ApiFuture<'_, u64> {
        Box::pin(async move {
            let response = self
                .client
                .current_user()
                .await
                .map_err(|e| map_error(&e))?;
            let user = response
                .model()
                .await
                .map_err(|_| DiscordApiError::Transport)?;
            Ok(user.id.get())
        })
    }

    fn guilds(&self) -> ApiFuture<'_, Vec<GuildSummary>> {
        Box::pin(
            async move { super::api::collect_guild_pages(|after| self.guild_page(after)).await },
        )
    }

    fn member_roles(&self, guild_id: u64, user_id: u64) -> ApiFuture<'_, Vec<u64>> {
        Box::pin(async move {
            let response = self
                .client
                .guild_member(id(guild_id)?, id(user_id)?)
                .await
                .map_err(|e| map_error(&e))?;
            let member = response
                .model()
                .await
                .map_err(|_| DiscordApiError::Transport)?;
            Ok(member.roles.into_iter().map(Id::get).collect())
        })
    }

    fn channels(&self, guild_id: u64) -> ApiFuture<'_, Vec<ChannelSummary>> {
        Box::pin(async move {
            let response = self
                .client
                .guild_channels(id(guild_id)?)
                .await
                .map_err(|e| map_error(&e))?;
            let channels = response
                .models()
                .await
                .map_err(|_| DiscordApiError::Transport)?;
            Ok(channels.into_iter().map(channel_summary).collect())
        })
    }

    fn history(&self, channel_id: u64, limit: u16) -> ApiFuture<'_, Vec<MessageSummary>> {
        Box::pin(async move {
            let response = self
                .client
                .channel_messages(id(channel_id)?)
                .limit(limit)
                .await
                .map_err(|e| map_error(&e))?;
            let messages = response
                .models()
                .await
                .map_err(|_| DiscordApiError::Transport)?;
            Ok(messages.into_iter().map(message_summary).collect())
        })
    }

    fn send_files(
        &self,
        channel_id: u64,
        body: String,
        files: Vec<UploadFile>,
    ) -> ApiFuture<'_, MessageSummary> {
        Box::pin(async move {
            let attachments: Vec<twilight_model::http::attachment::Attachment> = files
                .into_iter()
                .zip(0_u64..)
                .map(|(file, index)| {
                    twilight_model::http::attachment::Attachment::from_bytes(
                        file.name, file.bytes, index,
                    )
                })
                .collect();
            let mut request = self
                .client
                .create_message(id(channel_id)?)
                .attachments(&attachments);
            if !body.trim().is_empty() {
                request = request.content(&body);
            }
            let response = request.await.map_err(|e| map_error(&e))?;
            let message = response
                .model()
                .await
                .map_err(|_| DiscordApiError::Transport)?;
            Ok(message_summary(message))
        })
    }

    fn history_before(
        &self,
        channel_id: u64,
        before: u64,
        limit: u16,
    ) -> ApiFuture<'_, Vec<MessageSummary>> {
        Box::pin(async move {
            let response = self
                .client
                .channel_messages(id(channel_id)?)
                .before(id(before)?)
                .limit(limit)
                .await
                .map_err(|e| map_error(&e))?;
            let messages = response
                .models()
                .await
                .map_err(|_| DiscordApiError::Transport)?;
            Ok(messages.into_iter().map(message_summary).collect())
        })
    }

    fn download(&self, url: String, max_bytes: usize) -> ApiFuture<'_, Vec<u8>> {
        Box::pin(async move { super::download::fetch(&url, max_bytes).await })
    }

    fn send(
        &self,
        channel_id: u64,
        body: String,
        reply_to: Option<u64>,
    ) -> ApiFuture<'_, MessageSummary> {
        Box::pin(async move {
            let mut request = self.client.create_message(id(channel_id)?).content(&body);
            if let Some(reply_to) = reply_to {
                request = request.reply(id(reply_to)?);
            }
            let response = request.await.map_err(|e| map_error(&e))?;
            let message = response
                .model()
                .await
                .map_err(|_| DiscordApiError::Transport)?;
            Ok(message_summary(message))
        })
    }

    fn message(&self, channel_id: u64, message_id: u64) -> ApiFuture<'_, MessageSummary> {
        Box::pin(async move {
            let response = self
                .client
                .message(id(channel_id)?, id(message_id)?)
                .await
                .map_err(|e| map_error(&e))?;
            let message = response
                .model()
                .await
                .map_err(|_| DiscordApiError::Transport)?;
            Ok(message_summary(message))
        })
    }

    fn edit_message(
        &self,
        channel_id: u64,
        message_id: u64,
        body: String,
    ) -> ApiFuture<'_, MessageSummary> {
        Box::pin(async move {
            let response = self
                .client
                .update_message(id(channel_id)?, id(message_id)?)
                .content(Some(&body))
                .await
                .map_err(|e| map_error(&e))?;
            let message = response
                .model()
                .await
                .map_err(|_| DiscordApiError::Transport)?;
            Ok(message_summary(message))
        })
    }

    fn typing(&self, channel_id: u64) -> ApiFuture<'_, ()> {
        Box::pin(async move {
            self.client
                .create_typing_trigger(id(channel_id)?)
                .await
                .map_err(|e| map_error(&e))?;
            Ok(())
        })
    }

    fn delete_message(&self, channel_id: u64, message_id: u64) -> ApiFuture<'_, ()> {
        Box::pin(async move {
            self.client
                .delete_message(id(channel_id)?, id(message_id)?)
                .await
                .map_err(|e| map_error(&e))?;
            Ok(())
        })
    }

    fn react(
        &self,
        channel_id: u64,
        message_id: u64,
        emoji: String,
        add: bool,
    ) -> ApiFuture<'_, ()> {
        Box::pin(async move {
            let reaction =
                twilight_http::request::channel::reaction::RequestReactionType::Unicode {
                    name: &emoji,
                };
            let (channel, message) = (id(channel_id)?, id(message_id)?);
            let result = if add {
                self.client
                    .create_reaction(channel, message, &reaction)
                    .await
                    .map(|_| ())
            } else {
                self.client
                    .delete_current_user_reaction(channel, message, &reaction)
                    .await
                    .map(|_| ())
            };
            result.map_err(|e| map_error(&e))
        })
    }
}
