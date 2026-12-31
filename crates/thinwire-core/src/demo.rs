//! Demo scenarios (#120): fixed screens with invented data.
//!
//! [`Scenario::build`] starts a [`Core`] over scripted demo adapters
//! (`thinwire_protocol::demo`), drives it through [`Intent`] and
//! `AdapterEvent` only (ADR 0010), waits until every answer is applied, and
//! returns it. A frontend renders `core.view()`. The UI snapshot tests and
//! the headless example use the same scenarios.
//!
//! Rules:
//!
//! - Invented names and texts only. No real chat, account, or secret.
//! - No network, no OS keychain, no settings file.
//! - Fixed UTC times. `Clock::fixed_utc` formats day breaks, so the
//!   process time zone does not change a screen.

use std::sync::Arc;
use std::time::Duration;

use thinwire_protocol::demo::{
    DemoAdapter, DemoCounters, DemoLogin, DemoOlder, DemoScript, DemoSend,
};
use thinwire_protocol::{
    AdapterEvent, AdapterHost, AdapterStatus, CallPhase, CallUpdate, ChatMessage, ChatTopic,
    Conversation, Delivery, ImageBytes, MessageAudio, MessageLink, MessagePhoto, MessageTopic,
    PhotoSize, ProtocolAdapter, ProtocolCapabilities, ProtocolId, Reaction, TelegramApiSource,
    TelegramAuthError, TelegramAuthPhase, TelegramAuthStep, UserId, WhatsAppPhoneVault,
    topic_mute_id,
};
use tokio::runtime::Handle;

use crate::secrets::SecretStore;
use crate::settings::Settings;
use crate::{AuthField, Clock, Core, CoreConfig, Intent, NotifyLevel, SecretText, TelegramIntent};

/// 2026-03-02 10:00 UTC: "now" in every scenario.
const NOW: i64 = 1_772_445_600;
const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// Messages in the long chat.
const LONG_CHAT_MESSAGES: usize = 120;
/// Messages in the short long chat, whose start one older page reaches.
const SHORT_HISTORY_MESSAGES: usize = 40;
/// Messages in one history page of the demo adapters.
const PAGE: usize = 30;
/// The longest wait on the change signal before the idle check runs again.
const SETTLE_POLL: Duration = Duration::from_millis(20);
/// The longest wait for all answers of one step. Reaching it is a bug.
const SETTLE_LIMIT: Duration = Duration::from_secs(5);

const ADA: &str = "telegram:demo-ada";
const BOOK_CLUB: &str = "telegram:demo-book-club";
const MILO: &str = "telegram:demo-milo";
const NORA: &str = "telegram:demo-nora";
const CAMP: &str = "telegram:demo-camp";
const SLACK_GENERAL: &str = "slack:demo-general";
const SLACK_DESIGN: &str = "slack:demo-design";

/// Invented lines for generated chats. One is long, so a bubble wraps.
const LINES: [&str; 8] = [
    "Morning! Did the parcel arrive?",
    "Yes, it came an hour ago.",
    "Great. I will bring the tent on Saturday.",
    concat!(
        "Can you also bring the small stove? Ours has a broken valve, and the shop ",
        "only has the big one until next week, which does not fit in the car with ",
        "four bags and the cooler.",
    ),
    "Sure.",
    "The weather looks good for both days.",
    "Let's leave at 8.",
    "👍",
];

/// One fixed screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    /// No account, in a build with every service.
    Welcome,
    /// Telegram signed in, no chats yet.
    EmptyInbox,
    /// A chat with a long history, the newest page open.
    LongChat,
    /// The long chat while an older page loads.
    LongChatLoadingOlder,
    /// A chat whose first message is loaded: "Start of chat".
    LongChatStartOfChat,
    /// A group chat with sender names and a day break.
    GroupChat,
    /// The same group chat with one bubble color for each person (#581).
    PersonColors,
    /// A send that failed: a failed row with Retry, and the error.
    FailedSend,
    /// A send with no answer yet: a pending row.
    PendingSend,
    /// Login: the phone step.
    LoginPhone,
    /// Login: the code step.
    LoginCode,
    /// Login: the 2FA password step.
    Login2fa,
    /// Login: a wrong code.
    LoginError,
    /// The keychain read failed: the Try again screen.
    KeychainTryAgain,
    /// An error line on the status strip.
    StatusError,
    /// A protocol note on the status strip.
    StatusNotice,
    /// Telegram and Slack at once. Slack comes from its demo adapter, so the
    /// default build shows it.
    SeveralProtocols,
    /// Telegram and Slack with the account sidebar collapsed to its icons.
    CollapsedRail,
    /// The split view: Telegram in the left pane and Slack in the right
    /// pane, which has the focus.
    SplitView,
    /// Muted chats in the inbox (#153): one muted in thinwire, one muted in
    /// Telegram. A chat with no mute is open: its header shows Mute.
    MutedInbox,
    /// The chat muted in thinwire is open: its header shows Unmute.
    MutedHere,
    /// The chat muted in Telegram is open: its header shows a disabled
    /// "Muted in Telegram".
    MutedByProtocol,
    /// A forum is one sidebar row. The center pane lists its topics.
    ForumTopics,
    /// One topic of the forum is open.
    OpenForumTopic,
    /// A closed topic: a lock, and the compose box does not take text.
    ClosedTopic,
    /// A tall photo with a link in the caption.
    PhotoTall,
    /// A wide photo.
    PhotoWide,
    /// A photo that stays blurred until a click.
    PhotoSpoiler,
    /// A photo that did not load.
    PhotoFailed,
    /// The README picture: several protocols with unread counts, a muted
    /// chat, and an open group with a reply, reactions, a photo, a voice
    /// message, a mention, and a link.
    Showcase,
    /// The chats of every account in one chat list, newest first (#507),
    /// with the accounts of the README picture.
    AllChats,
    /// Link cards under the text: a video with a play mark, an article
    /// with a wide picture, and a page with a small picture.
    LinkPreview,
    /// A group chat with people who are not in the address book.
    UnsavedSenders,
    /// A video call rings over an open chat (ADR 0019).
    IncomingCall,
    /// A video call runs, and the other person shows a camera.
    VideoCall,
    /// A Telegram voice call runs (ADR 0020). It has no camera.
    VoiceCall,
}

impl Scenario {
    /// Every scenario, in a fixed order.
    pub const ALL: [Self; 36] = [
        Self::Welcome,
        Self::EmptyInbox,
        Self::LongChat,
        Self::LongChatLoadingOlder,
        Self::LongChatStartOfChat,
        Self::GroupChat,
        Self::PersonColors,
        Self::FailedSend,
        Self::PendingSend,
        Self::LoginPhone,
        Self::LoginCode,
        Self::Login2fa,
        Self::LoginError,
        Self::KeychainTryAgain,
        Self::StatusError,
        Self::StatusNotice,
        Self::SeveralProtocols,
        Self::CollapsedRail,
        Self::SplitView,
        Self::MutedInbox,
        Self::MutedHere,
        Self::MutedByProtocol,
        Self::ForumTopics,
        Self::OpenForumTopic,
        Self::ClosedTopic,
        Self::PhotoTall,
        Self::PhotoWide,
        Self::PhotoSpoiler,
        Self::PhotoFailed,
        Self::Showcase,
        Self::AllChats,
        Self::LinkPreview,
        Self::UnsavedSenders,
        Self::IncomingCall,
        Self::VideoCall,
        Self::VoiceCall,
    ];

