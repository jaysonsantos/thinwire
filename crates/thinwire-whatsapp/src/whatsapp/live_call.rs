// SPDX-License-Identifier: AGPL-3.0-only
//! The calls of whatsapp-rust (ADR 0019). Compiled only with
//! `whatsapp-web`.
//!
//! [`LiveCall`] is one running call. Its tasks move the sound and the
//! pictures between the call and the [`CallBus`], and they change the
//! events of the library into [`CallSignal`] values. No log line has a
//! JID, a call id, or a text of the library.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use whatsapp_rust::async_channel::{Receiver, Sender, bounded};
use whatsapp_rust::types::events::Event;
use whatsapp_rust::voip::{
    CallEvent, CallHandle, KeyframeUrgency, TimedVideoFrame, VideoFrame, VideoSink, VideoSource,
    VideoState, VideoUpgradeToken,
};
use whatsapp_rust::wacore::types::call::{CallAction, IncomingCall};
use whatsapp_rust::{Client, Jid};

use thinwire_protocol::{CallBus, CallEnd, CallMedia, CallPacket};

use super::calls::{CallLine, CallNews, CallSignal, CallWires, Offer};
use super::session::ActionFuture;

/// Sound frames that wait for the library: 480 ms.
const AUDIO_WAIT: usize = 8;
/// Pictures that wait for the library.
const VIDEO_WAIT: usize = 8;
/// The other side answers a camera request in 5 s, or the library ends the
/// request.
const CAMERA_ANSWER: Duration = Duration::from_secs(7);
/// The reason of an end can arrive after the media stopped.
const END_REASON_WAIT: Duration = Duration::from_millis(400);

// region: events of the client

/// The news in one event of the client.
pub(super) fn news_of(event: &Event) -> Option<CallNews> {
    match event {
        Event::IncomingCall(call) => action_news(call),
        Event::MissedCall(missed) => Some(CallNews::Missed {
            call_id: missed.call_id.clone(),
            jid: missed.from.to_non_ad().to_string(),
        }),
        Event::CallEndedElsewhere(ended) => Some(CallNews::Ended {
            call_id: ended.call_id.clone(),
            end: CallEnd::Elsewhere,
        }),
        _ => None,
    }
}

fn action_news(call: &IncomingCall) -> Option<CallNews> {
    // A call from a time with no connection. The library says that it was
    // missed.
    if call.offline || call.is_call_ended() {
        return None;
    }
    let caller = || call.from.to_non_ad().to_string();
    Some(match &call.action {
        CallAction::Offer {
            group_jid: Some(group),
            ..
        } => CallNews::GroupOffer {
            jid: group.to_string(),
        },
        CallAction::Offer { .. } if call.group.is_some() => CallNews::GroupOffer { jid: caller() },
        CallAction::OfferNotice { is_group: true, .. } => CallNews::GroupOffer { jid: caller() },
        CallAction::Offer {
            call_id,
            caller_pn,
            is_video,
            ..
        } => CallNews::Offer(Offer {
            call_id: call_id.clone(),
            jid: caller(),
            phone: caller_pn.as_ref().map(|jid| jid.to_non_ad().to_string()),
            video: *is_video,
            handle: Arc::new(call.clone()),
        }),
        CallAction::PreAccept { call_id, .. } => CallNews::Rings {
            call_id: call_id.clone(),
        },
        CallAction::Accept { call_id, .. } => CallNews::Answered {
            call_id: call_id.clone(),
        },
        // `busy` and `enc`: one device cannot take the call, and the other
        // devices of the person still ring.
        CallAction::Reject {
            call_id,
            reason: None,
            ..
        } => CallNews::Ended {
            call_id: call_id.clone(),
            end: CallEnd::Declined,
        },
        CallAction::Terminate {
            call_id, reason, ..
        } => match reason.as_deref() {
            Some("accepted_elsewhere" | "rejected_elsewhere") => CallNews::Ended {
                call_id: call_id.clone(),
                end: CallEnd::Elsewhere,
            },
            // The state of the call says what this end is.
            _ => CallNews::PeerEnded {
                call_id: call_id.clone(),
            },
        },
        _ => return None,
    })
}

// endregion: events of the client

// region: call

