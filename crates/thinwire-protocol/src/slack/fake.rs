//! In-process Slack fakes and inbox tests. No network except the loopback
//! OAuth redirect, which the test drives like a browser would.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use super::api::{
    FileRead, SlackApiError, SlackAppToken, SlackBotToken, SlackBrowser, SlackChannel,
    SlackChannelKind, SlackChannelPage, SlackCodeExchange, SlackEventSource, SlackEventStream,
    SlackHistoryPage, SlackInbound, SlackInstallGrant, SlackPost, SlackSocketScope, SlackWebApi,
};
use super::audio::{FilesHostUrl, IncomingFile};
use super::credentials::SlackApiSource;
use super::install::SlackInstalledWorkspace;
use super::loopback::tests::get;
use super::secrets::{MemorySlackVault, SlackSecretKey, SlackSecretVault};
use super::session::{
    DEDUP_FRESH_SECS, HISTORY_LIMIT, MAX_CHANNEL_PAGES, SlackDeps, SlackInbox, unix_secs,
};
use crate::adapter::{
    AccountState, AdapterCommand, AdapterEvent, AdapterStatus, ChatMessage, Conversation,
    ProtocolAdapter, ProtocolId,
};
use crate::media::VoiceStop;

const BOT_TOKEN: &str = "xoxb-fake-bot-token";
const APP_TOKEN: &str = "xapp-fake-app-token";
const CLIENT_ID: &str = "client-id-fake";
const CLIENT_SECRET: &str = "client-secret-fake";
const CODE: &str = "oauth-code-fake";
const BOT_USER: &str = "U0BOT";
const INSTALLER: &str = "U9INSTALLER";
const SECRETS: &[&str] = &[BOT_TOKEN, APP_TOKEN, CLIENT_SECRET, CODE];

#[derive(Default)]
struct ApiState {
    calls: Vec<String>,
    exchanged: Vec<SlackCodeExchange>,
    identify_error: Option<SlackApiError>,
    pages: Vec<SlackChannelPage>,
    list_error: Option<SlackApiError>,
    /// Every list call returns another cursor. Used to prove the page cap.
    list_forever: bool,
    /// Pages returned before `pages`, one call each.
    script: Vec<SlackChannelPage>,
    history: HashMap<String, SlackHistoryPage>,
    history_error: Option<SlackApiError>,
    post_error: Option<SlackApiError>,
    /// `conversations.info` answer. `None` uses the listed `can_post`.
    info_can_post: Option<bool>,
    users: HashMap<String, String>,
    posted: Vec<(String, String)>,
    next_ts: u64,
    file_script: VecDeque<(u16, Vec<u8>)>,
    file_calls: u32,
    /// The size limit of each file read, in call order.
    file_caps: Vec<usize>,
    file_started: Option<oneshot::Sender<()>>,
    file_hold: Option<oneshot::Receiver<()>>,
}

#[derive(Default)]
struct FakeApi {
    state: Mutex<ApiState>,
}

impl FakeApi {
    fn with<R>(&self, apply: impl FnOnce(&mut ApiState) -> R) -> R {
        apply(&mut self.state.lock().expect("fake api"))
    }

    fn check_token(token: &SlackBotToken) {
        assert_eq!(token.reveal(), BOT_TOKEN, "only the workspace bot token");
    }

    fn workspace() -> Self {
        let api = Self::default();
        api.with(|state| {
            state.pages = vec![
                SlackChannelPage {
                    channels: vec![
                        channel("C1", "general", SlackChannelKind::Public, true),
                        channel("C2", "random", SlackChannelKind::Public, false),
                    ],
                    next_cursor: Some("page-2".into()),
                },
                SlackChannelPage {
                    channels: vec![
                        SlackChannel {
                            dm_user: Some("U1".into()),
                            ..channel("D1", "", SlackChannelKind::DirectMessage, true)
                        },
                        channel("G1", "mpdm-ana--bo-1", SlackChannelKind::GroupMessage, true),
                    ],
                    next_cursor: None,
                },
            ];
            state.users.insert("U1".into(), "Ana".into());
            state.users.insert(BOT_USER.into(), "thinwire".into());
            state.history.insert(
                "C1".into(),
                SlackHistoryPage::complete(vec![
                    post("C1", "1700000002.000200", BOT_USER, "second, from the app"),
                    post("C1", "1700000001.000100", "U1", "first"),
                ]),
            );
            state.next_ts = 1_700_000_100;
        });
        api
    }
}

fn channel(id: &str, name: &str, kind: SlackChannelKind, is_member: bool) -> SlackChannel {
    SlackChannel {
        id: id.into(),
        name: name.into(),
        kind,
        is_member,
        can_post: is_member,
        dm_user: None,
    }
}

fn post(channel: &str, ts: &str, user: &str, text: &str) -> SlackPost {
    SlackPost {
        channel: channel.into(),
        ts: ts.into(),
        user: Some(user.into()),
        username: None,
        text: text.into(),
        client_msg_id: None,
        files: Vec::new(),
    }
}

fn post_id(channel: &str, ts: &str, user: &str, text: &str, client_msg_id: &str) -> SlackPost {
    let mut post = post(channel, ts, user, text);
    post.client_msg_id = Some(client_msg_id.into());
    post
}

impl SlackWebApi for FakeApi {
    async fn identify(
        &self,
        token: &SlackBotToken,
    ) -> Result<SlackInstalledWorkspace, SlackApiError> {
        Self::check_token(token);
        self.with(|state| {
            state.calls.push("auth.test".into());
            match state.identify_error.clone() {
                Some(error) => Err(error),
                None => Ok(SlackInstalledWorkspace::new("T1", "Fake Co", BOT_USER, "")),
            }
        })
    }

    async fn exchange_code(
        &self,
        exchange: SlackCodeExchange,
    ) -> Result<SlackInstallGrant, SlackApiError> {
        self.with(|state| {
            state.calls.push("oauth.v2.access".into());
            state.exchanged.push(exchange);
        });
        Ok(SlackInstallGrant {
            workspace: SlackInstalledWorkspace::new("T1", "Fake Co", BOT_USER, "A1")
                .with_installer(INSTALLER),
            bot_token: SlackBotToken::new(BOT_TOKEN),
        })
    }

    async fn list_channels(
        &self,
        token: &SlackBotToken,
        cursor: Option<String>,
    ) -> Result<SlackChannelPage, SlackApiError> {
        Self::check_token(token);
        self.with(|state| {
            state.calls.push(format!(
                "conversations.list {}",
                cursor.as_deref().unwrap_or("-")
            ));
            if let Some(error) = state.list_error.clone() {
                return Err(error);
            }
            if !state.script.is_empty() {
                return Ok(state.script.remove(0));
            }
            if state.list_forever {
                return Ok(SlackChannelPage {
                    channels: vec![channel("C9", "extra", SlackChannelKind::Public, true)],
                    next_cursor: Some("again".into()),
                });
            }
            let index = usize::from(cursor.is_some());
            Ok(state.pages.get(index).cloned().unwrap_or_default())
        })
    }

    async fn history(
        &self,
        token: &SlackBotToken,
        channel: &str,
        limit: u16,
        latest: Option<&str>,
    ) -> Result<SlackHistoryPage, SlackApiError> {
        Self::check_token(token);
        assert!(limit > 0);
        self.with(|state| {
            state.calls.push(match latest {
                Some(latest) => format!("conversations.history {channel} before {latest}"),
                None => format!("conversations.history {channel}"),
            });
            if let Some(error) = state.history_error.clone() {
                return Err(error);
            }
            let mut page = state.history.get(channel).cloned().unwrap_or_default();
            if let Some(latest) = latest {
                let older = |ts: &str| {
                    ts.parse::<f64>().unwrap_or(0.0) < latest.parse::<f64>().unwrap_or(0.0)
                };
                page.posts.retain(|post| older(&post.ts));
                page.has_more = false;
            }
            Ok(page)
        })
    }

    async fn posting_allowed(
        &self,
        token: &SlackBotToken,
        channel: &str,
    ) -> Result<bool, SlackApiError> {
        Self::check_token(token);
        self.with(|state| {
            state.calls.push(format!("conversations.info {channel}"));
            if let Some(allowed) = state.info_can_post {
                return Ok(allowed);
            }
            let allowed = state
                .pages
                .iter()
                .flat_map(|page| page.channels.iter())
                .find(|row| row.id == channel)
                .is_some_and(|row| row.can_post);
            Ok(allowed)
        })
    }

    async fn post_message(
        &self,
        token: &SlackBotToken,
        channel: &str,
        text: &str,
    ) -> Result<SlackPost, SlackApiError> {
        Self::check_token(token);
        self.with(|state| {
            state.calls.push(format!("chat.postMessage {channel}"));
            if let Some(error) = state.post_error.clone() {
                return Err(error);
            }
            state.posted.push((channel.into(), text.into()));
            state.next_ts += 1;
            Ok(post(
                channel,
                &format!("{}.000100", state.next_ts),
                BOT_USER,
                text,
            ))
        })
    }

    async fn user_name(&self, token: &SlackBotToken, user: &str) -> Result<String, SlackApiError> {
        Self::check_token(token);
        self.with(|state| {
            state.calls.push(format!("users.info {user}"));
            state
                .users
                .get(user)
                .cloned()
                .ok_or_else(|| SlackApiError::api("user_not_found"))
        })
    }

    async fn read_file(
        &self,
        token: &SlackBotToken,
        url: &FilesHostUrl,
        max_bytes: usize,
    ) -> Result<FileRead, ()> {
        Self::check_token(token);
        let _ = url;
        let (started, hold, queued) = self.with(|state| {
            state.file_calls += 1;
            state.file_caps.push(max_bytes);
            (
                state.file_started.take(),
                state.file_hold.take(),
                state.file_script.pop_front(),
            )
        });
        if let Some(started) = started {
            let _ = started.send(());
        }
        if let Some(hold) = hold {
            let _ = hold.await;
        }
        let (status, body) = queued.unwrap_or((404, Vec::new()));
        // The live client refuses a file that is larger than the limit.
        if status == 200 && body.len() > max_bytes {
            return Err(());
        }
        Ok(FileRead { status, body })
    }
}

#[derive(Default)]
struct FakeSocket {
    sink: Mutex<Option<UnboundedSender<SlackInbound>>>,
    stopped: Arc<AtomicBool>,
}

impl FakeSocket {
    fn push(&self, event: SlackInbound) {
        let sink = self.sink.lock().expect("sink");
        sink.as_ref()
            .expect("socket connected")
            .send(event)
            .expect("inbox alive");
    }

    fn connected(&self) -> bool {
        self.sink.lock().expect("sink").is_some()
    }
}

struct FakeStream {
    stopped: Arc<AtomicBool>,
}

impl SlackEventStream for FakeStream {
    async fn stop(self) {
        self.stopped.store(true, Ordering::SeqCst);
    }
}

impl SlackEventSource for FakeSocket {
    type Stream = FakeStream;

    async fn connect(
        &self,
        app_token: SlackAppToken,
        scope: SlackSocketScope,
        sink: UnboundedSender<SlackInbound>,
    ) -> Result<FakeStream, SlackApiError> {
        assert_eq!(app_token.reveal(), APP_TOKEN);
        assert_eq!(scope.team_id, "T1");
        *self.sink.lock().expect("sink") = Some(sink);
        Ok(FakeStream {
            stopped: Arc::clone(&self.stopped),
        })
    }
}

