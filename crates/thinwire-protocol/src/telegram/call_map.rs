//! The TDLib side of [`super::calls`]: its requests, and its updates in the
//! words of that module. A key or a signal is base64 in TDLib.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tdlib_rs::{enums, functions, types};
use thinwire_ipc::{CallBytes, CallProtocol, CallServer, CallServerKind, CallSound, CallStart};

use super::calls::{CallService, Discard, Input, ServiceCall, ServiceState};

/// The calls of one TDLib client.
pub(super) struct TdlibCalls(pub(super) i32);

impl CallService for TdlibCalls {
    async fn create(&self, user: i64, protocol: CallProtocol, video: bool) -> bool {
        let made = functions::create_call(user, wire_protocol(protocol), video, self.0).await;
        // The text of the error can have a name, so only the code goes to
        // the log.
        made.inspect_err(|error| tracing::warn!(code = error.code, "createCall failed"))
            .is_ok()
    }

    async fn accept(&self, call: i32, protocol: CallProtocol) -> bool {
        let taken = functions::accept_call(call, wire_protocol(protocol), self.0).await;
        taken
            .inspect_err(|error| tracing::warn!(code = error.code, "acceptCall failed"))
            .is_ok()
    }

    async fn signal(&self, call: i32, data: CallBytes) {
        let data = STANDARD.encode(data.0);
        if let Err(error) = functions::send_call_signaling_data(call, data, self.0).await {
            tracing::warn!(code = error.code, "a call signal was not sent");
        }
    }

    async fn discard(&self, call: i32, broken: bool, seconds: i32, video: bool) {
        let link = String::new();
        let ended = functions::discard_call(call, broken, link, seconds, video, 0, self.0).await;
        if let Err(error) = ended {
            tracing::warn!(code = error.code, "discardCall failed");
        }
    }
}

fn wire_protocol(protocol: CallProtocol) -> types::CallProtocol {
    types::CallProtocol {
        udp_p2p: protocol.udp_p2p,
        udp_reflector: protocol.udp_reflector,
        min_layer: protocol.min_layer,
        max_layer: protocol.max_layer,
        library_versions: protocol.library_versions,
    }
}

/// `updateCall`. `title` is the name of the other person.
pub(super) fn call(call: types::Call, title: String) -> Input {
    let state = match call.state {
        enums::CallState::Pending(pending) => ServiceState::Pending {
            rings: pending.is_received,
        },
        enums::CallState::ExchangingKeys => ServiceState::ExchangingKeys,
        enums::CallState::Ready(ready) => {
            start(ready, call.is_outgoing).map_or(ServiceState::Error(0), ServiceState::Ready)
        }
        enums::CallState::HangingUp => ServiceState::HangingUp,
        enums::CallState::Discarded(discarded) => {
            ServiceState::Discarded(discard(&discarded.reason))
        }
        enums::CallState::Error(error) => ServiceState::Error(error.error.code),
    };
    Input::Update(ServiceCall {
        id: call.id,
        user: call.user_id,
        title,
        outbound: call.is_outgoing,
        video: call.is_video,
        state,
    })
}

/// `updateNewCallSignalingData`. `None`: the data is not base64.
pub(super) fn signal(update: &types::UpdateNewCallSignalingData) -> Option<Input> {
    Some(Input::Signal {
        call: update.call_id,
        data: CallBytes(STANDARD.decode(&update.data).ok()?),
    })
}

fn discard(reason: &enums::CallDiscardReason) -> Discard {
    match reason {
        enums::CallDiscardReason::Missed => Discard::Missed,
        enums::CallDiscardReason::Declined => Discard::Declined,
        enums::CallDiscardReason::Disconnected => Discard::Disconnected,
        enums::CallDiscardReason::HungUp => Discard::HungUp,
        _ => Discard::Unknown,
    }
}

/// `None`: the key is not a key, so the call cannot start.
fn start(ready: types::CallStateReady, outbound: bool) -> Option<CallStart> {
    let key = STANDARD.decode(&ready.encryption_key).ok()?;
    Some(CallStart {
        outbound,
        key: CallBytes(key),
        servers: ready.servers.into_iter().filter_map(server).collect(),
        versions: ready.protocol.library_versions,
        p2p: ready.allow_p2p,
        custom_parameters: ready.custom_parameters,
        // The desk puts the devices of the settings here.
        sound: CallSound::default(),
        pictures: None,
    })
}

/// A server that this app cannot read is left out: the others can work.
fn server(server: types::CallServer) -> Option<CallServer> {
    let kind = match server.r#type {
        enums::CallServerType::TelegramReflector(reflector) => CallServerKind::Reflector {
            peer_tag: CallBytes(STANDARD.decode(reflector.peer_tag).ok()?),
            tcp: reflector.is_tcp,
        },
        enums::CallServerType::Webrtc(webrtc) => CallServerKind::WebRtc {
            username: webrtc.username,
            password: webrtc.password,
            turn: webrtc.supports_turn,
            stun: webrtc.supports_stun,
        },
    };
    Some(CallServer {
        // TDLib gives the 64 bits of the id as a signed number.
        id: server.id.cast_unsigned(),
        ipv4: server.ip_address,
        ipv6: server.ipv6_address,
        port: u16::try_from(server.port).ok()?,
        kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(key: &str) -> types::Call {
        let server = |id, port, r#type| types::CallServer {
            id,
            ip_address: "192.0.2.1".into(),
            ipv6_address: String::new(),
            port,
            r#type,
        };
        let reflector = |tag: &str| {
            enums::CallServerType::TelegramReflector(types::CallServerTypeTelegramReflector {
                peer_tag: tag.into(),
                is_tcp: true,
            })
        };
        types::Call {
            id: 3,
            unique_id: 0,
            user_id: 42,
            is_outgoing: true,
            is_video: false,
            state: enums::CallState::Ready(types::CallStateReady {
                protocol: types::CallProtocol {
                    udp_p2p: true,
                    udp_reflector: true,
                    min_layer: 92,
                    max_layer: 92,
                    library_versions: vec!["9.0.0".into()],
                },
                servers: vec![
                    server(-1, 443, reflector("AQI=")),
                    server(2, 443, reflector("not base64")),
                    server(3, 70_000, reflector("AQI=")),
                ],
                config: String::new(),
                encryption_key: key.into(),
                emojis: Vec::new(),
                allow_p2p: false,
                is_group_call_supported: false,
                custom_parameters: "{}".into(),
            }),
        }
    }

    #[test]
    fn a_ready_call_gives_its_key_and_its_good_servers() {
        let Input::Update(update) = call(ready("AQID"), "Ada".into()) else {
            panic!("an update");
        };
        assert_eq!((update.id, update.user, update.outbound), (3, 42, true));
        let ServiceState::Ready(start) = update.state else {
            panic!("ready");
        };
        assert_eq!(start.key, CallBytes(vec![1, 2, 3]));
        assert!(!start.p2p, "the privacy of the account decides");
        assert_eq!(start.servers.len(), 1);
        assert_eq!(start.servers[0].id, u64::MAX);
        // No `Debug` here: a server has a password or a tag.
        let kind = CallServerKind::Reflector {
            peer_tag: CallBytes(vec![1, 2]),
            tcp: true,
        };
        assert!(start.servers[0].kind == kind);
    }

    #[test]
    fn a_call_with_a_bad_key_does_not_start() {
        let Input::Update(update) = call(ready("no key!"), String::new()) else {
            panic!("an update");
        };
        assert!(matches!(update.state, ServiceState::Error(_)));
    }
}
