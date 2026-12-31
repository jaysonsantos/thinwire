//! The one call of the app (ADR 0019).
//!
//! An adapter sends the state of its call. The core shows one call at a
//! time over every account, because there is one microphone. This module is
//! pure logic: no device, no OS call, and no clock read. No `Debug` and no
//! log line has the name or the chat of a call.

use thinwire_protocol::{CallEnd, CallPhase, CallUpdate, ProtocolId};

/// What the account of a call leaves to the app (ADR 0020).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CallKind {
    /// The adapter opens the sound devices, and it has the video codec.
    pub helper_sound: bool,
    /// The call has no picture, so no view offers a camera.
    pub voice_only: bool,
}

/// The call that the window shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveCall {
    pub protocol: ProtocolId,
    pub update: CallUpdate,
    /// Unix seconds of the start of the sound.
    pub since: Option<i64>,
    pub kind: CallKind,
}

impl ActiveCall {
    /// The microphone, the speaker, and the camera may be open. They stay
    /// closed while the call rings.
    #[must_use]
    pub const fn has_media(&self) -> bool {
        matches!(self.update.phase, CallPhase::Connecting | CallPhase::Active)
    }
}

/// The devices of a call. The name of a device is its name in the OS.
/// `None` is the default device of the OS.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallDevices {
    pub camera: Option<String>,
    pub microphone: Option<String>,
    pub speaker: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallDeviceKind {
    Camera,
    Microphone,
    Speaker,
}

impl CallDevices {
    #[must_use]
    pub fn get(&self, kind: CallDeviceKind) -> Option<&str> {
        match kind {
            CallDeviceKind::Camera => self.camera.as_deref(),
            CallDeviceKind::Microphone => self.microphone.as_deref(),
            CallDeviceKind::Speaker => self.speaker.as_deref(),
        }
    }

    pub(crate) fn slot(&mut self, kind: CallDeviceKind) -> &mut Option<String> {
        match kind {
            CallDeviceKind::Camera => &mut self.camera,
            CallDeviceKind::Microphone => &mut self.microphone,
            CallDeviceKind::Speaker => &mut self.speaker,
        }
    }
}

/// What a new state of a call does outside the call window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CallNote {
    /// A line for the user.
    pub(crate) notice: Option<String>,
    /// What the desktop notification of the call does.
    pub(crate) alert: Option<CallAlert>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum CallAlert {
    /// Show this text for the chat.
    Show {
        conversation_id: String,
        title: String,
        text: &'static str,
    },
    Dismiss {
        conversation_id: String,
    },
}

impl std::fmt::Debug for CallAlert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Show { .. } => "CallAlert(show)",
            Self::Dismiss { .. } => "CallAlert(dismiss)",
        })
    }
}

#[derive(Default)]
pub(crate) struct Calls {
    active: Option<ActiveCall>,
    /// A call that the user ended here. Its late states show nothing.
    dropped: Option<(ProtocolId, u64)>,
}

impl Calls {
    pub(crate) const fn active(&self) -> Option<&ActiveCall> {
        self.active.as_ref()
    }

    pub(crate) fn active_mut(&mut self) -> Option<&mut ActiveCall> {
        self.active.as_mut()
    }

    /// The user ended the call: it leaves the window at once.
    pub(crate) fn drop_active(&mut self) -> Option<ActiveCall> {
        let call = self.active.take()?;
        self.dropped = Some((call.protocol, call.update.call));
        Some(call)
    }

    /// The session of `protocol` ended, and its call with it.
    pub(crate) fn forget(&mut self, protocol: ProtocolId) -> Option<ActiveCall> {
        if self.dropped.is_some_and(|(owner, _)| owner == protocol) {
            self.dropped = None;
        }
        self.active.take_if(|call| call.protocol == protocol)
    }