struct FakeBrowser {
    opened: Mutex<Vec<String>>,
    works: bool,
}

impl FakeBrowser {
    fn new(works: bool) -> Self {
        Self {
            opened: Mutex::new(Vec::new()),
            works,
        }
    }

    fn last(&self) -> Option<String> {
        self.opened.lock().expect("browser").last().cloned()
    }
}

impl SlackBrowser for FakeBrowser {
    fn open(&self, url: &str) -> bool {
        self.opened.lock().expect("browser").push(url.into());
        self.works
    }
}

struct Harness {
    adapter: SlackInbox<FakeApi, FakeSocket, FakeBrowser>,
    api: Arc<FakeApi>,
    socket: Arc<FakeSocket>,
    browser: Arc<FakeBrowser>,
    vault: Arc<MemorySlackVault>,
    callback: SocketAddr,
    tx: UnboundedSender<AdapterEvent>,
    rx: UnboundedReceiver<AdapterEvent>,
    seen: Vec<AdapterEvent>,
}

impl Harness {
    fn new(api: FakeApi, vault: MemorySlackVault, browser_works: bool) -> Self {
        let vault = Arc::new(vault);
        let callback = free_loopback();
        let mut deps = SlackDeps::new(
            api,
            FakeSocket::default(),
            FakeBrowser::new(browser_works),
            Arc::clone(&vault) as Arc<dyn SlackSecretVault>,
            SlackApiSource::empty(),
        );
        deps.callback_addr = callback;
        deps.install_timeout = Duration::from_secs(5);
        let api = Arc::clone(&deps.api);
        let socket = Arc::clone(&deps.socket);
        let browser = Arc::clone(&deps.browser);
        let (tx, rx) = unbounded_channel();
        Self {
            adapter: SlackInbox::new(deps),
            api,
            socket,
            browser,
            vault,
            callback,
            tx,
            rx,
            seen: Vec::new(),
        }
    }

    fn start(&mut self) {
        self.adapter.start(self.tx.clone());
    }

    fn voice_at(&mut self, dir: std::path::PathBuf) {
        self.adapter.voice_at(dir);
    }

    fn send(&mut self, command: AdapterCommand) {
        self.adapter.handle(command, &self.tx).expect("queued");
    }

    fn shutdown(&mut self) {
        self.adapter.shutdown(&self.tx);
    }

    /// Wait until an event matches. Keeps every event for later checks.
    async fn until(&mut self, what: &str, test: impl Fn(&AdapterEvent) -> bool) -> AdapterEvent {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let event = tokio::time::timeout_at(deadline, self.rx.recv())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}; saw {:?}", self.seen))
                .expect("events open");
            assert_no_secrets(&event);
            self.seen.push(event.clone());
            if test(&event) {
                return event;
            }
        }
    }

    async fn status(&mut self, status: AdapterStatus) -> String {
        match self
            .until("status", |event| {
                matches!(event, AdapterEvent::Status { protocol: ProtocolId::Slack, status: seen, .. } if *seen == status)
            })
            .await
        {
            AdapterEvent::Status { detail, .. } => detail,
            _ => unreachable!(),
        }
    }

    async fn conversation(&mut self, id: &str) -> Conversation {
        match self
            .until(id, |event| {
                matches!(event, AdapterEvent::ConversationUpsert { conversation } if conversation.id == id)
            })
            .await
        {
            AdapterEvent::ConversationUpsert { conversation } => conversation,
            _ => unreachable!(),
        }
    }

    /// The name that the app shows for the sender of `message`.
    fn sender_name(&self, message: &ChatMessage) -> &str {
        let id = message.sender_id.as_ref().expect("a sender");
        self.seen
            .iter()
            .find_map(|event| match event {
                AdapterEvent::User { user, .. } if user.id == *id => Some(&*user.name),
                _ => None,
            })
            .expect("the person comes before the message")
    }

    async fn message(&mut self, body: &str) -> ChatMessage {
        match self
            .until(body, |event| {
                matches!(event, AdapterEvent::MessageReceived { message } if message.body == body)
            })
            .await
        {
            AdapterEvent::MessageReceived { message } => message,
            _ => unreachable!(),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.api.with(|state| state.calls.clone())
    }

    fn account_states(&self) -> Vec<AccountState> {
        self.seen
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::Account {
                    protocol: ProtocolId::Slack,
                    state,
                } => Some(*state),
                _ => None,
            })
            .collect()
    }
}

fn free_loopback() -> SocketAddr {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe");
    probe.local_addr().expect("addr")
}

fn assert_no_secrets(event: &AdapterEvent) {
    let shown = format!("{event:?}");
    for secret in SECRETS {
        assert!(!shown.contains(secret), "event leaked a secret: {shown}");
    }
}

fn installed_vault() -> MemorySlackVault {
    let vault = MemorySlackVault::new();
    vault.set_secret(SlackSecretKey::BotToken, BOT_TOKEN);
    vault.set_secret(SlackSecretKey::TeamId, "T1");
    vault
}

fn client_vault() -> MemorySlackVault {
    let vault = MemorySlackVault::new();
    vault.set_secret(SlackSecretKey::ClientId, CLIENT_ID);
    vault.set_secret(SlackSecretKey::ClientSecret, CLIENT_SECRET);
    vault
}

fn query_value(url: &str, name: &str) -> String {
    let query = url.split_once('?').expect("query").1;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
        .expect("parameter")
        .to_string()
}

#[tokio::test]
async fn install_exchanges_the_code_stores_the_bot_token_and_lists_channels() {
    let mut h = Harness::new(FakeApi::workspace(), client_vault(), true);
    h.start();
    assert!(
        h.status(AdapterStatus::Stubbed)
            .await
            .contains("not connected")
    );

    h.send(AdapterCommand::Connect {
        protocol: ProtocolId::Slack,
    });
    assert!(
        h.status(AdapterStatus::Connecting)
            .await
            .contains("browser")
    );
    let url = h.browser.last().expect("install page opened");
    assert!(url.starts_with("https://slack.com/oauth/v2/authorize?"));
    assert!(url.contains(CLIENT_ID));
    assert!(!url.contains(CLIENT_SECRET));
    assert!(!url.contains("user_scope"));
    let state = query_value(&url, "state");
    assert_eq!(
        h.vault.get_secret(SlackSecretKey::OAuthState).as_deref(),
        Some(state.as_str())
    );

    // A second Connect while waiting must not open a second install.
    h.send(AdapterCommand::Connect {
        protocol: ProtocolId::Slack,
    });
    h.status(AdapterStatus::Connecting).await;
    assert_eq!(h.browser.opened.lock().expect("browser").len(), 1);

    let reply = get(
        h.callback,
        &format!("/slack/oauth/callback?code={CODE}&state={state}"),
    )
    .await;
    assert!(reply.contains("200"));

    let ready = h.status(AdapterStatus::Ready).await;
    assert!(ready.contains("Fake Co"));
    assert!(ready.contains("Live updates are off"));
    let general = h.conversation("slack:C1").await;
    assert_eq!(general.title, "#general");
    assert_eq!(general.participant, "channel");

    let exchanged = h.api.with(|state| state.exchanged.clone());
    assert_eq!(exchanged.len(), 1);
    assert_eq!(exchanged[0].client_id, CLIENT_ID);
    assert_eq!(exchanged[0].client_secret, CLIENT_SECRET);
    assert_eq!(exchanged[0].code, CODE);
    assert_eq!(
        h.vault.get_secret(SlackSecretKey::BotToken).as_deref(),
        Some(BOT_TOKEN)
    );
    assert_eq!(
        h.vault.get_secret(SlackSecretKey::TeamId).as_deref(),
        Some("T1")
    );
    assert_eq!(
        h.vault.get_secret(SlackSecretKey::InstallerId).as_deref(),
        Some(INSTALLER)
    );
    assert_eq!(h.vault.get_secret(SlackSecretKey::OAuthCode), None);
    assert_eq!(h.vault.get_secret(SlackSecretKey::OAuthState), None);
    assert!(!h.socket.connected());
}

#[tokio::test]
async fn channel_list_pages_skip_non_member_channels_and_name_dms() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    let dm = h.conversation("slack:D1").await;
    assert_eq!(dm.title, "Ana");
    assert_eq!(dm.participant, "direct message");
    let group = h.conversation("slack:G1").await;
    assert_eq!(group.title, "ana, bo");

    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.message("first").await;
    let calls = h.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("conversations.list"))
            .collect::<Vec<_>>(),
        ["conversations.list -", "conversations.list page-2"]
    );
    assert!(
        h.seen
            .iter()
            .all(|event| !matches!(event, AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:C2")),
        "non-member channel must not be listed"
    );
    assert!(
        h.browser.last().is_none(),
        "a stored token must not reinstall"
    );
}

#[tokio::test]
async fn refresh_reloads_the_channel_list_and_sends_the_diff() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:G1").await;
    let listed = h
        .calls()
        .iter()
        .filter(|call| call.starts_with("conversations.list"))
        .count();

    h.api.with(|state| {
        state.pages[0]
            .channels
            .push(channel("C3", "quiet", SlackChannelKind::Public, true));
        state.pages[1].channels.retain(|row| row.id != "G1");
    });
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    let added = h.conversation("slack:C3").await;
    assert_eq!(added.title, "#quiet");
    let removed = h
        .until("left channel", |event| {
            matches!(
                event,
                AdapterEvent::ConversationRemoved { id, .. } if id == "slack:G1"
            )
        })
        .await;
    assert!(matches!(removed, AdapterEvent::ConversationRemoved { .. }));
    h.status(AdapterStatus::Ready).await;
    let listed_again = h
        .calls()
        .iter()
        .filter(|call| call.starts_with("conversations.list"))
        .count();
    assert_eq!(listed_again, listed + 2);
}

#[tokio::test]
async fn a_finished_channel_walk_drops_a_channel_from_an_earlier_page() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:G1").await;
    assert!(
        h.seen.iter().any(|event| matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:C1"
        )),
        "the first list includes C1"
    );
    let mut script = Vec::new();
    for index in 0..MAX_CHANNEL_PAGES {
        script.push(SlackChannelPage {
            channels: vec![channel("C1", "general", SlackChannelKind::Public, true)],
            next_cursor: Some(format!("walk-{index}")),
        });
    }
    script.push(SlackChannelPage {
        channels: vec![channel("C1", "general", SlackChannelKind::Public, true)],
        next_cursor: None,
    });
    h.api.with(|state| state.script = script);
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    h.status(AdapterStatus::Ready).await;
    assert!(
        h.seen.iter().all(|event| !matches!(
            event,
            AdapterEvent::ConversationRemoved { id, .. } if id == "slack:G1"
        )),
        "the walk is not finished, so G1 stays"
    );
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    h.until("G1 left", |event| {
        matches!(
            event,
            AdapterEvent::ConversationRemoved { id, .. } if id == "slack:G1"
        )
    })
    .await;
    assert!(
        h.seen.iter().all(|event| !matches!(
            event,
            AdapterEvent::ConversationRemoved { id, .. } if id == "slack:C1"
        )),
        "C1 was on the first page of this walk"
    );
}

