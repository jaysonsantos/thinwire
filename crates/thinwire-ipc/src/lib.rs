//! Wire protocol between the MIT thinwire app and a helper process
//! (ADR 0012 section 2, ADR 0013).
//!
//! WhatsApp and Signal need AGPL code. Each runs in its own helper program.
//! The app starts the helper as a child process and talks to it only through
//! the lines in this crate: one JSON object per line on the helper's stdin
//! and stdout. The helper writes its logs to stderr.
//!
//! The wire types are separate from `AdapterCommand` and `AdapterEvent` of
//! `thinwire-protocol`, and this crate does not depend on that crate. So a
//! change inside the app does not change the wire protocol, and the lines
//! stay at the level of user data: chats, messages, statuses.
//!
//! A change to a wire type that an older peer cannot read must raise
//! [`PROTOCOL_VERSION`].

mod call_pipe;
mod frame;
mod pictures;
mod secret;
mod wire;

pub use call_pipe::{
    CALL_PIPE_VERSION, CallBytes, CallOrder, CallProtocol, CallReport, CallServer, CallServerKind,
    CallSound, CallStart,
};
pub use frame::{FrameError, FrameReader, MAX_LINE_BYTES, decode, encode, write_line};
pub use pictures::{Picture, PictureLink, picture_bytes};
pub use secret::SecretText;
pub use wire::{
    AppLine, HelperLine, HelperRefusal, PROTOCOL_VERSION, WireAccountState, WireArrival, WireAudio,
    WireCall, WireCallMedia, WireCallPhase, WireCommand, WireConversation, WireDelivery,
    WireDocument, WireEvent, WireFile, WireFoundMessage, WireHistoryCursor, WireHistorySkip,
    WireLinkPreview, WireMediaKind, WireMention, WireMessage, WirePhoto, WireProtocol, WireQuote,
    WireReaction, WireStatus, WireStoreAccess, WireUser, WireVideo,
};