    /// Apply the state of a call. `has_devices`: this build has the
    /// microphone and the speaker for a call.
    pub(crate) fn apply(
        &mut self,
        protocol: ProtocolId,
        mut update: CallUpdate,
        has_devices: bool,
        kind: CallKind,
        now: i64,
    ) -> CallNote {
        // This side shows no picture, so it does not offer one.
        update.video &= !kind.voice_only;
        let id = (protocol, update.call);
        let begins = matches!(update.phase, CallPhase::Ringing | CallPhase::Calling);
        let ends = matches!(update.phase, CallPhase::Ended(_));
        let shown = self
            .active
            .as_ref()
            .is_some_and(|call| (call.protocol, call.update.call) == id);
        if self.dropped == Some(id) {
            // A helper that started again counts from 1 again.
            if !begins || self.active.is_some() {
                if ends {
                    self.dropped = None;
                }
                return CallNote::default();
            }
            self.dropped = None;
        }
        if !shown {
            if update.phase == CallPhase::Ringing && (!has_devices || self.active.is_some()) {
                return CallNote {
                    notice: Some(format!(
                        "{} is calling. Answer on your phone.",
                        update.title
                    )),
                    alert: None,
                };
            }
            if !begins || self.active.is_some() {
                return CallNote::default();
            }
        }
        if let CallPhase::Ended(end) = update.phase {
            let since = self.active.take().and_then(|call| call.since);
            return ended(&update, end, since, now);
        }
        let since = self
            .active
            .take()
            .and_then(|call| call.since)
            .or_else(|| (update.phase == CallPhase::Active).then_some(now));
        let alert = if !shown && update.phase == CallPhase::Ringing {
            Some(CallAlert::Show {
                conversation_id: update.conversation_id.clone(),
                title: update.title.clone(),
                text: if update.video {
                    "Incoming video call"
                } else {
                    "Incoming voice call"
                },
            })
        } else if shown && !update.outbound && update.phase == CallPhase::Connecting {
            Some(CallAlert::Dismiss {
                conversation_id: update.conversation_id.clone(),
            })
        } else {
            None
        };
        self.active = Some(ActiveCall {
            protocol,
            update,
            since,
            kind,
        });
        CallNote {
            notice: None,
            alert,
        }
    }
}

/// The words for the end of a call. The user did not end it here.
fn ended(update: &CallUpdate, end: CallEnd, since: Option<i64>, now: i64) -> CallNote {
    let title = &update.title;
    let notice = match end {
        CallEnd::HungUp => since.map_or_else(
            || "Call ended.".to_owned(),
            |since| format!("Call ended, {}.", duration(now - since)),
        ),
        CallEnd::Declined if update.outbound => format!("{title} declined the call."),
        CallEnd::Declined => "Call declined.".into(),
        CallEnd::Missed => format!("Missed call from {title}."),
        CallEnd::NoAnswer if update.rings => format!("{title} did not answer."),
        CallEnd::NoAnswer => format!("{title} did not answer. No phone said that it rang."),
        CallEnd::Elsewhere => "The call ended here: another device took it.".into(),
        CallEnd::Failed => "The call failed.".into(),
    };
    let alert = (!update.outbound).then(|| {
        let conversation_id = update.conversation_id.clone();
        if end == CallEnd::Missed {
            CallAlert::Show {
                conversation_id,
                title: title.clone(),
                text: if update.video {
                    "Missed video call"
                } else {
                    "Missed voice call"
                },
            }
        } else {
            CallAlert::Dismiss { conversation_id }
        }
    });
    CallNote {
        notice: Some(notice),
        alert,
    }
}