#[tokio::test]
async fn a_removed_channel_does_not_keep_its_old_preview() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:G1").await;
    h.socket.push(SlackInbound::Message(post(
        "G1",
        "1700000700.000100",
        "U1",
        "old preview",
    )));
    h.until("old preview", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:G1" && conversation.preview == "old preview"
        )
    })
    .await;
    h.api.with(|state| {
        state.pages[1].channels.retain(|row| row.id != "G1");
    });
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    h.until("G1 left", |event| {
        matches!(
            event,
            AdapterEvent::ConversationRemoved { id, .. } if id == "slack:G1"
        )
    })
    .await;
    h.api.with(|state| {
        state.pages[1].channels.push(channel(
            "G1",
            "mpdm-ana--bo-1",
            SlackChannelKind::GroupMessage,
            true,
        ));
    });
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    h.conversation("slack:G1").await;
    h.socket.push(SlackInbound::Message(post(
        "G1",
        "1700000800.000100",
        "U1",
        "fresh",
    )));
    h.message("fresh").await;
    h.socket.push(SlackInbound::Deleted {
        channel: "G1".into(),
        ts: "1700000800.000100".into(),
    });
    let row = h
        .until("preview cleared", |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == "slack:G1" && conversation.preview.is_empty()
            )
        })
        .await;
    let AdapterEvent::ConversationUpsert { conversation } = row else {
        unreachable!();
    };
    assert_ne!(conversation.preview, "old preview");
}

#[tokio::test]
async fn history_replaces_a_newer_cached_preview() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1800000000.000100",
        "U1",
        "newer than history",
    )));
    h.until("newer preview", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.preview == "newer than history"
        )
    })
    .await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    let row = h
        .until("preview follows history", |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == "slack:C1"
                        && conversation.preview == "second, from the app"
            )
        })
        .await;
    let AdapterEvent::ConversationUpsert { conversation } = row else {
        unreachable!();
    };
    assert_ne!(conversation.preview, "newer than history");
}

#[tokio::test]
async fn empty_history_clears_a_cached_preview() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state
            .history
            .insert("C1".into(), SlackHistoryPage::default());
    });
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(api, vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1800000000.000100",
        "U1",
        "only local",
    )));
    h.message("only local").await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.until("preview cleared", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1"
                    && conversation.preview.is_empty()
                    && conversation.order == 0
        )
    })
    .await;
}

#[tokio::test]
async fn history_drops_posts_outside_the_latest_page() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1600000000.000100",
        "U1",
        "stale",
    )));
    h.message("stale").await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.until("stale dropped", |event| {
        matches!(
            event,
            AdapterEvent::MessagesRemoved { message_ids, .. }
                if message_ids.iter().any(|id| id.contains("1600000000"))
        )
    })
    .await;
}

#[tokio::test]
async fn history_keeps_a_cached_post_behind_ignored_subtypes() {
    let api = FakeApi::workspace();
    api.with(|state| {
        // The latest raw page is joins. The displayable post is older than
        // that page, so it is outside the covered range.
        state.history.insert(
            "C1".into(),
            SlackHistoryPage {
                posts: Vec::new(),
                oldest_raw_ts: Some("1700000003.000100".into()),
                authoritative: false,
                has_more: true,
            },
        );
    });
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(api, vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1690000000.000100",
        "U1",
        "still shown",
    )));
    h.message("still shown").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000004.000100",
        "U1",
        "gone from slack",
    )));
    h.message("gone from slack").await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.until("history loaded", |event| {
        matches!(
            event,
            AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == "slack:C1"
        )
    })
    .await;
    assert!(
        h.seen.iter().any(|event| matches!(
            event,
            AdapterEvent::MessagesRemoved { message_ids, .. }
                if message_ids.iter().any(|id| id.contains("1700000004"))
        )),
        "a cached post inside the raw page that Slack omitted is removed"
    );
    assert!(
        !h.seen.iter().any(|event| matches!(
            event,
            AdapterEvent::MessagesRemoved { message_ids, .. }
                if message_ids.iter().any(|id| id.contains("1690000000"))
        )),
        "a displayable post older than the diluted page stays"
    );
    let preview = h.seen.iter().rev().find_map(|event| match event {
        AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:C1" => {
            Some((conversation.preview.as_str(), conversation.order))
        }
        _ => None,
    });
    assert_eq!(preview, Some(("still shown", 1_690_000_000_000_100)));
}

#[tokio::test]
async fn an_empty_diluted_page_clears_the_preview_when_nothing_remains() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state.history.insert(
            "C1".into(),
            SlackHistoryPage {
                posts: Vec::new(),
                oldest_raw_ts: Some("1600000000.000100".into()),
                authoritative: false,
                has_more: true,
            },
        );
    });
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(api, vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000005.000100",
        "U1",
        "only local",
    )));
    h.until("local preview", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.preview == "only local"
        )
    })
    .await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.until("history loaded", |event| {
        matches!(
            event,
            AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == "slack:C1"
        )
    })
    .await;
    let preview = h.seen.iter().rev().find_map(|event| match event {
        AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:C1" => {
            Some(conversation.preview.as_str())
        }
        _ => None,
    });
    assert_eq!(preview, Some(""));
}

#[tokio::test]
async fn evicting_a_counted_post_lowers_the_badge() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    for index in 0..51 {
        let ts = format!("170000{index:04}.000100");
        h.socket.push(SlackInbound::Message(post(
            "C1",
            &ts,
            "U1",
            &format!("n{index}"),
        )));
        h.message(&format!("n{index}")).await;
    }
    h.until("badge stays at the shown cap", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1"
                    && conversation.preview == "n50"
                    && conversation.unread == 50
        )
    })
    .await;
}

#[tokio::test]
async fn a_capped_history_removes_the_oldest_post() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    for index in 0..51 {
        let ts = format!("170000{index:04}.000100");
        h.socket.push(SlackInbound::Message(post(
            "C1",
            &ts,
            "U1",
            &format!("n{index}"),
        )));
        h.message(&format!("n{index}")).await;
    }
    h.until("newest stays", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.preview == "n50"
        )
    })
    .await;
    assert!(
        h.seen.iter().any(|event| matches!(
            event,
            AdapterEvent::MessagesRemoved { message_ids, .. }
                if message_ids.iter().any(|id| id.contains("1700000000000100"))
        )),
        "the 51st post removes the oldest row from the thread"
    );
}

#[tokio::test]
async fn an_incoming_post_older_than_the_window_is_not_shown() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    // Newest first, so the oldest `ts` is not the first insert.
    for index in (0..50).rev() {
        let ts = format!("170000{index:04}.000100");
        h.socket.push(SlackInbound::Message(post(
            "C1",
            &ts,
            "U1",
            &format!("n{index}"),
        )));
        h.message(&format!("n{index}")).await;
    }
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1600000000.000100",
        "U1",
        "too old",
    )));
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000050.000100",
        "U1",
        "brand new",
    )));
    h.until("newest stays inside the cap", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1"
                    && conversation.preview == "brand new"
                    && conversation.unread == 50
        )
    })
    .await;
    assert!(
        !h.seen.iter().any(|event| match event {
            AdapterEvent::MessageReceived { message } => message.body == "too old",
            AdapterEvent::MessagesRemoved { message_ids, .. } => {
                message_ids.iter().any(|id| id.contains("1600000000000100"))
            }
            _ => false,
        }),
        "the incoming post is the eviction victim, so it is never shown"
    );
    assert!(
        h.seen.iter().any(|event| matches!(
            event,
            AdapterEvent::MessagesRemoved { message_ids, .. }
                if message_ids.iter().any(|id| id.contains("1700000000000100"))
        )),
        "a later post still drops the oldest cached ts"
    );
    assert!(
        !h.seen.iter().any(|event| matches!(
            event,
            AdapterEvent::MessagesRemoved { message_ids, .. }
                if message_ids.iter().any(|id| id.contains("1700000049000100"))
        )),
        "eviction follows ts, so the newest cached post stays"
    );
}

#[tokio::test]
async fn cap_eviction_keeps_a_live_post_cached_before_history() {
    let api = FakeApi::workspace();
    // Newest first. The live post is the newest row. The last row is the oldest.
    let posts: Vec<SlackPost> = (1..=50)
        .rev()
        .map(|index| {
            post(
                "C1",
                &format!("170000{index:04}.000100"),
                "U1",
                &format!("h{index}"),
            )
        })
        .collect();
    api.with(|state| {
        state
            .history
            .insert("C1".into(), SlackHistoryPage::complete(posts));
    });
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(api, vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000050.000100",
        "U1",
        "live recent",
    )));
    h.message("live recent").await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.until("history loaded", |event| {
        matches!(
            event,
            AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == "slack:C1"
        )
    })
    .await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000051.000100",
        "U1",
        "one more",
    )));
    h.message("one more").await;
    assert!(
        h.seen.iter().any(|event| matches!(
            event,
            AdapterEvent::MessagesRemoved { message_ids, .. }
                if message_ids.iter().any(|id| id.contains("1700000001000100"))
        )),
        "the oldest history row leaves"
    );
    assert!(
        !h.seen.iter().any(|event| matches!(
            event,
            AdapterEvent::MessagesRemoved { message_ids, .. }
                if message_ids.iter().any(|id| id.contains("1700000050000100"))
        )),
        "the live post cached before history stays"
    );
}

#[tokio::test]
async fn a_read_only_channel_is_not_writable() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state.pages[0].channels[0].can_post = false;
    });
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    let row = h.conversation("slack:C1").await;
    assert!(!row.writable);
}

#[tokio::test]
async fn a_rejected_post_marks_the_channel_read_only() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state.post_error = Some(SlackApiError::api("not_in_channel"));
    });
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "nope".into(),
        request: 7,
        reply_to: None,
    });
    let row = h
        .until("read only", |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == "slack:C1" && !conversation.writable
            )
        })
        .await;
    assert!(matches!(row, AdapterEvent::ConversationUpsert { .. }));
}

#[tokio::test]
async fn a_read_only_post_error_marks_the_channel_read_only() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state.post_error = Some(SlackApiError::api("restricted_action_read_only_channel"));
    });
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "nope".into(),
        request: 8,
        reply_to: None,
    });
    h.until("read only", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && !conversation.writable
        )
    })
    .await;
}

#[tokio::test]
async fn a_refresh_keeps_a_read_only_channel() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state.post_error = Some(SlackApiError::api("restricted_action"));
    });
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "nope".into(),
        request: 9,
        reply_to: None,
    });
    h.until("read only", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && !conversation.writable
        )
    })
    .await;
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    h.until("list loaded", |event| {
        matches!(event, AdapterEvent::ChatListLoaded { .. })
    })
    .await;
    let writable = h.seen.iter().rev().find_map(|event| match event {
        AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:C1" => {
            Some(conversation.writable)
        }
        _ => None,
    });
    assert_eq!(writable, Some(false));
}

#[tokio::test]
async fn a_read_only_channel_can_post_again() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state.post_error = Some(SlackApiError::api("restricted_action"));
    });
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:G1").await;
    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "nope".into(),
        request: 11,
        reply_to: None,
    });
    h.until("policy refused", |event| {
        matches!(event, AdapterEvent::SendRejected { request: 11, .. })
    })
    .await;
    assert_eq!(latest_writable(&h, "slack:C1"), Some(false));
    assert_eq!(latest_writable(&h, "slack:G1"), Some(false));
    h.api.with(|state| {
        state.post_error = None;
        state.info_can_post = Some(true);
    });
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.until("history loaded", |event| {
        matches!(
            event,
            AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == "slack:C1"
        )
    })
    .await;
    assert_eq!(latest_writable(&h, "slack:C1"), Some(true));
    assert_eq!(latest_writable(&h, "slack:G1"), Some(true));
}

