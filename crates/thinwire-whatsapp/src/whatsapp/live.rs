// SPDX-License-Identifier: AGPL-3.0-only
//! Live backend of the WhatsApp link. Compiled only with `whatsapp-web`.
//!
//! The link owner ([`super::link`]) calls [`LiveBackend`] one step at a time.
//! This module holds no lifecycle state. `Bot` runs on a tokio task; the egui
//! thread never calls into this module. QR payloads and pair codes are
//! events, not command fields, and are not logged.

use std::sync::Arc;

use whatsapp_rust::bot::{Bot, BotHandle, BotRunOutcome, BotShutdownReport};
use whatsapp_rust::download::{DownloadLimits, DownloadParams, Downloadable, MediaType};
use whatsapp_rust::pair_code::PairCodeOptions;
use whatsapp_rust::send::SendError;
use whatsapp_rust::store::SqliteStore;
use whatsapp_rust::store::error::StoreError;
use whatsapp_rust::types::events::{Event, EventKind};
use whatsapp_rust::wacore::proto_helpers::{MessageBuilderExt, MessageExt};
use whatsapp_rust::wacore::store::DevicePropsOverride;
use whatsapp_rust::waproto::whatsapp as wa;
use whatsapp_rust::{Client, ClientError, Jid, RunCompletionReason};

use super::calls::{CallFuture, CallWires, Offer};
use super::inbox::TargetRef;
use super::inbox::{
    Document, GIF_LABEL, HistoryChat, LINK_THUMBNAIL_BYTES, Link, ME, MEDIA_MAX_BYTES, MediaClass,
    MediaRef, Mute, PHOTO_LABEL, Quote, STICKER_DOWNLOAD_MAX, Sticker, THUMBNAIL_MAX_BYTES, Video,
    Voice, WaContact, WaMessage, WaReaction,
};
use super::link::{Callbacks, LinkBackend, StartError, Started};
use super::lottie;
use super::path::{
    prepare_session_dir, remove_device_store, restrict_store_file, revoked_marker,
    whatsapp_device_store_path,
};
use super::session::{
    ActionFuture, DownloadFuture, HistoryAsk, LinkEvent, MediaSendFuture, NamesFuture, PhoneFuture,
    PictureAnswer, PictureFuture, SendFailure, SendFuture, SentMedia, SubjectFuture, VideoFuture,
    WhatsAppSender,
};
use thinwire_protocol::RedactedPairingSecret;

/// whatsapp-rust client work for the link owner. No state of its own.
#[derive(Clone, Copy)]
pub(super) struct LiveBackend;

impl LinkBackend for LiveBackend {
    type Bot = BotHandle;

    async fn start(
        &self,
        _generation: u64,
        phone: Option<String>,
        callbacks: Callbacks,
        resume: bool,
    ) -> Result<Started<BotHandle>, StartError> {
        let path = whatsapp_device_store_path().map_err(|()| StartError::DataDir)?;
        // A resume never makes a store or a key: no file, no session.
        if resume && !path.is_file() {
            return Err(StartError::NotPaired);
        }
        let parent = path
            .parent()
            .map(std::path::Path::to_path_buf)
            .ok_or(StartError::DataDir)?;
        tokio::task::spawn_blocking(move || prepare_session_dir(&parent))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(StartError::Store)?;
        let store_path = path.clone();
        let protected =
            tokio::task::spawn_blocking(move || super::cipher::protect_store(&store_path))
                .await
                .map_err(|_| StartError::Store)?;
        protected.map_err(|fail| match fail {
            super::cipher::ProtectFail::KeychainDenied => StartError::KeychainDenied {
                saved: path.is_file(),
            },
            super::cipher::ProtectFail::WrongKey => StartError::WrongKey,
            super::cipher::ProtectFail::NotMoved => StartError::MoveFailed,
            super::cipher::ProtectFail::NotSaved => {
                StartError::Reported(thinwire_protocol::whatsapp_key_not_saved().to_string())
            }
            super::cipher::ProtectFail::EncryptFailed => {
                StartError::Reported(thinwire_protocol::whatsapp_encrypt_failed().to_string())
            }
        })?;
        let db = path.to_str().ok_or(StartError::Store)?;
        let backend = super::cipher::open_store(db)
            .await
            .map_err(|()| StartError::Store)?;
        let _ = restrict_store_file(&path);
        // A store from a pairing that did not end has no phone number. A
        // resume of it would ask for a new QR code: stop before the client.
        let paired = {
            use whatsapp_rust::store::DeviceStore as _;
            backend
                .load()
                .await
                .ok()
                .flatten()
                .is_some_and(|device| device.pn.is_some())
        };
        if resume && !paired {
            return Err(StartError::NotPaired);
        }
        // The chat cache belongs to the paired device of this store. A new
        // pairing starts with an empty cache.
        let key = super::cipher::cache_key().map_err(|()| StartError::Store)?;
        let cache = Arc::new(super::cache::DiskCache::beside(&path, key));
        let saved = {
            let cache = Arc::clone(&cache);
            tokio::task::spawn_blocking(move || {
                if paired {
                    cache.load()
                } else {
                    cache.remove();
                    super::inbox::SavedInbox::default()
                }
            })
            .await
            .unwrap_or_default()
        };
        let bot = build_bot(backend, digits_only(phone), callbacks)
            .await
            .map_err(|()| StartError::Build)?;
        let client = bot.client();
        Ok(Started {
            bot: bot.spawn(),
            sender: Arc::new(LiveSender { client }),
            saved,
            cache: Some(cache),
        })
    }

    async fn stop(&self, bot: BotHandle) {
        note_shutdown(bot.shutdown().await);
    }

    fn log_out(&self, bot: &BotHandle) -> impl Future<Output = bool> + Send {
        // The client is taken here, so the future holds no borrow of the
        // handle. `logout` sends the "remove companion device" request and
        // then shuts the client down. It does not delete the store.
        let client = bot.client();
        async move {
            matches!(
                client.logout().await.deregistration,
                whatsapp_rust::DeregistrationOutcome::Confirmed
            )
        }
    }

    async fn delete_store(&self) -> Result<(), ()> {
        let path = whatsapp_device_store_path()?;
        tokio::task::spawn_blocking(move || {
            // The chats, the audio files, and the video files of a revoked
            // device go with its store.
            super::cache::remove_cache_files(&super::cache::cache_path(&path));
            if let Some(dir) = path.parent() {
                thinwire_protocol::voice_files::clear(&super::path::voice_dir_of(dir));
                thinwire_protocol::voice_files::clear(&super::path::video_dir_of(dir));
                thinwire_protocol::voice_files::clear(&super::path::files_dir_of(dir));
            }
            remove_device_store(&path)
        })
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
    }

    async fn mark_revoked(&self) -> Result<(), ()> {
        let path = whatsapp_device_store_path()?;
        let marker = revoked_marker(&path);
        tokio::task::spawn_blocking(move || std::fs::write(marker, b""))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())
    }

    async fn has_store(&self) -> bool {
        let Ok(path) = whatsapp_device_store_path() else {
            return false;
        };
        tokio::task::spawn_blocking(move || path.is_file())
            .await
            .unwrap_or(false)
    }

    async fn is_revoked(&self) -> bool {
        let Ok(path) = whatsapp_device_store_path() else {
            return false;
        };
        let marker = revoked_marker(&path);
        tokio::task::spawn_blocking(move || marker.exists())
            .await
            .unwrap_or(false)
    }
}

