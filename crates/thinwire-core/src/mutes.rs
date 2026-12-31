//! The notification level of each chat in thinwire (#153, #486), for every
//! protocol.
//!
//! A protocol mute comes from the adapter (`Conversation::muted`). Slack,
//! Discord, and Signal cannot read the user's mute, so thinwire keeps its
//! own levels here. A chat with the level [`NotifyLevel::Nothing`] is muted
//! in thinwire. A protocol mute wins: no thinwire level unmutes it.
//!
//! The levels are stored in `<data dir>/thinwire/muted_chats`, with mode
//! 0600 on Unix. A muted chat is the line `<protocol> <conversation_id>`,
//! as before the levels, and a chat with only mentions is the same line
//! after `mentions `. A chat id can hold personal data (a WhatsApp id holds
//! a phone number), so the file is not in the config dir, and no log line
//! names an id.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use thinwire_protocol::ProtocolId;

use crate::settings::PersistJob;

/// The file name in the thinwire data dir.
const FILE_NAME: &str = "muted_chats";

/// The first line of the file. A line that starts with `#` is skipped.
const HEADER: &str = "# Chats muted in thinwire. One '<protocol> <conversation_id>' per line. 'mentions' before it: only mentions notify.";

/// The first word of a line for a chat with [`NotifyLevel::Mentions`]. It is
/// no protocol name, so an older version skips the line.
const MENTIONS_WORD: &str = "mentions ";

/// The level of each chat that does not have [`NotifyLevel::All`].
type Chats = HashMap<ProtocolId, HashMap<String, NotifyLevel>>;

/// Which new messages of one chat notify: the choice of the user in thinwire
/// (#486). A later value lets fewer messages through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum NotifyLevel {
    /// Every message.
    #[default]
    All,
    /// Only a message with `ChatMessage::mentions_me`.
    Mentions,
    /// No message: the chat is muted in thinwire (#153).
    Nothing,
}

/// The mute of one chat, as the view shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatMute {
    /// The chat can notify.
    None,
    /// Muted in thinwire. Unmute in thinwire.
    Here,
    /// Muted in the protocol, for example on the phone. It wins over a
    /// thinwire mute, and only the protocol can unmute it.
    Protocol,
}

impl ChatMute {
    /// The chat does not notify and does not count in the unread total.
    #[must_use]
    pub const fn is_muted(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Protocol mute first, then the thinwire mute.
    #[must_use]
    pub const fn of(protocol_muted: bool, muted_here: bool) -> Self {
        if protocol_muted {
            Self::Protocol
        } else if muted_here {
            Self::Here
        } else {
            Self::None
        }
    }
}

/// The level of each chat in thinwire, and the queued write of the file.
#[derive(Debug, Clone)]
pub struct ChatMutes {
    chats: Chats,
    /// `None`: never read or write a file (the demo and tests).
    path: Option<PathBuf>,
    persist_pending: bool,
    persist_epoch: u64,
    latest_persist: Arc<AtomicU64>,
    persist_lock: Arc<Mutex<()>>,
}

impl ChatMutes {
    /// Load from the thinwire data dir. A missing or unreadable file means
    /// no mute.
    #[must_use]
    pub fn load() -> Self {
        match dirs::data_dir() {
            Some(root) => Self::load_from(root.join("thinwire").join(FILE_NAME)),
            None => Self::in_memory(),
        }
    }