#[tokio::test]
async fn a_new_channel_stays_read_only_under_a_workspace_denial() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state.post_error = Some(SlackApiError::api("restricted_action"));
    });
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(api, vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "nope".into(),
        request: 12,
        reply_to: None,
    });
    h.until("policy refused", |event| {
        matches!(event, AdapterEvent::SendRejected { request: 12, .. })
    })
    .await;
    h.socket.push(SlackInbound::Message(post(
        "C9",
        "1700000300.000100",
        "U1",
        "later channel",
    )));
    let row = h.conversation("slack:C9").await;
    assert!(!row.writable);
}

#[tokio::test]
async fn a_channel_added_during_denial_can_post_after_the_policy_lifts() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state.post_error = Some(SlackApiError::api("restricted_action"));
    });
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(api, vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:G1").await;
    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "nope".into(),
        request: 13,
        reply_to: None,
    });
    h.until("policy refused", |event| {
        matches!(event, AdapterEvent::SendRejected { request: 13, .. })
    })
    .await;
    h.socket.push(SlackInbound::Message(post(
        "C9",
        "1700000300.000100",
        "U1",
        "later channel",
    )));
    let row = h.conversation("slack:C9").await;
    assert!(!row.writable);
    h.api.with(|state| {
        state.post_error = None;
        state.info_can_post = Some(true);
    });
    // Clear from another channel. Restoring only the original snapshot would
    // leave C9 unwritable.
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.until("history loaded", |event| {
        matches!(
            event,
            AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == "slack:C1"
        )
    })
    .await;
    assert_eq!(latest_writable(&h, "slack:C9"), Some(true));
    assert_eq!(latest_writable(&h, "slack:C1"), Some(true));
    assert_eq!(latest_writable(&h, "slack:G1"), Some(true));
}

#[tokio::test]
async fn a_listed_channel_during_denial_follows_can_post_when_the_policy_lifts() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state.post_error = Some(SlackApiError::api("restricted_action"));
    });
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "nope".into(),
        request: 14,
        reply_to: None,
    });
    h.until("policy refused", |event| {
        matches!(event, AdapterEvent::SendRejected { request: 14, .. })
    })
    .await;
    h.api.with(|state| {
        state.pages[0]
            .channels
            .push(channel("C8", "later", SlackChannelKind::Public, true));
        let mut quiet = channel("C7", "quiet", SlackChannelKind::Public, true);
        quiet.can_post = false;
        state.pages[0].channels.push(quiet);
    });
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    h.until("list loaded", |event| {
        matches!(event, AdapterEvent::ChatListLoaded { .. })
    })
    .await;
    assert_eq!(latest_writable(&h, "slack:C8"), Some(false));
    assert_eq!(latest_writable(&h, "slack:C7"), Some(false));
    h.api.with(|state| {
        state.post_error = None;
        state.info_can_post = Some(true);
    });
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.until("history loaded", |event| {
        matches!(
            event,
            AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == "slack:C1"
        )
    })
    .await;
    assert_eq!(latest_writable(&h, "slack:C8"), Some(true));
    assert_eq!(latest_writable(&h, "slack:C7"), Some(false));
    assert_eq!(latest_writable(&h, "slack:C1"), Some(true));
}

fn latest_writable(h: &Harness, id: &str) -> Option<bool> {
    h.seen.iter().rev().find_map(|event| match event {
        AdapterEvent::ConversationUpsert { conversation } if conversation.id == id => {
            Some(conversation.writable)
        }
        _ => None,
    })
}

#[tokio::test]
async fn a_rejoin_drops_the_old_posting_denial() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state.post_error = Some(SlackApiError::api("not_in_channel"));
    });
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "nope".into(),
        request: 10,
        reply_to: None,
    });
    h.until("read only", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && !conversation.writable
        )
    })
    .await;
    h.api.with(|state| {
        state.pages[0].channels.retain(|row| row.id != "C1");
    });
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    h.until("C1 left", |event| {
        matches!(
            event,
            AdapterEvent::ConversationRemoved { id, .. } if id == "slack:C1"
        )
    })
    .await;
    h.api.with(|state| {
        state.pages[0]
            .channels
            .insert(0, channel("C1", "general", SlackChannelKind::Public, true));
    });
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    h.until("C1 can post again", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.writable
        )
    })
    .await;
}

#[tokio::test]
async fn channel_list_stops_at_the_page_cap() {
    let api = FakeApi::workspace();
    api.with(|state| state.list_forever = true);
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    let mut pages = 0usize;
    while pages < MAX_CHANNEL_PAGES as usize {
        h.until("list page", |event| {
            matches!(event, AdapterEvent::ConversationUpsert { .. })
        })
        .await;
        pages += 1;
    }
    let lists = h
        .calls()
        .iter()
        .filter(|call| call.starts_with("conversations.list"))
        .count();
    assert_eq!(lists, MAX_CHANNEL_PAGES as usize);
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    while pages < (MAX_CHANNEL_PAGES as usize) * 2 {
        h.until("page after the cap", |event| {
            matches!(event, AdapterEvent::ConversationUpsert { .. })
        })
        .await;
        pages += 1;
    }
    let lists = h
        .calls()
        .iter()
        .filter(|call| call.starts_with("conversations.list"))
        .count();
    assert_eq!(lists, (MAX_CHANNEL_PAGES as usize) * 2);
}

#[tokio::test]
async fn history_is_oldest_first_with_names_and_the_app_as_outbound() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;

    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    let first = h.message("first").await;
    assert_eq!(h.sender_name(&first), "Ana");
    assert!(!first.outbound);
    assert_eq!(first.id, "slack:C1:1700000001000100");
    let second = h.message("second, from the app").await;
    assert!(second.outbound);
    assert_eq!(second.conversation_id, "slack:C1");
    let row = h
        .until("history preview", |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == "slack:C1"
                        && conversation.preview == "second, from the app"
            )
        })
        .await;
    let AdapterEvent::ConversationUpsert { conversation } = row else {
        unreachable!();
    };
    assert_eq!(conversation.order, 1_700_000_002_000_200);
    assert_eq!(conversation.last_at, 1_700_000_002);
    h.until("history loaded", |event| {
        matches!(
            event,
            AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == "slack:C1"
        )
    })
    .await;
}

/// The top of the thread asks for the posts older than its oldest row.
/// Slack gets that `ts` as `latest`, and the older post comes with one
/// `OlderHistoryLoaded`.
#[tokio::test]
async fn an_older_page_asks_for_posts_before_the_oldest_row() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.until("history loaded", |event| {
        matches!(
            event,
            AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == "slack:C1"
        )
    })
    .await;
    h.send(AdapterCommand::LoadOlderMessages {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        before_message_id: "slack:C1:1700000002000200".into(),
        store_cursor: None,
    });
    let older = h.message("first").await;
    assert_eq!(older.id, "slack:C1:1700000001000100");
    h.until("older loaded", |event| {
        matches!(
            event,
            AdapterEvent::OlderHistoryLoaded { conversation_id, before_message_id, more: false, .. }
                if conversation_id == "slack:C1"
                    && before_message_id == "slack:C1:1700000002000200"
        )
    })
    .await;
    assert!(h.api.with(|state| {
        state
            .calls
            .iter()
            .any(|call| call == "conversations.history C1 before 1700000002.000200")
    }));
}

#[tokio::test]
async fn a_live_message_ranks_after_older_history() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000200.000100",
        "U1",
        "live hello",
    )));
    let live = h.message("live hello").await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    let first = h.message("first").await;
    let ranks = [shell_rank(&first.id), shell_rank(&live.id)];
    assert!(ranks[0] > 0 && ranks[0] < ranks[1]);
    h.until("history loaded", |event| {
        matches!(
            event,
            AdapterEvent::HistoryLoaded { conversation_id, .. } if conversation_id == "slack:C1"
        )
    })
    .await;
    let preview = h.seen.iter().rev().find_map(|event| match event {
        AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:C1" => {
            Some(conversation.preview.as_str())
        }
        _ => None,
    });
    // The live post is not on the history page, so open drops it and the
    // preview follows the newest fetched post.
    assert_eq!(preview, Some("second, from the app"));
}

#[tokio::test]
async fn a_socket_mode_post_is_live_once_and_history_is_not() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    let pushed = || SlackInbound::Message(post("C1", "1700000200.000100", "U1", "live hello"));
    h.socket.push(pushed());
    let live = h.message("live hello").await;
    assert_eq!(live.arrival, crate::Arrival::Live);
    // The same post again (a Socket Mode retry): not live.
    h.socket.push(pushed());
    let again = h
        .until("the repeat", |event| {
            matches!(
                event,
                AdapterEvent::MessageReceived { message }
                    if message.body == "live hello" && message.arrival == crate::Arrival::History
            )
        })
        .await;
    assert!(matches!(again, AdapterEvent::MessageReceived { .. }));
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    let first = h.message("first").await;
    assert_eq!(first.arrival, crate::Arrival::History, "a history page");
}

#[tokio::test]
async fn a_retry_after_the_display_cache_fills_is_not_live() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;

    // One original post, then enough newer posts to evict it from `shown`.
    // The whole flood sits inside the notification freshness window, which is
    // when a retried `Live` arrival would notify again.
    let base = unix_secs();
    let extra = usize::from(HISTORY_LIMIT);
    let span = i64::try_from(extra).expect("flood span");
    assert!(
        span < DEDUP_FRESH_SECS,
        "the flood must stay inside the freshness window"
    );
    let original = post_id(
        "C1",
        &format!("{base}.000100"),
        "U1",
        "original",
        "client-original",
    );
    h.socket.push(SlackInbound::Message(original.clone()));
    let live = h.message("original").await;
    assert_eq!(live.arrival, crate::Arrival::Live);

    for index in 1..=extra {
        let text = format!("later {index}");
        let offset = i64::try_from(index).expect("offset");
        h.socket.push(SlackInbound::Message(post(
            "C1",
            &format!("{}.000100", base + offset),
            "U1",
            &text,
        )));
        let message = h.message(&text).await;
        assert_eq!(message.arrival, crate::Arrival::Live);
    }

    let before_retries = h.seen.len();
    h.socket.push(SlackInbound::Message(original));
    // Same client_msg_id, different ts. That id is not on screen either.
    h.socket.push(SlackInbound::Message(post_id(
        "C1",
        &format!("{base}.000200"),
        "U1",
        "same client",
        "client-original",
    )));
    h.socket.push(SlackInbound::Message(post(
        "C1",
        &format!("{}.000100", base + span + 1),
        "U1",
        "after the flood",
    )));
    let fresh = h.message("after the flood").await;
    assert_eq!(fresh.arrival, crate::Arrival::Live);
    let after = h.conversation("slack:C1").await;
    let retried = h.seen[before_retries..].iter().any(|event| {
        matches!(
            event,
            AdapterEvent::MessageReceived { message }
                if message.body == "original" || message.body == "same client"
        )
    });
    assert!(!retried, "a retry of an evicted post is not emitted");
    assert_eq!(after.unread, u32::from(HISTORY_LIMIT));
    assert_eq!(after.preview, "after the flood");
}