fn digits_only(phone: Option<String>) -> Option<String> {
    let raw = phone?;
    let digits: String = raw.chars().filter(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

/// Event kinds the inbox reads. Everything else is skipped by the bus.
const INBOX_EVENTS: &[EventKind] = &[
    EventKind::PairingQrCode,
    EventKind::PairingCode,
    EventKind::PairingCodeError,
    EventKind::PairingQrCodesExhausted,
    EventKind::PairSuccess,
    EventKind::PairError,
    EventKind::Connected,
    EventKind::Disconnected,
    EventKind::LoggedOut,
    EventKind::TemporaryBan,
    EventKind::HistorySync,
    EventKind::Messages,
    EventKind::MuteUpdate,
    EventKind::Receipt,
    EventKind::MarkChatAsReadUpdate,
    EventKind::ContactUpdate,
    EventKind::ContactRemoved,
    EventKind::PictureUpdate,
    EventKind::IncomingCall,
    EventKind::MissedCall,
    EventKind::CallEndedElsewhere,
];

async fn build_bot(
    backend: SqliteStore,
    phone_number: Option<String>,
    callbacks: Callbacks,
) -> Result<Bot, ()> {
    let mut builder = Bot::builder()
        .with_backend(backend)
        .with_device_props(device_props())
        .on_event_for(INBOX_EVENTS, move |event, client| {
            let callbacks = callbacks.clone();
            async move {
                let own: Vec<String> = [client.pn(), client.lid()]
                    .into_iter()
                    .flatten()
                    .map(|jid| jid.to_non_ad().to_string())
                    .collect();
                if let Some(link_event) = map_event(&event, &own) {
                    callbacks.send(link_event);
                }
                if let Some(news) = super::live_call::news_of(&event) {
                    callbacks.send(LinkEvent::Call(news));
                }
                if let Some(reactions) = map_reactions(&event) {
                    callbacks.send(LinkEvent::Reactions(reactions));
                }
            }
        });
    if let Some(phone_number) = phone_number {
        builder = builder.with_pair_code(PairCodeOptions {
            phone_number,
            ..Default::default()
        });
    }
    builder.build().await.map_err(|_| ())
}

/// The name on the phone's Linked devices list. The library default is
/// "rust". WhatsApp reads it only when the device pairs, so a device that
/// linked before keeps the old name until it links again.
pub(crate) const DEVICE_NAME: &str = "thinwire";

fn device_props() -> DevicePropsOverride {
    DevicePropsOverride::new().with_os(DEVICE_NAME)
}

/// The event for the link. `own` has the JIDs of this account: its phone JID
/// and its LID, with no device part.
fn map_event(event: &Event, own: &[String]) -> Option<LinkEvent> {
    Some(match event {
        Event::PairingQrCode(qr) => LinkEvent::Qr(RedactedPairingSecret::new(qr.code.clone())),
        Event::PairingCode(code) => {
            LinkEvent::PairCode(RedactedPairingSecret::new(code.code.clone()))
        }
        Event::PairingCodeError(error)
            if error
                .rejection
                .is_some_and(|rejection| rejection.is_throttled()) =>
        {
            LinkEvent::PairThrottled
        }
        Event::PairingCodeError(_) | Event::PairError(_) => LinkEvent::PairFailed,
        Event::PairingQrCodesExhausted(_) => LinkEvent::QrExhausted,
        Event::PairSuccess(_) => LinkEvent::Paired,
        Event::Connected(_) => LinkEvent::Connected,
        Event::Disconnected(_) => LinkEvent::Disconnected,
        Event::LoggedOut(_) => LinkEvent::LoggedOut,
        Event::TemporaryBan(_) => LinkEvent::TemporaryBan,
        Event::HistorySync(sync) => {
            let request_id = sync.peer_data_request_session_id().map(str::to_string);
            let mut event = map_history(sync.get()?);
            if let LinkEvent::History {
                request_id: slot, ..
            } = &mut event
            {
                *slot = request_id;
            }
            event
        }
        Event::MuteUpdate(update) => LinkEvent::Mute {
            jid: update.jid.to_string(),
            mute: Mute::from_action(update.action.muted, update.action.mute_end_timestamp),
        },
        // A read of this account on another device. The library gives it
        // the type `ReadSelf` and the chat of the other person or the group.
        Event::Receipt(receipt)
            if receipt.r#type == whatsapp_rust::wacore::types::presence::ReceiptType::ReadSelf =>
        {
            LinkEvent::Read {
                jid: receipt.source.chat.to_non_ad().to_string(),
                at: receipt.timestamp.as_secs(),
            }
        }
        // "Mark as read" on another device. A replay of an old action does
        // not move the read point back.
        Event::MarkChatAsReadUpdate(update) if update.action.read == Some(true) => {
            LinkEvent::Read {
                jid: update.jid.to_non_ad().to_string(),
                at: update
                    .action_timestamp
                    .unwrap_or(update.timestamp)
                    .as_secs(),
            }
        }
        Event::Messages(batch) => LinkEvent::Messages(
            batch
                .iter()
                .filter_map(|inbound| {
                    let info = &inbound.info;
                    Some(WaMessage {
                        lost_media: lost_media(&inbound.message),
                        chat_jid: info.source.chat.to_string(),
                        id: info.id.to_string(),
                        from_me: info.source.is_from_me,
                        sender_name: non_empty(info.push_name.as_str()),
                        sender_jid: Some(info.source.sender.to_non_ad().to_string()),
                        sender_alt: info
                            .source
                            .sender_alt
                            .as_ref()
                            .map(|jid| jid.to_non_ad().to_string()),
                        body: body_of(&inbound.message)?,
                        timestamp: info.timestamp.as_secs(),
                        sticker: picture_of(&inbound.message),
                        voice: voice_of(&inbound.message),
                        video: video_of(&inbound.message),
                        document: document_of(&inbound.message),
                        reactions: Vec::new(),
                        reply_to: reply_of(&inbound.message),
                        quote: quote_of(&inbound.message),
                        mentions: mentions_of(&inbound.message),
                        link: link_of(&inbound.message),
                        mentions_me: !info.source.is_from_me && mentions_own(&inbound.message, own),
                    })
                })
                .collect(),
        ),
        Event::ContactUpdate(update) => {
            LinkEvent::Contacts(vec![contact_of(&update.jid, &update.action)])
        }
        Event::ContactRemoved(removed) => LinkEvent::Contacts(vec![WaContact {
            jid: removed.jid.to_non_ad().to_string(),
            name: None,
            lid: None,
            phone: None,
        }]),
        Event::PictureUpdate(update) => LinkEvent::Picture {
            jid: update.jid.to_non_ad().to_string(),
            removed: update.removed,
        },
        _ => return None,
    })
}

/// An address-book contact: its full name, else its first name, and its
/// LID and phone JID when the action has them.
fn contact_of(jid: &Jid, action: &wa::sync_action_value::ContactAction) -> WaContact {
    let jid_of = |value: &Option<String>| {
        value
            .as_deref()
            .and_then(|value| value.parse::<Jid>().ok())
            .map(|jid| jid.to_non_ad().to_string())
    };
    WaContact {
        jid: jid.to_non_ad().to_string(),
        name: action
            .full_name
            .as_deref()
            .and_then(non_empty)
            .or_else(|| action.first_name.as_deref().and_then(non_empty)),
        lid: jid_of(&action.lid_jid),
        phone: jid_of(&action.pn_jid),
    }
}

fn map_history(sync: &wa::HistorySync) -> LinkEvent {
    let mut ended = Vec::new();
    let chats = sync
        .conversations
        .iter()
        .map(|conversation| {
            let jid = conversation.id.clone();
            if no_older_messages(conversation) {
                ended.push(jid.clone());
            }
            let messages = conversation
                .messages
                .iter()
                .filter_map(|row| map_history_message(&jid, &row.message))
                .collect();
            HistoryChat {
                name: conversation
                    .name
                    .as_deref()
                    .or(conversation.display_name.as_deref())
                    .and_then(non_empty),
                unread: conversation.unread_count.unwrap_or(0),
                timestamp: conversation
                    .conversation_timestamp
                    .or(conversation.last_msg_timestamp)
                    .and_then(|ts| i64::try_from(ts).ok())
                    .unwrap_or(0),
                mute: Mute::from_history(conversation.mute_end_time),
                jid,
                messages,
            }
        })
        .collect();
    let push_names = sync
        .pushnames
        .iter()
        .filter_map(|row| Some((row.id.clone()?, row.pushname.clone()?)))
        .collect();
    LinkEvent::History {
        chats,
        push_names,
        request_id: None,
        ended,
    }
}

/// The phone says this chat has no older page this device can read.
///
/// `COMPLETE_AND_NO_MORE_MESSAGE_REMAIN_ON_PRIMARY` means the primary has
/// nothing older. `COMPLETE_ON_DEMAND_SYNC_WITH_MORE_MSG_ON_PRIMARY_BUT_NO_ACCESS`
/// means the primary still has older messages, and this linked device is
/// not allowed to read them. Another request cannot return those messages,
/// so the chat ends here.
fn no_older_messages(conversation: &wa::Conversation) -> bool {
    use whatsapp_rust::waproto::whatsapp::conversation::EndOfHistoryTransferType;
    matches!(
        conversation.end_of_history_transfer_type,
        Some(
            EndOfHistoryTransferType::COMPLETE_AND_NO_MORE_MESSAGE_REMAIN_ON_PRIMARY
                | EndOfHistoryTransferType::COMPLETE_ON_DEMAND_SYNC_WITH_MORE_MSG_ON_PRIMARY_BUT_NO_ACCESS,
        )
    )
}

fn map_history_message(chat_jid: &str, info: &wa::WebMessageInfo) -> Option<WaMessage> {
    let key = &info.key;
    let from_me = key.from_me.unwrap_or(false);
    let sender_jid = key
        .participant
        .clone()
        .or_else(|| info.participant.clone())
        .or_else(|| (!from_me).then(|| chat_jid.to_string()));
    let message = info.message.as_option()?;
    Some(WaMessage {
        lost_media: lost_media(message),
        chat_jid: chat_jid.to_string(),
        id: key.id.clone()?,
        from_me,
        sender_name: info.push_name.as_deref().and_then(non_empty),
        sender_jid,
        sender_alt: None,
        body: body_of(info.message.as_option()?)?,
        timestamp: info
            .message_timestamp
            .and_then(|ts| i64::try_from(ts).ok())
            .unwrap_or(0),
        sticker: info.message.as_option().and_then(picture_of),
        voice: info.message.as_option().and_then(voice_of),
        video: info.message.as_option().and_then(video_of),
        document: info.message.as_option().and_then(document_of),
        reactions: history_reactions(chat_jid, info),
        reply_to: info.message.as_option().and_then(reply_of),
        quote: info.message.as_option().and_then(quote_of),
        mentions: info
            .message
            .as_option()
            .map(mentions_of)
            .unwrap_or_default(),
        link: info.message.as_option().and_then(link_of),
        mentions_me: false,
    })
}

/// `true` when `message` has media that the cache keeps no reference
/// for: a view-once file, or a file larger than the helper keeps.
fn lost_media(message: &wa::Message) -> bool {
    let base = message.get_base_message();
    let has_media = base.image_message.is_set()
        || base.video_message.is_set()
        || base.ptv_message.is_set()
        || base.audio_message.is_set()
        || base.document_message.is_set()
        || base.sticker_message.is_set()
        || base.lottie_sticker_message.is_set();
    let kept = picture_of(message).is_some()
        || voice_of(message).is_some()
        || video_of(message).is_some()
        || document_of(message).is_some_and(|document| document.media.is_some());
    has_media && !kept
}

/// The id of the message that `message` replies to.
fn reply_of(message: &wa::Message) -> Option<String> {
    message
        .context_info()
        .and_then(|context| context.stanza_id.clone())
        .filter(|id| !id.is_empty())
}

/// The message that `message` replies to, as the reply carries it: the
/// JID of its sender and its text, or the label of its media. A reply to a
/// message that the cache does not have shows this.
fn quote_of(message: &wa::Message) -> Option<Quote> {
    let context = message.context_info()?;
    context.stanza_id.as_deref().filter(|id| !id.is_empty())?;
    let quoted = context.quoted_message.as_option()?;
    Some(Quote {
        sender_jid: context
            .participant
            .as_deref()
            .and_then(non_empty)
            .map(|jid| without_device(&jid)),
        text: body_of(quoted)?,
    })
}

/// The preview card of the web link of a text, as its sender made it: the
/// matched address, the title, the description, and the JPEG thumbnail. A
/// thumbnail over [`LINK_THUMBNAIL_BYTES`] stays out. A card with no title,
/// no text, and no thumbnail is `None`.
fn link_of(message: &wa::Message) -> Option<Link> {
    use wa::message::extended_text_message::PreviewType;
    let base = message.get_base_message();
    let text = base.extended_text_message.as_option()?;
    let matched = text
        .matched_text
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())?;
    let url = thinwire_protocol::openable_url(matched)?;
    let web = url.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    });
    if !web {
        return None;
    }
    let title = text.title.clone().unwrap_or_default();
    let description = text.description.clone().unwrap_or_default();
    let thumbnail = text
        .jpeg_thumbnail
        .clone()
        .filter(|bytes| bytes.len() <= LINK_THUMBNAIL_BYTES)
        .unwrap_or_default();
    if title.trim().is_empty() && description.trim().is_empty() && thumbnail.is_empty() {
        return None;
    }
    Some(Link {
        url,
        title,
        description,
        thumbnail,
        video: text.preview_type == Some(PreviewType::VIDEO),
    })
}

/// `jid` with no device part. A text that is no JID stays as it is.
fn without_device(jid: &str) -> String {
    jid.parse::<Jid>()
        .map_or_else(|_| jid.to_owned(), |parsed| parsed.to_non_ad().to_string())
}

/// `message` mentions this account, or replies to a message of it (#503).
/// `own` is the same list as in [`map_event`].
fn mentions_own(message: &wa::Message, own: &[String]) -> bool {
    let is_own = |jid: &str| own.contains(&without_device(jid.trim()));
    let replied = message.context_info().is_some_and(|context| {
        context
            .stanza_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
            && context.participant.as_deref().is_some_and(is_own)
    });
    replied || mentions_of(message).iter().any(|jid| is_own(jid))
}