    /// A stable snake_case name, for example for a snapshot file.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Welcome => "welcome",
            Self::EmptyInbox => "empty_inbox",
            Self::LongChat => "long_chat",
            Self::LongChatLoadingOlder => "long_chat_loading_older",
            Self::LongChatStartOfChat => "long_chat_start_of_chat",
            Self::GroupChat => "group_chat",
            Self::PersonColors => "person_colors",
            Self::FailedSend => "failed_send",
            Self::PendingSend => "pending_send",
            Self::LoginPhone => "login_phone",
            Self::LoginCode => "login_code",
            Self::Login2fa => "login_2fa",
            Self::LoginError => "login_error",
            Self::KeychainTryAgain => "keychain_try_again",
            Self::StatusError => "status_error",
            Self::StatusNotice => "status_notice",
            Self::SeveralProtocols => "several_protocols",
            Self::CollapsedRail => "collapsed_rail",
            Self::SplitView => "split_view",
            Self::MutedInbox => "muted_inbox",
            Self::MutedHere => "muted_here",
            Self::MutedByProtocol => "muted_by_protocol",
            Self::ForumTopics => "forum_topics",
            Self::OpenForumTopic => "open_topic",
            Self::ClosedTopic => "closed_topic",
            Self::PhotoTall => "photo_tall",
            Self::PhotoWide => "photo_wide",
            Self::PhotoSpoiler => "photo_spoiler",
            Self::PhotoFailed => "photo_failed",
            Self::Showcase => "showcase",
            Self::AllChats => "all_chats",
            Self::LinkPreview => "link_preview",
            Self::UnsavedSenders => "unsaved_senders",
            Self::IncomingCall => "incoming_call",
            Self::VideoCall => "video_call",
            Self::VoiceCall => "voice_call",
        }
    }

    /// The scenario with this name, if one has it.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|scenario| scenario.name() == name)
    }

    /// Start a core for this scenario and bring it to its screen.
    ///
    /// Call it from a thread that is not a worker of `runtime`, as for every
    /// [`Core`] method. It waits on the change signal only.
    #[must_use]
    pub fn build(self, runtime: &Handle) -> Core {
        let setup = self.setup();
        let secrets = Arc::new(if setup.keychain_failed {
            SecretStore::demo_read_failed()
        } else {
            SecretStore::demo_saved()
        });
        let counters = Arc::new(DemoCounters::default());
        let adapters: Vec<Box<dyn ProtocolAdapter>> = setup
            .scripts
            .into_iter()
            .map(|script| {
                Box::new(DemoAdapter::with_counters(script, Arc::clone(&counters)))
                    as Box<dyn ProtocolAdapter>
            })
            .collect();
        let adapters_count = u64::try_from(adapters.len()).unwrap_or(u64::MAX);
        let host = AdapterHost::spawn_adapters(runtime, adapters);
        let config = CoreConfig::new(Settings::in_memory())
            .with_memory_secrets()
            .with_clock(Clock::fixed_utc(NOW));
        let mut core = Core::with_host(
            runtime,
            config,
            secrets,
            Arc::new(WhatsAppPhoneVault::new()),
            host,
        );
        {
            let state = core.state_mut();
            state.extra_visible.extend(setup.visible);
            for row in &mut state.accounts {
                row.caps.calls |= setup.calls && row.caps.id == ProtocolId::WhatsApp;
                if setup.voice_calls && row.caps.id == ProtocolId::Telegram {
                    row.caps.calls = true;
                    row.caps.adapter_call_sound = true;
                    row.caps.voice_calls_only = true;
                }
            }
            state.set_api_source(TelegramApiSource::with_publisher("12345", "demo-api-hash"));
        }
        settle(&mut core, runtime, &counters, adapters_count);
        for intent in setup.intents {
            core.dispatch(intent);
            settle(&mut core, runtime, &counters, adapters_count);
        }
        core
    }

    fn setup(self) -> Setup {
        let mut telegram = telegram_linked(inbox_rows());
        let mut setup = Setup::default();
        match self {
            Self::Welcome => {
                telegram = telegram_unlinked();
                setup.visible.extend(ProtocolId::ALL);
            }
            Self::EmptyInbox => telegram = telegram_linked(Vec::new()),
            Self::LongChat => setup.intents.push(select(ADA)),
            Self::LongChatLoadingOlder => {
                telegram.older = DemoOlder::Hold;
                setup.intents.extend([select(ADA), older(ADA)]);
            }
            Self::LongChatStartOfChat => {
                telegram
                    .history
                    .insert(ADA.into(), two_person_chat(ADA, SHORT_HISTORY_MESSAGES));
                setup.intents.extend([select(ADA), older(ADA)]);
            }
            Self::GroupChat => setup.intents.push(select(BOOK_CLUB)),
            Self::PersonColors => setup
                .intents
                .extend([Intent::SetPersonColors(true), select(BOOK_CLUB)]),
            Self::FailedSend => {
                telegram.send = DemoSend::Reject;
                setup.intents.extend(send(ADA, "See you at 6?"));
            }
            Self::PendingSend => {
                telegram.send = DemoSend::Hold;
                setup.intents.extend(send(ADA, "On my way."));
            }
            Self::LoginPhone | Self::LoginCode | Self::Login2fa | Self::LoginError => {
                telegram = telegram_login(self == Self::LoginError);
                setup.intents.extend(login_steps(self));
            }
            Self::KeychainTryAgain => {
                telegram = telegram_unlinked();
                setup.keychain_failed = true;
            }
            Self::StatusError => telegram.start.push(AdapterEvent::Status {
                protocol: ProtocolId::Telegram,
                status: AdapterStatus::Error,
                detail: "Telegram connection lost. Trying again in 10 seconds.".into(),
            }),
            Self::StatusNotice => telegram.start.push(AdapterEvent::Notice {
                protocol: ProtocolId::Telegram,
                text: "Older chats load in the background.".into(),
            }),
            Self::SeveralProtocols | Self::CollapsedRail | Self::SplitView => {
                setup.scripts.push(slack_linked());
                setup.visible.push(ProtocolId::Slack);
                setup.intents.push(select(ADA));
                if self == Self::CollapsedRail {
                    setup.intents.push(Intent::SetRailCollapsed(true));
                }
                if self == Self::SplitView {
                    setup.intents.push(Intent::OpenSplit(ProtocolId::Slack));
                }
            }
            Self::MutedInbox | Self::MutedHere | Self::MutedByProtocol => {
                telegram = telegram_linked(muted_rows());
                setup.intents.push(Intent::SetNotifyLevel {
                    protocol: ProtocolId::Telegram,
                    conversation_id: MILO.into(),
                    level: NotifyLevel::Nothing,
                });
                setup.intents.push(Intent::SetNotifyLevel {
                    protocol: ProtocolId::Telegram,
                    conversation_id: BOOK_CLUB.into(),
                    level: NotifyLevel::Mentions,
                });
                setup.intents.push(select(match self {
                    Self::MutedHere => MILO,
                    Self::MutedByProtocol => NORA,
                    _ => ADA,
                }));
            }
            Self::ForumTopics | Self::OpenForumTopic | Self::ClosedTopic => {
                telegram = forum_script();
                setup.intents.push(Intent::SetNotifyLevel {
                    protocol: ProtocolId::Telegram,
                    conversation_id: topic_mute_id(CAMP, MessageTopic::Forum(3)),
                    level: NotifyLevel::Nothing,
                });
                setup.intents.push(select(CAMP));
                let topic = match self {
                    Self::OpenForumTopic => Some(MessageTopic::Forum(2)),
                    Self::ClosedTopic => Some(MessageTopic::Forum(4)),
                    Self::ForumTopics => None,
                    _ => None,
                };
                if let Some(topic) = topic {
                    setup.intents.push(Intent::SelectTopic {
                        conversation_id: CAMP.into(),
                        topic,
                    });
                }
            }
            Self::PhotoTall | Self::PhotoWide | Self::PhotoSpoiler | Self::PhotoFailed => {
                let photo = match self {
                    Self::PhotoTall => photo_message(PhotoKind::Tall),
                    Self::PhotoWide => photo_message(PhotoKind::Wide),
                    Self::PhotoSpoiler => photo_message(PhotoKind::Spoiler),
                    Self::PhotoFailed => photo_message(PhotoKind::Failed),
                    _ => unreachable!(),
                };
                let preview = if photo.body.is_empty() {
                    "Photo".to_string()
                } else {
                    photo.body.clone()
                };
                set_ada_preview(&mut telegram, &preview);
                telegram.history.insert(ADA.into(), photo_chat(photo));
                setup.intents.push(select(ADA));
            }
            Self::UnsavedSenders => {
                telegram
                    .history
                    .insert(BOOK_CLUB.into(), unsaved_senders_chat());
                telegram.users = unsaved_senders();
                setup.intents.push(select(BOOK_CLUB));
            }
            Self::LinkPreview => {
                let thread = link_preview_chat();
                if let Some(last) = thread.last() {
                    set_ada_preview(&mut telegram, &last.body);
                }
                telegram.history.insert(ADA.into(), thread);
                setup.intents.push(select(ADA));
            }
            Self::IncomingCall | Self::VideoCall => {
                setup.scripts.push(calls_demo(self == Self::VideoCall));
                setup.visible.push(ProtocolId::WhatsApp);
                setup.calls = true;
                setup.intents.push(select(ADA));
            }
            Self::VoiceCall => {
                telegram.start.extend(call_events(
                    ProtocolId::Telegram,
                    (ADA, "Ada"),
                    &[CallPhase::Calling, CallPhase::Connecting, CallPhase::Active],
                    false,
                ));
                setup.voice_calls = true;
                setup.intents.push(select(ADA));
            }
            Self::Showcase | Self::AllChats => {
                telegram = showcase_telegram();
                setup.scripts.extend(showcase_others());
                setup.visible.extend([
                    ProtocolId::WhatsApp,
                    ProtocolId::Discord,
                    ProtocolId::Slack,
                    ProtocolId::Signal,
                ]);
                setup.intents.push(Intent::SetNotifyLevel {
                    protocol: ProtocolId::Telegram,
                    conversation_id: MILO.into(),
                    level: NotifyLevel::Nothing,
                });
                setup.intents.push(select(BOOK_CLUB));
                if self == Self::AllChats {
                    setup.intents.push(Intent::SelectAll);
                }
            }
        }
        setup.scripts.insert(0, telegram);
        // Every catalog protocol has an adapter, so Shutdown gets a Stopped
        // from each one (PR #122 review).
        for caps in thinwire_protocol::catalog() {
            if !setup.scripts.iter().any(|script| script.caps.id == caps.id) {
                setup.scripts.push(DemoScript::silent(caps, NOW));
            }
        }
        setup
    }
}