/// "1:05", or "1:02:05" for a call of an hour and more.
#[must_use]
pub fn duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (hours, minutes, rest) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{rest:02}")
    } else {
        format!("{minutes}:{rest:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WA: ProtocolId = ProtocolId::WhatsApp;

    fn update(call: u64, outbound: bool, phase: CallPhase) -> CallUpdate {
        CallUpdate {
            call,
            conversation_id: "whatsapp:chat:ada".into(),
            title: "Ada".into(),
            outbound,
            video: true,
            phase,
            muted: false,
            camera: outbound,
            peer_muted: false,
            peer_camera: !outbound,
            video_asked: false,
            rings: false,
        }
    }

    /// The note at the end says when no phone of the other person rang.
    #[test]
    fn a_call_with_no_answer_says_if_a_phone_rang() {
        for (rings, text) in [
            (true, "Ada did not answer."),
            (false, "Ada did not answer. No phone said that it rang."),
        ] {
            let mut calls = Calls::default();
            calls.apply(
                WA,
                update(1, true, CallPhase::Calling),
                true,
                CallKind::default(),
                10,
            );
            let mut end = update(1, true, CallPhase::Ended(CallEnd::NoAnswer));
            end.rings = rings;
            assert_eq!(
                calls
                    .apply(WA, end, true, CallKind::default(), 80)
                    .notice
                    .as_deref(),
                Some(text)
            );
        }
    }

    #[test]
    fn an_answered_call_counts_its_time_and_tells_it() {
        let mut calls = Calls::default();
        let note = calls.apply(
            WA,
            update(1, false, CallPhase::Ringing),
            true,
            CallKind::default(),
            10,
        );
        assert!(matches!(note.alert, Some(CallAlert::Show { .. })));
        assert!(!calls.active().expect("call").has_media());
        let note = calls.apply(
            WA,
            update(1, false, CallPhase::Connecting),
            true,
            CallKind::default(),
            12,
        );
        assert!(matches!(note.alert, Some(CallAlert::Dismiss { .. })));
        assert!(calls.active().expect("call").has_media());
        calls.apply(
            WA,
            update(1, false, CallPhase::Active),
            true,
            CallKind::default(),
            20,
        );
        // A later state of the same call keeps the start.
        calls.apply(
            WA,
            update(1, false, CallPhase::Active),
            true,
            CallKind::default(),
            50,
        );
        assert_eq!(calls.active().expect("call").since, Some(20));
        let end = CallPhase::Ended(CallEnd::HungUp);
        let note = calls.apply(WA, update(1, false, end), true, CallKind::default(), 95);
        assert_eq!(note.notice.as_deref(), Some("Call ended, 1:15."));
        assert!(calls.active().is_none());
    }

    #[test]
    fn a_missed_call_keeps_a_notification() {
        let mut calls = Calls::default();
        calls.apply(
            WA,
            update(1, false, CallPhase::Ringing),
            true,
            CallKind::default(),
            10,
        );
        let end = CallPhase::Ended(CallEnd::Missed);
        let note = calls.apply(WA, update(1, false, end), true, CallKind::default(), 40);
        assert_eq!(note.notice.as_deref(), Some("Missed call from Ada."));
        assert!(matches!(
            note.alert,
            Some(CallAlert::Show {
                text: "Missed video call",
                ..
            })
        ));
    }

    #[test]
    fn a_second_call_and_a_build_with_no_devices_only_tell_it() {
        let mut calls = Calls::default();
        let note = calls.apply(
            WA,
            update(1, false, CallPhase::Ringing),
            false,
            CallKind::default(),
            10,
        );
        assert!(note.notice.is_some() && note.alert.is_none());
        assert!(calls.active().is_none());
        calls.apply(
            WA,
            update(2, true, CallPhase::Calling),
            true,
            CallKind::default(),
            10,
        );
        let other = ProtocolId::account(WA.kind(), 1).expect("account 1");
        let note = calls.apply(
            other,
            update(1, false, CallPhase::Ringing),
            true,
            CallKind::default(),
            11,
        );
        assert!(note.notice.is_some());
        assert_eq!(calls.active().expect("call").protocol, WA);
        // Its end is not the end of the call that shows.
        let end = CallPhase::Ended(CallEnd::Missed);
        assert_eq!(
            calls.apply(other, update(1, false, end), true, CallKind::default(), 12),
            CallNote::default()
        );
        assert!(calls.active().is_some());
    }

    #[test]
    fn late_states_of_a_call_that_the_user_ended_show_nothing() {
        let mut calls = Calls::default();
        calls.apply(
            WA,
            update(1, true, CallPhase::Calling),
            true,
            CallKind::default(),
            10,
        );
        assert!(calls.drop_active().is_some());
        calls.apply(
            WA,
            update(1, true, CallPhase::Connecting),
            true,
            CallKind::default(),
            11,
        );
        assert!(calls.active().is_none());
        let end = CallPhase::Ended(CallEnd::HungUp);
        assert_eq!(
            calls.apply(WA, update(1, true, end), true, CallKind::default(), 12),
            CallNote::default()
        );
        // A helper that started again uses the number again.
        calls.apply(
            WA,
            update(1, false, CallPhase::Ringing),
            true,
            CallKind::default(),
            20,
        );
        assert!(calls.active().is_some());
    }

    #[test]
    fn the_debug_text_has_no_name() {
        let call = ActiveCall {
            protocol: WA,
            update: update(1, false, CallPhase::Ringing),
            since: None,
            kind: CallKind::default(),
        };
        let shown = format!("{call:?}");
        assert!(!shown.contains("Ada") && !shown.contains("ada"), "{shown}");
    }

    #[test]
    fn durations_have_hours_only_when_necessary() {
        assert_eq!(duration(5), "0:05");
        assert_eq!(duration(75), "1:15");
        assert_eq!(duration(3725), "1:02:05");
    }
}
