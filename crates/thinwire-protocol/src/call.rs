//! Voice and video calls (ADR 0019).
//!
//! The adapter owns the signalling and the encryption of a call. The app
//! owns the devices: the microphone, the speaker, and the camera. A
//! [`CallUpdate`] says what the call does now. The sound and the pictures
//! go through a [`CallBus`], not through the events of the adapter: the
//! event queue of the core runs with the window, and sound cannot wait for
//! a frame of the window.
//!
//! Sound is 16 kHz mono PCM in frames of [`CALL_AUDIO_FRAME`] samples. A
//! picture is one H.264 access unit in Annex B form.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Notify;

use crate::adapter::ProtocolId;

/// Samples of sound in one second of a call.
pub const CALL_AUDIO_RATE: u32 = 16_000;
/// Samples in one sound frame: 60 ms.
pub const CALL_AUDIO_FRAME: usize = 960;
/// Ticks in one second of [`CallMedia::Video::timestamp`].
pub const CALL_VIDEO_CLOCK: u32 = 90_000;

/// Why a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallEnd {
    /// One side hung up a call that was answered, or the caller gave up.
    HungUp,
    /// The other person declined, or the user declined here.
    Declined,
    /// The caller gave up before an answer.
    Missed,
    /// Nobody answered an outgoing call.
    NoAnswer,
    /// Another device of this account answered or declined.
    Elsewhere,
    /// The call could not start, or its connection broke.
    Failed,
}

/// What a call does now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallPhase {
    /// An incoming call rings.
    Ringing,
    /// An outgoing call rings at the other side.
    Calling,
    /// The call is answered, and its media connects.
    Connecting,
    Active,
    Ended(CallEnd),
}

/// The whole state of one call. Each update takes the place of the last.
#[derive(Clone, PartialEq, Eq)]
pub struct CallUpdate {
    /// The number of the call in this adapter. It is not the id of the
    /// service.
    pub call: u64,
    pub conversation_id: String,
    /// The name of the other person.
    pub title: String,
    pub outbound: bool,
    /// The call started as a video call.
    pub video: bool,
    pub phase: CallPhase,
    pub muted: bool,
    /// This side sends its camera.
    pub camera: bool,
    pub peer_muted: bool,
    /// The other side sends its camera.
    pub peer_camera: bool,
    /// The other side asks to change a voice call to a video call.
    pub video_asked: bool,
    /// An outgoing call: a device of the other person said that it rings.
    pub rings: bool,
}

/// The chat id can hold a phone number, and the title is a name.
impl fmt::Debug for CallUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallUpdate")
            .field("call", &self.call)
            .field("outbound", &self.outbound)
            .field("video", &self.video)
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

/// One piece of sound or picture.
#[derive(Clone, PartialEq, Eq)]
pub enum CallMedia {
    /// [`CALL_AUDIO_FRAME`] samples.
    Audio(Vec<i16>),
    Video {
        data: Vec<u8>,
        /// Capture time, in ticks of [`CALL_VIDEO_CLOCK`]. It wraps.
        timestamp: u32,
        /// A decoder can start here.
        keyframe: bool,
        /// Quarter turns clockwise that make the picture upright, 0 to 3.
        orientation: u8,
    },
    /// A whole picture with no codec, for an adapter that has the codec
    /// (ADR 0020).
    Picture(thinwire_ipc::Picture),
    /// The receiver of this side's camera needs a keyframe.
    KeyframeNeeded,
}

impl fmt::Debug for CallMedia {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Audio(samples) => write!(f, "Audio({} samples)", samples.len()),
            Self::Video { data, keyframe, .. } => {
                write!(f, "Video({} bytes, keyframe: {keyframe})", data.len())
            }
            Self::Picture(picture) => picture.fmt(f),
            Self::KeyframeNeeded => f.write_str("KeyframeNeeded"),
        }
    }
}

/// A piece of media and the call it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallPacket {
    pub call: u64,
    pub media: CallMedia,
}