/// The JIDs that `message` mentions. An empty or repeated JID is left out.
fn mentions_of(message: &wa::Message) -> Vec<String> {
    let mut jids: Vec<String> = Vec::new();
    if let Some(context) = message.context_info() {
        for jid in &context.mentioned_jid {
            let jid = jid.trim();
            if !jid.is_empty() && !jids.iter().any(|known| known == jid) {
                jids.push(jid.to_owned());
            }
        }
    }
    jids
}

/// The reactions that a history row carries.
fn history_reactions(chat_jid: &str, info: &wa::WebMessageInfo) -> Vec<(String, String)> {
    let mut reactions = Vec::new();
    for reaction in &info.reactions {
        let Some(key) = reaction.key.as_option() else {
            continue;
        };
        let reactor = if key.from_me.unwrap_or(false) {
            ME.to_owned()
        } else if let Some(participant) = key.participant.clone() {
            participant
        } else {
            chat_jid.to_owned()
        };
        let emoji = reaction.text.as_deref().unwrap_or_default();
        super::inbox::set_reaction(&mut reactions, &reactor, emoji);
    }
    reactions
}

/// The live reactions of a message batch. Each reaction message names the
/// message it reacts to. An empty text removes the reaction.
fn map_reactions(event: &Event) -> Option<Vec<WaReaction>> {
    let Event::Messages(batch) = event else {
        return None;
    };
    let reactions: Vec<WaReaction> = batch
        .iter()
        .filter_map(|inbound| {
            let reaction = inbound.message.reaction_message.as_option()?;
            let target_id = reaction.key.as_option()?.id.clone()?;
            let info = &inbound.info;
            Some(WaReaction {
                chat_jid: info.source.chat.to_string(),
                target_id,
                reactor: if info.source.is_from_me {
                    ME.to_owned()
                } else {
                    info.source.sender.to_non_ad().to_string()
                },
                emoji: reaction.text.clone().unwrap_or_default(),
            })
        })
        .collect();
    (!reactions.is_empty()).then_some(reactions)
}

/// The download reference of an encrypted media file. `None` when the
/// message has no path, no key of 32 bytes, or no hashes of 32 bytes: such
/// a file does not download.
fn media_ref(class: MediaClass, media: &dyn Downloadable, mime: Option<&str>) -> Option<MediaRef> {
    const HASH: usize = 32;
    let direct_path = media.direct_path().filter(|path| !path.is_empty())?;
    let media_key = media.media_key().filter(|key| key.len() == HASH)?;
    let file_sha256 = media.file_sha256().filter(|hash| hash.len() == HASH)?;
    let file_enc_sha256 = media.file_enc_sha256().filter(|hash| hash.len() == HASH)?;
    Some(MediaRef {
        class,
        direct_path: direct_path.to_owned(),
        media_key: media_key.to_vec(),
        file_sha256: file_sha256.to_vec(),
        file_enc_sha256: file_enc_sha256.to_vec(),
        file_length: media.file_length().unwrap_or(0),
        mime: mime.unwrap_or_default().to_owned(),
    })
}

/// `true` when the file is not larger than `max` bytes. A message with no
/// length passes: the download has its own limit.
fn fits(length: Option<u64>, max: u64) -> bool {
    length.is_none_or(|length| length <= max)
}

/// The sticker of a sticker message, when the app can draw it: a WebP or a
/// PNG image, or a Lottie animation, of [`STICKER_DOWNLOAD_MAX`] or less. An
/// animated sticker shows one picture.
fn sticker_of(message: &wa::Message) -> Option<Sticker> {
    let sticker = message.get_base_message().sticker_message.as_option()?;
    let mime = if sticker.is_lottie == Some(true) {
        Some(lottie::MIME)
    } else {
        sticker.mimetype.as_deref()
    };
    let drawable =
        mime.is_none_or(|mime| ["image/webp", "image/png", lottie::MIME].contains(&mime));
    if !drawable || !fits(sticker.file_length, STICKER_DOWNLOAD_MAX) {
        return None;
    }
    Some(Sticker {
        width: sticker.width.unwrap_or(0),
        height: sticker.height.unwrap_or(0),
        media: media_ref(MediaClass::Sticker, sticker, mime)?,
        photo: false,
    })
}

/// The sticker or the photo of a message, when the app can draw it.
fn picture_of(message: &wa::Message) -> Option<Sticker> {
    sticker_of(message).or_else(|| photo_of(message))
}

/// The photo of a photo message, when it is not larger than the helper
/// downloads. A view-once photo does not download: its row keeps the label.
fn photo_of(message: &wa::Message) -> Option<Sticker> {
    if message.is_view_once() {
        return None;
    }
    let image = message.get_base_message().image_message.as_option()?;
    if !fits(
        image.file_length,
        thinwire_protocol::photo_resize::PHOTO_DOWNLOAD_MAX as u64,
    ) {
        return None;
    }
    Some(Sticker {
        width: image.width.unwrap_or(0),
        height: image.height.unwrap_or(0),
        media: media_ref(MediaClass::Image, image, image.mimetype.as_deref())?,
        photo: true,
    })
}

/// The audio of a voice note or an audio message, when it is not larger
/// than the helper keeps. A view-once voice note does not download.
fn voice_of(message: &wa::Message) -> Option<Voice> {
    if message.is_view_once() {
        return None;
    }
    let audio = message.get_base_message().audio_message.as_option()?;
    if !fits(
        audio.file_length,
        thinwire_protocol::voice_files::VOICE_MAX_BYTES as u64,
    ) {
        return None;
    }
    Some(Voice {
        seconds: audio.seconds.unwrap_or(0),
        media: media_ref(MediaClass::Audio, audio, audio.mimetype.as_deref())?,
    })
}

/// The video of a video message, of a round video message (`ptv_message`),
/// or of a GIF, when it is not larger than the helper keeps. Only the round
/// video message is a note. A view-once video does not download: its row
/// keeps the label.
fn video_of(message: &wa::Message) -> Option<Video> {
    if message.is_view_once() {
        return None;
    }
    let base = message.get_base_message();
    let (video, note) = match base.video_message.as_option() {
        Some(video) => (video, false),
        None => (base.ptv_message.as_option()?, true),
    };
    if video.view_once == Some(true)
        || !fits(
            video.file_length,
            thinwire_protocol::voice_files::VIDEO_MAX_BYTES as u64,
        )
    {
        return None;
    }
    Some(Video {
        seconds: video.seconds.unwrap_or(0),
        width: video.width.unwrap_or(0),
        height: video.height.unwrap_or(0),
        media: media_ref(MediaClass::Video, video, video.mimetype.as_deref())?,
        note,
        gif: !note && video.gif_playback == Some(true),
        thumbnail: video
            .jpeg_thumbnail
            .clone()
            .filter(|bytes| !bytes.is_empty() && bytes.len() <= THUMBNAIL_MAX_BYTES),
    })
}

/// The file of a document message. A file that is larger than the helper
/// keeps, and a view-once file, have no download reference: the row shows
/// the name and the size only.
fn document_of(message: &wa::Message) -> Option<Document> {
    let document = message.get_base_message().document_message.as_option()?;
    let media = (!message.is_view_once()
        && fits(
            document.file_length,
            thinwire_protocol::voice_files::DOCUMENT_MAX_BYTES as u64,
        ))
    .then(|| media_ref(MediaClass::Document, document, document.mimetype.as_deref()))
    .flatten();
    Some(Document {
        name: document
            .file_name
            .clone()
            .or_else(|| document.title.clone())
            .unwrap_or_default(),
        mime: document.mimetype.clone().unwrap_or_default(),
        size: document.file_length.unwrap_or(0),
        media,
    })
}

/// Plain text, a media caption, or a short media label. Protocol-only
/// messages (reactions, key distribution, receipts) return `None`.
fn body_of(message: &wa::Message) -> Option<String> {
    let base = message.get_base_message();
    if let Some(text) = base.text_content().or_else(|| base.get_caption()) {
        return non_empty(text);
    }
    let label = if base.image_message.is_set() {
        PHOTO_LABEL
    } else if base
        .video_message
        .as_option()
        .is_some_and(|video| video.gif_playback == Some(true))
    {
        GIF_LABEL
    } else if base.video_message.is_set() {
        "[video]"
    } else if base.ptv_message.is_set() {
        "[video message]"
    } else if base
        .audio_message
        .as_option()
        .is_some_and(|audio| audio.ptt == Some(true))
    {
        "[voice message]"
    } else if base.audio_message.is_set() {
        "[audio]"
    } else if let Some(document) = document_of(message) {
        // The file name, for the chat list. The row shows the file.
        return Some(document.label().to_string());
    } else if base.sticker_message.is_set() || base.lottie_sticker_message.is_set() {
        "[sticker]"
    } else if base.contact_message.is_set() {
        "[contact]"
    } else if base.location_message.is_set() {
        "[location]"
    } else {
        return None;
    };
    Some(label.to_string())
}

/// The rows that are only a label. A label row with no media that the
/// cache keeps (a contact, a place, a view-once file, a file larger than
/// the helper keeps) does not forward: its text is not the message.
const LABELS: [&str; 9] = [
    PHOTO_LABEL,
    GIF_LABEL,
    "[video]",
    "[video message]",
    "[voice message]",
    "[audio]",
    "[sticker]",
    "[contact]",
    "[location]",
];

/// The caption of a media row: its body, when the body is not the label
/// that the helper gave a media message with no caption.
fn caption_of(body: &str, label: &str) -> Option<String> {
    let body = body.trim();
    (!body.is_empty() && body != label && !LABELS.contains(&body)).then(|| body.to_owned())
}

/// The MIME type of a file: the type that the message gave, else the
/// common type of its kind.
fn mime_of(media: &MediaRef, fallback: &str) -> String {
    if media.mime.is_empty() {
        fallback.to_owned()
    } else {
        media.mime.clone()
    }
}