#[tokio::test]
async fn a_displayed_post_older_than_the_freshness_window_is_not_live_again() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;

    let older = "1700000200.000100";
    let newer_at = 1_700_000_200 + DEDUP_FRESH_SECS + 1;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        older,
        "U1",
        "still shown",
    )));
    let first = h.message("still shown").await;
    assert_eq!(first.arrival, crate::Arrival::Live);
    h.socket.push(SlackInbound::Message(post(
        "C1",
        &format!("{newer_at}.000100"),
        "U1",
        "much later",
    )));
    h.message("much later").await;

    h.socket.push(SlackInbound::Message(post(
        "C1",
        older,
        "U1",
        "still shown",
    )));
    let again = h.message("still shown").await;
    assert_eq!(
        again.arrival,
        crate::Arrival::History,
        "a post still in the display cache is not live again"
    );
}

#[tokio::test]
async fn an_edit_updates_the_body_and_a_delete_removes_the_row() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000001.000100",
        "U1",
        "first",
    )));
    let original = h.message("first").await;

    h.socket.push(SlackInbound::Edited {
        channel: "C1".into(),
        ts: "1700000001.000100".into(),
        text: "first, edited".into(),
    });
    let edited = h
        .until("edited body", |event| {
            matches!(event, AdapterEvent::MessageBody { .. })
        })
        .await;
    let AdapterEvent::MessageBody {
        message_id, body, ..
    } = edited
    else {
        unreachable!();
    };
    assert_eq!(message_id, original.id);
    assert_eq!(body, "first, edited");

    h.socket.push(SlackInbound::Deleted {
        channel: "C1".into(),
        ts: "1700000001.000100".into(),
    });
    let removed = h
        .until("deleted row", |event| {
            matches!(event, AdapterEvent::MessagesRemoved { .. })
        })
        .await;
    let AdapterEvent::MessagesRemoved { message_ids, .. } = removed else {
        unreachable!();
    };
    assert_eq!(message_ids, [original.id]);
}

#[tokio::test]
async fn editing_the_latest_message_updates_the_preview() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000100.000100",
        "U1",
        "older",
    )));
    h.message("older").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000200.000100",
        "U1",
        "newest",
    )));
    h.message("newest").await;

    h.socket.push(SlackInbound::Edited {
        channel: "C1".into(),
        ts: "1700000100.000100".into(),
        text: "older, edited".into(),
    });
    h.until("older edit", |event| {
        matches!(event, AdapterEvent::MessageBody { .. })
    })
    .await;
    if let Ok(event) = h.rx.try_recv() {
        assert!(
            !matches!(
                event,
                AdapterEvent::ConversationUpsert { ref conversation }
                    if conversation.preview == "older, edited"
            ),
            "an older edit must not replace the preview"
        );
        h.seen.push(event);
    }

    h.socket.push(SlackInbound::Edited {
        channel: "C1".into(),
        ts: "1700000200.000100".into(),
        text: "newest, edited".into(),
    });
    let row = h
        .until("preview", |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == "slack:C1" && conversation.preview == "newest, edited"
            )
        })
        .await;
    assert!(matches!(row, AdapterEvent::ConversationUpsert { .. }));
}

#[tokio::test]
async fn a_first_post_in_an_unknown_chat_arrives_after_its_row() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;

    h.socket.push(SlackInbound::Message(post(
        "C9",
        "1700000300.000100",
        "U1",
        "first in a new channel",
    )));
    let live = h.message("first in a new channel").await;
    assert_eq!(live.arrival, crate::Arrival::Live);
    assert_eq!(live.conversation_id, "slack:C9");
    let channel = h
        .seen
        .iter()
        .rev()
        .find_map(|event| match event {
            AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:C9" => {
                Some(conversation.clone())
            }
            _ => None,
        })
        .expect("channel row");
    assert_eq!(channel.title, "#C9");
    assert!(channel.is_group);
    assert_eq!(channel.unread, 1);
    assert!(
        row_before_message(&h.seen, "slack:C9", "first in a new channel"),
        "the row is applied before the live message, so core can notify"
    );

    h.socket.push(SlackInbound::Message(post(
        "D9",
        "1700000301.000100",
        "U1",
        "first in a new dm",
    )));
    let dm_message = h.message("first in a new dm").await;
    assert_eq!(dm_message.arrival, crate::Arrival::Live);
    assert_eq!(dm_message.conversation_id, "slack:D9");
    let dm = h
        .seen
        .iter()
        .rev()
        .find_map(|event| match event {
            AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:D9" => {
                Some(conversation.clone())
            }
            _ => None,
        })
        .expect("dm row");
    assert_eq!(dm.title, "Ana");
    assert!(!dm.is_group);
    assert_eq!(dm.unread, 1);
    assert!(row_before_message(&h.seen, "slack:D9", "first in a new dm"));

    h.socket.push(SlackInbound::Message(post(
        "C9",
        "1700000300.000100",
        "U1",
        "first in a new channel",
    )));
    let again = h
        .until("the repeat", |event| {
            matches!(
                event,
                AdapterEvent::MessageReceived { message }
                    if message.conversation_id == "slack:C9"
                        && message.arrival == crate::Arrival::History
            )
        })
        .await;
    assert!(matches!(again, AdapterEvent::MessageReceived { .. }));
    let unread = h.seen.iter().rev().find_map(|event| match event {
        AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:C9" => {
            Some(conversation.unread)
        }
        _ => None,
    });
    assert_eq!(
        unread,
        Some(1),
        "a retry is history and does not notify again"
    );
}

fn row_before_message(seen: &[AdapterEvent], id: &str, body: &str) -> bool {
    let row = seen.iter().position(|event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation } if conversation.id == id
        )
    });
    let message = seen.iter().position(|event| {
        matches!(
            event,
            AdapterEvent::MessageReceived { message }
                if message.conversation_id == id && message.body == body
        )
    });
    matches!((row, message), (Some(row), Some(message)) if row < message)
}

#[tokio::test]
async fn load_chats_names_a_channel_first_seen_by_id() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;

    h.socket.push(SlackInbound::Message(post(
        "C9",
        "1700000300.000100",
        "U1",
        "new channel",
    )));
    let placeholder = h.conversation("slack:C9").await;
    assert_eq!(placeholder.title, "#C9");

    h.api.with(|state| {
        state.pages[0]
            .channels
            .push(channel("C9", "shipped", SlackChannelKind::Public, true));
    });
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    let named = h
        .until("named channel", |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == "slack:C9" && conversation.title == "#shipped"
            )
        })
        .await;
    let AdapterEvent::ConversationUpsert { conversation } = named else {
        unreachable!();
    };
    assert_eq!(conversation.preview, "new channel");
}

#[tokio::test]
async fn deleting_the_latest_message_updates_the_preview() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000100.000100",
        "U1",
        "older",
    )));
    h.message("older").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000150.000100",
        "U1",
        "middle",
    )));
    h.message("middle").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000200.000100",
        "U1",
        "newest",
    )));
    h.message("newest").await;

    h.socket.push(SlackInbound::Deleted {
        channel: "C1".into(),
        ts: "1700000150.000100".into(),
    });
    h.until("middle removed", |event| {
        matches!(event, AdapterEvent::MessagesRemoved { .. })
    })
    .await;
    if let Ok(event) = h.rx.try_recv() {
        assert!(
            !matches!(
                event,
                AdapterEvent::ConversationUpsert { ref conversation }
                    if conversation.id == "slack:C1" && conversation.preview != "newest"
            ),
            "deleting an older message must leave the preview"
        );
        h.seen.push(event);
    }

    h.socket.push(SlackInbound::Deleted {
        channel: "C1".into(),
        ts: "1700000200.000100".into(),
    });
    let stepped = h
        .until("preview steps back", |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == "slack:C1" && conversation.preview == "older"
            )
        })
        .await;
    let AdapterEvent::ConversationUpsert { conversation } = stepped else {
        unreachable!();
    };
    assert_eq!(conversation.order, 1_700_000_100_000_100);
    assert_eq!(conversation.last_at, 1_700_000_100);

    h.socket.push(SlackInbound::Deleted {
        channel: "C1".into(),
        ts: "1700000100.000100".into(),
    });
    let cleared = h
        .until("preview cleared", |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == "slack:C1" && conversation.preview.is_empty()
            )
        })
        .await;
    let AdapterEvent::ConversationUpsert { conversation } = cleared else {
        unreachable!();
    };
    assert_eq!(conversation.order, 0);
    assert_eq!(conversation.last_at, 0);
}

fn shell_rank(id: &str) -> i64 {
    id.rsplit(':')
        .next()
        .and_then(|part| part.parse().ok())
        .unwrap_or(0)
}

#[tokio::test]
async fn send_posts_as_the_app_and_shows_the_sent_message() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;

    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "hello from thinwire".into(),
        request: 1,
        reply_to: None,
    });
    let sent = h.message("hello from thinwire").await;
    assert!(sent.outbound);
    assert_eq!(sent.sender_id, None);
    assert_eq!(
        h.api.with(|state| state.posted.clone()),
        [("C1".to_string(), "hello from thinwire".to_string())]
    );
}

#[tokio::test]
async fn send_without_socket_mode_updates_the_conversation_row() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    let ready = h.status(AdapterStatus::Ready).await;
    assert!(ready.contains("Live updates are off"));
    assert!(!h.socket.connected());
    let before = h.conversation("slack:C1").await;
    assert!(before.preview.is_empty());

    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "hello from thinwire".into(),
        request: 1,
        reply_to: None,
    });
    h.message("hello from thinwire").await;
    let row = h
        .until("sent preview", |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == "slack:C1"
                        && conversation.preview == "hello from thinwire"
            )
        })
        .await;
    let AdapterEvent::ConversationUpsert { conversation } = row else {
        unreachable!();
    };
    assert_eq!(conversation.order, 1_700_000_101_000_100);
    assert_eq!(conversation.last_at, 1_700_000_101);
    assert!(conversation.writable);
}

#[tokio::test]
async fn a_ready_workspace_is_linked_before_its_channels() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    let linked = h.seen.iter().position(|event| {
        matches!(
            event,
            AdapterEvent::Account {
                state: AccountState::Linked,
                ..
            }
        )
    });
    let row = h
        .seen
        .iter()
        .position(|event| matches!(event, AdapterEvent::ConversationUpsert { .. }));
    assert!(linked.is_some() && linked < row);
}

#[tokio::test]
async fn an_open_channel_stays_read_when_a_message_arrives() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.adapter.view_chat(Some("slack:C1"), &h.tx);
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000200.000100",
        "U1",
        "while open",
    )));
    h.message("while open").await;
    let row = h
        .until("read row", |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == "slack:C1" && conversation.preview == "while open"
            )
        })
        .await;
    let AdapterEvent::ConversationUpsert { conversation } = row else {
        unreachable!();
    };
    assert_eq!(conversation.unread, 0);
}

#[tokio::test]
async fn resend_posts_the_same_text_again() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "hello from thinwire".into(),
        request: 1,
        reply_to: None,
    });
    let sent = h.message("hello from thinwire").await;
    h.send(AdapterCommand::ResendMessage {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        message_id: sent.id,
        request: 2,
    });
    let again = h
        .until("resent", |event| {
            matches!(event, AdapterEvent::SendAccepted { request: 2, .. })
        })
        .await;
    assert!(matches!(again, AdapterEvent::SendAccepted { .. }));
    assert_eq!(h.api.with(|state| state.posted.len()), 2);
}