/// What one scenario starts with.
#[derive(Default)]
struct Setup {
    scripts: Vec<DemoScript>,
    /// Protocols that the shell shows even with their feature off.
    visible: Vec<ProtocolId>,
    intents: Vec<Intent>,
    /// The WhatsApp account has the devices of a call.
    calls: bool,
    /// The Telegram account makes voice calls.
    voice_calls: bool,
    /// Use a store whose keychain read failed: the Try again screen.
    keychain_failed: bool,
}

/// Pump until no work is left: every demo adapter started, the demo
/// adapters handled every command the core sent, and the core read every
/// event they sent (#120 qa). No timing
/// guess: a slow machine only waits longer.
///
/// # Panics
///
/// After [`SETTLE_LIMIT`] with work left. That is a bug in a scenario.
fn settle(core: &mut Core, runtime: &Handle, counters: &DemoCounters, adapters: u64) {
    let mut signal = core.signal();
    let started = std::time::Instant::now();
    loop {
        core.pump();
        let (sent, read) = core.work_counts();
        let all_started = counters.started() == adapters;
        if all_started && counters.handled() == sent && counters.emitted() == read {
            return;
        }
        assert!(
            started.elapsed() < SETTLE_LIMIT,
            "demo did not settle: sent {sent}, handled {}, emitted {}, read {read}",
            counters.handled(),
            counters.emitted()
        );
        runtime.block_on(async {
            let _ = tokio::time::timeout(SETTLE_POLL, signal.changed()).await;
        });
    }
}

/// The screen of a built scenario as text: the status line, the center
/// view, the rows, the thread, the older state, and the error. Two builds of
/// one scenario give the same text.
#[must_use]
pub fn summary(core: &Core) -> String {
    use std::fmt::Write as _;

    let view = core.view();
    let mut text = String::new();
    let _ = writeln!(text, "status: {}", view.status_line());
    let _ = writeln!(
        text,
        "screen: {:?} auth: {:?}",
        view.center_view(),
        view.auth
    );
    for row in view.visible_conversations() {
        let mark = if view.pane.conversation.as_deref() == Some(row.id.as_str()) {
            '>'
        } else {
            ' '
        };
        let _ = writeln!(
            text,
            "{mark} {} | {} | {}",
            row.title, row.preview, row.unread
        );
    }
    for message in view.selected_messages() {
        let _ = writeln!(
            text,
            "    {} {}: {} [{:?}]",
            message.sent_at,
            view.sender_name(message),
            message.body,
            message.delivery
        );
    }
    let _ = writeln!(text, "older: {:?}", view.older_state());
    if let Some(error) = &view.error {
        let _ = writeln!(
            text,
            "error: {} | {} | {}",
            error.happened, error.why, error.next
        );
    }
    text
}

fn caps(protocol: ProtocolId) -> ProtocolCapabilities {
    thinwire_protocol::catalog()
        .into_iter()
        .find(|caps| caps.id == protocol)
        .expect("every protocol is in the catalog")
}

fn select(id: &str) -> Intent {
    Intent::SelectConversation { id: id.into() }
}

fn older(id: &str) -> Intent {
    Intent::LoadOlderMessages {
        protocol: ProtocolId::Telegram,
        conversation_id: id.into(),
        topic: None,
    }
}

fn send(id: &str, text: &str) -> [Intent; 3] {
    [
        select(id),
        Intent::SetDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: id.into(),
            topic: None,
            text: SecretText::new(text),
        },
        Intent::SendDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: id.into(),
            topic: None,
        },
    ]
}

fn field(field: AuthField, value: &str) -> Intent {
    Intent::Telegram(TelegramIntent::SetField(field, SecretText::new(value)))
}

fn login_steps(scenario: Scenario) -> Vec<Intent> {
    let submit = || Intent::Telegram(TelegramIntent::Submit);
    let mut intents = vec![Intent::Telegram(TelegramIntent::AddAccount)];
    if scenario == Scenario::LoginPhone {
        return intents;
    }
    intents.extend([field(AuthField::Phone, "+1 555 0100"), submit()]);
    if scenario == Scenario::LoginCode {
        return intents;
    }
    intents.extend([field(AuthField::Code, "12345"), submit()]);
    intents
}

/// Telegram signed in, with these rows and the demo histories.
fn telegram_linked(rows: Vec<Conversation>) -> DemoScript {
    let mut script = DemoScript::linked(caps(ProtocolId::Telegram), rows, NOW);
    // Telegram reaches its inbox through the login phase Ready.
    script.start.insert(
        0,
        AdapterEvent::TelegramAuth {
            phase: TelegramAuthPhase::Ready,
        },
    );
    script.page = PAGE;
    script
        .history
        .insert(ADA.into(), two_person_chat(ADA, LONG_CHAT_MESSAGES));
    script.history.insert(BOOK_CLUB.into(), group_chat());
    script.history.insert(MILO.into(), two_person_chat(MILO, 6));
    script.history.insert(NORA.into(), two_person_chat(NORA, 3));
    // The people of the group, for the name completion after "@".
    script.start.push(AdapterEvent::ChatMembers {
        protocol: ProtocolId::Telegram,
        conversation_id: BOOK_CLUB.into(),
        members: book_club_members(),
    });
    script
}

/// The other people of the book club. Nora has no username.
fn book_club_members() -> Vec<thinwire_protocol::ChatMember> {
    [
        ("Ada Park", Some("ada_park")),
        ("Milo Chen", Some("milo")),
        ("Nora Silva", None),
        ("Noel Brandt", Some("noel_b")),
        ("Quiz Bot", Some("book_quiz_bot")),
    ]
    .into_iter()
    .map(|(name, handle)| thinwire_protocol::ChatMember {
        name: name.to_owned(),
        handle: handle.map(str::to_owned),
    })
    .collect()
}

fn telegram_unlinked() -> DemoScript {
    DemoScript::unlinked(caps(ProtocolId::Telegram), NOW)
}

/// Telegram with no account, and answers for each login step. With
/// `wrong_code`, the code step is refused.
fn telegram_login(wrong_code: bool) -> DemoScript {
    let mut script = telegram_unlinked();
    let code = if wrong_code {
        DemoLogin::Reject(TelegramAuthError::CodeInvalid)
    } else {
        DemoLogin::Phase(TelegramAuthPhase::NeedTwoFactor)
    };
    script.login = vec![
        (
            TelegramAuthStep::ApiCredentials,
            DemoLogin::Phase(TelegramAuthPhase::NeedPhone),
        ),
        (
            TelegramAuthStep::Phone,
            DemoLogin::Phase(TelegramAuthPhase::NeedCode),
        ),
        (TelegramAuthStep::Code, code),
    ];
    script
}

fn slack_linked() -> DemoScript {
    let rows = vec![
        row(
            ProtocolId::Slack,
            SLACK_GENERAL,
            "#general",
            "Lunch at 12?",
            2,
            true,
        ),
        row(
            ProtocolId::Slack,
            SLACK_DESIGN,
            "#design",
            "New icons are up.",
            1,
            true,
        ),
    ];
    let mut script = DemoScript::linked(caps(ProtocolId::Slack), rows, NOW);
    script
        .history
        .insert(SLACK_GENERAL.into(), two_person_chat(SLACK_GENERAL, 4));
    script
}