/// The message to forward, made again from a cached row: the text, or the
/// media with its download reference and its caption. whatsapp-rust marks
/// it as forwarded and sends the file from the same place on the server.
/// `None`: the cache does not keep what the message was.
fn forward_source(message: &WaMessage) -> Option<wa::Message> {
    use whatsapp_rust::waproto::protobuf::MessageField;
    if message.lost_media {
        return None;
    }
    let body = message.body.as_str();
    let mut out = wa::Message::default();
    // The proto structs are non-exhaustive: set the fields one by one.
    macro_rules! file {
        ($proto:ident, $media:expr, $mime:expr) => {{
            let media: &MediaRef = $media;
            $proto.mimetype = Some(mime_of(media, $mime));
            $proto.direct_path = Some(media.direct_path.clone());
            $proto.media_key = Some(media.media_key.clone());
            $proto.file_sha256 = Some(media.file_sha256.clone());
            $proto.file_enc_sha256 = Some(media.file_enc_sha256.clone());
            $proto.file_length = (media.file_length > 0).then_some(media.file_length);
        }};
    }
    if let Some(video) = &message.video {
        let mut clip = wa::message::VideoMessage::default();
        file!(clip, &video.media, "video/mp4");
        clip.seconds = (video.seconds > 0).then_some(video.seconds);
        clip.width = (video.width > 0).then_some(video.width);
        clip.height = (video.height > 0).then_some(video.height);
        clip.jpeg_thumbnail.clone_from(&video.thumbnail);
        if video.note {
            out.ptv_message = MessageField::some(clip);
        } else {
            let gif = video.gif || body == GIF_LABEL;
            clip.gif_playback = gif.then_some(true);
            clip.caption = caption_of(body, if gif { GIF_LABEL } else { "[video]" });
            out.video_message = MessageField::some(clip);
        }
    } else if let Some(picture) = &message.sticker {
        if picture.photo {
            let mut image = wa::message::ImageMessage::default();
            file!(image, &picture.media, "image/jpeg");
            image.width = (picture.width > 0).then_some(picture.width);
            image.height = (picture.height > 0).then_some(picture.height);
            image.caption = caption_of(body, PHOTO_LABEL);
            out.image_message = MessageField::some(image);
        } else {
            let mut sticker = wa::message::StickerMessage::default();
            file!(sticker, &picture.media, "image/webp");
            sticker.width = (picture.width > 0).then_some(picture.width);
            sticker.height = (picture.height > 0).then_some(picture.height);
            // WhatsApp sends a Lottie sticker in a wrapper of its own.
            if picture.media.mime == lottie::MIME {
                sticker.is_lottie = Some(true);
                sticker.is_animated = Some(true);
                let mut inner = wa::Message::default();
                inner.sticker_message = MessageField::some(sticker);
                let mut wrapper = wa::message::FutureProofMessage::default();
                wrapper.message = MessageField::some(inner);
                out.lottie_sticker_message = MessageField::some(wrapper);
            } else {
                out.sticker_message = MessageField::some(sticker);
            }
        }
    } else if let Some(voice) = &message.voice {
        let mut audio = wa::message::AudioMessage::default();
        let note = body == "[voice message]";
        file!(
            audio,
            &voice.media,
            if note {
                "audio/ogg; codecs=opus"
            } else {
                "audio/mpeg"
            }
        );
        audio.seconds = (voice.seconds > 0).then_some(voice.seconds);
        audio.ptt = note.then_some(true);
        out.audio_message = MessageField::some(audio);
    } else if let Some(document) = &message.document {
        let media = document.media.as_ref()?;
        let mut file = wa::message::DocumentMessage::default();
        file!(file, media, "application/octet-stream");
        if !document.mime.is_empty() {
            file.mimetype = Some(document.mime.clone());
        }
        let name = document.name.trim();
        if !name.is_empty() {
            file.file_name = Some(name.to_owned());
            file.title = Some(name.to_owned());
        }
        file.caption = caption_of(body, document.label());
        out.document_message = MessageField::some(file);
    } else {
        let text = body.trim();
        if text.is_empty() || LABELS.contains(&text) {
            return None;
        }
        return Some(wa::Message::text(text));
    }
    Some(out)
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Read the shutdown report. A device flush that failed, a message-secret
/// batch that did not persist, or a background run that did not finish is
/// logged as a fixed class. The report text can carry a path or a server
/// string, so it stays out of the log.
fn note_shutdown(report: BotShutdownReport) {
    if let Err(error) = &report.shutdown.device {
        tracing::warn!(
            error = store_error_class(error),
            "whatsapp shutdown did not save the device"
        );
    }
    let secrets = &report.shutdown.message_secrets;
    if secrets.failed_batches > 0 {
        tracing::warn!(
            failed_batches = secrets.failed_batches,
            error = secrets.first_error.as_deref().map(store_error_class),
            "whatsapp shutdown did not save message secrets"
        );
    }
    if let Some(outcome) = run_failure(&report.run) {
        tracing::warn!(outcome, "whatsapp background run did not finish cleanly");
    }
}

fn store_error_class(error: &StoreError) -> &'static str {
    match error {
        StoreError::Io(_) => "io",
        StoreError::Serialization(_) => "serialization",
        StoreError::Validation(_) => "validation",
        StoreError::InvalidMessageSecret(_) => "invalid message secret",
        StoreError::Connection(_) => "connection",
        StoreError::Database(_) => "database",
        StoreError::RetriesExhausted { .. } => "retries exhausted",
        StoreError::Migration(_) => "migration",
        StoreError::InvalidConfig(_) => "invalid config",
        StoreError::DeviceNotFound(_) => "device not found",
        _ => "store",
    }
}

/// `None` when the background run was observed to finish. An abort, a lost
/// task, and a run loop this handle did not own are failures. A session that
/// ended on its own (`Stopped`, reconnect disabled) is not.
fn run_failure(run: &BotRunOutcome) -> Option<&'static str> {
    match run {
        BotRunOutcome::Completed(
            RunCompletionReason::ShutdownRequested
            | RunCompletionReason::Stopped
            | RunCompletionReason::AutoReconnectDisabled { .. },
        ) => None,
        BotRunOutcome::Completed(RunCompletionReason::AlreadyRunning) => Some("already running"),
        BotRunOutcome::AbortRequested => Some("aborted"),
        BotRunOutcome::Unobserved => Some("unobserved"),
        BotRunOutcome::Completed(_) => Some("unexpected"),
        _ => Some("unexpected"),
    }
}

/// Class of a send error. The error text is dropped: it can hold JIDs.
fn classify_send_error(error: &SendError) -> SendFailure {
    match error {
        SendError::NotLoggedIn | SendError::Client(ClientError::NotLoggedIn) => {
            SendFailure::Unlinked
        }
        SendError::Client(_) | SendError::Iq(_) => SendFailure::Network,
        _ => SendFailure::Rejected,
    }
}

/// Sends plain text through the linked-device client.
struct LiveSender {
    client: Arc<Client>,
}

/// The largest profile picture the helper reads. A preview is far less.
const PICTURE_MAX_BYTES: usize = 1024 * 1024;

/// The address of a one-to-one chat for WhatsApp. An account that moved to
/// LIDs has its chats, also the old ones, under the LID. Another account has
/// them under the phone JID. `other` is the other JID of `jid`: with none,
/// and for a group, `jid` stays.
fn chat_address(jid: Jid, migrated: bool, other: Option<Jid>) -> Jid {
    match other {
        Some(other) if (migrated && jid.is_pn()) || (!migrated && jid.is_lid()) => other,
        _ => jid,
    }
}

impl LiveSender {
    /// The phone JID of a LID, or the LID of a phone JID.
    async fn paired(&self, jid: &Jid) -> Option<Jid> {
        let entry = self.client.get_lid_pn_entry(jid).await.ok()??;
        let (user, server) = if jid.is_lid() {
            (entry.phone_number.trim(), "s.whatsapp.net")
        } else {
            (entry.lid.trim(), "lid")
        };
        (!user.is_empty())
            .then(|| format!("{user}@{server}").parse().ok())
            .flatten()
    }

    /// The address that WhatsApp has for the chat `jid` of the inbox. The
    /// inbox names a chat by its LID, also when the account did not move.
    async fn address(&self, jid: &str) -> Option<Jid> {
        let jid: Jid = jid.parse().ok()?;
        if !jid.is_lid() && !jid.is_pn() {
            return Some(jid);
        }
        let migrated = self.client.is_lid_migrated().await;
        let other = if migrated == jid.is_lid() {
            None
        } else {
            self.paired(&jid).await
        };
        Some(chat_address(jid, migrated, other))
    }

    /// The address of a cached message. A group message of another person
    /// needs its sender.
    fn reference<'a>(
        chat: &'a Jid,
        sender: Option<&'a Jid>,
        target: &TargetRef,
    ) -> Result<whatsapp_rust::MessageRef<'a>, ()> {
        let id = whatsapp_rust::MessageId::new(&target.id).map_err(|_| ())?;
        whatsapp_rust::MessageRef::new(chat, id, sender, target.from_me).map_err(|_| ())
    }
}

impl WhatsAppSender for LiveSender {
    fn start_call<'a>(&'a self, jid: &'a str, video: bool, wires: CallWires) -> CallFuture<'a> {
        Box::pin(super::live_call::start(&self.client, jid, video, wires))
    }