#[tokio::test]
async fn an_older_socket_event_does_not_replace_the_preview() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000300.000200",
        "U1",
        "newer",
    )));
    h.until("newer preview", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.preview == "newer"
        )
    })
    .await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000200.000100",
        "U1",
        "older",
    )));
    let message = h.message("older").await;
    assert_eq!(message.body, "older");
    let row = h.conversation("slack:C1").await;
    assert_eq!(row.preview, "newer");
}

#[tokio::test]
async fn opening_a_channel_clears_unread_marks() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000500.000100",
        "U1",
        "read me",
    )));
    h.until("badge", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.unread == 1
        )
    })
    .await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.until("read", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.unread == 0
        )
    })
    .await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000501.000100",
        "U1",
        "later",
    )));
    h.until("later badge", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.unread == 1 && conversation.preview == "later"
        )
    })
    .await;
    h.socket.push(SlackInbound::Deleted {
        channel: "C1".into(),
        ts: "1700000500.000100".into(),
    });
    h.until("deleted", |event| {
        matches!(
            event,
            AdapterEvent::MessagesRemoved { message_ids, .. }
                if message_ids.iter().any(|id| id.contains("1700000500"))
        )
    })
    .await;
    let unread = h.seen.iter().rev().find_map(|event| match event {
        AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:C1" => {
            Some(conversation.unread)
        }
        _ => None,
    });
    assert_eq!(unread, Some(1));
}

/// "Mark as read" clears the count of a channel that is not open.
#[tokio::test]
async fn mark_read_clears_the_badge_of_a_channel_that_is_not_open() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000500.000100",
        "U1",
        "read me",
    )));
    h.until("badge", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.unread == 1
        )
    })
    .await;
    h.send(AdapterCommand::MarkRead {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.until("read", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.unread == 0
        )
    })
    .await;
}

#[tokio::test]
async fn a_redelivered_slack_event_does_not_raise_unread_again() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    let first = post_id("C1", "1700000600.000100", "U1", "once", "client-1");
    h.socket.push(SlackInbound::Message(first.clone()));
    h.until("one", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.unread == 1
        )
    })
    .await;
    h.socket.push(SlackInbound::Message(first.clone()));
    h.message("once").await;
    // A new `ts` with the same `client_msg_id` is the same post. Emitting it
    // would insert a second row. The same `ts` again is the sentinel.
    let before = h.seen.len();
    h.socket.push(SlackInbound::Message(post_id(
        "C1",
        "1700000601.000100",
        "U1",
        "same id",
        "client-1",
    )));
    h.socket.push(SlackInbound::Message(first));
    h.until("same ts again", |event| {
        matches!(
            event,
            AdapterEvent::MessageReceived { message }
                if message.body == "once" && message.arrival == crate::Arrival::History
        )
    })
    .await;
    assert!(
        h.seen[before..].iter().all(|event| !matches!(
            event,
            AdapterEvent::MessageReceived { message } if message.body == "same id"
        )),
        "a different ts with the same client_msg_id is not emitted"
    );
    let unread = h.seen.iter().rev().find_map(|event| match event {
        AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:C1" => {
            Some(conversation.unread)
        }
        _ => None,
    });
    assert_eq!(unread, Some(1));
}

#[tokio::test]
async fn deleting_an_unread_post_clears_the_badge() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000400.000100",
        "U1",
        "unread one",
    )));
    h.until("badge", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.unread == 1
        )
    })
    .await;
    h.socket.push(SlackInbound::Deleted {
        channel: "C1".into(),
        ts: "1700000400.000100".into(),
    });
    h.until("badge cleared", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.unread == 0
        )
    })
    .await;
}

#[tokio::test]
async fn a_new_session_does_not_keep_posts_from_the_previous_one() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let api = FakeApi::workspace();
    api.with(|state| {
        state.history.insert(
            "C1".into(),
            SlackHistoryPage::complete(vec![
                post("C1", "1700000100.000100", "U1", "gone"),
                post("C1", "1700000200.000100", "U1", "kept"),
            ]),
        );
    });
    let mut h = Harness::new(api, vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.message("kept").await;
    h.send(AdapterCommand::Disconnect {
        protocol: ProtocolId::Slack,
    });
    h.status(AdapterStatus::Stubbed).await;
    h.api.with(|state| {
        state.history.insert(
            "C1".into(),
            SlackHistoryPage::complete(vec![post("C1", "1700000200.000100", "U1", "kept")]),
        );
    });
    h.send(AdapterCommand::Connect {
        protocol: ProtocolId::Slack,
    });
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    h.message("kept").await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000200.000100",
        "U1",
        "kept",
    )));
    h.until("row rank", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.preview == "kept"
        )
    })
    .await;
    h.socket.push(SlackInbound::Deleted {
        channel: "C1".into(),
        ts: "1700000200.000100".into(),
    });
    h.until("preview cleared", |event| {
        matches!(
            event,
            AdapterEvent::ConversationUpsert { conversation }
                if conversation.id == "slack:C1" && conversation.preview.is_empty()
        )
    })
    .await;
}

#[tokio::test]
async fn socket_mode_messages_update_preview_and_unread_and_stop_on_disconnect() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    let ready = h.status(AdapterStatus::Ready).await;
    assert!(!ready.contains("Live updates are off"));
    h.conversation("slack:C1").await;
    assert!(h.socket.connected());

    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000200.000100",
        "U1",
        "live hello",
    )));
    let live = h.message("live hello").await;
    assert_eq!(h.sender_name(&live), "Ana");
    let row = h
        .until("updated row", |event| {
            matches!(event, AdapterEvent::ConversationUpsert { conversation } if conversation.preview == "live hello")
        })
        .await;
    let AdapterEvent::ConversationUpsert { conversation } = row else {
        unreachable!();
    };
    assert_eq!(conversation.unread, 1);
    assert_eq!(conversation.order, 1_700_000_200_000_100);
    assert_eq!(conversation.last_at, 1_700_000_200);

    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    let read = h
        .until("unread reset", |event| {
            matches!(event, AdapterEvent::ConversationUpsert { conversation } if conversation.id == "slack:C1" && conversation.unread == 0)
        })
        .await;
    assert!(matches!(read, AdapterEvent::ConversationUpsert { .. }));

    h.send(AdapterCommand::Disconnect {
        protocol: ProtocolId::Slack,
    });
    assert!(
        h.status(AdapterStatus::Stubbed)
            .await
            .contains("disconnected")
    );
    assert!(h.socket.stopped.load(Ordering::SeqCst));
    assert_eq!(
        h.vault.get_secret(SlackSecretKey::BotToken).as_deref(),
        Some(BOT_TOKEN),
        "disconnect keeps the install"
    );
}

/// #506: a live post mentions the installer by their member id or with a
/// mention of the whole channel. An install from before #506 has no member
/// id: it works, and there only a mention of the channel counts.
#[tokio::test]
async fn a_mention_of_the_installer_is_found_and_an_old_install_still_works() {
    for installer in [Some(INSTALLER), None] {
        let vault = installed_vault();
        vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
        if let Some(id) = installer {
            vault.set_secret(SlackSecretKey::InstallerId, id);
        }
        let mut h = Harness::new(FakeApi::workspace(), vault, true);
        h.start();
        h.status(AdapterStatus::Ready).await;
        h.conversation("slack:C1").await;
        let known = installer.is_some();
        let cases = [
            ("U1", format!("hi <@{INSTALLER}>"), known),
            ("U1", format!("hi <@{INSTALLER}|ada>, look"), known),
            ("U1", format!("typed &lt;@{INSTALLER}&gt;"), false),
            ("U1", format!("plain {INSTALLER}"), false),
            ("U1", "hi <@U1>".to_owned(), false),
            ("U1", "see <https://example.com|@here>".to_owned(), false),
            ("U1", "<!subteam^S1|@team> hi".to_owned(), false),
            ("U1", "<!here> lunch".to_owned(), true),
            ("U1", "<!channel|channel> lunch".to_owned(), true),
            ("U1", "a < b and <!everyone>".to_owned(), true),
            (INSTALLER, "<!here> from me".to_owned(), !known),
            (BOT_USER, "<!here> from the app".to_owned(), false),
        ];
        for (index, (user, text, expected)) in cases.into_iter().enumerate() {
            let ts = format!("17000003{index:02}.000100");
            h.socket
                .push(SlackInbound::Message(post("C1", &ts, user, &text)));
            let live = h.message(&text).await;
            assert_eq!(live.mentions_me, expected, "{text} (known: {known})");
        }
    }
}

/// An unlink stops Socket Mode and removes the workspace tokens of the
/// account. The flush event lets the shell remove them from the keychain.
/// The keys of the Slack app stay, so the user can install again.
#[tokio::test]
async fn unlink_removes_the_workspace_tokens_and_keeps_the_app_keys() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    vault.set_secret(SlackSecretKey::AppId, "A1");
    vault.set_secret(SlackSecretKey::InstallerId, INSTALLER);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    assert!(h.socket.connected());

    h.send(AdapterCommand::Unlink {
        protocol: ProtocolId::Slack,
    });
    assert!(h.status(AdapterStatus::Stubbed).await.contains("unlinked"));
    assert!(h.socket.stopped.load(Ordering::SeqCst));
    for key in [
        SlackSecretKey::BotToken,
        SlackSecretKey::TeamId,
        SlackSecretKey::AppId,
        SlackSecretKey::InstallerId,
    ] {
        assert_eq!(h.vault.get_secret(key), None, "{key:?}");
    }
    assert_eq!(
        h.vault.get_secret(SlackSecretKey::AppToken).as_deref(),
        Some(APP_TOKEN),
        "the app keys stay"
    );
    assert!(h.seen.contains(&AdapterEvent::FlushSecrets));
    assert_eq!(h.account_states().last(), Some(&AccountState::Unlinked));
    assert!(
        h.seen.iter().any(|event| matches!(
            event,
            AdapterEvent::ConversationRemoved { id, .. } if id == "slack:C1"
        )),
        "the channel rows leave the inbox"
    );
}

#[tokio::test]
async fn same_second_messages_order_by_microseconds() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.socket.push(SlackInbound::Message(post(
        "C1",
        "1700000200.000100",
        "U1",
        "early",
    )));
    let early = h
        .until("early row", |event| {
            matches!(
                event,
                AdapterEvent::ConversationUpsert { conversation }
                    if conversation.id == "slack:C1" && conversation.preview == "early"
            )
        })
        .await;
    h.socket.push(SlackInbound::Message(post(
        "C9",
        "1700000200.000200",
        "U1",
        "later",
    )));
    let later = h.conversation("slack:C9").await;
    let AdapterEvent::ConversationUpsert {
        conversation: early,
    } = early
    else {
        unreachable!();
    };
    assert!(later.order > early.order);
    assert_eq!(early.last_at, later.last_at);
}