/// Most sound frames that wait: 480 ms. Old sound is worse than a gap.
const MAX_AUDIO: usize = 8;
/// Most pictures that wait: about half a second.
const MAX_VIDEO: usize = 10;

#[derive(Default)]
struct Waiting {
    packets: VecDeque<CallPacket>,
    /// A picture was dropped. The next ones need it, so they are dropped
    /// too, until a keyframe comes.
    broken: bool,
}

impl Waiting {
    fn audio(&self) -> usize {
        self.packets
            .iter()
            .filter(|packet| matches!(packet.media, CallMedia::Audio(_)))
            .count()
    }

    fn video(&self) -> usize {
        self.packets
            .iter()
            .filter(|packet| matches!(packet.media, CallMedia::Video { .. }))
            .count()
    }

    fn drop_video(&mut self) {
        self.packets
            .retain(|packet| !matches!(packet.media, CallMedia::Video { .. }));
    }
}

/// Media that goes one way. It never grows without a bound, and
/// [`Self::push`] never waits: it drops the oldest sound, or all waiting
/// pictures, for a reader that is too slow.
#[derive(Default)]
pub struct CallQueue {
    waiting: Mutex<Waiting>,
    ready: Notify,
}

impl CallQueue {
    fn lock(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Add one packet. `false` when a picture was dropped: the reader then
    /// needs a keyframe.
    pub fn push(&self, packet: CallPacket) -> bool {
        let whole = {
            let mut waiting = self.lock();
            match &packet.media {
                CallMedia::Audio(_) => {
                    if waiting.audio() >= MAX_AUDIO
                        && let Some(oldest) = waiting
                            .packets
                            .iter()
                            .position(|packet| matches!(packet.media, CallMedia::Audio(_)))
                    {
                        waiting.packets.remove(oldest);
                    }
                    waiting.packets.push_back(packet);
                    true
                }
                CallMedia::Video { keyframe, .. } => {
                    if *keyframe {
                        // The pictures before a keyframe are not necessary
                        // when the reader is late.
                        if waiting.video() >= MAX_VIDEO {
                            waiting.drop_video();
                        }
                        waiting.broken = false;
                    } else if waiting.video() >= MAX_VIDEO {
                        waiting.drop_video();
                        waiting.broken = true;
                    }
                    let whole = !waiting.broken;
                    if whole {
                        waiting.packets.push_back(packet);
                    }
                    whole
                }
                CallMedia::Picture(_) => {
                    // Each one is whole, so only the newest is of use.
                    waiting
                        .packets
                        .retain(|packet| !matches!(packet.media, CallMedia::Picture(_)));
                    waiting.packets.push_back(packet);
                    true
                }
                CallMedia::KeyframeNeeded => {
                    if !waiting.packets.contains(&packet) {
                        waiting.packets.push_back(packet);
                    }
                    true
                }
            }
        };
        self.ready.notify_one();
        whole
    }

    /// The oldest packet, if one waits.
    pub fn try_next(&self) -> Option<CallPacket> {
        self.lock().packets.pop_front()
    }

    /// The oldest packet. It waits for one. Cancel safe: a dropped call
    /// takes no packet. One reader at a time.
    pub async fn next(&self) -> CallPacket {
        loop {
            if let Some(packet) = self.try_next() {
                return packet;
            }
            self.ready.notified().await;
        }
    }

    /// Drop everything, for example at the start of a call.
    pub fn clear(&self) {
        *self.lock() = Waiting::default();
    }
}

/// The media of the calls of one account, in both directions.
#[derive(Default)]
pub struct CallBus {
    /// From the devices of this computer to the service.
    pub to_service: CallQueue,
    /// From the service to the devices of this computer.
    pub from_service: CallQueue,
}

impl CallBus {
    pub fn clear(&self) {
        self.to_service.clear();
        self.from_service.clear();
    }
}

impl fmt::Debug for CallBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CallBus")
    }
}