/// Start a call to `jid`.
pub(super) async fn start(
    client: &Client,
    jid: &str,
    video: bool,
    wires: CallWires,
) -> Result<Arc<dyn CallLine>, ()> {
    let jid: Jid = jid.parse().map_err(|_| ())?;
    let media = Media::new();
    let voip = client.voip();
    let mut builder = voip
        .call(&jid)
        .audio(media.audio_in.clone(), media.audio_out.clone());
    if video {
        builder = builder.video(media.camera(), media.screen());
    }
    let handle = builder.start().await.map_err(|error| failed(&error))?;
    tracing::info!(video, "a whatsapp call was sent");
    Ok(LiveCall::run(handle, media, wires, video, true))
}

/// Answer the call of `offer`.
pub(super) async fn answer(
    client: &Client,
    offer: &Offer,
    camera: bool,
    wires: CallWires,
) -> Result<Arc<dyn CallLine>, ()> {
    let incoming = offer.handle.downcast_ref::<IncomingCall>().ok_or(())?;
    let media = Media::new();
    let voip = client.voip();
    let mut builder = voip
        .accept(incoming)
        .audio(media.audio_in.clone(), media.audio_out.clone());
    if offer.video {
        // Also with no camera here: the pictures of the caller need it.
        // The call then says that this side sends none.
        builder = builder.video(media.camera(), media.screen());
    }
    let handle = builder.start().await.map_err(|error| failed(&error))?;
    Ok(LiveCall::run(handle, media, wires, offer.video, camera))
}

/// Decline the call of `offer` on every device of this account.
pub(super) async fn reject(client: &Client, offer: &Offer) -> Result<(), ()> {
    let incoming = offer.handle.downcast_ref::<IncomingCall>().ok_or(())?;
    client.voip().reject(incoming).await.map_err(|_| ())
}

/// The error text can hold a JID, so the log has only its kind.
fn failed(error: &whatsapp_rust::CallError) {
    let kind = format!("{error:?}");
    let kind = kind
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default();
    tracing::warn!(kind, "a whatsapp call did not start");
}

/// The channels between the library and the bus.
struct Media {
    audio_in: Receiver<Vec<i16>>,
    audio_out: Sender<Vec<i16>>,
    screen_out: Sender<VideoFrame>,
    /// The way of the camera pictures. A camera that stops and starts again
    /// needs a new channel: the library closes the old one.
    camera_in: Arc<Mutex<Option<Sender<TimedVideoFrame>>>>,
    microphone: Sender<Vec<i16>>,
    speaker: Receiver<Vec<i16>>,
    screen: Receiver<VideoFrame>,
}

struct Camera(Receiver<TimedVideoFrame>);

impl VideoSource for Camera {
    /// Not used: the pictures have their own time.
    fn frames(&self) -> Receiver<Vec<u8>> {
        bounded(1).1
    }

    fn timed_frames(&self) -> Option<Receiver<TimedVideoFrame>> {
        Some(self.0.clone())
    }
}

struct Screen(Sender<VideoFrame>);

impl VideoSink for Screen {
    fn playout(&self) -> Sender<VideoFrame> {
        self.0.clone()
    }
}

impl Media {
    fn new() -> Self {
        let (microphone, audio_in) = bounded(AUDIO_WAIT);
        let (audio_out, speaker) = bounded(AUDIO_WAIT);
        let (screen_out, screen) = bounded(VIDEO_WAIT);
        Self {
            audio_in,
            audio_out,
            screen_out,
            camera_in: Arc::default(),
            microphone,
            speaker,
            screen,
        }
    }

    fn camera(&self) -> Camera {
        new_camera(&self.camera_in)
    }

    fn screen(&self) -> Screen {
        Screen(self.screen_out.clone())
    }
}

fn new_camera(slot: &Mutex<Option<Sender<TimedVideoFrame>>>) -> Camera {
    let (tx, rx) = bounded(VIDEO_WAIT);
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
    Camera(rx)
}

struct LiveCall {
    handle: CallHandle,
    camera_in: Arc<Mutex<Option<Sender<TimedVideoFrame>>>>,
    screen_out: Sender<VideoFrame>,
    /// The open request of the other side for a video call.
    asked: Arc<Mutex<Option<VideoUpgradeToken>>>,
    signals: tokio::sync::mpsc::UnboundedSender<CallSignal>,
}