#[tokio::test]
async fn disconnect_removes_every_listed_channel() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.conversation("slack:D1").await;
    h.conversation("slack:G1").await;

    h.send(AdapterCommand::Disconnect {
        protocol: ProtocolId::Slack,
    });
    let mut removed = Vec::new();
    while removed.len() < 3 {
        let event = h
            .until("channel removal", |event| {
                matches!(
                    event,
                    AdapterEvent::ConversationRemoved {
                        protocol: ProtocolId::Slack,
                        ..
                    }
                )
            })
            .await;
        let AdapterEvent::ConversationRemoved { id, .. } = event else {
            unreachable!();
        };
        removed.push(id);
    }
    removed.sort();
    assert_eq!(removed, ["slack:C1", "slack:D1", "slack:G1"]);
}

#[tokio::test]
async fn revoked_token_removes_every_listed_channel() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.conversation("slack:C1").await;
    h.conversation("slack:D1").await;
    h.conversation("slack:G1").await;
    h.socket.push(SlackInbound::Revoked);

    let mut removed = Vec::new();
    while removed.len() < 3 {
        let event = h
            .until("channel removal after revoke", |event| {
                matches!(
                    event,
                    AdapterEvent::ConversationRemoved {
                        protocol: ProtocolId::Slack,
                        ..
                    }
                )
            })
            .await;
        let AdapterEvent::ConversationRemoved { id, .. } = event else {
            unreachable!();
        };
        removed.push(id);
    }
    removed.sort();
    assert_eq!(removed, ["slack:C1", "slack:D1", "slack:G1"]);
    assert!(
        h.status(AdapterStatus::Error)
            .await
            .contains("access ended")
    );
}

#[tokio::test]
async fn revoked_token_clears_the_install() {
    let api = FakeApi::workspace();
    api.with(|state| state.identify_error = Some(SlackApiError::api("token_revoked")));
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    let detail = h.status(AdapterStatus::Error).await;
    assert!(detail.contains("access ended"));
    assert_eq!(h.vault.get_secret(SlackSecretKey::BotToken), None);
    assert_eq!(h.vault.get_secret(SlackSecretKey::TeamId), None);
}

#[tokio::test]
async fn app_uninstall_event_clears_the_install() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.socket.push(SlackInbound::Revoked);
    assert!(
        h.status(AdapterStatus::Error)
            .await
            .contains("access ended")
    );
    assert!(h.socket.stopped.load(Ordering::SeqCst));
    assert_eq!(h.vault.get_secret(SlackSecretKey::BotToken), None);
}

#[tokio::test]
async fn network_error_on_channel_list_keeps_the_install() {
    let api = FakeApi::workspace();
    api.with(|state| state.list_error = Some(SlackApiError::Network));
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    let failed = h
        .until("list failed", |event| {
            matches!(event, AdapterEvent::CommandFailed { .. })
        })
        .await;
    let AdapterEvent::CommandFailed { detail, .. } = failed else {
        unreachable!();
    };
    assert!(detail.contains("could not reach Slack"));
    assert_eq!(
        h.vault.get_secret(SlackSecretKey::BotToken).as_deref(),
        Some(BOT_TOKEN)
    );
    assert_eq!(
        h.vault.get_secret(SlackSecretKey::TeamId).as_deref(),
        Some("T1")
    );
    assert!(
        !h.seen
            .iter()
            .any(|event| matches!(event, AdapterEvent::ConversationUpsert { .. }))
    );

    h.api.with(|state| state.list_error = None);
    h.send(AdapterCommand::LoadChats {
        protocol: ProtocolId::Slack,
    });
    h.conversation("slack:C1").await;
}

#[tokio::test]
async fn rate_limit_on_send_keeps_the_install() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.api
        .with(|state| state.post_error = Some(SlackApiError::RateLimited));
    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "not sent".into(),
        request: 1,
        reply_to: None,
    });
    let failed = h
        .until("send failed", |event| {
            matches!(event, AdapterEvent::CommandFailed { .. })
        })
        .await;
    let AdapterEvent::CommandFailed { detail, .. } = failed else {
        unreachable!();
    };
    assert!(detail.contains("rate limit"));
    assert!(h.api.with(|state| state.posted.is_empty()));
    assert!(!h.seen.iter().any(|event| {
        matches!(event, AdapterEvent::MessageReceived { message } if message.body == "not sent")
    }));
    assert_eq!(
        h.vault.get_secret(SlackSecretKey::BotToken).as_deref(),
        Some(BOT_TOKEN)
    );

    h.api.with(|state| state.post_error = None);
    h.send(AdapterCommand::SendText {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
        body: "sent after the limit".into(),
        request: 2,
        reply_to: None,
    });
    h.message("sent after the limit").await;
}

#[tokio::test]
async fn shutdown_stops_the_socket_and_reports_stopped() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(FakeApi::workspace(), vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    assert!(h.socket.connected());
    h.shutdown();
    h.until("stopped", |event| {
        matches!(
            event,
            AdapterEvent::Stopped {
                protocol: ProtocolId::Slack
            }
        )
    })
    .await;
    assert!(h.socket.stopped.load(Ordering::SeqCst));
    assert_eq!(
        h.vault.get_secret(SlackSecretKey::BotToken).as_deref(),
        Some(BOT_TOKEN)
    );
}

#[tokio::test]
async fn revoked_token_on_history_stops_the_session() {
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let api = FakeApi::workspace();
    let mut h = Harness::new(api, vault, true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    assert!(h.socket.connected());
    h.api.with(|state| {
        state.history_error = Some(SlackApiError::api("token_revoked"));
    });
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    assert!(
        h.status(AdapterStatus::Error)
            .await
            .contains("access ended")
    );
    assert_eq!(h.vault.get_secret(SlackSecretKey::BotToken), None);
    assert_eq!(h.vault.get_secret(SlackSecretKey::TeamId), None);
    assert!(h.socket.stopped.load(Ordering::SeqCst));
    assert!(
        !h.seen
            .iter()
            .any(|event| matches!(event, AdapterEvent::MessageReceived { .. }))
    );
}

#[tokio::test]
async fn failed_user_lookup_is_not_cached() {
    let api = FakeApi::workspace();
    api.with(|state| {
        state.users.remove("U1");
        state.pages = vec![SlackChannelPage {
            channels: vec![SlackChannel {
                dm_user: Some("U1".into()),
                ..channel("D1", "", SlackChannelKind::DirectMessage, true)
            }],
            next_cursor: None,
        }];
    });
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    let row = h.conversation("slack:D1").await;
    assert_eq!(row.title, "U1");

    h.api.with(|state| {
        state.users.insert("U1".into(), "Ana".into());
        state.history.insert(
            "D1".into(),
            SlackHistoryPage::complete(vec![post("D1", "1700000003.000100", "U1", "dm hello")]),
        );
    });
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:D1".into(),
    });
    let message = h.message("dm hello").await;
    assert_eq!(h.sender_name(&message), "Ana");
    let lookups = h.api.with(|state| {
        state
            .calls
            .iter()
            .filter(|call| call.as_str() == "users.info U1")
            .count()
    });
    assert_eq!(lookups, 2);
}

#[tokio::test]
async fn not_in_channel_asks_to_add_the_app() {
    let api = FakeApi::workspace();
    api.with(|state| state.history_error = Some(SlackApiError::api("not_in_channel")));
    let mut h = Harness::new(api, installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    let note = h
        .until("not in channel", |event| {
            matches!(event, AdapterEvent::Notice { .. })
        })
        .await;
    let AdapterEvent::Notice { text, .. } = note else {
        unreachable!();
    };
    assert!(text.contains("Add the app"));
    assert_eq!(
        h.vault.get_secret(SlackSecretKey::BotToken).as_deref(),
        Some(BOT_TOKEN)
    );
}

#[tokio::test]
async fn declined_install_stores_nothing() {
    let mut h = Harness::new(FakeApi::workspace(), client_vault(), true);
    h.start();
    h.send(AdapterCommand::Connect {
        protocol: ProtocolId::Slack,
    });
    h.status(AdapterStatus::Connecting).await;
    let state = query_value(&h.browser.last().expect("opened"), "state");
    get(
        h.callback,
        &format!("/slack/oauth/callback?error=access_denied&state={state}"),
    )
    .await;
    assert!(h.status(AdapterStatus::Error).await.contains("cancelled"));
    assert_eq!(h.vault.get_secret(SlackSecretKey::BotToken), None);
    assert_eq!(h.vault.get_secret(SlackSecretKey::OAuthState), None);
    assert!(h.api.with(|state| state.exchanged.is_empty()));
}

#[tokio::test]
async fn disconnect_cancels_a_pending_install() {
    let mut h = Harness::new(FakeApi::workspace(), client_vault(), true);
    h.start();
    h.send(AdapterCommand::Connect {
        protocol: ProtocolId::Slack,
    });
    h.status(AdapterStatus::Connecting).await;
    h.send(AdapterCommand::Disconnect {
        protocol: ProtocolId::Slack,
    });
    h.status(AdapterStatus::Stubbed).await;
    assert_eq!(h.vault.get_secret(SlackSecretKey::OAuthState), None);
    // The listener is gone, so a new install can bind the port again.
    h.send(AdapterCommand::Connect {
        protocol: ProtocolId::Slack,
    });
    h.status(AdapterStatus::Connecting).await;
    assert_eq!(h.browser.opened.lock().expect("browser").len(), 2);
}

#[tokio::test]
async fn missing_client_credentials_or_browser_fail_without_waiting() {
    let mut h = Harness::new(FakeApi::workspace(), MemorySlackVault::new(), true);
    h.start();
    h.send(AdapterCommand::Connect {
        protocol: ProtocolId::Slack,
    });
    assert!(
        h.status(AdapterStatus::Error)
            .await
            .contains("credentials are missing")
    );
    assert!(h.browser.last().is_none());
    assert_eq!(
        h.account_states().last().copied(),
        Some(AccountState::Unlinked)
    );
    assert!(h.account_states().contains(&AccountState::Linking));

    let mut h = Harness::new(FakeApi::workspace(), client_vault(), false);
    h.start();
    h.send(AdapterCommand::Connect {
        protocol: ProtocolId::Slack,
    });
    assert!(h.status(AdapterStatus::Error).await.contains("browser"));
    assert_eq!(h.vault.get_secret(SlackSecretKey::OAuthState), None);
    assert_eq!(
        h.account_states().last().copied(),
        Some(AccountState::Unlinked)
    );

    let mut h = Harness::new(FakeApi::workspace(), client_vault(), true);
    let _hold = std::net::TcpListener::bind(h.callback).expect("hold the install port");
    h.start();
    h.send(AdapterCommand::Connect {
        protocol: ProtocolId::Slack,
    });
    assert!(h.status(AdapterStatus::Error).await.contains("listen"));
    assert_eq!(
        h.account_states().last().copied(),
        Some(AccountState::Unlinked)
    );
}

/// The workspace inbox follows the adapter contract of the shell (ADR 0010).
#[tokio::test]
async fn the_workspace_inbox_follows_the_adapter_contract() {
    let h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    let mut kit = crate::contract::Contract::new(Box::new(h.adapter));
    kit.linked().await;
    kit.check_loads_after_reconnect(AdapterCommand::Connect {
        protocol: ProtocolId::Slack,
    })
    .await;
    kit.run_all().await;
}

const AUDIO_URL: &str = "https://files.slack.com/files-pri/T1/F9/download/song.mp3";

fn seed_audio(api: &FakeApi, ts: &str) {
    api.with(|state| {
        let mut row = post("C1", ts, "U1", "");
        row.files.push(IncomingFile {
            mimetype: "audio/mpeg".into(),
            filetype: "mp3".into(),
            name: "song.mp3".into(),
            url: FilesHostUrl::parse(AUDIO_URL),
        });
        state
            .history
            .entry("C1".into())
            .or_default()
            .posts
            .insert(0, row);
    });
}

async fn shown_audio(h: &mut Harness) -> i32 {
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    let message = h.message("[audio]").await;
    message.audio.expect("clip").file_id()
}

fn quiet(seen: &[AdapterEvent]) -> bool {
    seen.iter().all(|event| {
        !matches!(
            event,
            AdapterEvent::CommandFailed { .. } | AdapterEvent::Notice { .. }
        )
    })
}

#[tokio::test]
async fn a_scripted_audio_file_is_ready_for_the_player() {
    let api = FakeApi::workspace();
    seed_audio(&api, "1700000009.000900");
    api.with(|state| {
        state.file_script.push_back((200, b"ID3-slack".to_vec()));
    });
    let mut h = Harness::new(api, installed_vault(), true);
    let file_id = shown_audio(&mut h).await;
    h.send(AdapterCommand::DownloadVoice {
        protocol: ProtocolId::Slack,
        file_id,
    });
    let event = h
        .until("voice ready", |event| {
            matches!(event, AdapterEvent::VoiceReady { file_id: seen, .. } if *seen == file_id)
        })
        .await;
    let AdapterEvent::VoiceReady { path, .. } = event else {
        unreachable!("voice ready");
    };
    let stored = std::fs::read(path.as_path()).expect("stored audio");
    assert_eq!(stored, b"ID3-slack");
    assert!(quiet(&h.seen));
    assert_eq!(h.api.with(|state| state.file_calls), 1);
}

const VIDEO_URL: &str = "https://files.slack.com/files-pri/T1/F8/download/lake.mp4";

fn seed_video(api: &FakeApi, ts: &str, text: &str) {
    api.with(|state| {
        let mut row = post("C1", ts, "U1", text);
        row.files.push(IncomingFile {
            mimetype: "video/mp4".into(),
            filetype: "mp4".into(),
            name: "lake.mp4".into(),
            url: FilesHostUrl::parse(VIDEO_URL),
        });
        state
            .history
            .entry("C1".into())
            .or_default()
            .posts
            .insert(0, row);
    });
}

async fn shown_video(h: &mut Harness) -> i32 {
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.send(AdapterCommand::OpenChat {
        protocol: ProtocolId::Slack,
        conversation_id: "slack:C1".into(),
    });
    let message = h.message("[video]").await;
    assert!(message.audio.is_none(), "a video file is not audio");
    assert!(message.photo.is_none(), "the Slack model has no thumbnail");
    let clip = message.video.expect("clip");
    assert!(!clip.is_note());
    clip.file_id()
}

/// A video file of a message is a clip. Play reads it with the bot token
/// and the video limit, and stores it for the player.
#[tokio::test]
async fn a_scripted_video_file_is_ready_for_the_player() {
    let api = FakeApi::workspace();
    seed_video(&api, "1700000019.000900", "");
    api.with(|state| {
        state.file_script.push_back((200, b"ftyp-slack".to_vec()));
    });
    let mut h = Harness::new(api, installed_vault(), true);
    let file_id = shown_video(&mut h).await;
    h.send(AdapterCommand::DownloadVideo {
        protocol: ProtocolId::Slack,
        file_id,
    });
    let event = h
        .until("video ready", |event| {
            matches!(event, AdapterEvent::VideoReady { file_id: seen, .. } if *seen == file_id)
        })
        .await;
    let AdapterEvent::VideoReady { path, .. } = event else {
        unreachable!("video ready");
    };
    assert!(path.as_path().is_absolute());
    let stored = std::fs::read(path.as_path()).expect("stored video");
    assert_eq!(stored, b"ftyp-slack");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = std::fs::metadata(path.as_path()).expect("file");
        assert_eq!(file.permissions().mode() & 0o777, 0o600);
    }
    assert!(quiet(&h.seen));
    assert_eq!(
        h.api.with(|state| state.file_caps.clone()),
        vec![crate::voice_files::VIDEO_MAX_BYTES]
    );
}