fn inbox_rows() -> Vec<Conversation> {
    let mut rows = vec![
        row(
            ProtocolId::Telegram,
            ADA,
            "Ada Park",
            "Let's leave at 8.",
            4,
            false,
        ),
        row(
            ProtocolId::Telegram,
            BOOK_CLUB,
            "Book club",
            "Nora: Chapter 5 next.",
            3,
            true,
        ),
        row(ProtocolId::Telegram, MILO, "Milo Chen", "Sure.", 2, false),
        row(
            ProtocolId::Telegram,
            NORA,
            "Nora Silva",
            "Thanks!",
            1,
            false,
        ),
    ];
    // Ada is the open chat in the long-chat scenes: initials, selected.
    // Milo carries a still photo. Book club and Nora stay initials.
    for row in &mut rows {
        row.avatar.accent = match row.id.as_str() {
            ADA => 2,
            BOOK_CLUB => 3,
            MILO => 1,
            NORA => 6,
            _ => 0,
        };
        if row.id == MILO {
            row.avatar.file_id = Some(42);
            row.avatar.bytes = Some(ImageBytes::new(AVATAR_PNG.to_vec()));
        }
    }
    rows
}

/// The inbox with unread counts on two muted chats: Milo (muted in thinwire
/// by the scenario) and Nora (muted in Telegram).
fn muted_rows() -> Vec<Conversation> {
    inbox_rows()
        .into_iter()
        .map(|row| match row.id.as_str() {
            MILO => Conversation { unread: 5, ..row },
            NORA => Conversation {
                unread: 1,
                muted: true,
                ..row
            },
            _ => row,
        })
        .collect()
}

fn forum_script() -> DemoScript {
    let mut camp = row(
        ProtocolId::Telegram,
        CAMP,
        "Camp forum",
        "Meet at the ridge.",
        4,
        true,
    );
    camp.has_topics = true;
    let mut script = telegram_linked(vec![camp]);
    script.start.extend([
        forum_topic(1, "General", 1, NOW - 5 * HOUR, true, false),
        forum_topic(2, "Trail", 2, NOW - HOUR, false, false),
        forum_topic(3, "Food", 4, NOW - 2 * HOUR, false, false),
        forum_topic(4, "Archive", 0, NOW - 6 * HOUR, false, true),
    ]);
    script.history.insert(CAMP.into(), forum_messages());
    script
}

fn forum_topic(
    id: i64,
    name: &str,
    unread: u32,
    last_at: i64,
    general: bool,
    closed: bool,
) -> AdapterEvent {
    AdapterEvent::TopicUpsert {
        topic: ChatTopic {
            protocol: ProtocolId::Telegram,
            conversation_id: CAMP.into(),
            topic: MessageTopic::Forum(id),
            name: name.into(),
            unread,
            last_at,
            general,
            hidden: false,
            closed,
            muted: false,
        },
    }
}

fn forum_messages() -> Vec<ChatMessage> {
    let mut welcome = message(CAMP, 1, "Ada", "Welcome to camp.", NOW - 5 * HOUR);
    welcome.topic = Some(MessageTopic::Forum(1));
    let mut meet = message(CAMP, 2, "Ada", "Meet at the ridge.", NOW - HOUR);
    meet.topic = Some(MessageTopic::Forum(2));
    let mut map = message(CAMP, 3, "You", "I will bring the map.", NOW - HOUR + MINUTE);
    map.topic = Some(MessageTopic::Forum(2));
    let mut packed = message(CAMP, 4, "Ada", "The box is packed.", NOW - 6 * HOUR);
    packed.topic = Some(MessageTopic::Forum(4));
    vec![welcome, meet, map, packed]
}

fn row(
    protocol: ProtocolId,
    id: &str,
    title: &str,
    preview: &str,
    order: i64,
    is_group: bool,
) -> Conversation {
    Conversation {
        protocol,
        id: id.into(),
        title: title.into(),
        participant: title.into(),
        preview: preview.into(),
        unread: u32::from(order == 3) * 2,
        order,
        last_at: NOW - (4 - order) * HOUR,
        is_group,
        writable: true,
        muted: false,
        placeholder: false,
        has_topics: false,
        avatar: Default::default(),
        mentions_notify: false,
    }
}

fn message(chat: &str, index: usize, sender: &str, body: &str, sent_at: i64) -> ChatMessage {
    let protocol = if chat.starts_with("slack:") {
        ProtocolId::Slack
    } else {
        ProtocolId::Telegram
    };
    ChatMessage {
        protocol,
        conversation_id: chat.into(),
        id: format!("{chat}:{index}"),
        body: body.into(),
        outbound: sender == "You",
        delivery: Delivery::Sent,
        sent_at,
        arrival: thinwire_protocol::Arrival::History,
        topic: None,
        links: Vec::new(),
        photo: None,
        audio: None,
        video: None,
        file: None,
        reactions: Vec::new(),
        reply_quote: None,
        reply_to: None,
        edited: false,
        keyboard: None,
        link_preview: None,
        // The id is the name, except for people of `DemoScript::people`.
        sender_id: (sender != "You").then(|| UserId::new(sender)),
        mentions_me: false,
    }
}

const AVATAR_PNG: &[u8] = include_bytes!("../assets/avatar-milo.png");
const TALL_PNG: &[u8] = include_bytes!("../assets/photo-tall.png");
const WIDE_PNG: &[u8] = include_bytes!("../assets/photo-wide.png");
const MINI_PNG: &[u8] = include_bytes!("../assets/photo-mini.png");

enum PhotoKind {
    Tall,
    Wide,
    Spoiler,
    Failed,
}

fn set_ada_preview(script: &mut DemoScript, preview: &str) {
    for event in &mut script.start {
        if let AdapterEvent::ConversationUpsert { conversation } = event
            && conversation.id == ADA
        {
            conversation.preview = preview.to_owned();
        }
    }
}

/// A text message with a link to `url`, and the card of that link.
fn link_message(
    index: usize,
    sender: &str,
    text: &str,
    url: &str,
    card: thinwire_protocol::LinkPreview,
    sent_at: i64,
) -> ChatMessage {
    let body = format!("{text} {url}");
    let mut row = message(ADA, index, sender, &body, sent_at);
    row.links
        .push(MessageLink::web(body.len() - url.len(), body.len(), url));
    row.link_preview = Some(card);
    row
}

/// The picture of a card, from bytes in memory, shown at `width` × `height`.
fn card_photo(bytes: &[u8], width: u32, height: u32) -> MessagePhoto {
    MessagePhoto {
        width,
        height,
        mini: None,
        sizes: vec![PhotoSize {
            width,
            height,
            file_id: None,
            path: None,
            bytes: Some(ImageBytes::new(bytes.to_vec())),
        }],
        has_spoiler: false,
        is_secret: false,
        failed: false,
    }
}

/// A WhatsApp account with one chat and its call: it rings, or it runs.
fn calls_demo(running: bool) -> DemoScript {
    const CHAT: &str = "whatsapp:demo-noor";
    let chat = row(
        ProtocolId::WhatsApp,
        CHAT,
        "Noor Haddad",
        "Can I call you?",
        2,
        false,
    );
    let mut script = DemoScript::linked(caps(ProtocolId::WhatsApp), vec![chat], NOW);
    let phases: &[CallPhase] = if running {
        &[CallPhase::Calling, CallPhase::Connecting, CallPhase::Active]
    } else {
        &[CallPhase::Ringing]
    };
    script.start.extend(call_events(
        ProtocolId::WhatsApp,
        (CHAT, "Noor Haddad"),
        phases,
        true,
    ));
    script
}

/// The states of one call with the person of a chat (its id and name).
fn call_events(
    protocol: ProtocolId,
    (chat, title): (&str, &str),
    phases: &[CallPhase],
    video: bool,
) -> Vec<AdapterEvent> {
    let state = |&phase: &CallPhase| {
        let camera = video && phase == CallPhase::Active;
        AdapterEvent::Call {
            protocol,
            update: CallUpdate {
                call: 1,
                conversation_id: chat.into(),
                title: title.into(),
                outbound: phases.first() != Some(&CallPhase::Ringing),
                video,
                phase,
                muted: false,
                camera,
                peer_muted: false,
                peer_camera: camera,
                video_asked: false,
                rings: false,
            },
        }
    };
    phases.iter().map(state).collect()
}

