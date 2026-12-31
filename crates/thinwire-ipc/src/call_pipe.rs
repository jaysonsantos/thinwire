//! The pipe between the app and the helper of one Telegram call (ADR 0020).
//!
//! The lines are the JSON lines of [`crate::FrameReader`]. They have the
//! control of a call only: no sound and no picture goes through this pipe.
//! The helper opens the microphone and the speaker. The pictures go through
//! [`crate::PictureLink`], and a line here has only their number.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Raise it for a change that an older peer cannot read.
pub const CALL_PIPE_VERSION: u32 = 2;

/// Bytes that no `Debug` shows: a key, or a signal.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CallBytes(#[serde(with = "text")] pub Vec<u8>);

impl fmt::Debug for CallBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CallBytes({})", self.0.len())
    }
}

mod text {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], out: S) -> Result<S::Ok, S::Error> {
        out.serialize_str(&STANDARD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(from)?;
        STANDARD
            .decode(text)
            .map_err(|_| D::Error::custom("not base64"))
    }
}

/// What the media library can do, for `createCall` and `acceptCall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallProtocol {
    pub min_layer: i32,
    pub max_layer: i32,
    pub udp_p2p: bool,
    pub udp_reflector: bool,
    pub library_versions: Vec<String>,
}

/// One server of `callStateReady`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallServer {
    pub id: u64,
    pub ipv4: String,
    pub ipv6: String,
    pub port: u16,
    pub kind: CallServerKind,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallServerKind {
    Reflector {
        peer_tag: CallBytes,
        tcp: bool,
    },
    WebRtc {
        username: String,
        password: String,
        turn: bool,
        stun: bool,
    },
}

/// A server has a password.
impl fmt::Debug for CallServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CallServer")
    }
}

/// The parameters of a call that is ready.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallStart {
    pub outbound: bool,
    pub key: CallBytes,
    pub servers: Vec<CallServer>,
    pub versions: Vec<String>,
    pub p2p: bool,
    pub custom_parameters: String,
    pub sound: CallSound,
    /// The file of [`crate::PictureLink`]. `None`: the app shows no video.
    pub pictures: Option<std::path::PathBuf>,
}

/// The sound devices of a call, by the name that the OS shows. `None` is
/// the default device.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSound {
    pub microphone: Option<String>,
    pub speaker: Option<String>,
}

/// A device can have the name of a person.
impl fmt::Debug for CallSound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CallSound")
    }
}

impl fmt::Debug for CallStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallStart")
            .field("outbound", &self.outbound)
            .field("servers", &self.servers.len())
            .field("versions", &self.versions)
            .field("p2p", &self.p2p)
            .finish_non_exhaustive()
    }
}

/// From the app to the helper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallOrder {
    /// The first order, one time.
    Start(CallStart),
    /// `updateNewCallSignalingData`.
    Signal(CallBytes),
    Muted(bool),
    /// Send the pictures of the app, or stop. It is off at the start.
    Camera(bool),
    /// The app wrote the picture with this number.
    Picture(u64),
    /// Change the devices of the call that runs.
    Sound(CallSound),
    /// End the call and the process.
    Stop,
}

/// From the helper to the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallReport {
    /// The first report, before any order.
    Hello {
        version: u32,
        protocol: CallProtocol,
    },
    /// For `sendCallSignalingData`.
    Signal(CallBytes),
    Connected,
    /// The connection broke or did not start. The process ends.
    Failed,
    /// A sound device did not open. The call goes on.
    NoSound,
    PeerMuted(bool),
    PeerCamera(bool),
    /// The helper wrote the picture with this number.
    Picture(u64),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_order_crosses_the_pipe_and_its_debug_has_no_secret() {
        let order = CallOrder::Start(CallStart {
            outbound: true,
            key: CallBytes(vec![7; 256]),
            servers: vec![CallServer {
                id: 1,
                ipv4: "192.0.2.1".into(),
                ipv6: String::new(),
                port: 443,
                kind: CallServerKind::WebRtc {
                    username: "user".into(),
                    password: "do-not-log".into(),
                    turn: true,
                    stun: false,
                },
            }],
            versions: vec!["9.0.0".into()],
            p2p: false,
            custom_parameters: "{}".into(),
            sound: CallSound {
                microphone: Some("Headset of Ada".into()),
                speaker: None,
            },
            pictures: Some("/run/user/1000/file-name".into()),
        });
        let line = crate::encode(&order).expect("encode");
        assert_eq!(
            crate::decode::<CallOrder>(line.trim_end()).ok(),
            Some(order.clone())
        );
        let text = format!("{order:?}");
        for secret in ["do-not-log", "192.0", "7, 7", "Ada", "file-name"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}