    /// Load from `path`. A bad line is skipped; the next write drops it. A
    /// missing file means no mute. Any other read error keeps the mutes in
    /// memory for this run and never writes the file, so a file that could
    /// not be read does not lose its list (#201 qa).
    #[must_use]
    pub fn load_from(path: PathBuf) -> Self {
        match fs::read(&path) {
            Ok(bytes) => Self {
                path: Some(path),
                ..Self::with_chats(parse(&bytes))
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self {
                path: Some(path),
                ..Self::in_memory()
            },
            Err(error) => {
                // The kind only: the path names the user.
                tracing::warn!(
                    kind = ?error.kind(),
                    "muted chats could not be read; new mutes stay in memory for this run"
                );
                Self::in_memory()
            }
        }
    }

    /// No file: a mute stays in memory.
    #[must_use]
    pub fn in_memory() -> Self {
        Self::with_chats(Chats::new())
    }

    fn with_chats(chats: Chats) -> Self {
        Self {
            chats,
            path: None,
            persist_pending: false,
            persist_epoch: 0,
            latest_persist: Arc::new(AtomicU64::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
        }
    }

    /// The chat is muted in thinwire: its level is [`NotifyLevel::Nothing`].
    #[must_use]
    pub fn contains(&self, protocol: ProtocolId, conversation_id: &str) -> bool {
        self.level(protocol, conversation_id) == NotifyLevel::Nothing
    }

    /// The level of a chat. A chat with no saved level has
    /// [`NotifyLevel::All`].
    #[must_use]
    pub fn level(&self, protocol: ProtocolId, conversation_id: &str) -> NotifyLevel {
        self.chats
            .get(&protocol)
            .and_then(|chats| chats.get(conversation_id))
            .copied()
            .unwrap_or_default()
    }

    /// Set the level of a chat. Returns `true` when it changed. A disk
    /// write is queued.
    pub fn set(&mut self, protocol: ProtocolId, conversation_id: &str, level: NotifyLevel) -> bool {
        let changed = self.level(protocol, conversation_id) != level;
        if changed {
            let chats = self.chats.entry(protocol).or_default();
            if level == NotifyLevel::All {
                chats.remove(conversation_id);
            } else {
                chats.insert(conversation_id.to_owned(), level);
            }
        }
        self.persist_pending |= changed;
        changed
    }

    /// The chat `from` has the id `to` now: its level goes with it. When
    /// both have a level, the quieter one stays.
    pub fn move_chat(&mut self, protocol: ProtocolId, from: &str, to: &str) {
        if from == to {
            return;
        }
        let level = self.level(protocol, from).max(self.level(protocol, to));
        self.set(protocol, from, NotifyLevel::All);
        self.set(protocol, to, level);
    }

    /// Drop every level of `protocol`: its account ended for good (#153
    /// review). A disk write is queued when one was set.
    pub fn forget(&mut self, protocol: ProtocolId) {
        let changed = self
            .chats
            .remove(&protocol)
            .is_some_and(|ids| !ids.is_empty());
        self.persist_pending |= changed;
    }

    /// Take the latest queued write. The caller runs it off the UI thread.
    #[must_use]
    pub fn take_persist_job(&mut self) -> Option<PersistJob> {
        if !std::mem::take(&mut self.persist_pending) {
            return None;
        }
        let path = self.path.clone()?;
        self.persist_epoch = self.persist_epoch.saturating_add(1);
        self.latest_persist
            .store(self.persist_epoch, Ordering::Release);
        Some(PersistJob::private(
            path,
            render(&self.chats),
            self.persist_epoch,
            Arc::clone(&self.latest_persist),
            Arc::clone(&self.persist_lock),
        ))
    }
}

/// The file key of an account. Never changes: the file keeps it. Account 0
/// is the protocol name, as before ADR 0014. Another account adds `#n`.
fn key(protocol: ProtocolId) -> String {
    protocol.key()
}

fn protocol_of(key_text: &str) -> Option<ProtocolId> {
    ProtocolId::from_key(key_text)
}

/// The levels in the file. A line that is empty, a comment, not UTF-8, or
/// not `<known protocol> <id>`, with or without `mentions ` before it, is
/// skipped. One bad byte skips its line
/// only. Only a count goes to the log.
fn parse(contents: &[u8]) -> Chats {
    let mut skipped = 0_usize;
    let mut chats = Chats::new();
    let lines = contents
        .split(|byte| *byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.trim_ascii().is_empty() && !line.starts_with(b"#"))
        .filter_map(|line| {
            let parsed = std::str::from_utf8(line).ok().and_then(|line| {
                let (level, chat) = match line.strip_prefix(MENTIONS_WORD) {
                    Some(chat) => (NotifyLevel::Mentions, chat),
                    None => (NotifyLevel::Nothing, line),
                };
                let (protocol, id) = chat.split_once(' ')?;
                (!id.is_empty()).then_some((protocol_of(protocol)?, id.to_owned(), level))
            });
            skipped += usize::from(parsed.is_none());
            parsed
        });
    for (protocol, id, level) in lines {
        chats.entry(protocol).or_default().insert(id, level);
    }
    if skipped > 0 {
        tracing::warn!(skipped, "muted chats: bad lines were skipped");
    }
    chats
}

/// The file text, sorted. The level of an id with a line break stays in
/// memory only: it cannot be one line.
fn render(chats: &Chats) -> String {
    let mut text = format!("{HEADER}\n");
    let mut accounts: Vec<ProtocolId> = chats.keys().copied().collect();
    // The order of `ProtocolId::ALL`, then the account number.
    accounts.sort_by_key(|account| {
        let first = ProtocolId::ALL
            .iter()
            .position(|known| *known == account.first_account());
        (first, account.slot())
    });
    for protocol in accounts {
        let Some(ids) = chats.get(&protocol) else {
            continue;
        };
        let sorted: BTreeMap<&String, &NotifyLevel> = ids.iter().collect();
        for (id, level) in sorted {
            if id.contains(['\n', '\r']) || *level == NotifyLevel::All {
                continue;
            }
            if *level == NotifyLevel::Mentions {
                text.push_str(MENTIONS_WORD);
            }
            text.push_str(&key(protocol));
            text.push(' ');
            text.push_str(id);
            text.push('\n');
        }
    }
    text
}

/// Write `contents` to a new temp file with mode 0600, then rename it over
/// `path`. A reader sees the old file or the new one, never a part.
pub(crate) fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    create_private_dir(parent)?;
    let name = path
        .file_name()
        .map_or_else(|| FILE_NAME.into(), |name| name.to_string_lossy());
    let temp = parent.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&temp);
    let written = open_private(&temp).and_then(|mut file| {
        file.write_all(contents.as_bytes())?;
        file.sync_all()
    });
    let result = written.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)
}