/// The thread of [`Scenario::LinkPreview`]. The names and the pages are
/// invented.
fn link_preview_chat() -> Vec<ChatMessage> {
    let reel = "https://www.example.com/share/r/7Rk2Lq/";
    let article = "https://news.example.org/trails/autumn-camping";
    let docs = "https://docs.example.net/stove/valve";
    vec![
        link_message(
            0,
            "Ada",
            "The valve part:",
            docs,
            thinwire_protocol::LinkPreview {
                url: docs.into(),
                site_name: "Stove Docs".into(),
                title: "Replace the valve of a camp stove".into(),
                description: "Five steps and one spare part.".into(),
                photo: Some(card_photo(AVATAR_PNG, 160, 160)),
                is_video: false,
            },
            NOW - 2 * HOUR,
        ),
        link_message(
            1,
            "You",
            "Good list for Saturday:",
            article,
            thinwire_protocol::LinkPreview {
                url: article.into(),
                site_name: "Trail News".into(),
                title: "Ten quiet places to camp this autumn".into(),
                description: concat!(
                    "Lakes, forests, and hills with few people, cold nights, ",
                    "and good water. Each place has a map and the nearest shop."
                )
                .into(),
                photo: Some(card_photo(WIDE_PNG, 720, 288)),
                is_video: false,
            },
            NOW - HOUR,
        ),
        link_message(
            2,
            "Ada",
            "This one made me laugh 😂",
            reel,
            thinwire_protocol::LinkPreview {
                url: reel.into(),
                site_name: "Example Video".into(),
                title: "1.1M views • 26K likes | Reel by Grandpa's Jokes".into(),
                description: String::new(),
                photo: Some(card_photo(TALL_PNG, 432, 1080)),
                is_video: true,
            },
            NOW - 10 * MINUTE,
        ),
    ]
}

fn photo_chat(photo: ChatMessage) -> Vec<ChatMessage> {
    vec![
        message(ADA, 0, "Ada", "The trail photos are in.", NOW - 2 * HOUR),
        message(ADA, 1, "You", "Send one.", NOW - HOUR),
        photo,
    ]
}

fn photo_message(kind: PhotoKind) -> ChatMessage {
    let (body, width, height, bytes, mini, spoiler, failed) = match kind {
        PhotoKind::Tall => (
            "Map: https://example.com/trail",
            144,
            360,
            Some(TALL_PNG),
            None,
            false,
            false,
        ),
        PhotoKind::Wide => ("Hello", 360, 144, Some(WIDE_PNG), None, false, false),
        PhotoKind::Spoiler => ("", 280, 280, None, Some(MINI_PNG), true, false),
        PhotoKind::Failed => ("Hello", 360, 144, None, None, false, true),
    };
    let mut row = message(ADA, 2, "Ada", body, NOW - 10 * MINUTE);
    if let Some(start) = body.find("https://") {
        row.links.push(MessageLink::web(
            start,
            body.len(),
            "https://example.com/trail",
        ));
    }
    row.photo = Some(MessagePhoto {
        width,
        height,
        mini: mini.map(|bytes| ImageBytes::new(bytes.to_vec())),
        sizes: vec![PhotoSize {
            width,
            height,
            file_id: Some(1),
            path: None,
            bytes: bytes.map(|bytes| ImageBytes::new(bytes.to_vec())),
        }],
        has_spoiler: spoiler,
        is_secret: false,
        failed,
    });
    row
}

/// A chat of two people, oldest first, 20 minutes apart, ending one hour
/// before [`NOW`]. Long chats cross several days.
fn two_person_chat(chat: &str, count: usize) -> Vec<ChatMessage> {
    let other = chat.rsplit('-').next().unwrap_or("demo");
    let other = format!("{}{}", other[..1].to_uppercase(), &other[1..]);
    (0..count)
        .map(|index| {
            let sender = if index % 3 == 1 {
                "You"
            } else {
                other.as_str()
            };
            let back = i64::try_from(count - index).unwrap_or_default() * 20 * MINUTE;
            message(
                chat,
                index,
                sender,
                LINES[index % LINES.len()],
                NOW - HOUR - back,
            )
        })
        .collect()
}

const LONG_NAME: &str =
    "Bartholomew Montgomery from the book shop at the corner of the old town square";

/// A group chat with a saved person, a person who is not saved and has the
/// same name, one with a long name, and one with no name. The people and the
/// numbers are invented.
fn unsaved_senders_chat() -> Vec<ChatMessage> {
    let lines = [
        ("nora", "Welcome, everyone!", -3 * HOUR),
        ("nora-2", "Thanks!", -2 * HOUR),
        (
            "nora-2",
            "I bring the second book on Thursday.",
            -2 * HOUR + MINUTE,
        ),
        (
            "long",
            "Which edition do you read? I have two copies left in the shop.",
            -HOUR,
        ),
        ("number", "The blue one.", -30 * MINUTE),
    ];
    lines
        .iter()
        .enumerate()
        .map(|(index, (id, body, offset))| message(BOOK_CLUB, index, id, body, NOW + offset))
        .collect()
}

/// The people of [`unsaved_senders_chat`]. Two are not in the address book.
fn unsaved_senders() -> Vec<thinwire_protocol::User> {
    [
        ("nora", "Nora", None, None),
        ("nora-2", "Nora", Some("+1 212-555-0142"), Some(AVATAR_PNG)),
        ("long", LONG_NAME, Some("+44 1632 960983"), None),
        ("number", "+1 212-555-0177", None, None),
    ]
    .into_iter()
    .map(|(id, name, phone, picture)| {
        let mut user = thinwire_protocol::User::named(UserId::new(id), name);
        user.unsaved = phone.is_some();
        user.phone = phone.map(str::to_owned);
        user.avatar.bytes = picture.map(|png| thinwire_protocol::ImageBytes::new(png.to_vec()));
        user
    })
    .collect()
}

/// A group chat over two days, so a day break shows.
fn group_chat() -> Vec<ChatMessage> {
    let lines = [
        ("Nora", "Who has read chapter 4?", -DAY - 3 * HOUR),
        ("Milo", "Me, last night.", -DAY - 2 * HOUR),
        ("Ada", "Halfway through.", -DAY - 2 * HOUR + 5 * MINUTE),
        ("You", "Done. The ending surprised me.", -DAY - HOUR),
        ("Nora", "Same here!", -3 * HOUR),
        ("Milo", "Shall we meet on Thursday?", -2 * HOUR),
        ("Ada", "Thursday works.", -2 * HOUR + 2 * MINUTE),
        ("Nora", "Chapter 5 next.", -HOUR),
    ];
    lines
        .iter()
        .enumerate()
        .map(|(index, (sender, body, offset))| {
            message(BOOK_CLUB, index, sender, body, NOW + offset)
        })
        .collect()
}

/// Telegram for the showcase: the inbox with unread counts, and the book
/// club thread with every kind of row.
fn showcase_telegram() -> DemoScript {
    let rows = inbox_rows()
        .into_iter()
        .map(|row| match row.id.as_str() {
            ADA => Conversation { unread: 3, ..row },
            MILO => Conversation {
                unread: 5,
                preview: "Photo".into(),
                ..row
            },
            BOOK_CLUB => Conversation {
                preview: "Nora: Can you book a table?".into(),
                ..row
            },
            _ => row,
        })
        .collect();
    let mut script = telegram_linked(rows);
    script.history.insert(BOOK_CLUB.into(), showcase_thread());
    // The line under the name of a chat.
    for (chat, status) in [
        (BOOK_CLUB, thinwire_protocol::ChatStatus::Members(6)),
        (ADA, thinwire_protocol::ChatStatus::Online),
    ] {
        script.start.push(AdapterEvent::ChatStatus {
            protocol: ProtocolId::Telegram,
            conversation_id: chat.into(),
            status: Some(status),
        });
    }
    script
}

/// One linked account with one or two rows for each other protocol, so the
/// rail shows every protocol with an unread count.
fn showcase_others() -> Vec<DemoScript> {
    let unread = |mut row: Conversation, count: u32| {
        row.unread = count;
        row
    };
    let script = |protocol: ProtocolId, rows: Vec<Conversation>| {
        DemoScript::linked(caps(protocol), rows, NOW)
    };
    vec![
        script(
            ProtocolId::WhatsApp,
            vec![unread(
                row(
                    ProtocolId::WhatsApp,
                    "whatsapp:demo-family",
                    "Family",
                    "Dinner on Sunday?",
                    2,
                    true,
                ),
                4,
            )],
        ),
        script(
            ProtocolId::Discord,
            vec![unread(
                row(
                    ProtocolId::Discord,
                    "discord:demo-builds",
                    "#builds",
                    "Nightly is green.",
                    1,
                    true,
                ),
                1,
            )],
        ),
        script(
            ProtocolId::Slack,
            vec![unread(
                row(
                    ProtocolId::Slack,
                    SLACK_GENERAL,
                    "#general",
                    "Lunch at 12?",
                    1,
                    true,
                ),
                2,
            )],
        ),
        script(
            ProtocolId::Signal,
            vec![unread(
                row(
                    ProtocolId::Signal,
                    "signal:demo-sam",
                    "Sam Ortiz",
                    "See you there.",
                    1,
                    false,
                ),
                1,
            )],
        ),
    ]
}