    fn answer_call<'a>(
        &'a self,
        offer: &'a Offer,
        camera: bool,
        wires: CallWires,
    ) -> CallFuture<'a> {
        Box::pin(super::live_call::answer(&self.client, offer, camera, wires))
    }

    fn reject_call<'a>(&'a self, offer: &'a Offer) -> ActionFuture<'a> {
        Box::pin(super::live_call::reject(&self.client, offer))
    }

    fn send_reply<'a>(
        &'a self,
        chat_jid: &'a str,
        body: &'a str,
        quote: &'a TargetRef,
    ) -> SendFuture<'a> {
        Box::pin(async move {
            let jid = self.address(chat_jid).await.ok_or(SendFailure::Rejected)?;
            // The quote names who wrote the message: this account, the sender
            // in a group, or the other person of a direct chat.
            let author = if quote.from_me {
                self.client.pn().map(|own| own.to_non_ad().to_string())
            } else {
                quote.sender_jid.clone()
            }
            .unwrap_or_else(|| chat_jid.to_string());
            let context = whatsapp_rust::wacore::proto_helpers::build_quote_context(
                quote.id.clone(),
                author,
                &wa::Message::text(quote.body.clone()),
            );
            self.client
                .send_message(jid, wa::Message::text_with_context(body, context))
                .await
                .map(|sent| sent.message_id.to_string())
                .map_err(|error| classify_send_error(&error))
        })
    }

    fn react<'a>(
        &'a self,
        chat_jid: &'a str,
        target: &'a TargetRef,
        emoji: &'a str,
    ) -> ActionFuture<'a> {
        Box::pin(async move {
            let chat = self.address(chat_jid).await.ok_or(())?;
            let sender: Option<Jid> = target
                .sender_jid
                .as_deref()
                .and_then(|jid| jid.parse().ok());
            let reference = Self::reference(&chat, sender.as_ref(), target)?;
            self.client
                .send_reaction(&reference, emoji)
                .await
                .map(|_| ())
                .map_err(|_| ())
        })
    }

    fn revoke<'a>(&'a self, chat_jid: &'a str, target: &'a TargetRef) -> ActionFuture<'a> {
        Box::pin(async move {
            let chat = self.address(chat_jid).await.ok_or(())?;
            let sender: Option<Jid> = target
                .sender_jid
                .as_deref()
                .and_then(|jid| jid.parse().ok());
            let reference = Self::reference(&chat, sender.as_ref(), target)?;
            self.client
                .revoke_message(&reference)
                .await
                .map(|_| ())
                .map_err(|_| ())
        })
    }

    fn delete_for_me<'a>(&'a self, chat_jid: &'a str, target: &'a TargetRef) -> ActionFuture<'a> {
        Box::pin(async move {
            let chat = self.address(chat_jid).await.ok_or(())?;
            let sender: Option<Jid> = target
                .sender_jid
                .as_deref()
                .and_then(|jid| jid.parse().ok());
            let reference = Self::reference(&chat, sender.as_ref(), target)?;
            self.client
                .chat_actions()
                .delete_message_for_me(&reference, true, Some(target.timestamp))
                .await
                .map_err(|_| ())
        })
    }

    fn forward<'a>(&'a self, chat_jid: &'a str, message: &'a WaMessage) -> SendFuture<'a> {
        Box::pin(async move {
            let jid = self.address(chat_jid).await.ok_or(SendFailure::Rejected)?;
            let source = forward_source(message).ok_or(SendFailure::Rejected)?;
            self.client
                .forward_message(jid, &source)
                .await
                .map(|sent| sent.message_id.to_string())
                .map_err(|error| classify_send_error(&error))
        })
    }

    fn group_names(&self) -> NamesFuture<'_> {
        Box::pin(async move {
            // The error can name a group. It stays out of the log.
            let groups = self
                .client
                .groups()
                .list_participating()
                .await
                .map_err(|_| ())?;
            Ok(groups
                .into_iter()
                .filter_map(|group| {
                    let subject = group.subject?.trim().to_string();
                    (!subject.is_empty()).then(|| (group.id.to_string(), subject))
                })
                .collect())
        })
    }

    fn group_subject<'a>(&'a self, jid: &'a str) -> SubjectFuture<'a> {
        Box::pin(async move {
            let jid: Jid = jid.parse().map_err(|_| ())?;
            let meta = self
                .client
                .groups()
                .fetch_metadata(&jid)
                .await
                .map_err(|_| ())?;
            let subject = meta.subject.unwrap_or_default();
            let subject = subject.trim();
            Ok((!subject.is_empty()).then(|| subject.to_string()))
        })
    }

    fn group_phones<'a>(&'a self, jid: &'a str) -> NamesFuture<'a> {
        Box::pin(async move {
            let jid: Jid = jid.parse().map_err(|_| ())?;
            let group = self
                .client
                .groups()
                .fetch_metadata(&jid)
                .await
                .map_err(|_| ())?;
            Ok(group
                .participants
                .into_iter()
                .filter_map(|member| {
                    // One of the two JIDs is the LID, by the group mode.
                    let (lid, phone) = match (member.lid, member.phone_number) {
                        (_, Some(phone)) => (member.jid, phone),
                        (Some(lid), None) => (lid, member.jid),
                        (None, None) => return None,
                    };
                    Some((lid.to_non_ad().to_string(), phone.to_non_ad().to_string()))
                })
                .collect())
        })
    }

    fn other_jid<'a>(&'a self, jid: &'a str) -> PhoneFuture<'a> {
        Box::pin(async move {
            let jid: Jid = jid.parse().ok()?;
            self.paired(&jid).await.map(|other| other.to_string())
        })
    }

    fn allocate_history_id(&self) -> Option<String> {
        Some(self.client.generate_message_id().as_str().to_string())
    }

    fn request_history<'a>(&'a self, ask: &'a HistoryAsk<'a>) -> ActionFuture<'a> {
        Box::pin(async move {
            let chat = self.address(ask.chat_jid).await.ok_or(())?;
            let request_id = whatsapp_rust::MessageId::new(ask.request_id).map_err(|_| ())?;
            self.client
                .fetch_message_history_with_id(
                    &chat,
                    ask.oldest_id,
                    ask.oldest_from_me,
                    ask.oldest_timestamp_ms,
                    ask.count,
                    &request_id,
                )
                .await
                .map(|_| ())
                .map_err(|_| ())
        })
    }

    fn profile_picture<'a>(&'a self, jid: &'a str, known: Option<&'a str>) -> PictureFuture<'a> {
        use whatsapp_rust::wacore::iq::contacts::ProfilePictureLookup;
        use whatsapp_rust::{ProfilePictureRequest, ProfilePictureTarget, ProfilePictureType};
        Box::pin(async move {
            let jid: Jid = jid.parse().map_err(|_| ())?;
            let target = if jid.to_string().ends_with("@g.us") {
                ProfilePictureTarget::Group(&jid)
            } else {
                ProfilePictureTarget::Contact(&jid)
            };
            let lookup = self
                .client
                .pictures()
                .lookup(
                    ProfilePictureRequest::new(target, ProfilePictureType::Preview)
                        .existing_id(known),
                )
                .await
                .map_err(|_| ())?;
            let picture = match lookup {
                ProfilePictureLookup::Found(picture) => picture,
                ProfilePictureLookup::Unchanged if known.is_some() => {
                    return Ok(PictureAnswer::Unchanged);
                }
                ProfilePictureLookup::NotFound | ProfilePictureLookup::NotAuthorized => {
                    return Ok(PictureAnswer::Gone);
                }
                _ => return Err(()),
            };
            // The URL holds a signed token. It stays out of the log.
            let response = self
                .client
                .http_client()
                .execute(whatsapp_rust::wacore::net::HttpRequest::get(picture.url))
                .await
                .map_err(|_| ())?;
            if !(200..300).contains(&response.status_code)
                || response.body.is_empty()
                || response.body.len() > PICTURE_MAX_BYTES
            {
                return Err(());
            }
            Ok(PictureAnswer::Found {
                id: picture.id,
                bytes: response.body,
            })
        })
    }

    fn send_text<'a>(&'a self, chat_jid: &'a str, body: &'a str) -> SendFuture<'a> {
        Box::pin(async move {
            let jid = self.address(chat_jid).await.ok_or(SendFailure::Rejected)?;
            self.client
                .send_message(jid, wa::Message::text(body))
                .await
                .map(|sent| sent.message_id.to_string())
                .map_err(|error| classify_send_error(&error))
        })
    }

    fn send_media<'a>(
        &'a self,
        chat_jid: &'a str,
        file: &'a thinwire_protocol::OutgoingFile,
        caption: &'a str,
    ) -> MediaSendFuture<'a> {
        Box::pin(async move {
            use whatsapp_rust::download::MediaType;
            use whatsapp_rust::waproto::protobuf::MessageField;
            let jid = self.address(chat_jid).await.ok_or(SendFailure::Rejected)?;
            // An error can hold the path. It stays out of the log.
            let size = tokio::fs::metadata(&file.path)
                .await
                .map_err(|_| SendFailure::Rejected)?
                .len();
            if size > thinwire_protocol::MAX_ATTACHMENT_BYTES {
                return Err(SendFailure::Rejected);
            }
            let data = tokio::fs::read(&file.path)
                .await
                .map_err(|_| SendFailure::Rejected)?;
            let kind = match file.kind {
                thinwire_protocol::MediaKind::Photo => MediaType::Image,
                thinwire_protocol::MediaKind::Video => MediaType::Video,
            };
            let upload = self
                .client
                .upload(data, kind, whatsapp_rust::UploadOptions::new())
                .await
                .map_err(|_| SendFailure::Network)?;
            let caption = (!caption.is_empty()).then(|| caption.to_string());
            // The row of this send downloads the file as a row of another
            // device does.
            let reference = |class| MediaRef {
                class,
                direct_path: upload.direct_path.clone(),
                media_key: upload.media_key.as_bytes().to_vec(),
                file_sha256: upload.file_sha256.as_bytes().to_vec(),
                file_enc_sha256: upload.file_enc_sha256.as_bytes().to_vec(),
                file_length: upload.file_length,
                mime: file.mime().to_string(),
            };
            let (sticker, video) = match file.kind {
                thinwire_protocol::MediaKind::Photo => (
                    fits(
                        Some(upload.file_length),
                        thinwire_protocol::photo_resize::PHOTO_DOWNLOAD_MAX as u64,
                    )
                    .then(|| Sticker {
                        width: 0,
                        height: 0,
                        media: reference(MediaClass::Image),
                        photo: true,
                    }),
                    None,
                ),
                thinwire_protocol::MediaKind::Video => (
                    None,
                    Some(Video {
                        seconds: 0,
                        width: 0,
                        height: 0,
                        media: reference(MediaClass::Video),
                        note: false,
                        gif: false,
                        thumbnail: None,
                    }),
                ),
            };
            let mut message = wa::Message::default();
            // The proto structs are non-exhaustive: set the fields one by one.
            match file.kind {
                thinwire_protocol::MediaKind::Photo => {
                    let mut image = wa::message::ImageMessage::default();
                    image.url = Some(upload.url);
                    image.mimetype = Some(file.mime().to_string());
                    image.caption = caption;
                    image.file_sha256 = Some(upload.file_sha256.as_bytes().to_vec());
                    image.file_length = Some(upload.file_length);
                    image.media_key = Some(upload.media_key.as_bytes().to_vec());
                    image.file_enc_sha256 = Some(upload.file_enc_sha256.as_bytes().to_vec());
                    image.direct_path = Some(upload.direct_path);
                    image.media_key_timestamp = Some(upload.media_key_timestamp);
                    message.image_message = MessageField::some(image);
                }
                thinwire_protocol::MediaKind::Video => {
                    let mut video = wa::message::VideoMessage::default();
                    video.url = Some(upload.url);
                    video.mimetype = Some(file.mime().to_string());
                    video.caption = caption;
                    video.file_sha256 = Some(upload.file_sha256.as_bytes().to_vec());
                    video.file_length = Some(upload.file_length);
                    video.media_key = Some(upload.media_key.as_bytes().to_vec());
                    video.file_enc_sha256 = Some(upload.file_enc_sha256.as_bytes().to_vec());
                    video.direct_path = Some(upload.direct_path);
                    video.media_key_timestamp = Some(upload.media_key_timestamp);
                    video.streaming_sidecar =
                        upload.streaming_sidecar.map(|sidecar| sidecar.into_vec());
                    message.video_message = MessageField::some(video);
                }
            }
            self.client
                .send_message(jid, message)
                .await
                .map(|sent| SentMedia {
                    id: sent.message_id.to_string(),
                    sticker,
                    video,
                })
                .map_err(|error| classify_send_error(&error))
        })
    }

    fn download<'a>(&'a self, media: &'a MediaRef) -> DownloadFuture<'a> {
        Box::pin(async move {
            // The error can name a host or a path. It stays out of the log.
            let max = match media.class {
                MediaClass::Sticker => STICKER_DOWNLOAD_MAX,
                MediaClass::Image => thinwire_protocol::photo_resize::PHOTO_DOWNLOAD_MAX as u64,
                MediaClass::Audio => thinwire_protocol::voice_files::VOICE_MAX_BYTES as u64,
                // A video and a document go to a file: `download_video`
                // and `download_document`.
                MediaClass::Video | MediaClass::Document => return Err(()),
            };
            let params = download_params(media)?;
            let bytes = self
                .client
                .download(&params, download_limits(max))
                .await
                .map_err(|_| ())?;
            match media.class {
                // An animated sticker becomes one picture, and a large one
                // becomes smaller, so the image fits one line.
                MediaClass::Sticker => {
                    tokio::task::spawn_blocking(move || lottie::sticker_image(&bytes))
                        .await
                        .map_err(|_| ())?
                        .filter(|bytes| bytes.len() <= MEDIA_MAX_BYTES)
                        .ok_or(())
                }
                // A photo crosses the pipe as an image that fits one line.
                MediaClass::Image => tokio::task::spawn_blocking(move || {
                    thinwire_protocol::photo_resize::photo_from_bytes(&bytes)
                })
                .await
                .map_err(|_| ())?
                .ok_or(())?
                .sizes
                .into_iter()
                .find_map(|size| size.bytes)
                .map(|bytes| bytes.as_slice().to_vec())
                .ok_or(()),
                MediaClass::Audio | MediaClass::Video | MediaClass::Document => Ok(bytes),
            }
        })
    }

    fn download_video<'a>(
        &'a self,
        media: &'a MediaRef,
        dir: &'a std::path::Path,
        file_id: i32,
    ) -> VideoFuture<'a> {
        Box::pin(async move {
            use thinwire_protocol::voice_files::VideoPart;
            if media.class != MediaClass::Video {
                return Err(());
            }
            let folder = dir.to_path_buf();
            self.download_to_file(media, move || VideoPart::begin(&folder, file_id))
                .await
        })
    }

    fn download_document<'a>(
        &'a self,
        media: &'a MediaRef,
        dir: &'a std::path::Path,
        file_id: i32,
        name: &'a str,
    ) -> VideoFuture<'a> {
        Box::pin(async move {
            use thinwire_protocol::voice_files::VideoPart;
            if media.class != MediaClass::Document {
                return Err(());
            }
            let (folder, name) = (dir.to_path_buf(), name.to_string());
            self.download_to_file(media, move || {
                VideoPart::begin_document(&folder, file_id, &name)
            })
            .await
        })
    }
}