#[cfg(unix)]
fn open_private(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_private(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join("thinwire-mutes-tests")
            .join(format!("{}-{name}", std::process::id()))
            .join(FILE_NAME)
    }

    #[test]
    fn a_protocol_mute_wins_over_a_thinwire_mute() {
        assert_eq!(ChatMute::of(false, false), ChatMute::None);
        assert_eq!(ChatMute::of(false, true), ChatMute::Here);
        assert_eq!(ChatMute::of(true, false), ChatMute::Protocol);
        assert_eq!(ChatMute::of(true, true), ChatMute::Protocol);
        assert!(!ChatMute::None.is_muted());
        assert!(ChatMute::Here.is_muted());
        assert!(ChatMute::Protocol.is_muted());
    }

    /// A mute of another account keeps its account. The same chat id of
    /// account 0 is not muted (ADR 0014).
    #[test]
    fn a_mute_of_another_account_keeps_its_account() {
        let path = temp_file("accounts");
        let _ = fs::remove_file(&path);
        let second =
            ProtocolId::account(thinwire_protocol::ProtocolKind::Telegram, 1).expect("slot");
        let mut mutes = ChatMutes::load_from(path.clone());
        assert!(mutes.set(second, "telegram:1", NotifyLevel::Nothing));
        assert!(mutes.set(ProtocolId::Telegram, "telegram:2", NotifyLevel::Nothing));
        mutes.take_persist_job().expect("a write").run();
        let text = fs::read_to_string(&path).expect("file");
        assert!(
            text.contains("\ntelegram telegram:2\ntelegram#1 telegram:1\n"),
            "{text}"
        );
        let loaded = ChatMutes::load_from(path);
        assert!(loaded.contains(second, "telegram:1"));
        assert!(!loaded.contains(ProtocolId::Telegram, "telegram:1"));
        assert!(loaded.contains(ProtocolId::Telegram, "telegram:2"));
    }

    #[test]
    fn mutes_round_trip_through_a_private_file() {
        let path = temp_file("round-trip");
        let _ = fs::remove_file(&path);
        let mut mutes = ChatMutes::load_from(path.clone());
        let ids = [
            (ProtocolId::Telegram, "telegram:-100123"),
            (ProtocolId::WhatsApp, "whatsapp:4915550100@s.whatsapp.net"),
            (ProtocolId::Signal, "signal:group:a/b+c=="),
            (ProtocolId::Slack, "slack:T1:C1"),
            (ProtocolId::Discord, "discord:1 2"),
        ];
        for (protocol, id) in ids {
            assert!(mutes.set(protocol, id, NotifyLevel::Nothing));
        }
        assert!(
            !mutes.set(ProtocolId::Slack, "slack:T1:C1", NotifyLevel::Nothing),
            "no change"
        );
        mutes.take_persist_job().expect("a write").run();
        assert!(mutes.take_persist_job().is_none(), "one write per change");

        let loaded = ChatMutes::load_from(path.clone());
        for (protocol, id) in ids {
            assert!(loaded.contains(protocol, id), "{id}");
        }
        assert!(!loaded.contains(ProtocolId::Telegram, "slack:T1:C1"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("file").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let parent = path.parent().expect("dir");
        let names: Vec<_> = fs::read_dir(parent)
            .expect("dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from(FILE_NAME)],
            "no temp file left"
        );

        let mut loaded = loaded;
        assert!(loaded.set(
            ProtocolId::WhatsApp,
            "whatsapp:4915550100@s.whatsapp.net",
            NotifyLevel::All
        ));
        loaded.take_persist_job().expect("a write").run();
        let again = ChatMutes::load_from(path);
        assert!(!again.contains(ProtocolId::WhatsApp, "whatsapp:4915550100@s.whatsapp.net"));
        assert!(again.contains(ProtocolId::Telegram, "telegram:-100123"));
    }

    #[test]
    fn a_bad_line_is_skipped() {
        let chats = parse(
            b"# comment\n\ntelegram telegram:1\nnot-a-protocol x\ntelegram\nslack \nslack slack:\xff\nslack slack:C1\r\n",
        );
        assert_eq!(
            render(&chats),
            format!("{HEADER}\ntelegram telegram:1\nslack slack:C1\n")
        );
    }

    /// #201 qa: one bad byte skips its line only, and the next write keeps
    /// the other mutes.
    #[test]
    fn a_bad_byte_skips_one_line_and_the_next_write_keeps_the_rest() {
        let path = temp_file("bad-byte");
        fs::create_dir_all(path.parent().expect("dir")).expect("dir");
        fs::write(
            &path,
            b"telegram telegram:1\nslack slack:\xfe\xff\nslack slack:C1\n",
        )
        .expect("file");
        let mut mutes = ChatMutes::load_from(path.clone());
        assert!(mutes.contains(ProtocolId::Telegram, "telegram:1"));
        assert!(mutes.contains(ProtocolId::Slack, "slack:C1"));
        assert!(mutes.set(ProtocolId::Discord, "discord:9", NotifyLevel::Nothing));
        mutes.take_persist_job().expect("a write").run();
        let again = ChatMutes::load_from(path);
        assert!(again.contains(ProtocolId::Telegram, "telegram:1"));
        assert!(again.contains(ProtocolId::Slack, "slack:C1"));
        assert!(again.contains(ProtocolId::Discord, "discord:9"));
    }

    /// #201 qa: a file that cannot be read keeps its list. New mutes work
    /// in memory, and no write replaces the file.
    #[test]
    fn an_unreadable_file_is_never_replaced() {
        // A directory at the path: the read fails, and not with NotFound.
        let path = temp_file("unreadable");
        fs::create_dir_all(&path).expect("dir");
        let mut mutes = ChatMutes::load_from(path.clone());
        assert!(mutes.set(ProtocolId::Telegram, "telegram:1", NotifyLevel::Nothing));
        assert!(mutes.contains(ProtocolId::Telegram, "telegram:1"));
        assert!(mutes.take_persist_job().is_none(), "no write");
        assert!(path.is_dir(), "the path is not replaced");
    }

    /// #153 review: an ended account drops its protocol's mutes only.
    #[test]
    fn forget_drops_one_protocol_and_queues_a_write() {
        let mut mutes = ChatMutes::load_from(temp_file("forget"));
        mutes.set(ProtocolId::Telegram, "telegram:1", NotifyLevel::Nothing);
        mutes.set(ProtocolId::Slack, "slack:C1", NotifyLevel::Nothing);
        let _ = mutes.take_persist_job();
        mutes.forget(ProtocolId::Telegram);
        assert!(!mutes.contains(ProtocolId::Telegram, "telegram:1"));
        assert!(mutes.contains(ProtocolId::Slack, "slack:C1"));
        assert!(mutes.take_persist_job().is_some(), "the file changes");
        mutes.forget(ProtocolId::Telegram);
        assert!(mutes.take_persist_job().is_none(), "nothing to drop");
    }

    /// #486: a level stays after a restart, and a file from before the
    /// levels keeps its mutes.
    #[test]
    fn levels_round_trip_and_an_old_file_keeps_its_mutes() {
        let path = temp_file("levels");
        fs::create_dir_all(path.parent().expect("dir")).expect("dir");
        fs::write(&path, b"telegram telegram:1\n").expect("file");
        let mut mutes = ChatMutes::load_from(path.clone());
        assert_eq!(
            mutes.level(ProtocolId::Telegram, "telegram:1"),
            NotifyLevel::Nothing
        );
        assert!(mutes.set(ProtocolId::Slack, "slack:C1", NotifyLevel::Mentions));
        assert!(!mutes.contains(ProtocolId::Slack, "slack:C1"), "not muted");
        mutes.take_persist_job().expect("a write").run();
        assert_eq!(
            fs::read_to_string(&path).expect("file"),
            format!("{HEADER}\ntelegram telegram:1\nmentions slack slack:C1\n")
        );
        let mut mutes = ChatMutes::load_from(path);
        for (protocol, id, level) in [
            (ProtocolId::Telegram, "telegram:1", NotifyLevel::Nothing),
            (ProtocolId::Slack, "slack:C1", NotifyLevel::Mentions),
            (ProtocolId::Slack, "slack:C2", NotifyLevel::All),
        ] {
            assert_eq!(mutes.level(protocol, id), level, "{id}");
        }
        assert!(mutes.set(ProtocolId::Slack, "slack:C1", NotifyLevel::All));
        assert_eq!(
            render(&mutes.chats),
            format!("{HEADER}\ntelegram telegram:1\n")
        );
    }

    /// A moved chat keeps its level, and the quieter of two levels stays.
    #[test]
    fn a_moved_chat_keeps_the_quieter_level() {
        use NotifyLevel::{All, Mentions, Nothing};
        for (from, to, after) in [
            (Nothing, All, Nothing),
            (Mentions, All, Mentions),
            (Mentions, Nothing, Nothing),
            (Nothing, Mentions, Nothing),
            (All, Mentions, Mentions),
            (All, All, All),
        ] {
            let mut mutes = ChatMutes::in_memory();
            mutes.set(ProtocolId::WhatsApp, "old", from);
            mutes.set(ProtocolId::WhatsApp, "new", to);
            mutes.move_chat(ProtocolId::WhatsApp, "old", "new");
            assert_eq!(mutes.level(ProtocolId::WhatsApp, "old"), All);
            assert_eq!(
                mutes.level(ProtocolId::WhatsApp, "new"),
                after,
                "{from:?} to {to:?}"
            );
        }
    }

    #[test]
    fn a_missing_file_means_no_mute_and_memory_mutes_never_write() {
        let missing = ChatMutes::load_from(temp_file("missing"));
        assert!(!missing.contains(ProtocolId::Telegram, "telegram:1"));
        let mut memory = ChatMutes::in_memory();
        assert!(memory.set(ProtocolId::Telegram, "telegram:1", NotifyLevel::Nothing));
        assert!(memory.contains(ProtocolId::Telegram, "telegram:1"));
        assert!(memory.take_persist_job().is_none());
    }

    #[test]
    fn an_id_with_a_line_break_is_not_written() {
        let mut chats = Chats::new();
        chats.entry(ProtocolId::Slack).or_default().extend(
            ["slack:bad\nline", "slack:C1"].map(|id| (id.to_owned(), NotifyLevel::Nothing)),
        );
        assert_eq!(render(&chats), format!("{HEADER}\nslack slack:C1\n"));
    }
}