/// The book club thread of the showcase, oldest first, over two days.
fn showcase_thread() -> Vec<ChatMessage> {
    let question = message(
        BOOK_CLUB,
        0,
        "Nora",
        "Who has read chapter 4?",
        NOW - DAY - 3 * HOUR,
    );
    let mut photo = message(
        BOOK_CLUB,
        1,
        "Ada",
        "Our corner for Thursday",
        NOW - DAY - 2 * HOUR,
    );
    photo.photo = Some(MessagePhoto {
        width: 300,
        height: 120,
        mini: None,
        sizes: vec![PhotoSize {
            width: 300,
            height: 120,
            file_id: Some(2),
            path: None,
            bytes: Some(ImageBytes::new(WIDE_PNG.to_vec())),
        }],
        has_spoiler: false,
        is_secret: false,
        failed: false,
    });
    let mut answer = message(
        BOOK_CLUB,
        2,
        "You",
        "Done. The ending surprised me.",
        NOW - 3 * HOUR,
    );
    answer.reply_to = Some(question.id.clone());
    answer.reactions = vec![Reaction {
        emoji: "❤".into(),
        count: 3,
        mine: false,
        names: vec!["Ada".into(), "Milo".into(), "Nora".into()],
    }];
    let mut voice = message(BOOK_CLUB, 3, "Milo", "", NOW - 2 * HOUR);
    voice.audio = MessageAudio::new(42, 3, None);
    let body = "@Ada can you book a table? Menu: https://example.com/cafe";
    let mut ask = message(BOOK_CLUB, 4, "Nora", body, NOW - HOUR);
    ask.links = vec![
        MessageLink::mention(0, "@Ada".len(), Some(ADA.into())),
        MessageLink::web(
            body.find("https://").unwrap_or(0),
            body.len(),
            "https://example.com/cafe",
        ),
    ];
    ask.reactions = vec![Reaction {
        emoji: "👍".into(),
        count: 2,
        mine: true,
        names: vec!["Ada".into()],
    }];
    vec![question, photo, answer, voice, ask]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SplitSide;
    use crate::mutes::ChatMute;
    use crate::state::{AuthScreen, OlderState};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime")
    }

    #[test]
    fn every_scenario_has_a_unique_name() {
        let mut names: Vec<&str> = Scenario::ALL
            .iter()
            .map(|scenario| scenario.name())
            .collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Scenario::ALL.len());
        for scenario in Scenario::ALL {
            assert_eq!(Scenario::from_name(scenario.name()), Some(scenario));
        }
    }

    /// PR #122 review: every catalog protocol has a demo adapter, so a
    /// frontend that waits for all adapters to stop does not time out.
    #[test]
    fn a_demo_core_stops_every_adapter() {
        let runtime = runtime();
        for scenario in [Scenario::Welcome, Scenario::SeveralProtocols] {
            let mut core = scenario.build(runtime.handle());
            assert!(
                core.block_until_stopped(Duration::from_secs(2)),
                "{}: every adapter stops",
                scenario.name()
            );
        }
    }

    /// #120 qa: a scenario gives the same screen on each build.
    #[test]
    fn a_scenario_builds_the_same_screen_twice() {
        let runtime = runtime();
        for scenario in Scenario::ALL {
            let first = summary(&scenario.build(runtime.handle()));
            let second = summary(&scenario.build(runtime.handle()));
            assert_eq!(first, second, "{}", scenario.name());
        }
    }

    /// The view clock of a demo core is fixed at the scenario's now.
    #[test]
    fn a_demo_core_has_a_fixed_clock() {
        let runtime = runtime();
        let core = Scenario::LongChat.build(runtime.handle());
        assert_eq!(core.view().now(), Clock::fixed_utc(NOW).now());
    }

    fn draft(protocol: ProtocolId, chat: &str, text: &str) -> Intent {
        Intent::SetDraft {
            protocol,
            conversation_id: chat.into(),
            topic: None,
            text: crate::SecretText::new(text),
        }
    }

    /// The focus moves between the panes. Each pane keeps its account, its
    /// chat, its search, and the draft of its thread.
    #[test]
    fn each_pane_of_the_split_keeps_its_chat_and_its_draft() {
        let runtime = runtime();
        let mut core = Scenario::SplitView.build(runtime.handle());
        core.dispatch(draft(ProtocolId::Slack, SLACK_GENERAL, "to slack"));
        core.dispatch(Intent::SetSearch(crate::SecretText::new("gen")));

        core.dispatch(Intent::FocusOtherPane);
        let view = core.view();
        assert_eq!(view.split(), Some(SplitSide::Left));
        assert_eq!(view.pane.protocol, ProtocolId::Telegram);
        assert_eq!(view.pane.conversation.as_deref(), Some(ADA));
        assert_eq!(view.pane.compose, "");
        assert_eq!(view.pane.search, "");
        assert_eq!(
            view.split_other_chat(),
            Some((ProtocolId::Slack, SLACK_GENERAL, None))
        );
        core.dispatch(draft(ProtocolId::Telegram, ADA, "to ada"));

        core.dispatch(Intent::FocusOtherPane);
        let view = core.view();
        assert_eq!(view.split(), Some(SplitSide::Right));
        assert_eq!(view.pane.protocol, ProtocolId::Slack);
        assert_eq!(view.pane.conversation.as_deref(), Some(SLACK_GENERAL));
        assert_eq!(view.pane.compose, "to slack");
        assert_eq!(view.pane.search, "gen");
    }

    /// A focus change keeps the edit of each pane, and the other pane
    /// draws its edit.
    #[test]
    fn a_focus_change_keeps_the_edit_of_each_pane() {
        let runtime = runtime();
        let mut core = Scenario::SplitView.build(runtime.handle());
        core.dispatch(Intent::FocusOtherPane);
        core.dispatch(draft(ProtocolId::Telegram, ADA, "to ada"));
        let own = core
            .view()
            .selected_messages()
            .iter()
            .find(|row| crate::state::can_edit(row))
            .map(|row| (row.id.clone(), row.body.clone()))
            .expect("the demo thread has an own text message");
        core.dispatch(Intent::EditMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: ADA.into(),
            message_id: own.0.clone(),
        });
        assert_eq!(core.view().pane.compose, own.1);

        core.dispatch(Intent::FocusOtherPane);
        let view = core.view();
        assert_eq!(view.pane.protocol, ProtocolId::Slack);
        assert!(view.edit_target().is_none());
        assert_eq!(view.pane.compose, "");
        // The other pane draws its edit, not the draft of its thread.
        let seen = core.with_other_pane(|view| {
            (
                view.pane.compose.clone(),
                view.edit_target().map(|row| row.id.clone()),
            )
        });
        assert_eq!(seen, Some((own.1.clone(), Some(own.0.clone()))));

        core.dispatch(Intent::FocusOtherPane);
        let view = core.view();
        assert_eq!(
            view.edit_target().map(|row| row.id.as_str()),
            Some(own.0.as_str())
        );
        assert_eq!(view.pane.compose, own.1);
        core.dispatch(Intent::CancelEdit);
        assert_eq!(core.view().pane.compose, "to ada");
    }

    /// A draw of the other pane sees its chat and its draft, and changes
    /// nothing.
    #[test]
    fn a_look_at_the_other_pane_changes_nothing() {
        let runtime = runtime();
        let mut core = Scenario::SplitView.build(runtime.handle());
        core.dispatch(Intent::FocusOtherPane);
        core.dispatch(draft(ProtocolId::Telegram, ADA, "to ada"));
        core.dispatch(Intent::FocusOtherPane);
        core.dispatch(draft(ProtocolId::Slack, SLACK_GENERAL, "to slack"));
        let before = summary(&core);

        let seen = core.with_other_pane(|view| {
            (
                view.pane.protocol,
                view.pane.conversation.clone(),
                view.pane.compose.clone(),
                view.selected_messages().len(),
            )
        });
        assert_eq!(
            seen,
            Some((
                ProtocolId::Telegram,
                Some(ADA.into()),
                "to ada".into(),
                PAGE
            ))
        );
        assert_eq!(summary(&core), before);
        let view = core.view();
        assert_eq!(view.pane.protocol, ProtocolId::Slack);
        assert_eq!(view.pane.compose, "to slack");
        assert_eq!(view.split(), Some(SplitSide::Right));
    }

    /// Close keeps the pane with the focus. With no split, the other pane
    /// does not draw and the focus intent does nothing.
    #[test]
    fn a_closed_split_is_one_pane() {
        let runtime = runtime();
        let mut core = Scenario::SplitView.build(runtime.handle());
        core.dispatch(Intent::CloseSplit);
        assert_eq!(core.view().split(), None);
        assert_eq!(core.view().pane.protocol, ProtocolId::Slack);
        assert_eq!(core.with_other_pane(|_| ()), None);
        core.dispatch(Intent::FocusOtherPane);
        assert_eq!(core.view().pane.protocol, ProtocolId::Slack);
    }

    /// With the split open, "Open in split" of another account changes
    /// the pane with the focus. The other pane stays.
    #[test]
    fn a_second_open_changes_the_pane_with_the_focus() {
        let runtime = runtime();
        let mut core = Scenario::SplitView.build(runtime.handle());
        core.dispatch(Intent::OpenSplit(ProtocolId::Telegram));
        let view = core.view();
        assert_eq!(view.split(), Some(SplitSide::Right));
        assert_eq!(view.pane.protocol, ProtocolId::Telegram);
        assert_eq!(view.split_other_protocol(), Some(ProtocolId::Telegram));
    }

    /// The demo answers a search of message text from its histories, and a
    /// click on a found message opens its chat at that message.
    #[test]
    fn the_demo_finds_messages_by_their_text() {
        let runtime = runtime();
        let mut core = Scenario::LongChat.build(runtime.handle());
        core.dispatch(Intent::SetSearch(crate::SecretText::new("Chapter")));
        let found = |core: &Core| match core.view().message_search() {
            crate::MessageSearchView::Found(hits) => hits
                .iter()
                .map(|hit| {
                    (
                        hit.chat.id.clone(),
                        hit.message.message_id.clone(),
                        hit.snippet.clone(),
                    )
                })
                .collect(),
            _ => Vec::new(),
        };
        let started = std::time::Instant::now();
        while found(&core).is_empty() {
            assert!(started.elapsed() < SETTLE_LIMIT, "no search answer");
            std::thread::sleep(SETTLE_POLL);
            core.pump();
        }
        let hits = found(&core);
        let texts: Vec<&str> = hits.iter().map(|(_, _, text)| text.as_str()).collect();
        assert_eq!(texts, ["Chapter 5 next.", "Who has read chapter 4?"]);
        assert!(hits.iter().all(|(chat, _, _)| chat == BOOK_CLUB));
        // The older message: the chat opens and the thread scrolls to it.
        let (chat, message_id, _) = hits[1].clone();
        assert_eq!(core.view().pane.conversation.as_deref(), Some(ADA));
        core.dispatch(Intent::OpenFoundMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: chat,
            topic: None,
            message_id: message_id.clone(),
        });
        let started = std::time::Instant::now();
        while core.view().wants_scroll_to_message() != Some(message_id.as_str()) {
            assert!(started.elapsed() < SETTLE_LIMIT, "no jump to the message");
            std::thread::sleep(SETTLE_POLL);
            core.pump();
        }
        assert_eq!(core.view().pane.conversation.as_deref(), Some(BOOK_CLUB));
    }

    /// Each scenario reaches its screen. One runtime serves all of them.
    #[test]
    fn every_scenario_reaches_its_screen() {
        let runtime = runtime();
        for scenario in Scenario::ALL {
            let core = scenario.build(runtime.handle());
            let view = core.view();
            let name = scenario.name();
            match scenario {
                Scenario::Welcome => {
                    assert!(view.welcome(), "{name}");
                    assert!(!view.telegram_ready(), "{name}");
                    assert!(view.visible_conversations().is_empty(), "{name}");
                }
                Scenario::KeychainTryAgain => {
                    assert!(view.secrets.read_failed(), "{name}");
                }
                Scenario::EmptyInbox => {
                    assert!(view.telegram_ready(), "{name}");
                    assert!(view.visible_conversations().is_empty(), "{name}");
                }
                Scenario::LongChat | Scenario::SeveralProtocols => {
                    assert_eq!(view.selected_messages().len(), PAGE, "{name}");
                }
                Scenario::CollapsedRail => {
                    assert_eq!(view.selected_messages().len(), PAGE, "{name}");
                    assert!(view.rail_collapsed(), "{name}");
                }
                Scenario::SplitView => {
                    assert_eq!(view.split(), Some(SplitSide::Right), "{name}");
                    assert_eq!(view.pane.protocol, ProtocolId::Slack, "{name}");
                    assert_eq!(
                        view.split_other_chat(),
                        Some((ProtocolId::Telegram, ADA, None)),
                        "{name}"
                    );
                }
                Scenario::LongChatLoadingOlder => {
                    assert_eq!(view.older_state(), OlderState::Loading, "{name}");
                }
                Scenario::LongChatStartOfChat => {
                    assert_eq!(view.older_state(), OlderState::StartOfChat, "{name}");
                    assert_eq!(
                        view.selected_messages().len(),
                        SHORT_HISTORY_MESSAGES,
                        "{name}"
                    );
                }
                Scenario::GroupChat => {
                    assert_eq!(view.selected_messages().len(), 8, "{name}");
                    assert_eq!(
                        view.chat_members(ProtocolId::Telegram, BOOK_CLUB).len(),
                        5,
                        "{name}"
                    );
                    assert!(!view.person_colors(), "{name}");
                }
                Scenario::PersonColors => {
                    assert_eq!(view.selected_messages().len(), 8, "{name}");
                    assert!(view.person_colors(), "{name}");
                }
                Scenario::IncomingCall | Scenario::VideoCall | Scenario::VoiceCall => {
                    let call = view.call().expect("a call");
                    let running = scenario != Scenario::IncomingCall;
                    assert_eq!(call.kind.voice_only, scenario == Scenario::VoiceCall);
                    assert_eq!(call.has_media(), running, "{name}");
                    assert_eq!(call.since.is_some(), running, "{name}");
                    assert!(!view.can_call(call.protocol, &call.update.conversation_id));
                }
                Scenario::UnsavedSenders => {
                    let messages = view.selected_messages();
                    assert_eq!(messages.len(), 5, "{name}");
                    let unsaved = messages
                        .iter()
                        .filter(|row| view.user(row).is_some_and(|user| user.unsaved));
                    assert_eq!(unsaved.count(), 3, "{name}");
                }
                Scenario::LinkPreview => {
                    let messages = view.selected_messages();
                    assert_eq!(messages.len(), 3, "{name}");
                    assert!(
                        messages.iter().all(|message| message
                            .link_preview
                            .as_ref()
                            .is_some_and(|card| card.photo.is_some())),
                        "{name}"
                    );
                    assert!(
                        messages[2]
                            .link_preview
                            .as_ref()
                            .is_some_and(|card| card.is_video),
                        "{name}"
                    );
                }
                Scenario::Showcase => {
                    let messages = view.selected_messages();
                    assert_eq!(messages.len(), 5, "{name}");
                    assert!(messages.iter().any(|row| row.reply_to.is_some()), "{name}");
                    assert!(messages.iter().any(|row| row.photo.is_some()), "{name}");
                    assert!(messages.iter().any(|row| row.audio.is_some()), "{name}");
                    assert!(
                        messages
                            .iter()
                            .any(|row| row.links.iter().any(MessageLink::is_mention)),
                        "{name}"
                    );
                    assert_eq!(
                        view.chat_mute(ProtocolId::Telegram, MILO),
                        ChatMute::Here,
                        "{name}"
                    );
                    for protocol in [
                        ProtocolId::WhatsApp,
                        ProtocolId::Discord,
                        ProtocolId::Signal,
                    ] {
                        assert!(view.shows_in_switcher(protocol), "{name}");
                    }
                }
                Scenario::AllChats => {
                    assert!(view.pane.all, "{name}");
                    assert_eq!(view.pane.conversation.as_deref(), Some(BOOK_CLUB));
                    let rows = view.visible_conversations();
                    for protocol in ProtocolId::ALL {
                        assert!(
                            rows.iter().any(|row| row.protocol == protocol),
                            "{name}: a chat of {protocol}"
                        );
                    }
                    assert!(
                        rows.windows(2)
                            .all(|pair| pair[0].last_at >= pair[1].last_at),
                        "{name}: newest first"
                    );
                }
                Scenario::FailedSend => {
                    let last = view.selected_messages().last().expect("rows");
                    assert_eq!(last.delivery, Delivery::Failed, "{name}");
                    assert!(view.error.is_some(), "{name}");
                }
                Scenario::PendingSend => {
                    let last = view.selected_messages().last().expect("rows");
                    assert_eq!(last.delivery, Delivery::Pending, "{name}");
                    assert!(!view.can_send(), "{name}: locked while it sends");
                }
                Scenario::LoginPhone => assert_eq!(view.auth, AuthScreen::TelegramPhone, "{name}"),
                Scenario::LoginCode => assert_eq!(view.auth, AuthScreen::TelegramCode, "{name}"),
                Scenario::Login2fa => assert_eq!(view.auth, AuthScreen::Telegram2fa, "{name}"),
                Scenario::LoginError => {
                    assert_eq!(view.auth, AuthScreen::TelegramCode, "{name}");
                    assert!(
                        view.error.is_some() || view.auth_rejection.is_some(),
                        "{name}"
                    );
                }
                Scenario::StatusError => {
                    assert!(view.status_line().contains("connection lost"), "{name}");
                }
                Scenario::StatusNotice => {
                    assert!(view.notice(ProtocolId::Telegram).is_some(), "{name}");
                }
                Scenario::MutedInbox | Scenario::MutedHere | Scenario::MutedByProtocol => {
                    let open = view.pane.conversation.as_deref().expect("open chat");
                    let expected = match scenario {
                        Scenario::MutedHere => ChatMute::Here,
                        Scenario::MutedByProtocol => ChatMute::Protocol,
                        _ => ChatMute::None,
                    };
                    assert_eq!(
                        view.chat_mute(ProtocolId::Telegram, open),
                        expected,
                        "{name}"
                    );
                    assert_eq!(
                        view.chat_mute(ProtocolId::Telegram, MILO),
                        ChatMute::Here,
                        "{name}"
                    );
                    assert_eq!(
                        view.chat_mute(ProtocolId::Telegram, NORA),
                        ChatMute::Protocol,
                        "{name}"
                    );
                }
                Scenario::ForumTopics | Scenario::OpenForumTopic | Scenario::ClosedTopic => {
                    assert!(
                        view.showing_topic_list() || view.open_topic().is_some(),
                        "{name}"
                    );
                    let rows = view.visible_conversations();
                    let row = rows.iter().find(|row| row.id == CAMP).expect("forum row");
                    match scenario {
                        Scenario::ForumTopics => {
                            assert!(view.showing_topic_list(), "{name}");
                            assert_eq!(view.selected_topics().len(), 4, "{name}");
                            assert_eq!(view.display_unread(row), 3, "{name}");
                            assert_eq!(view.selected_topics()[0].name, "General", "{name}");
                            assert_eq!(view.selected_topics()[1].name, "Trail", "{name}");
                        }
                        Scenario::OpenForumTopic => {
                            let topic = view.open_topic().expect("topic");
                            assert_eq!(topic.name, "Trail", "{name}");
                            assert_eq!(view.compose_hint(), "Message in Trail", "{name}");
                            assert!(!view.selected_messages().is_empty(), "{name}");
                            assert_eq!(view.display_unread(row), 1, "{name}");
                        }
                        Scenario::ClosedTopic => {
                            assert!(view.topic_closed(), "{name}");
                            assert!(!view.can_send(), "{name}");
                            assert_eq!(view.display_unread(row), 3, "{name}");
                        }
                        _ => {}
                    }
                }
                Scenario::PhotoTall
                | Scenario::PhotoWide
                | Scenario::PhotoSpoiler
                | Scenario::PhotoFailed => {
                    let messages = view.selected_messages();
                    let photo = messages
                        .last()
                        .and_then(|message| message.photo.as_ref())
                        .expect("photo");
                    match scenario {
                        Scenario::PhotoTall => {
                            assert!(!photo.failed, "{name}");
                            assert!(
                                photo.sizes.iter().any(|size| size.bytes.is_some()),
                                "{name}"
                            );
                            assert!(
                                messages
                                    .last()
                                    .is_some_and(|message| !message.links.is_empty()),
                                "{name}"
                            );
                        }
                        Scenario::PhotoWide => {
                            assert!(
                                photo.sizes.iter().any(|size| size.bytes.is_some()),
                                "{name}"
                            );
                        }
                        Scenario::PhotoSpoiler => {
                            assert!(photo.has_spoiler, "{name}");
                            assert!(photo.mini.is_some(), "{name}");
                            assert!(
                                photo.sizes.iter().all(|size| size.bytes.is_none()),
                                "{name}"
                            );
                        }
                        Scenario::PhotoFailed => {
                            assert!(photo.failed, "{name}");
                        }
                        _ => {}
                    }
                }
            }
            if scenario == Scenario::SeveralProtocols {
                assert!(view.shows_in_switcher(ProtocolId::Slack), "{name}");
            }
        }
    }

    /// An account whose adapter opens the sound devices hears the choice
    /// before each call. It never gets a video call, and a video call of
    /// another person rings as a voice call (ADR 0020).
    #[test]
    fn a_voice_only_account_gets_its_devices_and_no_video() {
        use thinwire_protocol::{AdapterCommand, CallSound};
        let runtime = runtime();
        let mut core = Scenario::VoiceCall.build(runtime.handle());
        let telegram = ProtocolId::Telegram;
        let devices = crate::CallDevices {
            speaker: Some("Headset".into()),
            ..Default::default()
        };
        let mut ringing = core.view().call().expect("a call").update.clone();
        let state = core.state_mut();
        state.end_call();
        state.take_commands();

        assert!(state.can_call(telegram, ADA));
        assert!(!state.can_video_call(telegram, ADA));
        state.send_call_sound(telegram, &devices);
        state.start_call(telegram, ADA, true);
        assert_eq!(
            state.take_commands(),
            [
                AdapterCommand::SetCallSound {
                    protocol: telegram,
                    sound: CallSound {
                        microphone: None,
                        speaker: Some("Headset".into()),
                    },
                },
                AdapterCommand::StartCall {
                    protocol: telegram,
                    conversation_id: ADA.into(),
                    video: false,
                },
            ]
        );

        ringing.call += 1;
        ringing.outbound = false;
        ringing.video = true;
        ringing.phase = CallPhase::Ringing;
        state.apply(AdapterEvent::Call {
            protocol: telegram,
            update: ringing,
        });
        assert!(!state.call().expect("it rings").update.video);

        // With the camera of the app, the same account has video calls.
        state.end_call();
        for row in &mut state.accounts {
            row.caps.voice_calls_only = false;
        }
        state.take_commands();
        assert!(state.can_video_call(telegram, ADA));
        state.start_call(telegram, ADA, true);
        assert_eq!(
            state.take_commands(),
            [AdapterCommand::StartCall {
                protocol: telegram,
                conversation_id: ADA.into(),
                video: true,
            }]
        );

        // The app opens the devices of a WhatsApp call by itself.
        state.send_call_sound(ProtocolId::WhatsApp, &devices);
        assert!(state.take_commands().is_empty());
    }

    /// A call that rings shows a desktop notification while the window has
    /// no focus. The end of the ringing takes it away.
    #[test]
    fn a_ringing_call_has_a_notification_until_it_ends() {
        use crate::notify::NotifyCommand;
        let runtime = runtime();
        let mut core = Scenario::IncomingCall.build(runtime.handle());
        assert!(core.take_notify().is_empty(), "the window has the focus");
        let mut update = core.view().call().expect("a call").update.clone();
        core.dispatch(Intent::EndCall);
        core.dispatch(Intent::WindowFocus(false));
        update.call += 1;
        core.state_mut().apply(AdapterEvent::Call {
            protocol: ProtocolId::WhatsApp,
            update,
        });
        core.pump();
        let shown = core.take_notify();
        assert!(
            matches!(&shown[..], [NotifyCommand::Show(note)] if note.preview == "Incoming video call"),
            "{shown:?}"
        );
        core.dispatch(Intent::EndCall);
        assert!(core.view().call().is_none());
        core.pump();
        assert!(matches!(
            &core.take_notify()[..],
            [NotifyCommand::Dismiss(key)] if key.protocol == ProtocolId::WhatsApp
        ));
    }
}