impl LiveCall {
    fn run(
        handle: CallHandle,
        media: Media,
        wires: CallWires,
        video: bool,
        camera: bool,
    ) -> Arc<dyn CallLine> {
        let asked = Arc::new(Mutex::new(None));
        let pumps = [
            tokio::spawn(send_media(
                handle.clone(),
                Arc::clone(&wires.bus),
                wires.number,
                media.microphone,
                Arc::clone(&media.camera_in),
            )),
            tokio::spawn(play_sound(
                Arc::clone(&wires.bus),
                wires.number,
                media.speaker,
            )),
            tokio::spawn(show_pictures(
                handle.clone(),
                Arc::clone(&wires.bus),
                wires.number,
                media.screen,
            )),
        ];
        tokio::spawn(follow(
            handle.clone(),
            wires.signals.clone(),
            wires.bus,
            wires.number,
            Arc::clone(&asked),
            video && !camera,
            pumps,
        ));
        Arc::new(Self {
            handle,
            camera_in: media.camera_in,
            screen_out: media.screen_out,
            asked,
            signals: wires.signals,
        })
    }

    async fn camera_on(&self) -> Result<(), ()> {
        let source = new_camera(&self.camera_in);
        let sink = Screen(self.screen_out.clone());
        let token = self
            .asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(token) = token {
            return self
                .handle
                .accept_video(token, source, sink)
                .await
                .map_err(|_| ());
        }
        let peer_sends = self
            .handle
            .video_states()
            .is_some_and(|(_, peer)| !peer.is_inactive_for_call_mode());
        if peer_sends {
            // The call is a video call already: no request is necessary.
            return self.handle.resume_video(source, sink).await.map_err(|_| ());
        }
        self.handle
            .start_video(source, sink)
            .await
            .map_err(|_| ())?;
        // The other side answers, or the camera goes off again.
        let handle = self.handle.clone();
        let signals = self.signals.clone();
        tokio::spawn(async move {
            tokio::time::sleep(CAMERA_ANSWER).await;
            let taken = handle
                .video_states()
                .is_some_and(|(own, _)| own == VideoState::Enabled);
            if !taken {
                let _ = handle.stop_video().await;
                let _ = signals.send(CallSignal::CameraRefused);
            }
        });
        Ok(())
    }
}

impl CallLine for LiveCall {
    fn call_id(&self) -> String {
        self.handle.call_id().to_string()
    }

    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if !self.handle.terminate().await.peer_notified() {
                tracing::debug!("a whatsapp call ended on this computer only, or it was over");
            }
        })
    }

    fn set_muted(&self, muted: bool) -> ActionFuture<'_> {
        Box::pin(async move { self.handle.set_muted(muted).await.map_err(|_| ()) })
    }

    fn set_camera(&self, on: bool) -> ActionFuture<'_> {
        Box::pin(async move {
            if on {
                self.camera_on().await
            } else {
                // The capture stops also when the other side does not hear
                // of it.
                self.camera_in
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                let _ = self.handle.stop_video().await;
                Ok(())
            }
        })
    }
}

/// Change the events of one call into signals, until the call ends.
async fn follow(
    handle: CallHandle,
    signals: tokio::sync::mpsc::UnboundedSender<CallSignal>,
    bus: Arc<CallBus>,
    number: u64,
    asked: Arc<Mutex<Option<VideoUpgradeToken>>>,
    mut camera_off: bool,
    pumps: [tokio::task::JoinHandle<()>; 3],
) {
    let mut events = handle.take_events();
    let mut connected = false;
    let mut broken = false;
    loop {
        let event = tokio::select! {
            () = handle.wait_ended() => break,
            event = next_event(&mut events) => event,
        };
        let Some(event) = event else {
            // No more events. The end still comes.
            events = None;
            continue;
        };
        let set_asked = |token: Option<VideoUpgradeToken>| {
            *asked.lock().unwrap_or_else(PoisonError::into_inner) = token;
        };
        match event {
            // The relay comes with the answer of the service to the call.
            CallEvent::RelayAllocated => tracing::info!("whatsapp took a call"),
            CallEvent::MediaConnected => {
                tracing::info!("the media of a whatsapp call is connected");
                connected = true;
                let _ = signals.send(CallSignal::Connected);
                let peer = handle
                    .video_states()
                    .is_some_and(|(_, peer)| !peer.is_inactive_for_call_mode());
                let _ = signals.send(CallSignal::PeerCamera(peer));
                if std::mem::take(&mut camera_off) {
                    let _ = handle.stop_video().await;
                }
                ask_app_keyframe(&bus, number);
            }
            CallEvent::PeerMuteChanged { muted, .. } => {
                let _ = signals.send(CallSignal::PeerMuted(muted));
            }
            CallEvent::VideoKeyframeNeeded => ask_app_keyframe(&bus, number),
            CallEvent::PeerVideoStateChanged {
                state,
                upgrade_token,
                ..
            } => {
                if state.is_upgrade_request() && upgrade_token.is_some() {
                    set_asked(upgrade_token);
                    let _ = signals.send(CallSignal::VideoAsked(true));
                } else {
                    set_asked(None);
                    if matches!(
                        state,
                        VideoState::UpgradeReject | VideoState::UpgradeRejectByTimeout
                    ) {
                        let _ = handle.stop_video().await;
                        let _ = signals.send(CallSignal::CameraRefused);
                    }
                    let on = !state.is_inactive_for_call_mode() && state != VideoState::Paused;
                    let _ = signals.send(CallSignal::PeerCamera(on));
                }
            }
            CallEvent::RelayAllocateFailed(_)
            | CallEvent::RelayAllocateTimedOut
            | CallEvent::MediaSetupFailed(_)
            | CallEvent::RelayReconnectTimedOut => {
                broken = true;
                tracing::warn!("the media of a whatsapp call failed");
            }
            _ => {}
        }
    }
    for pump in pumps {
        pump.abort();
    }
    // The client can still say why: a decline, or an answer elsewhere.
    tokio::time::sleep(END_REASON_WAIT).await;
    let end = if broken || !connected {
        CallEnd::Failed
    } else {
        CallEnd::HungUp
    };
    let _ = signals.send(CallSignal::Ended(end));
}