impl LiveSender {
    /// Download and decrypt `media` into the file that `begin` starts. The
    /// file never is in memory as a whole.
    async fn download_to_file(
        &self,
        media: &MediaRef,
        begin: impl FnOnce() -> Result<
            (std::fs::File, thinwire_protocol::voice_files::VideoPart),
            thinwire_protocol::voice_files::StoreError,
        > + Send
        + 'static,
    ) -> Result<thinwire_protocol::AudioPath, ()> {
        // A video and a document have the same limit.
        const MAX: u64 = thinwire_protocol::voice_files::VIDEO_MAX_BYTES as u64;
        let params = download_params(media)?;
        let (file, part) = tokio::task::spawn_blocking(begin)
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        // The client decrypts into the file and checks both hashes. A
        // failed download drops `part`, and the part file goes.
        let file = self
            .client
            .download_to_writer(&params, file, download_limits(MAX))
            .await
            .map_err(|_| ())?;
        tokio::task::spawn_blocking(move || part.finish(file))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())
    }
}

/// The largest padding and checksum that WhatsApp adds to an encrypted
/// media file: one cipher block and the 10 bytes of the MAC.
const MEDIA_CIPHER_OVERHEAD: u64 = 16 + 10;

/// The limits of one download: `max` plain bytes, and the encrypted bytes
/// of such a file.
const fn download_limits(max: u64) -> DownloadLimits {
    DownloadLimits::new(max + MEDIA_CIPHER_OVERHEAD, max)
}