/// A video that Slack does not give, and a handle with no row, fail. A
/// failure is `VideoFailed`, not a voice event.
#[tokio::test]
async fn a_video_that_does_not_download_fails() {
    let api = FakeApi::workspace();
    seed_video(&api, "1700000020.000900", "");
    api.with(|state| {
        state.file_script.push_back((403, b"nope".to_vec()));
    });
    let mut h = Harness::new(api, installed_vault(), true);
    let file_id = shown_video(&mut h).await;
    h.send(AdapterCommand::DownloadVideo {
        protocol: ProtocolId::Slack,
        file_id,
    });
    h.until("video failed", |event| {
        matches!(event, AdapterEvent::VideoFailed { file_id: seen, .. } if *seen == file_id)
    })
    .await;
    assert_eq!(h.api.with(|state| state.file_calls), 1);
    let unknown = file_id.wrapping_add(1).max(1);
    h.send(AdapterCommand::DownloadVideo {
        protocol: ProtocolId::Slack,
        file_id: unknown,
    });
    h.until("unknown handle", |event| {
        matches!(event, AdapterEvent::VideoFailed { file_id: seen, .. } if *seen == unknown)
    })
    .await;
    assert_eq!(h.api.with(|state| state.file_calls), 1, "no read");
    assert!(
        h.seen
            .iter()
            .all(|event| !matches!(event, AdapterEvent::VoiceFailed { .. })),
        "a video failure is not a voice failure"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_missing_file_scope_stops_without_another_error() {
    let (logs, _guard) = capture_debug();
    let api = FakeApi::workspace();
    seed_audio(&api, "1700000010.000900");
    api.with(|state| {
        state.file_script.push_back((403, b"nope".to_vec()));
    });
    let mut h = Harness::new(api, installed_vault(), true);
    let file_id = shown_audio(&mut h).await;
    tracing::callsite::rebuild_interest_cache();
    h.send(AdapterCommand::DownloadVoice {
        protocol: ProtocolId::Slack,
        file_id,
    });
    let event = h
        .until("voice failed", |event| {
            matches!(event, AdapterEvent::VoiceFailed { file_id: seen, .. } if *seen == file_id)
        })
        .await;
    assert!(matches!(
        event,
        AdapterEvent::VoiceFailed {
            stop: VoiceStop::SlackFilesDenied,
            ..
        }
    ));
    let shown = format!("{event:?}");
    assert!(!shown.contains(BOT_TOKEN));
    assert!(!shown.contains(AUDIO_URL));
    assert!(!shown.contains("files.slack.com"));
    assert!(quiet(&h.seen));
    let locked = logs.lock().expect("logs");
    let text = String::from_utf8_lossy(&locked);
    assert!(text.contains("a slack audio file did not download"));
    assert!(!text.contains(BOT_TOKEN));
    assert!(!text.contains("files.slack.com"));
}

#[tokio::test]
async fn an_unknown_voice_handle_is_unplayable() {
    let mut h = Harness::new(FakeApi::workspace(), installed_vault(), true);
    h.start();
    h.status(AdapterStatus::Ready).await;
    h.send(AdapterCommand::DownloadVoice {
        protocol: ProtocolId::Slack,
        file_id: 42,
    });
    let event = h
        .until("missing clip", |event| {
            matches!(event, AdapterEvent::VoiceFailed { file_id: 42, .. })
        })
        .await;
    assert!(matches!(
        event,
        AdapterEvent::VoiceFailed {
            stop: VoiceStop::Unplayable,
            ..
        }
    ));
    assert!(quiet(&h.seen));
    assert_eq!(h.api.with(|state| state.file_calls), 0);
}

#[tokio::test]
async fn a_second_download_waits_for_the_first() {
    let api = FakeApi::workspace();
    seed_audio(&api, "1700000011.000900");
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    api.with(|state| {
        state.file_script.push_back((200, b"ID3-once".to_vec()));
        state.file_started = Some(started_tx);
        state.file_hold = Some(release_rx);
    });
    let mut h = Harness::new(api, installed_vault(), true);
    let file_id = shown_audio(&mut h).await;
    h.send(AdapterCommand::DownloadVoice {
        protocol: ProtocolId::Slack,
        file_id,
    });
    tokio::time::timeout(Duration::from_secs(2), started_rx)
        .await
        .expect("download started")
        .expect("started signal");
    h.send(AdapterCommand::DownloadVoice {
        protocol: ProtocolId::Slack,
        file_id,
    });
    h.send(AdapterCommand::DownloadVoice {
        protocol: ProtocolId::Slack,
        file_id: 0,
    });
    h.until("unknown handle", |event| {
        matches!(event, AdapterEvent::VoiceFailed { file_id: 0, .. })
    })
    .await;
    assert_eq!(h.api.with(|state| state.file_calls), 1);
    release_tx.send(()).expect("release");
    h.until(
        "voice ready",
        |event| matches!(event, AdapterEvent::VoiceReady { file_id: seen, .. } if *seen == file_id),
    )
    .await;
    assert_eq!(h.api.with(|state| state.file_calls), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn a_revoked_download_does_not_stay_in_the_player_folder() {
    let api = FakeApi::workspace();
    seed_audio(&api, "1700000012.000900");
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    api.with(|state| {
        state.file_script.push_back((200, b"ID3-revoked".to_vec()));
        state.file_started = Some(started_tx);
        state.file_hold = Some(release_rx);
    });
    let dir = std::env::temp_dir()
        .join("thinwire-slack-voice-revoke")
        .join(std::process::id().to_string());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("voice dir");
    let vault = installed_vault();
    vault.set_secret(SlackSecretKey::AppToken, APP_TOKEN);
    let mut h = Harness::new(api, vault, true);
    h.voice_at(dir.clone());
    let file_id = shown_audio(&mut h).await;
    h.send(AdapterCommand::DownloadVoice {
        protocol: ProtocolId::Slack,
        file_id,
    });
    tokio::time::timeout(Duration::from_secs(2), started_rx)
        .await
        .expect("download started")
        .expect("started signal");
    h.socket.push(SlackInbound::Revoked);
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    release_tx.send(()).expect("release");
    let detail = h.status(AdapterStatus::Error).await;
    assert!(detail.contains("access ended"));
    let late = tokio::time::timeout(Duration::from_millis(300), h.rx.recv()).await;
    if let Ok(Some(event)) = late {
        assert!(
            !matches!(event, AdapterEvent::VoiceReady { file_id: seen, .. } if seen == file_id),
            "a revoked download became ready: {event:?}"
        );
        h.seen.push(event);
    }
    assert!(!h.seen.iter().any(|event| matches!(
        event,
        AdapterEvent::VoiceReady { file_id: seen, .. } if *seen == file_id
    )));
    let left = std::fs::read_dir(&dir)
        .expect("dir")
        .flatten()
        .any(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()));
    assert!(!left, "the revoked download wrote a file back");
    let _ = std::fs::remove_dir_all(&dir);
}

fn capture_debug() -> (
    std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    tracing::subscriber::DefaultGuard,
) {
    #[derive(Clone)]
    struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = Buf(std::sync::Arc::clone(&bytes));
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (bytes, guard)
}