async fn next_event(events: &mut Option<whatsapp_rust::voip::CallEvents>) -> Option<CallEvent> {
    match events {
        Some(events) => events.recv().await.ok(),
        None => std::future::pending().await,
    }
}

fn ask_app_keyframe(bus: &CallBus, call: u64) {
    bus.from_service.push(CallPacket {
        call,
        media: CallMedia::KeyframeNeeded,
    });
}

/// The microphone and the camera of this computer, to the call.
async fn send_media(
    handle: CallHandle,
    bus: Arc<CallBus>,
    number: u64,
    microphone: Sender<Vec<i16>>,
    camera: Arc<Mutex<Option<Sender<TimedVideoFrame>>>>,
) {
    loop {
        let packet = bus.to_service.next().await;
        if packet.call != number {
            continue;
        }
        match packet.media {
            // A full channel drops the frame: late sound is worse.
            CallMedia::Audio(samples) => {
                let _ = microphone.try_send(samples);
            }
            CallMedia::Video {
                data, timestamp, ..
            } => {
                let way = camera
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let Some(way) = way else {
                    continue;
                };
                let frame = TimedVideoFrame::builder()
                    .data(data)
                    .timestamp(timestamp)
                    .build();
                if way.try_send(frame).is_err_and(|error| error.is_full()) {
                    ask_app_keyframe(&bus, number);
                }
            }
            CallMedia::KeyframeNeeded => {
                handle.request_peer_keyframe(KeyframeUrgency::Immediate);
            }
            // Only for a protocol whose adapter has the codec.
            CallMedia::Picture(_) => {}
        }
    }
}

async fn play_sound(bus: Arc<CallBus>, call: u64, speaker: Receiver<Vec<i16>>) {
    while let Ok(samples) = speaker.recv().await {
        bus.from_service.push(CallPacket {
            call,
            media: CallMedia::Audio(samples),
        });
    }
}

/// The quarter turns clockwise that make a picture upright, from the rotation
/// bits of its frame. The bits count in the other direction: WhatsApp writes a
/// rotation of 90 degrees as 3, and a rotation of 270 degrees as 1.
const fn clockwise_turns(bits: u8) -> u8 {
    bits.wrapping_neg() & 3
}

async fn show_pictures(
    handle: CallHandle,
    bus: Arc<CallBus>,
    call: u64,
    screen: Receiver<VideoFrame>,
) {
    while let Ok(frame) = screen.recv().await {
        let whole = bus.from_service.push(CallPacket {
            call,
            media: CallMedia::Video {
                data: frame.data,
                timestamp: frame.timestamp,
                keyframe: frame.keyframe,
                orientation: clockwise_turns(frame.orientation),
            },
        });
        if !whole {
            handle.request_peer_keyframe(KeyframeUrgency::Coalesced);
        }
    }
}

// endregion: call

#[cfg(test)]
mod tests {
    use super::clockwise_turns;

    /// A phone that a person holds upright sends pictures that lie on their
    /// side. The wrong direction shows that person upside down.
    #[test]
    fn a_picture_turns_against_its_rotation_bits() {
        assert_eq!([0, 1, 2, 3].map(clockwise_turns), [0, 3, 2, 1]);
    }
}