/// The values that the client needs for the download of `media`.
fn download_params(media: &MediaRef) -> Result<DownloadParams, ()> {
    let kind = match media.class {
        MediaClass::Sticker => MediaType::Sticker,
        MediaClass::Image => MediaType::Image,
        MediaClass::Audio => MediaType::Audio,
        MediaClass::Video => MediaType::Video,
        MediaClass::Document => MediaType::Document,
    };
    DownloadParams::encrypted(
        media.direct_path.as_str(),
        &media.media_key,
        &media.file_sha256,
        &media.file_enc_sha256,
        media.file_length,
        kind,
    )
    .map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply carries the message that it answers: the app shows it when
    /// that message is older than the cache, as for a forwarded message.
    /// A text with a link card keeps the address, the title, the text, the
    /// thumbnail, and the video kind. A text with no card, a card with
    /// nothing to show, and a card of a script address give no card.
    #[test]
    fn a_link_card_keeps_its_parts() {
        use wa::message::extended_text_message::PreviewType;
        use whatsapp_rust::waproto::protobuf::MessageField;

        let with = |edit: &dyn Fn(&mut wa::message::ExtendedTextMessage)| {
            let mut text = wa::message::ExtendedTextMessage::default();
            text.text = Some("Look https://www.facebook.com/share/r/1FQTZzns4k/".into());
            text.matched_text = Some("https://www.facebook.com/share/r/1FQTZzns4k/".into());
            text.title = Some("1,1 mi visualizações | Reel".into());
            text.jpeg_thumbnail = Some(vec![0xff, 0xd8, 0xff, 0xe0]);
            text.preview_type = Some(PreviewType::VIDEO);
            edit(&mut text);
            let mut message = wa::Message::default();
            message.extended_text_message = MessageField::some(text);
            message
        };
        let link = link_of(&with(&|_| {})).expect("card");
        assert_eq!(link.url, "https://www.facebook.com/share/r/1FQTZzns4k/");
        assert_eq!(link.title, "1,1 mi visualizações | Reel");
        assert_eq!(link.thumbnail, vec![0xff, 0xd8, 0xff, 0xe0]);
        assert!(link.video);
        assert!(!format!("{link:?}").contains("facebook"));

        let bare = with(&|text| {
            text.title = None;
            text.jpeg_thumbnail = None;
        });
        assert!(link_of(&bare).is_none());
        let script = with(&|text| text.matched_text = Some("javascript:alert(1)".into()));
        assert!(link_of(&script).is_none());
        let large = with(&|text| text.jpeg_thumbnail = Some(vec![1; LINK_THUMBNAIL_BYTES + 1]));
        let link = link_of(&large).expect("card");
        assert!(link.thumbnail.is_empty());
        let mut plain = wa::Message::default();
        plain.conversation = Some("https://example.com".into());
        assert!(link_of(&plain).is_none());
    }

    /// #503: a mention can have the phone JID or the LID of this account,
    /// with or without a device part.
    #[test]
    fn a_mention_of_this_account_and_a_reply_to_it_are_found() {
        use whatsapp_rust::waproto::protobuf::MessageField;

        let own = [
            "5511999990000@s.whatsapp.net".to_owned(),
            "223853863252019@lid".to_owned(),
        ];
        let with = |edit: &dyn Fn(&mut wa::ContextInfo)| {
            let mut context = wa::ContextInfo::default();
            edit(&mut context);
            let mut text = wa::message::ExtendedTextMessage::default();
            text.text = Some("hi".into());
            text.context_info = MessageField::some(context);
            let mut message = wa::Message::default();
            message.extended_text_message = MessageField::some(text);
            message
        };
        let mention = |jid: &str| {
            let jid = jid.to_owned();
            with(&move |context| context.mentioned_jid = vec!["1@lid".into(), jid.clone()])
        };
        assert!(mentions_own(&mention("5511999990000@s.whatsapp.net"), &own));
        assert!(mentions_own(&mention("223853863252019@lid"), &own));
        assert!(mentions_own(&mention("223853863252019:7@lid"), &own));
        assert!(!mentions_own(
            &mention("223853863252019@s.whatsapp.net"),
            &own
        ));
        assert!(!mentions_own(&mention("2@lid"), &own));
        assert!(!mentions_own(&mention("2@lid"), &[]), "own JIDs not known");

        let reply = |author: &str| {
            let author = author.to_owned();
            with(&move |context| {
                context.stanza_id = Some("3EB0OLD".into());
                context.participant = Some(author.clone());
            })
        };
        assert!(mentions_own(&reply("5511999990000:3@s.whatsapp.net"), &own));
        assert!(mentions_own(&reply("223853863252019@lid"), &own));
        assert!(!mentions_own(&reply("2@lid"), &own));
        let mut plain = wa::Message::default();
        plain.conversation = Some("@223853863252019".into());
        assert!(!mentions_own(&plain, &own));
    }

    #[test]
    fn a_reply_keeps_the_sender_and_the_text_of_its_quote() {
        use whatsapp_rust::waproto::protobuf::MessageField;

        let mut quoted = wa::Message::default();
        quoted.conversation = Some("Pergunta no chat".into());
        let mut context = wa::ContextInfo::default();
        context.stanza_id = Some("3EB0OLD".into());
        context.participant = Some("5511999990000:7@s.whatsapp.net".into());
        context.quoted_message = MessageField::some(quoted);
        let reply_with = |context: wa::ContextInfo| {
            let mut text = wa::message::ExtendedTextMessage::default();
            text.text = Some("Obrigada".into());
            text.context_info = MessageField::some(context);
            let mut reply = wa::Message::default();
            reply.extended_text_message = MessageField::some(text);
            reply
        };
        let reply = reply_with(context.clone());
        assert_eq!(reply_of(&reply).as_deref(), Some("3EB0OLD"));
        let quote = quote_of(&reply).expect("quote");
        assert_eq!(quote.text, "Pergunta no chat");
        assert_eq!(
            quote.sender_jid.as_deref(),
            Some("5511999990000@s.whatsapp.net"),
            "the device part goes"
        );
        assert!(!format!("{quote:?}").contains("Pergunta"));

        // A context with no quoted message has no quote.
        context.quoted_message = MessageField::none();
        let bare = reply_with(context);
        assert!(quote_of(&bare).is_none());
    }

    #[test]
    fn shutdown_classes_drop_the_report_text() {
        let planted = "15551212 pair ABCD hello";
        let errors = [
            StoreError::Io(std::io::Error::other(planted)),
            StoreError::Validation(planted.into()),
            StoreError::InvalidConfig(planted.into()),
            StoreError::Database(Box::new(std::io::Error::other(planted))),
            StoreError::RetriesExhausted {
                op: planted.into(),
                attempts: 2,
                source: Box::new(std::io::Error::other(planted)),
            },
            StoreError::DeviceNotFound(7),
        ];
        for error in &errors {
            let class = store_error_class(error);
            assert!(!class.contains("1555"), "{class}");
            assert!(!class.contains("ABCD"), "{class}");
            assert!(!class.contains('7'), "{class}");
        }
        assert_eq!(
            store_error_class(&StoreError::Validation(planted.into())),
            "validation"
        );
        assert_eq!(
            store_error_class(&StoreError::DeviceNotFound(7)),
            "device not found"
        );

        let ended = BotRunOutcome::Completed(RunCompletionReason::AutoReconnectDisabled {
            connection: Some(whatsapp_rust::wacore::net::DisconnectReason::ReadError(
                planted.into(),
            )),
            connect_error: None,
            protocol_error: None,
        });
        assert_eq!(run_failure(&ended), None);
        assert_eq!(
            run_failure(&BotRunOutcome::Completed(
                RunCompletionReason::ShutdownRequested
            )),
            None
        );
        assert_eq!(
            run_failure(&BotRunOutcome::Completed(RunCompletionReason::Stopped)),
            None
        );
        assert_eq!(
            run_failure(&BotRunOutcome::Completed(
                RunCompletionReason::AlreadyRunning
            )),
            Some("already running")
        );
        assert_eq!(run_failure(&BotRunOutcome::AbortRequested), Some("aborted"));
        assert_eq!(run_failure(&BotRunOutcome::Unobserved), Some("unobserved"));
    }

    #[test]
    fn a_chat_address_follows_the_move_to_lids() {
        let jid = |value: &str| value.parse::<Jid>().expect("a jid");
        let lid = || jid("223853863252019@lid");
        let phone = || jid("12125550142@s.whatsapp.net");
        assert_eq!(chat_address(phone(), true, Some(lid())), lid());
        assert_eq!(chat_address(lid(), true, Some(phone())), lid());
        assert_eq!(chat_address(lid(), false, Some(phone())), phone());
        assert_eq!(chat_address(phone(), false, Some(lid())), phone());
        // No known pair: the JID of the inbox is the best address.
        assert_eq!(chat_address(phone(), true, None), phone());
        let group = || jid("120363000000000010@g.us");
        assert_eq!(chat_address(group(), true, None), group());
    }

    #[test]
    fn send_errors_map_to_failure_classes_without_text() {
        assert_eq!(
            classify_send_error(&SendError::Client(ClientError::NotConnected)),
            SendFailure::Network
        );
        assert_eq!(
            classify_send_error(&SendError::NotLoggedIn),
            SendFailure::Unlinked
        );
        assert_eq!(
            classify_send_error(&SendError::Client(ClientError::NotLoggedIn)),
            SendFailure::Unlinked
        );
        assert_eq!(
            classify_send_error(&SendError::InvalidRequest(
                whatsapp_rust::error::InvalidSendRequest::InvalidKeyFieldValue {
                    field: whatsapp_rust::error::KeyField::RemoteJid,
                    value: "111@s.whatsapp.net".into(),
                }
            )),
            SendFailure::Rejected
        );
        let debug = format!("{:?}", SendFailure::Rejected);
        assert!(!debug.contains("111"));
    }

    /// The phone lists this device as "thinwire", not as the library
    /// default "rust".
    #[test]
    fn the_linked_device_is_named_thinwire() {
        assert_eq!(device_props().os.as_deref(), Some("thinwire"));
    }

    /// The fields that every media message needs for a download.
    macro_rules! downloadable {
        ($media:expr) => {{
            $media.direct_path = Some("/v/t62/fixture.enc".into());
            $media.media_key = Some(vec![7; 32]);
            $media.file_sha256 = Some(vec![8; 32]);
            $media.file_enc_sha256 = Some(vec![9; 32]);
        }};
    }

    fn wrapped(inner: wa::Message) -> wa::message::FutureProofMessage {
        let mut wrapper = wa::message::FutureProofMessage::default();
        wrapper.message = whatsapp_rust::waproto::protobuf::MessageField::some(inner);
        wrapper
    }

    fn video_with(edit: fn(&mut wa::message::VideoMessage)) -> wa::message::VideoMessage {
        let mut video = wa::message::VideoMessage::default();
        downloadable!(video);
        video.mimetype = Some("video/mp4".into());
        video.seconds = Some(12);
        video.width = Some(640);
        video.height = Some(360);
        video.file_length = Some(2_000_000);
        video.jpeg_thumbnail = Some(vec![0xFF, 0xD8, 0xFF, 0xD9]);
        edit(&mut video);
        video
    }

    fn video_message(video: wa::message::VideoMessage) -> wa::Message {
        let mut message = wa::Message::default();
        message.video_message = whatsapp_rust::waproto::protobuf::MessageField::some(video);
        message
    }

    /// The row that the cache keeps for `message`.
    fn cached(message: wa::Message) -> WaMessage {
        let mut info = wa::WebMessageInfo::default();
        let mut key = wa::MessageKey::default();
        key.id = Some("m1".into());
        info.key = whatsapp_rust::waproto::protobuf::MessageField::some(key);
        info.message = whatsapp_rust::waproto::protobuf::MessageField::some(message);
        map_history_message("111@s.whatsapp.net", &info).expect("a row")
    }

    /// A forward of a cached video sends the same file: the reference, the
    /// type, the length, the size, the thumbnail, and the caption. A label
    /// is not a caption, and a GIF stays a GIF.
    #[test]
    fn a_forward_of_a_video_sends_the_same_file() {
        let source = cached(video_message(video_with(|video| {
            video.caption = Some("look".into());
        })));
        let out = forward_source(&source).expect("a forward");
        let video = out.video_message.as_option().expect("a video");
        assert_eq!(video.direct_path.as_deref(), Some("/v/t62/fixture.enc"));
        assert_eq!(video.media_key.as_deref(), Some(&[7; 32][..]));
        assert_eq!(video.file_sha256.as_deref(), Some(&[8; 32][..]));
        assert_eq!(video.file_enc_sha256.as_deref(), Some(&[9; 32][..]));
        assert_eq!(video.mimetype.as_deref(), Some("video/mp4"));
        assert_eq!(video.file_length, Some(2_000_000));
        assert_eq!(
            (video.seconds, video.width, video.height),
            (Some(12), Some(640), Some(360))
        );
        assert_eq!(
            video.jpeg_thumbnail.as_deref(),
            Some(&[0xFF, 0xD8, 0xFF, 0xD9][..])
        );
        assert_eq!(video.caption.as_deref(), Some("look"));
        assert_eq!(video.gif_playback, None);

        let plain = forward_source(&cached(video_message(video_with(|_| {})))).expect("a forward");
        assert_eq!(
            plain.video_message.as_option().expect("a video").caption,
            None
        );
        let gif = forward_source(&cached(video_message(video_with(|video| {
            video.gif_playback = Some(true);
        }))))
        .expect("a forward");
        let gif = gif.video_message.as_option().expect("a video");
        assert_eq!(
            (gif.gif_playback, gif.caption.as_deref()),
            (Some(true), None)
        );

        let mut note = wa::Message::default();
        note.ptv_message = whatsapp_rust::waproto::protobuf::MessageField::some(video_with(|_| {}));
        let note = forward_source(&cached(note)).expect("a forward");
        assert!(note.ptv_message.is_set() && !note.video_message.is_set());
    }

    /// A photo, a voice note, a document, and a text forward as what they
    /// were. A row that is only a label, such as a contact, does not.
    #[test]
    fn a_forward_keeps_the_kind_of_each_message() {
        let mut image = wa::message::ImageMessage::default();
        downloadable!(image);
        image.mimetype = Some("image/png".into());
        image.file_length = Some(1000);
        let mut photo = wa::Message::default();
        photo.image_message = whatsapp_rust::waproto::protobuf::MessageField::some(image);
        let out = forward_source(&cached(photo)).expect("a forward");
        let image = out.image_message.as_option().expect("a photo");
        assert_eq!(image.mimetype.as_deref(), Some("image/png"));
        assert_eq!(image.caption, None, "the label is not a caption");

        let mut audio = wa::message::AudioMessage::default();
        downloadable!(audio);
        audio.ptt = Some(true);
        audio.seconds = Some(4);
        let mut voice = wa::Message::default();
        voice.audio_message = whatsapp_rust::waproto::protobuf::MessageField::some(audio);
        let out = forward_source(&cached(voice)).expect("a forward");
        let audio = out.audio_message.as_option().expect("a voice note");
        assert_eq!((audio.ptt, audio.seconds), (Some(true), Some(4)));
        assert_eq!(audio.mimetype.as_deref(), Some("audio/ogg; codecs=opus"));

        let mut file = wa::message::DocumentMessage::default();
        downloadable!(file);
        file.mimetype = Some("application/pdf".into());
        file.file_name = Some("plan.pdf".into());
        file.file_length = Some(5000);
        let mut document = wa::Message::default();
        document.document_message = whatsapp_rust::waproto::protobuf::MessageField::some(file);
        let out = forward_source(&cached(document)).expect("a forward");
        let file = out.document_message.as_option().expect("a document");
        assert_eq!(file.file_name.as_deref(), Some("plan.pdf"));
        assert_eq!(file.mimetype.as_deref(), Some("application/pdf"));
        assert_eq!(file.caption, None, "the name is not a caption");

        let out = forward_source(&cached(wa::Message::text("hi"))).expect("a forward");
        assert_eq!(out.text_content(), Some("hi"));

        // A video larger than the helper keeps, with a caption, does not
        // go out as its caption only.
        let huge = cached(video_message(video_with(|video| {
            video.caption = Some("look".into());
            video.file_length = Some(u64::MAX);
        })));
        assert_eq!(huge.body, "look");
        assert!(forward_source(&huge).is_none());

        let mut contact = wa::Message::default();
        contact.contact_message = whatsapp_rust::waproto::protobuf::MessageField::some(
            wa::message::ContactMessage::default(),
        );
        assert!(forward_source(&cached(contact)).is_none());
    }

    /// A video message has a download reference, its length, its size, and
    /// its thumbnail. A GIF is a clip with its own mark and label. A caption
    /// is the body.
    #[test]
    fn a_video_and_a_gif_are_clips() {
        let plain = video_message(video_with(|_| {}));
        assert_eq!(body_of(&plain).as_deref(), Some("[video]"));
        let video = video_of(&plain).expect("a video");
        assert_eq!((video.seconds, video.width, video.height), (12, 640, 360));
        assert!(!video.note);
        assert_eq!(
            video.thumbnail.as_deref(),
            Some(&[0xFF, 0xD8, 0xFF, 0xD9][..])
        );
        assert_eq!(video.media.class, MediaClass::Video);
        assert_eq!(video.media.file_length, 2_000_000);
        assert_eq!(video.media.media_key, vec![7; 32]);
        assert!(download_params(&video.media).is_ok());
        assert!(picture_of(&plain).is_none() && voice_of(&plain).is_none());

        let gif = video_message(video_with(|video| video.gif_playback = Some(true)));
        assert_eq!(body_of(&gif).as_deref(), Some("[GIF]"));
        let clip = video_of(&gif).expect("a clip");
        assert!(clip.gif && !clip.note, "it plays in its row by itself");
        assert!(!video.gif);

        let caption = video_message(video_with(|video| video.caption = Some("look".into())));
        assert_eq!(body_of(&caption).as_deref(), Some("look"));
        assert!(video_of(&caption).is_some());

        // A message in a chat with a timer has a wrapper.
        let mut timed = wa::Message::default();
        timed.ephemeral_message =
            whatsapp_rust::waproto::protobuf::MessageField::some(wrapped(plain.clone()));
        assert!(video_of(&timed).is_some());

        // A thumbnail that is too large is left out. The video stays.
        let huge = video_message(video_with(|video| {
            video.jpeg_thumbnail = Some(vec![0; 100_000])
        }));
        assert!(video_of(&huge).expect("a video").thumbnail.is_none());
    }

    /// A round video message is a note. Before this change its row did not
    /// show at all.
    #[test]
    fn a_round_video_message_is_a_note() {
        let mut message = wa::Message::default();
        message.ptv_message =
            whatsapp_rust::waproto::protobuf::MessageField::some(video_with(|_| {}));
        assert_eq!(body_of(&message).as_deref(), Some("[video message]"));
        let video = video_of(&message).expect("a video message");
        assert!(video.note);
        assert_eq!(video.seconds, 12);
    }

    /// A document has its name, its type, its size, and a download
    /// reference, also inside the wrapper of a document with a caption.
    /// With no caption, the body is the file name. A document that is too
    /// large has no reference.
    #[test]
    fn a_document_has_its_file_and_its_name_as_the_body() {
        let mut document = wa::message::DocumentMessage::default();
        downloadable!(document);
        document.file_name = Some("notes.pdf".into());
        document.mimetype = Some("application/pdf".into());
        let mut plain = wa::Message::default();
        plain.document_message =
            whatsapp_rust::waproto::protobuf::MessageField::some(document.clone());
        let file = document_of(&plain).expect("document");
        assert_eq!(file.name, "notes.pdf");
        assert_eq!(file.mime, "application/pdf");
        assert_eq!(file.size, document.file_length.unwrap_or(0));
        let media = file.media.expect("reference");
        assert_eq!(media.class, MediaClass::Document);
        assert!(download_params(&media).is_ok());
        assert_eq!(body_of(&plain).as_deref(), Some("notes.pdf"));

        let mut with_caption = document.clone();
        with_caption.caption = Some("read this".into());
        let mut inner = wa::Message::default();
        inner.document_message = whatsapp_rust::waproto::protobuf::MessageField::some(with_caption);
        let mut outer = wa::Message::default();
        outer.document_with_caption_message =
            whatsapp_rust::waproto::protobuf::MessageField::some(wrapped(inner));
        assert!(document_of(&outer).and_then(|file| file.media).is_some());
        assert_eq!(body_of(&outer).as_deref(), Some("read this"));

        let mut large = document.clone();
        large.file_length = Some(thinwire_protocol::voice_files::DOCUMENT_MAX_BYTES as u64 + 1);
        large.file_name = None;
        let mut big = wa::Message::default();
        big.document_message = whatsapp_rust::waproto::protobuf::MessageField::some(large);
        let file = document_of(&big).expect("document");
        assert!(file.media.is_none());
        assert_eq!(body_of(&big).as_deref(), Some("[document]"));
        assert!(document_of(&wa::Message::text("hi")).is_none());
    }

    /// A video that is too large, or that has no key, keeps its label only.
    #[test]
    fn a_video_that_cannot_download_keeps_its_label() {
        let large = video_message(video_with(|video| {
            video.file_length = Some(thinwire_protocol::voice_files::VIDEO_MAX_BYTES as u64 + 1);
        }));
        assert!(video_of(&large).is_none());
        assert_eq!(body_of(&large).as_deref(), Some("[video]"));
        for edit in [
            (|video| video.media_key = None) as fn(&mut wa::message::VideoMessage),
            |video| video.media_key = Some(vec![7; 5]),
            |video| video.direct_path = Some(String::new()),
            |video| video.file_enc_sha256 = None,
            |video| video.file_sha256 = Some(vec![1]),
        ] {
            assert!(video_of(&video_message(video_with(edit))).is_none());
        }
        assert!(video_of(&wa::Message::text("hi")).is_none());
    }

    /// View-once media does not download and does not show. The row keeps
    /// its label.
    #[test]
    fn view_once_media_keeps_its_label() {
        let flagged = video_message(video_with(|video| video.view_once = Some(true)));
        assert!(video_of(&flagged).is_none());
        assert_eq!(body_of(&flagged).as_deref(), Some("[video]"));

        let mut image = wa::message::ImageMessage::default();
        downloadable!(image);
        let mut photo = wa::Message::default();
        photo.image_message = whatsapp_rust::waproto::protobuf::MessageField::some(image.clone());
        assert!(photo_of(&photo).is_some(), "a normal photo downloads");

        let mut audio = wa::message::AudioMessage::default();
        downloadable!(audio);
        audio.ptt = Some(true);
        let mut voice = wa::Message::default();
        voice.audio_message = whatsapp_rust::waproto::protobuf::MessageField::some(audio);
        assert!(voice_of(&voice).is_some(), "a normal voice note downloads");

        for (inner, label) in [
            (video_message(video_with(|_| {})), "[video]"),
            (photo, "[photo]"),
            (voice, "[voice message]"),
        ] {
            let mut old = wa::Message::default();
            old.view_once_message =
                whatsapp_rust::waproto::protobuf::MessageField::some(wrapped(inner.clone()));
            let mut v2 = wa::Message::default();
            v2.view_once_message_v2 =
                whatsapp_rust::waproto::protobuf::MessageField::some(wrapped(inner.clone()));
            let mut extension = wa::Message::default();
            extension.view_once_message_v2_extension =
                whatsapp_rust::waproto::protobuf::MessageField::some(wrapped(inner));
            for once in [old, v2, extension] {
                assert!(video_of(&once).is_none(), "{label}");
                assert!(picture_of(&once).is_none(), "{label}");
                assert!(voice_of(&once).is_none(), "{label}");
                assert_eq!(body_of(&once).as_deref(), Some(label));
            }
        }
        image.view_once = Some(true);
        let mut inline = wa::Message::default();
        inline.image_message = whatsapp_rust::waproto::protobuf::MessageField::some(image);
        assert!(photo_of(&inline).is_none());
        assert_eq!(body_of(&inline).as_deref(), Some("[photo]"));
    }

    /// Each media class has the key name of its WhatsApp file type.
    #[test]
    fn a_media_reference_gives_the_download_values() {
        let mut sticker = wa::message::StickerMessage::default();
        downloadable!(sticker);
        sticker.file_length = Some(40_000);
        let reference = media_ref(MediaClass::Sticker, &sticker, None).expect("a reference");
        let params = download_params(&reference).expect("values");
        assert_eq!(params.direct_path(), Some("/v/t62/fixture.enc"));
        assert_eq!(params.media_key(), Some(&[7; 32][..]));
        assert_eq!(params.file_length(), Some(40_000));
        for (class, kind) in [
            (MediaClass::Sticker, MediaType::Sticker),
            (MediaClass::Image, MediaType::Image),
            (MediaClass::Audio, MediaType::Audio),
            (MediaClass::Video, MediaType::Video),
            (MediaClass::Document, MediaType::Document),
        ] {
            let reference = MediaRef {
                class,
                ..reference.clone()
            };
            assert_eq!(
                download_params(&reference).expect("values").app_info(),
                kind
            );
        }
        let debug = format!("{reference:?}");
        assert!(
            !debug.contains("fixture") && !debug.contains('7'),
            "{debug}"
        );
    }

    /// A WebP and a Lottie sticker can be drawn, also an animated one. A
    /// large file cannot: its row keeps "[sticker]".
    #[test]
    fn only_a_small_sticker_downloads() {
        let with = |edit: fn(&mut wa::message::StickerMessage)| {
            let mut sticker = wa::message::StickerMessage::default();
            downloadable!(sticker);
            sticker.mimetype = Some("image/webp".into());
            sticker.width = Some(512);
            sticker.height = Some(512);
            sticker.file_length = Some(40_000);
            edit(&mut sticker);
            let mut message = wa::Message::default();
            message.sticker_message = whatsapp_rust::waproto::protobuf::MessageField::some(sticker);
            message
        };
        let webp = sticker_of(&with(|_| {})).expect("a webp sticker");
        assert_eq!((webp.width, webp.height), (512, 512));
        assert_eq!(body_of(&with(|_| {})).as_deref(), Some("[sticker]"));
        assert_eq!(webp.media.class, MediaClass::Sticker);
        assert!(sticker_of(&with(|sticker| sticker.is_animated = Some(true))).is_some());
        // An animated sticker can be larger than one line of the pipe: the
        // helper sends its first picture.
        assert!(sticker_of(&with(|sticker| sticker.file_length = Some(900_000))).is_some());
        assert!(sticker_of(&with(|sticker| sticker.file_length = Some(10_000_000))).is_none());
        assert!(sticker_of(&with(|sticker| sticker.media_key = None)).is_none());
        // A Lottie sticker comes in a wrapper, and a forward keeps both.
        let mut lottie = wa::Message::default();
        lottie.lottie_sticker_message =
            whatsapp_rust::waproto::protobuf::MessageField::some(wrapped(with(|sticker| {
                sticker.is_lottie = Some(true)
            })));
        assert_eq!(body_of(&lottie).as_deref(), Some("[sticker]"));
        assert!(!lost_media(&lottie));
        let drawn = picture_of(&lottie).expect("a Lottie sticker");
        assert_eq!(drawn.media.mime, lottie::MIME);
        let forward = forward_source(&cached(lottie)).expect("a forward");
        assert!(forward.lottie_sticker_message.is_set() && !forward.sticker_message.is_set());
        let inner = forward.get_base_message().sticker_message.as_option();
        assert_eq!(inner.and_then(|sticker| sticker.is_lottie), Some(true));
        assert!(sticker_of(&with(|sticker| sticker.mimetype = Some("video/mp4".into()))).is_none());
        assert!(sticker_of(&wa::Message::text("hi")).is_none());
    }

    #[test]
    fn body_uses_text_caption_or_media_label() {
        assert_eq!(body_of(&wa::Message::text("  hi ")).as_deref(), Some("hi"));
        let mut image = wa::Message::default();
        image.image_message = whatsapp_rust::waproto::protobuf::MessageField::some(
            wa::message::ImageMessage::default(),
        );
        assert_eq!(body_of(&image).as_deref(), Some("[photo]"));
        assert_eq!(body_of(&wa::Message::default()), None);
    }
}