/// The bus of each account. The app and its adapters share it.
#[derive(Clone, Default)]
pub struct CallHub(Arc<Mutex<HashMap<ProtocolId, Arc<CallBus>>>>);

impl CallHub {
    /// The bus of `account`. The first call makes it.
    #[must_use]
    pub fn bus(&self, account: ProtocolId) -> Arc<CallBus> {
        Arc::clone(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(account)
                .or_default(),
        )
    }
}

impl fmt::Debug for CallHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CallHub")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio(first: i16) -> CallPacket {
        CallPacket {
            call: 1,
            media: CallMedia::Audio(vec![first; CALL_AUDIO_FRAME]),
        }
    }

    fn video(timestamp: u32, keyframe: bool) -> CallPacket {
        CallPacket {
            call: 1,
            media: CallMedia::Video {
                data: vec![0, 0, 0, 1],
                timestamp,
                keyframe,
                orientation: 0,
            },
        }
    }

    #[test]
    fn a_slow_reader_loses_the_oldest_sound() {
        let queue = CallQueue::default();
        for index in 0..20 {
            assert!(queue.push(audio(index)));
        }
        assert_eq!(queue.try_next(), Some(audio(12)));
        assert_eq!(std::iter::from_fn(|| queue.try_next()).count(), 7);
    }

    #[test]
    fn a_dropped_picture_drops_the_next_ones_until_a_keyframe() {
        let queue = CallQueue::default();
        assert!(queue.push(video(0, true)));
        for index in 1..10 {
            assert!(queue.push(video(index, false)));
        }
        assert!(queue.push(audio(1)), "sound is not lost with the pictures");
        assert!(!queue.push(video(10, false)), "the queue is full");
        assert!(!queue.push(video(11, false)), "it needs the lost picture");
        assert!(queue.push(video(12, true)));
        assert!(queue.push(video(13, false)));
        let left: Vec<_> = std::iter::from_fn(|| queue.try_next()).collect();
        assert_eq!(left, vec![audio(1), video(12, true), video(13, false)]);
    }

    #[test]
    fn a_keyframe_request_waits_one_time() {
        let queue = CallQueue::default();
        let ask = CallPacket {
            call: 1,
            media: CallMedia::KeyframeNeeded,
        };
        assert!(queue.push(ask.clone()));
        assert!(queue.push(ask.clone()));
        assert_eq!(queue.try_next(), Some(ask));
        assert_eq!(queue.try_next(), None);
    }

    #[tokio::test]
    async fn a_waiting_reader_gets_the_next_packet() {
        let bus = Arc::new(CallBus::default());
        let reader = Arc::clone(&bus);
        let task = tokio::spawn(async move { reader.to_service.next().await });
        tokio::task::yield_now().await;
        bus.to_service.push(audio(3));
        assert_eq!(task.await.expect("read"), audio(3));
    }

    #[test]
    fn each_account_has_its_own_bus() {
        let hub = CallHub::default();
        let first = hub.bus(ProtocolId::WhatsApp);
        assert!(Arc::ptr_eq(&first, &hub.bus(ProtocolId::WhatsApp)));
        assert!(!Arc::ptr_eq(&first, &hub.bus(ProtocolId::Signal)));
    }

    #[test]
    fn debug_shows_no_name_no_chat_and_no_media() {
        let update = CallUpdate {
            call: 4,
            conversation_id: "whatsapp:15550100@s.whatsapp.net".into(),
            title: "Ada".into(),
            outbound: false,
            video: true,
            phase: CallPhase::Ringing,
            muted: false,
            camera: false,
            peer_muted: false,
            peer_camera: false,
            video_asked: false,
            rings: false,
        };
        let text = format!("{update:?} {:?}", audio(7));
        assert!(
            !text.contains("Ada") && !text.contains("15550100"),
            "{text}"
        );
        assert!(text.contains("960 samples"), "{text}");
    }
}
