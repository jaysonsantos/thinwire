//! The `Core` handle: owns the state, the secret store, the settings, and
//! the adapter host. A frontend owns one `Core` on its own thread.
//!
//! `dispatch` and `pump` change memory and send on channels only. Keychain
//! I/O and settings writes run on `spawn_blocking`. Adapters run on the tokio
//! worker. So a frontend thread never waits on protocol or OS I/O.

use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "whatsapp-web")]
use thinwire_protocol::WhatsAppPhoneVault as PhoneVault;
use thinwire_protocol::{
    AccountAdapter, AccountFactory, AdapterCommand, AdapterEvent, AdapterHost, Arrival,
    ChatMessage, DiscordAdapter, DiscordSecretVault, HostSender, MessageTopic, ProtocolAdapter,
    ProtocolId, ProtocolKind, SlackAdapter, SlackSecretVault, TelegramSecretVault,
    WhatsAppPhoneVault,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::calls::CallAlert;
use crate::clock::Clock;
use crate::control::{Replier, Reply};
use crate::intent::{
    AuthField, DiscordIntent, Intent, SignalIntent, SlackIntent, TelegramIntent, WhatsAppIntent,
};
use crate::mutes::NotifyLevel;
use crate::notify::{
    ChatNow, Notification, Notifications, NotifyCommand, NotifyContext, NotifyKey,
};
use crate::secrets::SecretStore;
use crate::settings::Settings;
use crate::signal::{ChangeNotifier, ChangeSignal, WeakNotifier, change_channel};
use crate::state::{AuthScreen, SendStage, Snapshot};
use crate::view::View;

/// How often the keychain watch wakes frontends while attach runs. The
/// "unlock the keychain" text needs a redraw after one second.
const KEYCHAIN_WATCH_STEP: Duration = Duration::from_millis(250);
/// Poll step of [`Core::block_until_stopped`].
const STOP_POLL: Duration = Duration::from_millis(50);
/// Status line while the clients close.
const CLOSING_STATUS: &str = "Closing…";
/// First status line. The keychain backend does not change it.
const SECRET_STORE_STATUS_PREFIX: &str = "Sign in with Telegram to get started.";
/// Live forum messages kept until their topic row arrives. One entry is one
/// topic. A topic that never arrives must not keep message text.
const HELD_TOPIC_NOTICE_CAP: usize = 32;
/// Most live messages remembered for one topic while its row is missing.
const HELD_TOPIC_NOTICE_COUNT: u32 = 99;
/// How long a live forum message waits for its topic row. A later `pump`
/// then notifies with the group title. A row that arrives first still
/// decides the mute and the name. The desktop window calls `pump` from
/// `ThinwireApp::logic` and schedules the next frame with `IDLE_REPAINT`
/// (100 ms) in `crates/thinwire/src/app/mod.rs`. A quiet app releases the
/// hold on that timer.
const HELD_TOPIC_NOTICE_WAIT: Duration = Duration::from_secs(4);

/// Start-up input for [`Core::new`].
#[derive(Clone)]
pub struct CoreConfig {
    settings: Settings,
    memory_secrets: bool,
    clock: Clock,
    helpers: Option<HelperBuilder>,
    telegram_calls: Option<thinwire_protocol::TelegramCalls>,
}

impl std::fmt::Debug for CoreConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreConfig")
            .field("settings", &self.settings)
            .field("memory_secrets", &self.memory_secrets)
            .field("clock", &self.clock)
            .field("helpers", &self.helpers.is_some())
            .finish()
    }
}

/// The helper program paths from the settings, for [`HelperBuilder`].
#[derive(Debug, Clone, Default)]
pub struct HelperPaths {
    pub whatsapp: Option<std::path::PathBuf>,
    pub signal: Option<std::path::PathBuf>,
}

/// Builds the helper adapter of a WhatsApp or Signal account after account 0
/// (ADR 0014). The app gives it: the core crate does not depend on the
/// helper programs. Every WhatsApp account shares the phone vault.
pub type HelperBuilder = Arc<
    dyn Fn(ProtocolId, &Arc<WhatsAppPhoneVault>, &HelperPaths) -> Option<Box<dyn ProtocolAdapter>>
        + Send
        + Sync,
>;

/// The secret stores of the Telegram, Discord, and Slack accounts after
/// account 0. The host factory reads it when an account starts.
type AccountStores = Arc<std::sync::Mutex<std::collections::HashMap<ProtocolId, Arc<SecretStore>>>>;

impl CoreConfig {
    /// Settings from the platform config dir. Missing file means System.
    #[must_use]
    pub fn load() -> Self {
        Self::new(Settings::load())
    }

    /// Use settings the caller loaded, for example from a test path.
    #[must_use]
    pub const fn new(settings: Settings) -> Self {
        Self {
            settings,
            memory_secrets: false,
            clock: Clock::System,
            helpers: None,
            telegram_calls: None,
        }
    }

    /// The clock of the view. The app keeps [`Clock::System`]; the demo and
    /// tests use a fixed clock (#120).
    #[must_use]
    pub const fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Build the helper adapters of more WhatsApp and Signal accounts with
    /// `builder` (ADR 0014).
    #[must_use]
    pub fn with_helper_builder(mut self, builder: HelperBuilder) -> Self {
        self.helpers = Some(builder);
        self
    }

    /// Make and take Telegram voice calls with the call helper (ADR 0020).
    #[must_use]
    pub fn with_telegram_calls(mut self, calls: thinwire_protocol::TelegramCalls) -> Self {
        self.telegram_calls = Some(calls);
        self
    }

    /// Keep every secret in memory, as `THINWIRE_KEYRING=memory` does.
    /// For headless runs and tests. Nothing reaches the OS keychain.
    #[must_use]
    pub const fn with_memory_secrets(mut self) -> Self {
        self.memory_secrets = true;
        self
    }
}

/// Frontend-independent app core (ADR 0010).
///
/// # Threads
///
/// Call every method from the frontend thread (for example the egui UI
/// thread, or the `main` loop of a headless frontend). Do not call a method
/// from a task on the adapter runtime (the `runtime` given to
/// [`Core::new`]), and not inside `Runtime::block_on`. The methods are
/// synchronous and never yield: [`Core::block_until_stopped`] sleeps until
/// the adapters stop. On the adapter runtime, such a call holds a worker
/// thread that the adapters need, and it can wait for itself (#55).
///
/// To wait for a change, `block_on` only [`ChangeSignal::changed`], then call
/// [`Core::pump`] after `block_on` returns. The headless example does this.
pub struct Core {
    runtime: Handle,
    /// Command side of the host. It also delivers stamped login events.
    commands: HostSender,
    events: UnboundedReceiver<AdapterEvent>,
    state: Snapshot,
    settings: Settings,
    clock: Clock,
    /// Commands sent to the host, and events read from it. The demo compares
    /// them with its adapters' counts to know when it is idle (#120).
    commands_sent: std::sync::atomic::AtomicU64,
    events_read: u64,
    secrets: Arc<SecretStore>,
    /// The stores of the accounts after account 0 (ADR 0014).
    account_stores: AccountStores,
    /// New accounts keep their secrets in memory too.
    memory_secrets: bool,
    /// Accounts after account 0 whose saved session was resumed at start.
    resumed: std::collections::HashSet<ProtocolId>,
    /// Accounts that the user unlinked, and when, until their row leaves
    /// the linked state. An entry goes after [`UNLINK_WAIT`]: an unlink that
    /// failed must not end the account when it leaves the linked state
    /// later for another reason.
    unlinking: std::collections::HashMap<ProtocolId, Instant>,
    whatsapp_phone: Arc<WhatsAppPhoneVault>,
    notifier: ChangeNotifier,
    closing: bool,
    /// A wake at the earliest send deadline, so a frontend that waits on the
    /// change signal pumps then and the chat unlocks (PR #81 review).
    send_wake: Option<(Instant, tokio::task::JoinHandle<()>)>,
    /// A wake at the time a message search sends its request (#514), so a
    /// frontend that waits on the change signal pumps then.
    search_wake: Option<(Instant, tokio::task::JoinHandle<()>)>,
    /// Desktop notification rules and queue (#32).
    notify: Notifications,
    /// Live forum messages whose topic row is not in state yet. The row has
    /// the mute and the name, and it can arrive after the message.
    held_topic_notices: Vec<HeldTopicNotice>,
}

/// The live messages of one forum topic, kept until that topic's row arrives.
struct HeldTopicNotice {
    newest: HeldMessages,
    /// The ones that mention the user. In a chat where only a mention
    /// notifies, a later message without one must not hide them (#486).
    mentions: Option<HeldMessages>,
    /// When the first message of this topic was held. Later messages of the
    /// same topic do not move it, so a burst cannot stretch the wait.
    held_at: Instant,
}

/// The latest one of some held messages.
struct HeldMessages {
    message: ChatMessage,
    /// The number of messages before `message`.
    earlier: u32,
}

impl HeldMessages {
    const fn new(message: ChatMessage) -> Self {
        Self {
            message,
            earlier: 0,
        }
    }

    fn add(&mut self, message: ChatMessage) {
        self.message = message;
        self.earlier = self
            .earlier
            .saturating_add(1)
            .min(HELD_TOPIC_NOTICE_COUNT - 1);
    }
}

/// While the app closes, a send answer is logged: a failure as a warning.
/// The protocol and the chat id only, never the text (#238).
fn log_send_answer_at_close(event: &AdapterEvent) {
    match event {
        AdapterEvent::SendRejected {
            protocol,
            conversation_id,
            ..
        } => tracing::warn!(
            protocol = %protocol,
            chat = %thinwire_protocol::LogChatId(conversation_id),
            "send failed while closing"
        ),
        AdapterEvent::SendAccepted {
            protocol,
            conversation_id,
            ..
        } => tracing::info!(
            protocol = %protocol,
            chat = %thinwire_protocol::LogChatId(conversation_id),
            "send accepted while closing"
        ),
        _ => {}
    }
}

impl Core {
    /// Tell the adapter of the call that runs the sound devices.
    fn send_call_sound(&mut self) {
        if let Some(call) = self.state.call() {
            self.state
                .send_call_sound(call.protocol, self.settings.call_devices());
        }
    }
}

/// How long the core waits for the adapter to end an account after the
/// user unlinked it. The helpers wait 5 s for the service.
const UNLINK_WAIT: Duration = Duration::from_secs(30);

impl Core {
    /// Start the adapter host and the keychain attach on `runtime`.
    ///
    /// `THINWIRE_KEYRING=memory` keeps every secret in memory.
    ///
    /// It is [`Self::with_replacement_adapters`] with no replacement, so the
    /// store choice and the phone vault setup have one copy (#186).
    #[must_use]
    pub fn new(runtime: &Handle, config: CoreConfig) -> Self {
        Self::with_replacement_adapters(runtime, config, |_, _| Vec::new())
    }

    /// [`Self::new`] with other adapters in place of the MIT stubs: the
    /// helper adapters of `thinwire-protocol` with `whatsapp-web` and with
    /// `signal-local` (ADR 0013). It chooses the secret store and makes the
    /// phone vault for both constructors.
    ///
    /// `build` gets the core's WhatsApp phone vault and the settings: the
    /// pairing screen writes the vault and the WhatsApp adapter reads it. Each
    /// adapter that `build` returns replaces the stub with the same protocol
    /// id, and its capabilities replace the account row's. The core crate
    /// does not depend on the AGPL crates.
    #[must_use]
    pub fn with_replacement_adapters(
        runtime: &Handle,
        config: CoreConfig,
        build: impl FnOnce(&Arc<WhatsAppPhoneVault>, &Settings) -> Vec<Box<dyn ProtocolAdapter>>,
    ) -> Self {
        let secrets = if config.memory_secrets {
            Arc::new(SecretStore::memory())
        } else {
            SecretStore::for_ui(runtime)
        };
        let whatsapp_phone = Arc::new(WhatsAppPhoneVault::new());
        let replacements = build(&whatsapp_phone, &config.settings);
        let caps: Vec<_> = replacements
            .iter()
            .map(|adapter| adapter.capabilities())
            .collect();
        let mut core = Self::with_store(runtime, config, secrets, whatsapp_phone, replacements);
        for caps in caps {
            if let Some(row) = core
                .state
                .accounts
                .iter_mut()
                .find(|row| row.caps.id == caps.id)
            {
                row.detail = caps.detail.to_string();
                row.caps = caps;
            }
        }
        core
    }

    fn with_store(
        runtime: &Handle,
        config: CoreConfig,
        secrets: Arc<SecretStore>,
        whatsapp_phone: Arc<WhatsAppPhoneVault>,
        replacements: Vec<Box<dyn ProtocolAdapter>>,
    ) -> Self {
        let stores = AccountStores::default();
        let factory = account_factory(&stores, &config, &whatsapp_phone);
        let host = AdapterHost::spawn_with_accounts(
            runtime,
            Arc::clone(&secrets) as Arc<dyn TelegramSecretVault>,
            Arc::clone(&secrets) as Arc<dyn DiscordSecretVault>,
            Arc::clone(&secrets) as Arc<dyn SlackSecretVault>,
            Arc::clone(&whatsapp_phone),
            replacements,
            config.telegram_calls.clone(),
            Some(factory),
        );
        let telegram_calls = config
            .telegram_calls
            .as_ref()
            .filter(|calls| {
                thinwire_protocol::TelegramAdapter::uses_tdlib_hook() && calls.installed()
            })
            .map(thinwire_protocol::TelegramCalls::has_pictures);
        let mut core = Self::with_host(runtime, config, secrets, whatsapp_phone, host);
        core.account_stores = stores;
        // Before the other accounts: they copy the row of account 0.
        for row in &mut core.state.accounts {
            if row.caps.id.is(ProtocolKind::Telegram) {
                row.caps.calls = telegram_calls.is_some();
                row.caps.adapter_call_sound = telegram_calls.is_some();
                row.caps.voice_calls_only = telegram_calls == Some(false);
            }
        }
        core.restore_accounts();
        core
    }

    /// A core over a host that the caller spawned, for example with the demo
    /// adapters (#120).
    pub(crate) fn with_host(
        runtime: &Handle,
        config: CoreConfig,
        secrets: Arc<SecretStore>,
        whatsapp_phone: Arc<WhatsAppPhoneVault>,
        host: AdapterHost,
    ) -> Self {
        // `for_ui` only schedules keychain attach. A start can run before
        // that blocking read finishes, so arm Discord and Slack again once
        // a token is in memory. The hook sends a command; it does not touch
        // the OS store.
        bind_discord_after_hydrate(&secrets, &host);
        bind_slack_after_hydrate(&secrets, &host);
        let (notifier, _) = change_channel();
        let (commands, host_events) = host.into_parts();
        let events = forward_events(runtime, host_events, notifier.downgrade());
        watch_keychain(runtime, Arc::clone(&secrets), &notifier);
        let mut state = Snapshot::new();
        state.status_text = secret_store_status_text(secrets.backend_name());
        // The last choice of the chat list: every account, or one account.
        state.pane.all = config.settings.inbox_all();
        let mut core = Self {
            runtime: runtime.clone(),
            commands,
            events,
            state,
            account_stores: AccountStores::default(),
            memory_secrets: config.memory_secrets,
            resumed: std::collections::HashSet::new(),
            unlinking: std::collections::HashMap::new(),
            settings: config.settings,
            clock: config.clock,
            commands_sent: std::sync::atomic::AtomicU64::new(0),
            events_read: 0,
            secrets,
            whatsapp_phone,
            notifier,
            closing: false,
            send_wake: None,
            search_wake: None,
            notify: Notifications::new(),
            held_topic_notices: Vec::new(),
        };
        core.restore_signal_notice();
        core.restore_whatsapp_gate();
        core.sync_auto_media();
        core
    }

    /// Photos and videos download by themselves when the setting and the
    /// network allow it (`media_auto::allows`).
    fn sync_auto_media(&mut self) {
        let on =
            crate::media_auto::allows(self.settings.media_download(), self.state.network_cost());
        self.state.set_auto_media(on);
    }

    // region: accounts

    /// Start the accounts after account 0 that the settings list.
    fn restore_accounts(&mut self) {
        let saved = self.settings.extra_accounts().to_vec();
        for account in saved {
            self.register_account(account);
            self.resume_helper_account(account);
        }
        self.state
            .apply_account_order(self.settings.account_order());
    }

    /// Keep the saved order of the sidebar complete after an account came
    /// or went. With no saved order, the sidebar keeps the order of the build.
    fn save_account_order(&mut self) {
        if !self.settings.account_order().is_empty() {
            self.settings.set_account_order(self.state.account_order());
        }
    }

    /// A WhatsApp or Signal account after account 0 starts its helper at
    /// start when the user accepted the current gate copy. The helper opens
    /// a saved session with no QR code, as account 0 does.
    fn resume_helper_account(&mut self, account: ProtocolId) {
        let accepted = match account.kind() {
            #[cfg(feature = "whatsapp-web")]
            ProtocolKind::WhatsApp => {
                self.settings.whatsapp_gate_version() == crate::state::WHATSAPP_GATE_VERSION
            }
            #[cfg(feature = "signal-local")]
            ProtocolKind::Signal => {
                self.settings.signal_notice_version() == crate::signal_notice::SIGNAL_NOTICE_VERSION
            }
            _ => false,
        };
        if accepted {
            self.state.resume_helper_account(account);
        }
    }

    /// Make the store, the row, and the adapter of `account`. The store
    /// goes in the map before the host reads it in `AddAccount`.
    fn register_account(&mut self, account: ProtocolId) {
        if account.slot() == 0 || !self.state.add_account_row(account) {
            return;
        }
        if matches!(
            account.kind(),
            ProtocolKind::Telegram | ProtocolKind::Discord | ProtocolKind::Slack
        ) {
            let store = if self.memory_secrets {
                Arc::new(SecretStore::memory_for_account(account.slot()))
            } else {
                SecretStore::for_account(&self.runtime, account.slot())
            };
            self.bind_after_hydrate(account, &store);
            self.account_stores
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(account, store);
        }
        self.send(AdapterCommand::AddAccount { protocol: account });
    }

    /// A Discord or Slack account connects when its token is in memory, as
    /// account 0 does.
    fn bind_after_hydrate(&self, account: ProtocolId, store: &Arc<SecretStore>) {
        let commands = self.commands.clone();
        match account.kind() {
            ProtocolKind::Discord if DiscordAdapter::bot_inbox_compiled() => {
                store.on_discord_token_hydrated(move || {
                    let _ = commands.send(AdapterCommand::Connect { protocol: account });
                });
            }
            ProtocolKind::Slack if SlackAdapter::slack_oauth_compiled() => {
                store.on_slack_token_hydrated(move || {
                    let _ = commands.send(AdapterCommand::Connect { protocol: account });
                });
            }
            _ => {}
        }
    }

    /// The secret store of `account`. Account 0 uses the main store.
    fn store_of(&self, account: ProtocolId) -> Arc<SecretStore> {
        if account.slot() == 0 {
            return Arc::clone(&self.secrets);
        }
        self.account_stores
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&account)
            .cloned()
            .unwrap_or_else(|| Arc::clone(&self.secrets))
    }

    /// Every store: account 0 first.
    fn all_stores(&self) -> Vec<Arc<SecretStore>> {
        let mut stores = vec![Arc::clone(&self.secrets)];
        stores.extend(
            self.account_stores
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .cloned(),
        );
        stores
    }

    /// Add an account of `kind` and open its login. Account 0 when free.
    fn add_account(&mut self, kind: ProtocolKind) {
        // One login screen for each protocol: no new row while one is open.
        if self.state.login_open(kind) {
            self.state.status_text = format!(
                "Finish or cancel the open {} sign-in first.",
                kind.display_name()
            );
            return;
        }
        let Some(account) = self.state.account_to_add(kind) else {
            self.state.status_text = format!(
                "{} has {} accounts at most.",
                kind.display_name(),
                thinwire_protocol::MAX_ACCOUNT_SLOT + 1
            );
            return;
        };
        if !self.state.account_ids().contains(&account) {
            self.register_account(account);
            // No row and nothing in the settings before it links
            // ([`Self::save_finished_accounts`]).
            self.state.mark_unfinished(account);
        }
        if kind == ProtocolKind::Discord {
            // There is no login screen: the list shows the steps. The next
            // start reads the token, so the settings must name the account.
            if account.slot() != 0 {
                self.settings.add_extra_account(account);
                self.save_account_order();
            }
            return;
        }
        self.link_account(account);
    }

    /// Save each new account that linked: the next start makes its row.
    fn save_finished_accounts(&mut self) {
        for account in self.state.take_finished_accounts() {
            if account.slot() != 0 {
                self.settings.add_extra_account(account);
                self.save_account_order();
            }
        }
    }

    /// Open the login screen of `account`.
    fn link_account(&mut self, account: ProtocolId) {
        let store = self.store_of(account);
        self.state.open_login(account, &store);
    }

    /// Remove an account after account 0 that is not linked.
    fn remove_account(&mut self, account: ProtocolId) {
        if account.slot() == 0 || self.state.protocol_is_linked(account) {
            return;
        }
        self.state.end_login_of(account);
        self.send(AdapterCommand::RemoveAccount { protocol: account });
        self.state.remove_account_row(account);
        self.account_stores
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&account);
        self.resumed.remove(&account);
        self.settings.remove_extra_account(account);
        self.save_account_order();
    }

    /// The user unlinks `account`. The adapter logs out and removes what
    /// is saved. [`Self::finish_unlinks`] runs when the row leaves the
    /// linked state.
    fn unlink_account(&mut self, account: ProtocolId) {
        if self.state.unlink_account(account) {
            self.unlinking.insert(account, Instant::now());
        }
    }

    /// End each unlink whose row left the linked state. The thinwire mutes
    /// of the account go: the next account must not get them. An account
    /// after account 0 leaves the sidebar and the settings, as Remove does.
    /// Account 0 leaves the sidebar and stays in Add account. When no other
    /// account of its protocol is linked, the saved gate acceptance goes too, so
    /// the next start does not start the helper by itself.
    fn finish_unlinks(&mut self) {
        self.unlinking
            .retain(|_, since| since.elapsed() < UNLINK_WAIT);
        let done: Vec<ProtocolId> = self
            .unlinking
            .keys()
            .copied()
            .filter(|account| !self.state.protocol_is_linked(*account))
            .collect();
        for account in done {
            self.unlinking.remove(&account);
            let last = !self.state.account_ids().into_iter().any(|other| {
                other != account
                    && other.same_protocol(account)
                    && self.state.protocol_is_linked(other)
            });
            let forget_gate = account.slot() == 0 && last;
            self.state.finish_unlink(account, forget_gate);
            self.settings.forget_chat_mutes(account);
            self.drop_held_topic_notices(account);
            if forget_gate && account.is(ProtocolKind::WhatsApp) {
                self.settings.set_whatsapp_gate_version(0);
            }
            if account.slot() != 0 {
                // The adapter removed the saved session or token from the
                // store of the account. Write that to the keychain before
                // the store leaves the map: the flush of the pump does not
                // see it after that.
                self.store_of(account).spawn_os_flush(&self.runtime);
                self.remove_account(account);
            }
        }
    }

    /// Resume the saved Telegram session of an account after account 0 once
    /// its keychain read ended. No screen opens: the row links.
    fn resume_accounts(&mut self) {
        let waiting: Vec<(ProtocolId, Arc<SecretStore>)> = self
            .account_stores
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(account, _)| {
                account.is(ProtocolKind::Telegram) && !self.resumed.contains(*account)
            })
            .map(|(account, store)| (*account, Arc::clone(store)))
            .collect();
        for (account, store) in waiting {
            if !store.attach_settled() {
                continue;
            }
            self.resumed.insert(account);
            self.state.resume_account(account, &store);
        }
    }

    // endregion: accounts

    /// A saved acceptance of the current WhatsApp ban gate starts the helper,
    /// and the helper opens the saved session. Another saved copy, or none,
    /// starts nothing: the user opens the gate on the next link.
    fn restore_whatsapp_gate(&mut self) {
        #[cfg(feature = "whatsapp-web")]
        if self.settings.whatsapp_gate_version() == crate::state::WHATSAPP_GATE_VERSION {
            self.state.restore_whatsapp_gate();
        }
    }

    /// A saved acceptance of the current Signal notice starts the helper.
    /// A different saved version shows the notice again and does not start
    /// the helper. No saved version leaves the notice closed until the user
    /// opens it. Accepting the notice is the opt-in.
    fn restore_signal_notice(&mut self) {
        #[cfg(feature = "signal-local")]
        {
            let stored = self.settings.signal_notice_version();
            let current = crate::signal_notice::SIGNAL_NOTICE_VERSION;
            if stored == current {
                self.state.restore_signal_notice();
            } else if stored != 0 {
                // The copy changed. Show the notice. This is not a user
                // re-show, so the saved hash stays until they accept or clear.
                self.state.show_outdated_signal_notice();
            }
        }
    }

    /// Write the Signal notice acceptance when the user accepts it. Drop the
    /// saved hash only after Cancel or an explicit re-show. A session end
    /// clears the in-memory flag and leaves the saved hash. A stored hash of
    /// an older copy stays until the user accepts the new one or clears it.
    fn sync_signal_notice(&mut self) {
        #[cfg(feature = "signal-local")]
        {
            let current = crate::signal_notice::SIGNAL_NOTICE_VERSION;
            let forget = self.state.take_signal_notice_forget();
            if self.state.signal_notice_acknowledged() {
                self.settings.set_signal_notice_version(current);
            } else if forget {
                self.settings.set_signal_notice_version(0);
            }
        }
    }

    /// A new change signal. It fires after adapter events, keychain progress,
    /// and each [`Self::dispatch`].
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    #[must_use]
    pub fn signal(&self) -> ChangeSignal {
        self.notifier.subscribe()
    }

    /// Commands sent to the host and events read from it (#120).
    pub(crate) fn work_counts(&self) -> (u64, u64) {
        (
            self.commands_sent.load(std::sync::atomic::Ordering::SeqCst),
            self.events_read,
        )
    }

    /// The state, for the demo scenarios (#120).
    pub(crate) const fn state_mut(&mut self) -> &mut Snapshot {
        &mut self.state
    }

    /// Apply one adapter event. Snapshots and tests use it. A frontend uses
    /// [`Self::pump`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn apply_event(&mut self, event: AdapterEvent) {
        self.state.apply(event);
        self.state.sync_viewed();
    }

    /// The state for this redraw.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    #[must_use]
    pub fn view(&self) -> View<'_> {
        View {
            state: &self.state,
            secrets: &self.secrets,
            settings: &self.settings,
            clock: self.clock,
        }
    }

    /// Run `draw` with a view of the other pane of the split view: its
    /// account, chat, topic, search, and draft are the selection of that
    /// view. Nothing else changes, and the selection is back when this
    /// returns. `None` with no split.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn with_other_pane<T>(&mut self, draw: impl FnOnce(&View<'_>) -> T) -> Option<T> {
        self.state.check_split();
        self.state.split()?;
        self.state.enter_other_pane();
        let drawn = draw(&self.view());
        self.state.leave_other_pane();
        Some(drawn)
    }

    /// Answer a send request of the control endpoint (ADR 0018). The answer
    /// comes when the account takes or refuses the message, so `replier`
    /// can stay open after this returns.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn control_send(&mut self, account: &str, chat: &str, text: &str, replier: Replier) {
        if !self.view().local_control() {
            replier.send(Reply::off());
        } else if !self.view().local_control_send() {
            replier.send(Reply::send_off());
        } else {
            self.state.control_send(account, chat, text, replier);
            self.flush();
        }
    }

    /// Apply the adapter events that arrived and run time-based checks.
    /// Returns true when the state changed: an event was applied, a send
    /// with no answer expired, a forum notice that waited for its topic
    /// row was released, or a person stopped typing.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn pump(&mut self) -> bool {
        // Expire first, then apply the queued events. A late answer then meets
        // an expired send, whatever the frontend's timing (PR #81 review).
        // Record the keychain before those events. A denial in this pump
        // then knows if the app keychain was already ready.
        let keychain_ready = self.secrets.attach_settled() && !self.secrets.read_failed();
        self.state.note_app_keychain_ready(keychain_ready);
        let expired = self.state.expire_sends();
        let typing = self.state.expire_typing(Instant::now());
        let mut applied = false;
        while let Ok(event) = self.events.try_recv() {
            self.events_read += 1;
            // The login epoch check runs here, on the thread that sends
            // Cancel, not in the forward task (issue #42, PR #49).
            if let Some(event) = self.commands.deliver(event) {
                if self.closing {
                    log_send_answer_at_close(&event);
                }
                let live = match &event {
                    AdapterEvent::MessageReceived { message }
                        if message.arrival == Arrival::Live =>
                    {
                        Some(message.clone())
                    }
                    _ => None,
                };
                if let AdapterEvent::ConversationMoved { protocol, from, to } = &event {
                    self.settings.move_chat_mute(*protocol, from, to);
                }
                self.state.apply(event);
                if let Some(message) = live {
                    self.notify_message(&message);
                }
                applied = true;
            }
        }
        self.save_finished_accounts();
        self.finish_unlinks();
        for protocol in self.state.take_ended_accounts() {
            // The next account must not get these mutes (#153 review).
            self.settings.forget_chat_mutes(protocol);
            self.drop_held_topic_notices(protocol);
        }
        // After the batch: a topic row in this pump frees its message, and a
        // row that never arrives gives up after [`HELD_TOPIC_NOTICE_WAIT`].
        let released = self.release_held_topic_notices();
        // Only after the queued answers: a late accept that was queued in
        // time still finds its send (#90 item 3).
        self.state.prune_late_answers();
        if let Some(text) =
            refreshed_secret_store_status(&self.state.status_text, self.secrets.backend_name())
        {
            self.state.status_text = text;
        }
        self.state.poll_resume(&self.secrets);
        self.resume_accounts();
        self.resume_denied_store_keys();
        self.state.sync_viewed();
        self.state.sync_timeout_hint();
        self.sync_notifications();
        // A jump to a found message asks for its next page when the wait
        // of its anchor ended.
        if self.state.jump_waits() {
            self.state.resume_jump();
        }
        // The text of a search stopped for the delay: its request goes out.
        let now = Instant::now();
        self.state.sync_message_search(now);
        let searched = self.state.send_due_searches(now);
        self.flush();
        applied || expired || released || typing || searched
    }

    /// Notifications for the frontend to show or remove, oldest first
    /// (#32). A frontend that shows none can skip this call.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn take_notify(&mut self) -> Vec<NotifyCommand> {
        self.notify.take()
    }

    fn notify_message(&mut self, message: &ChatMessage) {
        // A forum topic's mute and name live on its row. That row is empty
        // until it is loaded, including when the forum was never opened.
        // Notifying now would use the bare group title and miss a mute.
        // The notice waits, and a later pump uses the group title if the
        // row does not arrive.
        if self.topic_row_pending(message) {
            self.hold_topic_notice(message.clone());
            return;
        }
        self.notify_with_topic(message);
    }

    /// A live forum message whose chat is listed and whose topic row is not.
    fn topic_row_pending(&self, message: &ChatMessage) -> bool {
        if message.arrival != Arrival::Live || message.outbound {
            return false;
        }
        let Some(topic @ MessageTopic::Forum(_)) = message.topic else {
            return false;
        };
        self.state
            .conversation(message.protocol, &message.conversation_id)
            .is_some()
            && self
                .state
                .topic(message.protocol, &message.conversation_id, topic)
                .is_none()
    }

    fn hold_topic_notice(&mut self, message: ChatMessage) {
        let Some(topic) = message.topic else {
            return;
        };
        let mention = message.mentions_me.then(|| message.clone());
        if let Some(held) = self.held_topic_notices.iter_mut().find(|held| {
            let first = &held.newest.message;
            first.protocol == message.protocol
                && first.conversation_id == message.conversation_id
                && first.topic == Some(topic)
        }) {
            held.newest.add(message);
            match (&mut held.mentions, mention) {
                (Some(mentions), Some(mention)) => mentions.add(mention),
                (mentions @ None, Some(mention)) => *mentions = Some(HeldMessages::new(mention)),
                (_, None) => {}
            }
            return;
        }
        if self.held_topic_notices.len() >= HELD_TOPIC_NOTICE_CAP {
            self.held_topic_notices.remove(0);
        }
        self.held_topic_notices.push(HeldTopicNotice {
            newest: HeldMessages::new(message),
            mentions: mention.map(HeldMessages::new),
            held_at: Instant::now(),
        });
    }

    /// Notify held forum messages whose topic row is now known. A row that
    /// is still missing after [`HELD_TOPIC_NOTICE_WAIT`] notifies with the
    /// group title. Drop a hold whose chat or session is gone: there is
    /// nothing left to title.
    ///
    /// `true` when a hold was released. The caller reports that from `pump`.
    fn release_held_topic_notices(&mut self) -> bool {
        let now = Instant::now();
        let pending = std::mem::take(&mut self.held_topic_notices);
        let mut keep = Vec::new();
        let mut released = false;
        for held in pending {
            let message = &held.newest.message;
            let Some(topic) = message.topic else {
                continue;
            };
            if !self.state.has_session(message.protocol)
                || self
                    .state
                    .conversation(message.protocol, &message.conversation_id)
                    .is_none()
            {
                continue;
            }
            let row_ready = self
                .state
                .topic(message.protocol, &message.conversation_id, topic)
                .is_some();
            let waited = now.saturating_duration_since(held.held_at) >= HELD_TOPIC_NOTICE_WAIT;
            if row_ready || waited {
                // One call per message that waited. The queue keeps one
                // notification per topic (the key includes the topic) and
                // adds one to its count on each call. A second topic of the
                // same chat is a different notification.
                //
                // A topic row that arrives after this wait does not change
                // the title. The notice already shows the group title. That
                // is intended.
                let notice = if self.only_mentions_notify(message) {
                    held.mentions
                } else {
                    Some(held.newest)
                };
                if let Some(notice) = notice {
                    for _ in 0..notice.earlier.saturating_add(1) {
                        self.notify_with_topic(&notice.message);
                    }
                }
                released = true;
            } else {
                keep.push(held);
            }
        }
        self.held_topic_notices = keep;
        released
    }

    fn drop_held_topic_notices(&mut self, protocol: ProtocolId) {
        self.held_topic_notices
            .retain(|held| held.newest.message.protocol != protocol);
    }

    /// No message without a mention notifies in the chat of `message`.
    fn only_mentions_notify(&self, message: &ChatMessage) -> bool {
        self.state
            .conversation(message.protocol, &message.conversation_id)
            .is_some_and(|row| row.muted)
            || self
                .settings
                .chat_mutes()
                .level(message.protocol, &message.conversation_id)
                != NotifyLevel::All
    }

    fn notify_with_topic(&mut self, message: &ChatMessage) {
        let topic_name = message.topic.and_then(|topic| {
            self.state
                .topic(message.protocol, &message.conversation_id, topic)
                .map(|row| row.name.clone())
        });
        let topic_muted = message.topic.is_some_and(|topic| {
            let id = thinwire_protocol::topic_mute_id(&message.conversation_id, topic);
            let protocol_muted = self
                .state
                .topic(message.protocol, &message.conversation_id, topic)
                .is_some_and(|row| row.muted);
            protocol_muted || self.settings.chat_mutes().contains(message.protocol, &id)
        });
        let ctx = NotifyContext {
            enabled: self.settings.notifications(),
            preview: self.settings.notification_preview(),
            window_focused: self.notify.window_focused(),
            viewed: self.state.viewed(),
            viewed_topic: self.state.viewed_topic(),
            also_shown: self.state.split_other_chat(),
            has_session: self.state.has_session(message.protocol),
            level: self
                .settings
                .chat_mutes()
                .level(message.protocol, &message.conversation_id),
            topic_muted,
            topic_name: topic_name.as_deref(),
            sender: self.state.sender_name(message),
            now: unix_now(),
        };
        let chat = self
            .state
            .conversation(message.protocol, &message.conversation_id);
        // `on_message` logs the result: never the chat, the sender, or the text.
        let _ = self.notify.on_message(message, chat, &ctx);
    }

    /// The notification of a call. A window with the focus shows the call
    /// itself.
    fn notify_calls(&mut self) {
        for (protocol, alert) in self.state.take_call_alerts() {
            let key = |conversation_id| NotifyKey {
                protocol,
                conversation_id,
                topic: None,
            };
            match alert {
                CallAlert::Show {
                    conversation_id,
                    title,
                    text,
                } => {
                    let chat = self.state.conversation(protocol, &conversation_id);
                    let muted = chat.is_some_and(|row| row.muted)
                        || self
                            .settings
                            .chat_mutes()
                            .contains(protocol, &conversation_id);
                    if self.notify.window_focused() || !self.settings.notifications() || muted {
                        continue;
                    }
                    let avatar = chat.map(|row| row.avatar.clone()).unwrap_or_default();
                    self.notify.show_call(Notification {
                        key: key(conversation_id),
                        title,
                        sender: None,
                        preview: text.into(),
                        count: 1,
                        avatar,
                    });
                }
                CallAlert::Dismiss { conversation_id } => {
                    self.notify.dismiss_call(&key(conversation_id));
                }
            }
        }
    }

    fn sync_notifications(&mut self) {
        self.notify_calls();
        let state = &self.state;
        let viewed = state
            .viewed()
            .map(|(protocol, id)| (protocol, id, state.viewed_topic()));
        self.notify.sync(
            viewed,
            |protocol| state.has_session(protocol),
            |key| {
                // A topic row carries that topic's unread. A notice that
                // fell back to the group title has no row yet: the chat
                // decides, so the notice is not dropped as soon as it shows.
                if let Some(topic) = key.topic
                    && let Some(row) = state.topic(key.protocol, &key.conversation_id, topic)
                {
                    return ChatNow::Listed { unread: row.unread };
                }
                match state.conversation(key.protocol, &key.conversation_id) {
                    Some(row) => ChatNow::Listed { unread: row.unread },
                    None => ChatNow::Gone,
                }
            },
        );
    }

    /// Apply one user action, then queue its commands for the worker.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn dispatch(&mut self, intent: Intent) {
        // These open something in the inbox, so the list over it closes.
        if self.state.adding_account()
            && matches!(
                intent,
                Intent::SelectProtocol(_)
                    | Intent::SelectAll
                    | Intent::SelectRetainedSignal(_)
                    | Intent::JumpToChat { .. }
                    | Intent::OpenFromNotification(_)
            )
        {
            self.state.close_add_list();
        }
        match intent {
            Intent::SelectProtocol(protocol) => {
                self.state.select_protocol(protocol);
                self.settings.set_inbox_all(self.state.pane.all);
            }
            Intent::SelectAll => {
                self.state.select_all();
                self.settings.set_inbox_all(self.state.pane.all);
            }
            Intent::OpenAddAccount => self.state.open_add_list(),
            Intent::CloseAddAccount => self.state.close_add_list(),
            Intent::AddAccount(kind) => self.add_account(kind),
            Intent::LinkAccount(account) => self.link_account(account),
            Intent::RemoveAccount(account) => self.remove_account(account),
            Intent::UnlinkAccount(account) => self.unlink_account(account),
            Intent::SelectRetainedSignal(slot) => {
                self.state.select_retained_signal(slot);
                self.settings.set_inbox_all(self.state.pane.all);
            }
            Intent::SelectConversation { id } => self.state.select_conversation(id),
            Intent::JumpToChat {
                protocol,
                conversation_id,
            } => self.state.jump_to_chat(protocol, conversation_id),
            Intent::SelectTopic {
                conversation_id,
                topic,
            } => {
                let _ = self.state.select_topic(conversation_id, topic);
            }
            Intent::CloseTopic { conversation_id } => {
                if self.state.pane.conversation.as_deref() == Some(conversation_id.as_str()) {
                    self.state.close_open_topic();
                }
            }
            Intent::MoveInbox { delta } => self.state.move_inbox_selection(delta),
            Intent::FocusInbox { id } => self.state.focus_inbox_row(id),
            Intent::SetSearch(text) => self.state.set_search(text.into_inner()),
            Intent::SetChatFind(text) => self.state.set_chat_find(text.into_inner()),
            Intent::SetChatFindOpen(open) => self.state.set_chat_find_open(open),
            Intent::SetChatFindHighlight(highlight) => {
                self.state.set_chat_find_highlight(highlight)
            }
            Intent::Refresh => self.state.refresh_visible(),
            Intent::DismissError => self.state.error = None,
            Intent::Key(key) => self.state.center_key(key, &self.secrets),
            Intent::SetDraft {
                protocol,
                conversation_id,
                topic,
                text,
            } => {
                self.state
                    .set_draft(protocol, &conversation_id, topic, text.into_inner());
                if self.settings.send_typing() {
                    self.state
                        .send_typing(protocol, &conversation_id, topic, Instant::now());
                }
                self.state.ask_members(protocol, &conversation_id, topic);
            }
            Intent::AddAttachments {
                protocol,
                conversation_id,
                topic,
                paths,
            } => self
                .state
                .add_attachments(protocol, &conversation_id, topic, paths),
            Intent::RemoveAttachment {
                protocol,
                conversation_id,
                topic,
                index,
            } => self
                .state
                .remove_attachment(protocol, &conversation_id, topic, index),
            Intent::SendDraft {
                protocol,
                conversation_id,
                topic,
            } => {
                if self
                    .state
                    .is_selected_thread(protocol, &conversation_id, topic)
                {
                    // A send shows that the user looks at the thread.
                    self.state.see_newest();
                    self.state.send_compose();
                } else {
                    tracing::warn!("send dropped: its chat is no longer selected");
                }
            }
            Intent::Retry { message_id } => self.state.retry_send(&message_id),
            Intent::LoadOlderMessages {
                protocol,
                conversation_id,
                topic,
            } => {
                if self
                    .state
                    .is_selected_thread(protocol, &conversation_id, topic)
                {
                    self.state.load_older();
                }
            }
            Intent::RetryKeychain => self.state.retry_keychain(),
            Intent::SetTheme(theme) => self.settings.set_theme(theme),
            Intent::Shutdown => self.shutdown(),
            Intent::WindowFocus(focused) => {
                self.notify.set_focus(focused);
                self.state.set_window_focus(focused);
            }
            Intent::SeenNewest => self.state.see_newest(),
            Intent::OpenFromNotification(key) => {
                self.state
                    .open_notified(key.protocol, &key.conversation_id, key.topic);
                self.notify.dismiss(&key);
            }
            Intent::SetNotifications(on) => {
                self.settings.set_notifications(on);
                if !on {
                    self.notify.clear_all();
                }
            }
            Intent::SetNotificationPreview(on) => {
                self.settings.set_notification_preview(on);
                if !on {
                    self.notify.hide_previews();
                }
            }
            Intent::SetRailCollapsed(collapsed) => self.settings.set_rail_collapsed(collapsed),
            Intent::OpenSplit(protocol) => self.state.open_split(protocol),
            Intent::CloseSplit => self.state.close_split(),
            Intent::FocusOtherPane => self.state.focus_other_pane(),
            Intent::MoveAccount { account, up } => {
                if self.state.move_account(account, up) {
                    self.settings.set_account_order(self.state.account_order());
                }
            }
            Intent::SetSendTyping(on) => {
                self.settings.set_send_typing(on);
                if !on {
                    self.state.stop_typing(Instant::now());
                }
            }
            Intent::StartCall {
                protocol,
                conversation_id,
                video,
            } => {
                self.state
                    .send_call_sound(protocol, self.settings.call_devices());
                self.state.start_call(protocol, &conversation_id, video);
            }
            Intent::AnswerCall { video } => {
                self.send_call_sound();
                self.state.answer_call(video);
            }
            Intent::EndCall => self.state.end_call(),
            Intent::SetCallMuted(muted) => self.state.set_call_muted(muted),
            Intent::SetCallCamera(on) => self.state.set_call_camera(on),
            Intent::SetCallDevice { kind, device } => {
                self.settings.set_call_device(kind, device);
                self.send_call_sound();
            }
            Intent::SetUnreadBadge(on) => self.settings.set_unread_badge(on),
            Intent::SetLocalControl(on) => self.settings.set_local_control(on),
            Intent::SetLocalControlUi(on) => self.settings.set_local_control_ui(on),
            Intent::SetLocalControlSend(on) => self.settings.set_local_control_send(on),
            Intent::SetPersonColors(on) => self.settings.set_person_colors(on),
            Intent::SetLinkPreviews(on) => self.settings.set_link_previews(on),
            Intent::SetMediaDownload(value) => {
                self.settings.set_media_download(value);
                self.sync_auto_media();
            }
            Intent::SetNetworkCost(cost) => {
                self.state.set_network_cost(cost);
                self.sync_auto_media();
            }
            Intent::UseEmoji(emoji) => self.settings.use_emoji(&emoji),
            Intent::SetNotifyLevel {
                protocol,
                conversation_id,
                level,
            } => {
                self.settings
                    .set_notify_level(protocol, &conversation_id, level);
                if level == NotifyLevel::Nothing {
                    // A notification of this chat, or of this topic, goes away.
                    self.notify.dismiss_muted(protocol, &conversation_id);
                }
            }
            Intent::MarkChatRead {
                protocol,
                conversation_id,
            } => self.state.mark_chat_read(protocol, &conversation_id),
            Intent::PressButton {
                protocol,
                conversation_id,
                message_id,
                data,
            } => self
                .state
                .press_button(protocol, &conversation_id, &message_id, data),
            Intent::SendKeyboardText {
                protocol,
                conversation_id,
                text,
            } => self
                .state
                .send_keyboard_text(protocol, &conversation_id, &text),
            Intent::CloseButtonNotice => self.state.close_button_notice(),
            Intent::RestartHelper(protocol) => self.state.restart_helper(protocol),
            Intent::RetryStoreKey(protocol) => self.state.retry_store_key(protocol),
            Intent::ShowNotice(protocol) => self.state.open_notice_review(protocol),
            Intent::CloseNotice => self.state.close_notice_review(),
            Intent::LoadPhoto {
                protocol,
                conversation_id,
                message_id,
                file_id,
            } => self
                .state
                .load_photo(protocol, &conversation_id, &message_id, file_id),
            Intent::LoadAvatar {
                protocol,
                conversation_id,
                file_id,
            } => self.state.load_avatar(protocol, &conversation_id, file_id),
            Intent::LoadChatPicture {
                protocol,
                conversation_id,
            } => self.state.load_chat_picture(protocol, &conversation_id),
            Intent::LoadUserAvatar {
                protocol,
                user,
                file_id,
            } => self.state.load_user_avatar(protocol, user, file_id),
            Intent::PlayAudio {
                protocol,
                conversation_id,
                message_id,
                file_id,
            } => self
                .state
                .play_audio(protocol, &conversation_id, &message_id, file_id),
            Intent::PlayVideo {
                protocol,
                conversation_id,
                message_id,
                file_id,
            } => self
                .state
                .play_video(protocol, &conversation_id, &message_id, file_id),
            Intent::DownloadDocument {
                protocol,
                conversation_id,
                message_id,
                file_id,
            } => self
                .state
                .download_document(protocol, &conversation_id, &message_id, file_id),
            Intent::ReplyTo {
                protocol,
                conversation_id,
                message_id,
            } => self
                .state
                .begin_reply(protocol, &conversation_id, &message_id),
            Intent::CancelReply => self.state.cancel_reply(),
            Intent::JumpToMessage {
                protocol,
                conversation_id,
                message_id,
            } => {
                if self.state.pane.protocol == protocol
                    && self.state.pane.conversation.as_deref() == Some(conversation_id.as_str())
                {
                    self.state.jump_to_message(&message_id);
                }
            }
            Intent::OpenFoundMessage {
                protocol,
                conversation_id,
                topic,
                message_id,
            } => self
                .state
                .open_found_message(protocol, &conversation_id, topic, &message_id),
            Intent::EditMessage {
                protocol,
                conversation_id,
                message_id,
            } => self
                .state
                .begin_edit(protocol, &conversation_id, &message_id),
            Intent::CancelEdit => self.state.cancel_edit(),
            Intent::SelectMessage {
                protocol,
                conversation_id,
                message_id,
            } => self
                .state
                .toggle_selection(protocol, &conversation_id, &message_id),
            Intent::ClearSelection => self.state.clear_selection(),
            Intent::OpenForward {
                protocol,
                conversation_id,
                message_id,
            } => self
                .state
                .open_forward(protocol, &conversation_id, message_id.as_deref()),
            Intent::SetForwardQuery(query) => self.state.set_forward_query(query.into_inner()),
            Intent::ForwardTo { conversation_id } => self.state.forward_to(&conversation_id),
            Intent::CancelForward => self.state.cancel_forward(),
            Intent::ForwardToTopic { topic } => {
                self.state
                    .forward_to_topic(thinwire_protocol::ForwardTopic::Topic(topic));
            }
            Intent::ForwardToNewTopic { name } => {
                self.state
                    .forward_to_topic(thinwire_protocol::ForwardTopic::New(name.into_inner()));
            }
            Intent::ForwardBack => self.state.forward_back(),
            Intent::DeleteMessage {
                protocol,
                conversation_id,
                message_id,
                for_everyone,
            } => self
                .state
                .delete_message(protocol, &conversation_id, &message_id, for_everyone),
            Intent::React {
                protocol,
                conversation_id,
                message_id,
                emoji,
                add,
            } => self
                .state
                .react(protocol, &conversation_id, &message_id, &emoji, add),
            Intent::Telegram(intent) => self.telegram(intent),
            Intent::WhatsApp(intent) => self.whatsapp(intent),
            Intent::Discord(DiscordIntent::Connect) => {
                self.state.queue(AdapterCommand::Connect {
                    protocol: ProtocolId::Discord,
                });
            }
            Intent::Slack(SlackIntent::Connect) => self.link_account(ProtocolId::Slack),
            Intent::Slack(SlackIntent::Cancel) => self.state.cancel_slack_install(),
            Intent::Signal(intent) => self.signal_gate(intent),
        }
        self.state.sync_viewed();
        self.state.sync_timeout_hint();
        self.sync_notifications();
        // A new search text starts the wait before its request.
        self.state.sync_message_search(Instant::now());
        self.flush();
        self.notifier.notify();
    }

    /// Chat to focus the compose field on, once.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn take_focus_compose(&mut self) -> bool {
        self.state.take_focus_compose()
    }

    /// An address that a bot answer asks the frontend to open, once.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn take_open_url(&mut self) -> Option<String> {
        self.state.take_open_url()
    }

    /// The selected row moved; scroll it into view, once.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn take_scroll_to_selected(&mut self) -> bool {
        self.state.take_scroll_to_selected()
    }

    /// A reply quote was clicked; scroll its message into view, once.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn take_scroll_to_message(&mut self) -> Option<String> {
        self.state.take_scroll_to_message()
    }

    /// The keyboard highlight moved; scroll that row into view, once.
    pub fn take_scroll_to_focused(&mut self) -> bool {
        self.state.take_scroll_to_focused()
    }

    /// Start a keychain flush of the persistent keys on the runtime. The
    /// caller does not wait. The app calls it last at exit.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn flush_keychain(&self) {
        for store in self.all_stores() {
            store.spawn_os_flush(&self.runtime);
        }
    }

    /// [`Self::flush_keychain`] for another thread, for example an exit
    /// watchdog that runs while the frontend thread is stuck. The hook only
    /// spawns the flush on the runtime; it does not wait for it.
    pub fn keychain_flush_hook(&self) -> impl FnOnce() + Send + 'static {
        let stores = self.all_stores();
        let runtime = self.runtime.clone();
        move || {
            for store in stores {
                store.spawn_os_flush(&runtime);
            }
        }
    }

    /// Every adapter answered [`Intent::Shutdown`] with `Stopped`.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    #[must_use]
    pub fn stopped(&self) -> bool {
        self.state.all_stopped()
    }

    /// A send or retry still waits for its adapter's answer, or a Telegram
    /// send waits for the server's confirm. The app logs it when the close
    /// deadline passes before the adapters stopped.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    #[must_use]
    pub fn sending(&self) -> bool {
        self.state.next_send_deadline().is_some()
    }

    /// Log each send that has no final answer yet: the protocol and the chat
    /// id, never the text. Call it once at exit, after the last pump. A send
    /// is then never lost without a trace (#238).
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn log_unfinished_sends(&self) {
        for send in self.state.unfinished_sends() {
            match send.stage {
                SendStage::NoAnswer => tracing::warn!(
                    protocol = %send.protocol,
                    chat = %thinwire_protocol::LogChatId(&send.chat),
                    "send abandoned at exit: the protocol did not answer before the close limit"
                ),
                SendStage::NotConfirmed => tracing::warn!(
                    protocol = %send.protocol,
                    chat = %thinwire_protocol::LogChatId(&send.chat),
                    "send not confirmed by the server at exit; TDLib keeps it in its message database"
                ),
            }
        }
    }

    /// Shut down and wait up to `timeout` for the clients to close.
    ///
    /// Blocks the caller. Use it only after the window is gone. Never call
    /// it on the adapter runtime: it waits for tasks that run there. A
    /// `spawn_blocking` thread is fine.
    ///
    /// Frontend thread only. See [`Core`] "Threads".
    pub fn block_until_stopped(&mut self, timeout: Duration) -> bool {
        self.shutdown();
        let deadline = Instant::now() + timeout;
        loop {
            self.pump();
            if self.stopped() {
                return true;
            }
            if Instant::now() >= deadline {
                tracing::warn!("adapters did not close before exit");
                return false;
            }
            std::thread::sleep(STOP_POLL);
        }
    }

    fn shutdown(&mut self) {
        if self.closing {
            return;
        }
        self.closing = true;
        for send in self.state.unfinished_sends() {
            tracing::info!(
                protocol = %send.protocol,
                chat = %thinwire_protocol::LogChatId(&send.chat),
                "send in flight at close; waiting for its answer"
            );
        }
        self.notify.close();
        // Every adapter closes its sessions (TDLib, the WhatsApp session,
        // Discord, Slack) and answers `Stopped`. `stopped` waits for all.
        for account in self.state.account_ids() {
            self.send(AdapterCommand::Shutdown { protocol: account });
        }
        self.state.status_text = CLOSING_STATUS.into();
    }

    fn telegram(&mut self, intent: TelegramIntent) {
        let store = &self.store_of(self.state.telegram_login_account());
        match intent {
            TelegramIntent::AddAccount => self.state.open_add_account(store),
            TelegramIntent::OpenApiOverride => self.state.open_api_override(store),
            TelegramIntent::SetField(field, value) => {
                // Intents apply after the frame. A key typed in the same frame
                // as Escape must not refill a cleared form (qa L2).
                if self.state.auth == AuthScreen::Idle {
                    return;
                }
                let value = value.expose().to_owned();
                match field {
                    AuthField::ApiId => self.state.telegram_api_id = value,
                    AuthField::ApiHash => self.state.telegram_api_hash = value,
                    AuthField::Phone => self.state.telegram_phone = value,
                    AuthField::Code => self.state.telegram_code = value,
                    AuthField::Password => self.state.telegram_2fa = value,
                }
            }
            TelegramIntent::Submit => self.state.advance_telegram(store),
            TelegramIntent::Cancel => self.state.cancel_auth(store),
            TelegramIntent::ChangeNumber => self.state.change_number(),
            TelegramIntent::ResendCode => self.state.resend_code(),
        }
    }

    #[cfg(feature = "whatsapp-web")]
    fn whatsapp(&mut self, intent: WhatsAppIntent) {
        let phone: &PhoneVault = &self.whatsapp_phone;
        match intent {
            WhatsAppIntent::OpenRiskGate => self.state.open_whatsapp_risk_gate(),
            WhatsAppIntent::CloseGate => {
                // A close after the acceptance is Cancel: forget the saved
                // gate. A cancel for another account keeps it (ADR 0014).
                let accepted = self.state.whatsapp_gate_accepted();
                let first = self.state.whatsapp_link_account().slot() == 0;
                self.state.close_whatsapp_gate(phone);
                if first && accepted && !self.state.whatsapp_gate_accepted() {
                    self.settings.set_whatsapp_gate_version(0);
                }
            }
            WhatsAppIntent::AcknowledgeRisk => {
                self.state.acknowledge_whatsapp_risk();
                if self.state.whatsapp_gate_accepted() {
                    self.settings
                        .set_whatsapp_gate_version(crate::state::WHATSAPP_GATE_VERSION);
                }
            }
            WhatsAppIntent::SetPhone(value) => {
                self.state.set_whatsapp_phone(value.expose().to_owned());
            }
            WhatsAppIntent::BeginLink => self.state.begin_whatsapp_link(phone),
            WhatsAppIntent::LinkWithPhone => self.state.open_whatsapp_phone_link(phone),
            WhatsAppIntent::CancelLink => {
                let first = self.state.whatsapp_link_account().slot() == 0;
                self.state.cancel_whatsapp_link(phone);
                if first {
                    self.settings.set_whatsapp_gate_version(0);
                }
            }
        }
    }

    /// Feature off: the WhatsApp screens do not exist, so nothing happens.
    #[cfg(not(feature = "whatsapp-web"))]
    fn whatsapp(&mut self, intent: WhatsAppIntent) {
        let _ = (intent, &self.whatsapp_phone);
    }

    /// Feature on: the notice gate lives in the state, not in the frontend.
    #[cfg(feature = "signal-local")]
    fn signal_gate(&mut self, intent: SignalIntent) {
        match intent {
            SignalIntent::OpenNotice => {
                // A saved acceptance of this notice copy. Link does not
                // show the notice again. Only the first link shows it.
                let current = crate::signal_notice::SIGNAL_NOTICE_VERSION;
                if self.settings.signal_notice_version() == current {
                    self.state.keep_saved_signal_notice();
                }
                self.state.open_signal_notice();
            }
            SignalIntent::CloseGate => self.state.close_signal_gate(),
            SignalIntent::AcknowledgeNotice => self.state.acknowledge_signal_notice(),
            SignalIntent::BeginLink => self.state.begin_signal_link(),
            SignalIntent::CancelLink => self.state.cancel_signal_link(),
            SignalIntent::Relink => self.state.relink_removed_signal(),
        }
    }

    /// Feature off: the Signal screens do not exist, so nothing happens.
    #[cfg(not(feature = "signal-local"))]
    fn signal_gate(&mut self, intent: SignalIntent) {
        let _ = intent;
    }

    /// A saved account denied the session key while the app keychain was
    /// not settled. When that read succeeds, send `RetryStoreKey` once.
    /// The flag is cleared by that send. A denial after the keychain is
    /// ready does not arm it. The user clicks Retry for that denial.
    /// This does not send `BeginLink`.
    fn resume_denied_store_keys(&mut self) {
        let ready = self.secrets.attach_settled() && !self.secrets.read_failed();
        if !ready {
            return;
        }
        if !self.state.take_store_key_retry_due() {
            return;
        }
        self.state.retry_denied_store_keys();
    }

    fn flush(&mut self) {
        self.sync_signal_notice();
        let commands = self.state.take_commands();
        // While the clients close, a click must not reach a protocol worker.
        if !self.closing {
            for command in commands {
                self.send(command);
            }
        }
        if self.state.take_keychain_flush() {
            for store in self.all_stores() {
                store.spawn_os_flush(&self.runtime);
            }
        }
        if self.state.take_keychain_retry() {
            // Read again off the caller thread, with a fresh watch: the old
            // one stopped at the failed read.
            self.secrets.spawn_os_retry(&self.runtime);
            watch_keychain(&self.runtime, Arc::clone(&self.secrets), &self.notifier);
        }
        if let Some(job) = self.settings.take_persist_job() {
            self.runtime.spawn_blocking(move || job.run());
        }
        if let Some(job) = self.settings.take_mutes_job() {
            self.runtime.spawn_blocking(move || job.run());
        }
        self.arm_send_wake();
        self.arm_search_wake();
    }

    /// Keep one wake at the time the next message search sends its request.
    /// The wake only fires the change signal: the next `pump` of the
    /// frontend sends the request.
    fn arm_search_wake(&mut self) {
        let deadline = self.state.next_search_deadline();
        if self.search_wake.as_ref().map(|(at, _)| *at) == deadline {
            return;
        }
        if let Some((_, task)) = self.search_wake.take() {
            task.abort();
        }
        let Some(deadline) = deadline else {
            return;
        };
        let notifier = self.notifier.downgrade();
        let task = self.runtime.spawn(async move {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
            notifier.notify();
        });
        self.search_wake = Some((deadline, task));
    }

    /// Keep one wake at the earliest send deadline: re-arm when it moves,
    /// cancel when no send is in flight. The wake only fires the change
    /// signal; the frontend's next `pump` expires the send.
    fn arm_send_wake(&mut self) {
        let deadline = self.state.next_send_deadline();
        if self.send_wake.as_ref().map(|(at, _)| *at) == deadline {
            return;
        }
        if let Some((_, task)) = self.send_wake.take() {
            task.abort();
        }
        let Some(deadline) = deadline else {
            return;
        };
        let notifier = self.notifier.downgrade();
        let task = self.runtime.spawn(async move {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
            notifier.notify();
        });
        self.send_wake = Some((deadline, task));
    }

    fn send(&self, command: AdapterCommand) {
        self.commands_sent
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if !self.commands.send(command) {
            tracing::warn!("adapter host command channel closed");
        }
    }
}

/// Move adapter events to the core queue and wake the frontends.
fn forward_events(
    runtime: &Handle,
    mut from_host: UnboundedReceiver<AdapterEvent>,
    notifier: WeakNotifier,
) -> UnboundedReceiver<AdapterEvent> {
    let (to_core, events) = unbounded_channel();
    runtime.spawn(async move {
        while let Some(event) = from_host.recv().await {
            // The core is gone when its queue or its signal is gone.
            if to_core.send(event).is_err() || !notifier.notify() {
                return;
            }
        }
    });
    events
}

/// Wake the frontends while the keychain attach runs, and once when it ends.
///
/// The watch stops when the attach settles, when the read fails (Try again
/// starts a new watch), or when the core is gone: it holds only a weak
/// notifier (PR #48 review).
fn watch_keychain(runtime: &Handle, secrets: Arc<SecretStore>, notifier: &ChangeNotifier) {
    runtime.spawn(watch_until(
        move || secrets.attach_settled() || secrets.read_failed(),
        notifier.downgrade(),
        KEYCHAIN_WATCH_STEP,
    ));
}

/// Notify every `step` until `done` is true, then once more.
///
/// Check first, then notify: the last wake comes after the watch saw the
/// end. So the frame for it sees the end too (qa M2). Stops at once when
/// the core is gone.
async fn watch_until(done: impl Fn() -> bool, notifier: WeakNotifier, step: Duration) {
    loop {
        let finished = done();
        if !notifier.notify() || finished {
            return;
        }
        tokio::time::sleep(step).await;
    }
}

/// The host factory of the accounts after account 0: their stores, or the
/// helper adapter from the app's builder.
fn account_factory(
    stores: &AccountStores,
    config: &CoreConfig,
    phone: &Arc<WhatsAppPhoneVault>,
) -> AccountFactory {
    let stores = Arc::clone(stores);
    let helpers = config.helpers.clone();
    let paths = HelperPaths {
        whatsapp: config
            .settings
            .whatsapp_helper()
            .map(std::path::Path::to_path_buf),
        signal: config
            .settings
            .signal_helper()
            .map(std::path::Path::to_path_buf),
    };
    let phone = Arc::clone(phone);
    Arc::new(move |account| {
        let store = || {
            stores
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&account)
                .cloned()
        };
        match account.kind() {
            ProtocolKind::Telegram => Some(AccountAdapter::Telegram(
                store()? as Arc<dyn TelegramSecretVault>
            )),
            ProtocolKind::Discord => Some(AccountAdapter::Discord(
                store()? as Arc<dyn DiscordSecretVault>
            )),
            ProtocolKind::Slack => {
                Some(AccountAdapter::Slack(store()? as Arc<dyn SlackSecretVault>))
            }
            ProtocolKind::WhatsApp | ProtocolKind::Signal => helpers
                .as_ref()
                .and_then(|build| build(account, &phone, &paths))
                .map(AccountAdapter::Ready),
        }
    })
}

fn bind_slack_after_hydrate(secrets: &SecretStore, host: &AdapterHost) {
    if !SlackAdapter::slack_oauth_compiled() {
        return;
    }
    let commands = host.command_sender();
    secrets.on_slack_token_hydrated(move || {
        let _ = commands.send(AdapterCommand::Connect {
            protocol: ProtocolId::Slack,
        });
    });
}

fn bind_discord_after_hydrate(secrets: &SecretStore, host: &AdapterHost) {
    if !DiscordAdapter::bot_inbox_compiled() {
        return;
    }
    let commands = host.command_sender();
    secrets.on_discord_token_hydrated(move || {
        let _ = commands.send(AdapterCommand::Connect {
            protocol: ProtocolId::Discord,
        });
    });
}

fn secret_store_status_text(backend: &str) -> String {
    let _ = backend;
    SECRET_STORE_STATUS_PREFIX.to_string()
}

fn refreshed_secret_store_status(current: &str, backend: &str) -> Option<String> {
    if current != SECRET_STORE_STATUS_PREFIX {
        return None;
    }
    let next = secret_store_status_text(backend);
    (current != next).then_some(next)
}

/// Unix seconds now. Zero if the clock is before 1970.
pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use thinwire_protocol::AdapterStatus;

    use super::*;
    use crate::ThemeMode;

    const WAIT: Duration = Duration::from_secs(3);
    /// The limit for a file that a worker writes with `fsync`. A full or
    /// busy disk takes seconds for one sync, so this is longer than `WAIT`.
    const FILE_WAIT: Duration = Duration::from_secs(30);

    fn temp_settings() -> Settings {
        let path = std::env::temp_dir()
            .join("thinwire-core-tests")
            .join(format!(
                "{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ))
            .join("settings.toml");
        Settings::load_from(path)
    }

    fn memory_core() -> Core {
        Core::new(
            &Handle::current(),
            CoreConfig::new(temp_settings()).with_memory_secrets(),
        )
    }

    /// Wait for the signal, then pump, until `done` is true.
    async fn pump_until(core: &mut Core, mut done: impl FnMut(&Core) -> bool) {
        let mut signal = core.signal();
        let result = tokio::time::timeout(WAIT, async {
            loop {
                core.pump();
                if done(core) {
                    return;
                }
                signal.changed().await;
            }
        })
        .await;
        assert!(result.is_ok(), "core did not reach the state in time");
    }

    #[test]
    fn the_headless_example_calls_core_off_the_runtime() {
        let example = include_str!("../examples/headless.rs");
        let wait = &example[example.find("runtime.block_on(").expect("block_on")..];
        let wait = &wait[..wait.find("});").expect("end of block_on")];
        assert!(
            !wait.contains("core."),
            "no Core call inside block_on (#55)"
        );
        assert!(wait.contains("signal.changed()"));
        let core = include_str!("core.rs");
        let doc = &core[core.find("/// # Threads").expect("threads doc")..];
        let doc = &doc[..doc.find("pub struct Core").expect("struct")];
        assert!(doc.contains("not inside `Runtime::block_on`"));
        let methods = core[core.find("impl Core {").expect("impl")..]
            .matches("Frontend thread only. See [`Core`] \"Threads\".")
            .count();
        assert!(methods >= 9, "each sync method states the rule: {methods}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn adapter_events_wake_the_signal_and_reach_the_view() {
        let mut core = memory_core();
        pump_until(&mut core, |core| {
            core.view()
                .accounts
                .iter()
                .any(|row| row.caps.id == ProtocolId::Telegram && row.detail != row.caps.detail)
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dispatch_changes_the_view_and_fires_the_signal() {
        let mut core = memory_core();
        let mut signal = core.signal();
        signal.mark_seen();
        core.dispatch(Intent::SetSearch("alice".into()));
        assert!(signal.has_changed());
        assert_eq!(core.view().pane.search, "alice");
        core.state.pane.conversation = Some("telegram:1".into());
        core.dispatch(Intent::SetDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            text: "hello".into(),
            topic: None,
        });
        assert_eq!(core.view().pane.compose, "hello");
        core.dispatch(Intent::SetTheme(ThemeMode::Dark));
        assert_eq!(core.view().theme(), ThemeMode::Dark);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn typed_login_fields_stay_in_the_state_and_off_debug() {
        let mut core = memory_core();
        core.state.auth = AuthScreen::TelegramPhone;
        core.dispatch(Intent::Telegram(TelegramIntent::SetField(
            AuthField::Phone,
            "+15550100".into(),
        )));
        assert_eq!(core.view().telegram_phone, "+15550100");
        let shown = format!(
            "{:?}",
            Intent::Telegram(TelegramIntent::SetField(
                AuthField::Phone,
                "+15550100".into()
            ))
        );
        assert!(!shown.contains("5550100"));
    }

    /// A saved second account gets its row and its adapter at start. The
    /// close waits for it too. Remove forgets it in the settings.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_second_account_starts_stops_and_removes() {
        let second = ProtocolId::account(ProtocolKind::Telegram, 1).expect("slot");
        let mut settings = temp_settings();
        settings.add_extra_account(second);
        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(settings).with_memory_secrets(),
        );
        assert!(core.view().account_ids().contains(&second));
        assert!(
            core.account_stores
                .lock()
                .expect("stores")
                .contains_key(&second)
        );
        assert_eq!(core.store_of(second).scope(), 1);
        assert_eq!(core.store_of(ProtocolId::Telegram).scope(), 0);
        core.dispatch(Intent::RemoveAccount(second));
        assert!(!core.view().account_ids().contains(&second));
        assert!(core.settings.extra_accounts().is_empty());
        core.dispatch(Intent::RemoveAccount(ProtocolId::Telegram));
        assert!(core.view().account_ids().contains(&ProtocolId::Telegram));

        let mut settings = temp_settings();
        settings.add_extra_account(second);
        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(settings).with_memory_secrets(),
        );
        core.dispatch(Intent::Shutdown);
        pump_until(&mut core, Core::stopped).await;
        assert!(core.state.stopped_contains(second));
    }

    /// The last choice of the chat list (every account, or one account) is
    /// in the settings, and a restart starts with it (#507).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_all_chats_choice_is_saved_and_a_restart_keeps_it() {
        let mut core = memory_core();
        assert!(!core.view().pane.all);
        core.dispatch(Intent::SelectAll);
        assert!(core.view().pane.all);
        assert!(core.settings.inbox_all());

        let mut saved = temp_settings();
        saved.set_inbox_all(true);
        let restarted = Core::new(
            &Handle::current(),
            CoreConfig::new(saved).with_memory_secrets(),
        );
        assert!(restarted.view().pane.all);

        core.dispatch(Intent::SelectProtocol(ProtocolId::Telegram));
        assert!(!core.view().pane.all);
        assert!(!core.settings.inbox_all());
    }

    /// A moved account keeps its place: in the view, in the settings, and
    /// after a restart. An account at the end does not move past it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_moved_account_keeps_its_place_after_a_restart() {
        let second = ProtocolId::account(ProtocolKind::Telegram, 1).expect("slot");
        let mut settings = temp_settings();
        settings.add_extra_account(second);
        let path_settings = settings.clone();
        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(settings).with_memory_secrets(),
        );
        // The sidebar shows account 0 when it is linked.
        let link = |core: &mut Core| {
            core.state.apply(AdapterEvent::Account {
                protocol: ProtocolId::Telegram,
                state: thinwire_protocol::AccountState::Linked,
            });
        };
        link(&mut core);
        let shown = |core: &Core| -> Vec<ProtocolId> {
            let view = core.view();
            view.account_ids()
                .into_iter()
                .filter(|account| view.shows_in_switcher(*account))
                .collect()
        };
        let before = shown(&core);
        let at = before
            .iter()
            .position(|account| *account == second)
            .expect("the second account shows");
        assert!(at > 0, "account 0 of Telegram is before it");
        core.dispatch(Intent::MoveAccount {
            account: second,
            up: true,
        });
        let after = shown(&core);
        assert_eq!(after[at - 1], second);
        assert_eq!(after[at], before[at - 1]);
        assert_eq!(core.settings.account_order(), core.view().account_ids());

        let first = after[0];
        core.dispatch(Intent::MoveAccount {
            account: first,
            up: true,
        });
        assert_eq!(shown(&core), after, "the first account stays first");

        let mut saved = path_settings;
        saved.set_account_order(core.settings.account_order().to_vec());
        let mut restarted = Core::new(
            &Handle::current(),
            CoreConfig::new(saved).with_memory_secrets(),
        );
        link(&mut restarted);
        assert_eq!(shown(&restarted), after);
    }

    /// Unlink sends one command to the adapter of the account. The row
    /// stays until the adapter reports the end. Then an account after
    /// account 0 leaves the sidebar and the settings, and account 0 stays
    /// as a row that is not linked. An account that is not linked gets no
    /// command.
    #[tokio::test(flavor = "multi_thread")]
    async fn unlink_sends_the_command_and_ends_the_account() {
        use thinwire_protocol::AccountState;
        let first = ProtocolId::Telegram;
        let second = ProtocolId::account(ProtocolKind::Telegram, 1).expect("slot");
        let mut settings = temp_settings();
        settings.add_extra_account(second);
        settings.set_notify_level(second, "telegram:7", NotifyLevel::Nothing);
        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(settings).with_memory_secrets(),
        );
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let link = |core: &mut Core, protocol, state| {
            core.state.apply(AdapterEvent::Account { protocol, state });
        };

        core.dispatch(Intent::UnlinkAccount(second));
        assert!(sent.try_recv().is_err(), "the account is not linked");

        link(&mut core, first, AccountState::Linked);
        link(&mut core, second, AccountState::Linked);
        core.dispatch(Intent::UnlinkAccount(second));
        assert_eq!(
            sent.try_recv().ok(),
            Some(AdapterCommand::Unlink { protocol: second })
        );
        core.pump();
        assert!(
            core.view().account_ids().contains(&second),
            "the row stays until the adapter reports the end"
        );
        assert_eq!(core.settings.extra_accounts(), [second]);

        link(&mut core, second, AccountState::Unlinked);
        core.pump();
        assert!(!core.view().account_ids().contains(&second));
        assert!(core.settings.extra_accounts().is_empty());
        assert!(!core.settings.chat_mutes().contains(second, "telegram:7"));
        assert!(
            !core
                .account_stores
                .lock()
                .expect("stores")
                .contains_key(&second)
        );
        let mut later = Vec::new();
        while let Ok(command) = sent.try_recv() {
            later.push(command);
        }
        assert!(
            later.contains(&AdapterCommand::RemoveAccount { protocol: second }),
            "{later:?}"
        );
        assert!(
            core.state.protocol_is_linked(first),
            "account 0 is not touched"
        );

        core.dispatch(Intent::UnlinkAccount(first));
        assert_eq!(
            sent.try_recv().ok(),
            Some(AdapterCommand::Unlink { protocol: first })
        );
        link(&mut core, first, AccountState::Unlinked);
        core.pump();
        assert!(
            core.view().account_ids().contains(&first),
            "account 0 stays"
        );
        assert!(!core.state.protocol_is_linked(first));
        while let Ok(command) = sent.try_recv() {
            assert!(
                !matches!(command, AdapterCommand::RemoveAccount { .. }),
                "account 0 has no remove"
            );
        }
    }

    /// The unlink of account 0 drops the saved WhatsApp gate acceptance, so
    /// the next start does not start the helper by itself. While another
    /// WhatsApp account is linked, the acceptance stays: that account still
    /// needs it at the next start.
    #[tokio::test(flavor = "multi_thread")]
    async fn unlink_of_the_last_account_forgets_the_saved_gate() {
        use thinwire_protocol::AccountState;
        const SAVED: u64 = 7;
        let first = ProtocolId::WhatsApp;
        let second = ProtocolId::account(ProtocolKind::WhatsApp, 1).expect("slot");
        let unlink_first = |core: &mut Core| {
            core.state.apply(AdapterEvent::Account {
                protocol: first,
                state: AccountState::Linked,
            });
            core.dispatch(Intent::UnlinkAccount(first));
            core.state.apply(AdapterEvent::Account {
                protocol: first,
                state: AccountState::Unlinked,
            });
            core.pump();
        };

        let mut settings = temp_settings();
        settings.set_whatsapp_gate_version(SAVED);
        settings.add_extra_account(second);
        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(settings).with_memory_secrets(),
        );
        core.state.apply(AdapterEvent::Account {
            protocol: second,
            state: AccountState::Linked,
        });
        assert!(core.state.protocol_is_linked(second));
        unlink_first(&mut core);
        assert!(!core.state.protocol_is_linked(first));
        assert_eq!(
            core.settings.whatsapp_gate_version(),
            SAVED,
            "another linked account keeps the acceptance"
        );

        let mut settings = temp_settings();
        settings.set_whatsapp_gate_version(SAVED);
        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(settings).with_memory_secrets(),
        );
        unlink_first(&mut core);
        assert_eq!(core.settings.whatsapp_gate_version(), 0);
        assert!(
            core.view().account_ids().contains(&first),
            "account 0 stays"
        );
    }

    /// The unlink of Signal account 0 drops the saved notice acceptance.
    #[cfg(feature = "signal-local")]
    #[tokio::test(flavor = "multi_thread")]
    async fn unlink_of_signal_forgets_the_saved_notice() {
        use thinwire_protocol::AccountState;
        let mut settings = temp_settings();
        settings.set_signal_notice_version(crate::signal_notice::SIGNAL_NOTICE_VERSION);
        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(settings).with_memory_secrets(),
        );
        core.state.apply(AdapterEvent::Account {
            protocol: ProtocolId::Signal,
            state: AccountState::Linked,
        });
        core.pump();
        assert_ne!(core.settings.signal_notice_version(), 0);
        core.dispatch(Intent::UnlinkAccount(ProtocolId::Signal));
        core.state.apply(AdapterEvent::Account {
            protocol: ProtocolId::Signal,
            state: AccountState::Unlinked,
        });
        core.pump();
        assert_eq!(core.settings.signal_notice_version(), 0);
        assert!(!core.state.protocol_is_linked(ProtocolId::Signal));
    }

    /// Add account uses account 0 when it is free. With account 0 linked,
    /// it takes account 1. That account has no row and no place in the
    /// settings before it links, and a second click uses it again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_account_shows_and_is_saved_when_it_links() {
        let mut core = memory_core();
        let link = |core: &mut Core, account: ProtocolId| {
            core.state.apply(AdapterEvent::Account {
                protocol: account,
                state: thinwire_protocol::AccountState::Linked,
            });
            core.pump();
        };
        let shown = |core: &Core, account: ProtocolId| {
            core.view()
                .accounts
                .iter()
                .any(|row| row.caps.id == account && core.view().row_in_sidebar(row))
        };
        core.dispatch(Intent::AddAccount(ProtocolKind::Telegram));
        assert!(!shown(&core, ProtocolId::Telegram), "a login runs");
        core.dispatch(Intent::Telegram(crate::TelegramIntent::Cancel));
        assert!(core.view().welcome());
        core.state.apply(AdapterEvent::TelegramAuth {
            phase: thinwire_protocol::TelegramAuthPhase::Ready,
        });
        link(&mut core, ProtocolId::Telegram);
        assert!(shown(&core, ProtocolId::Telegram));
        assert!(core.settings.extra_accounts().is_empty());

        let second = ProtocolId::account(ProtocolKind::Telegram, 1).expect("slot");
        core.dispatch(Intent::OpenAddAccount);
        for _ in 0..2 {
            core.dispatch(Intent::AddAccount(ProtocolKind::Telegram));
            core.pump();
            assert!(!shown(&core, second));
            assert!(core.settings.extra_accounts().is_empty());
            assert_eq!(core.view().pane.protocol, ProtocolId::Telegram);
            core.state.end_login_of(second);
        }
        assert!(core.view().adding_account());
        link(&mut core, second);
        assert!(shown(&core, second));
        assert!(!core.view().adding_account(), "the inbox shows");
        assert_eq!(core.view().pane.protocol, second);
        assert_eq!(core.settings.extra_accounts(), [second]);
    }

    /// Back in the list of services leaves the inbox as it was. A saved
    /// account that is not linked keeps its row while its login is open.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_list_of_services_opens_over_the_inbox() {
        let second = ProtocolId::account(ProtocolKind::Telegram, 1).expect("slot");
        let mut settings = temp_settings();
        settings.add_extra_account(second);
        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(settings).with_memory_secrets(),
        );
        core.state.apply(AdapterEvent::Account {
            protocol: ProtocolId::Telegram,
            state: thinwire_protocol::AccountState::Linked,
        });
        core.pump();
        let pane = core.view().pane.protocol;
        assert!(!core.view().setup_fills_window());
        core.dispatch(Intent::OpenAddAccount);
        assert!(core.view().setup_fills_window());
        assert_eq!(
            core.view().center_view(),
            crate::state::CenterView::FirstRun
        );
        core.dispatch(Intent::CloseAddAccount);
        assert!(!core.view().setup_fills_window());
        assert_eq!(core.view().pane.protocol, pane);
        core.dispatch(Intent::OpenAddAccount);
        core.dispatch(Intent::Key(crate::AuthKey::Escape));
        assert!(!core.view().setup_fills_window());
        core.dispatch(Intent::OpenAddAccount);
        core.dispatch(Intent::SelectProtocol(ProtocolId::Telegram));
        assert!(!core.view().setup_fills_window(), "the inbox shows");

        core.dispatch(Intent::LinkAccount(second));
        assert!(core.view().setup_fills_window(), "Link opens the login");
        let view = core.view();
        assert!(
            view.accounts
                .iter()
                .any(|row| row.caps.id == second && view.row_in_sidebar(row)),
            "a saved account keeps its row"
        );
    }

    /// A WhatsApp account with no helper builder has no adapter. Its row
    /// still stops, so the close does not wait for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_account_with_no_adapter_does_not_hold_the_close() {
        let second = ProtocolId::account(ProtocolKind::WhatsApp, 1).expect("slot");
        let mut settings = temp_settings();
        settings.add_extra_account(second);
        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(settings).with_memory_secrets(),
        );
        assert!(core.view().account_ids().contains(&second));
        core.dispatch(Intent::Shutdown);
        pump_until(&mut core, Core::stopped).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_reports_stopped_and_drops_later_commands() {
        let mut core = memory_core();
        core.dispatch(Intent::Shutdown);
        assert_eq!(core.view().status_text, CLOSING_STATUS);
        core.dispatch(Intent::Refresh);
        pump_until(&mut core, Core::stopped).await;
        assert!(core.closing);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn block_until_stopped_returns_after_the_clients_close() {
        let mut core = memory_core();
        let stopped = tokio::task::spawn_blocking(move || core.block_until_stopped(WAIT))
            .await
            .expect("join");
        assert!(stopped);
    }

    #[tokio::test]
    async fn discord_arms_after_keychain_hydrate() {
        if !DiscordAdapter::bot_inbox_compiled() {
            return;
        }
        let store = SecretStore::detached_for_test();
        let whatsapp_phone = Arc::new(WhatsAppPhoneVault::new());
        let mut host = AdapterHost::spawn(
            &Handle::current(),
            Arc::clone(&store) as Arc<dyn TelegramSecretVault>,
            Arc::clone(&store) as Arc<dyn DiscordSecretVault>,
            Arc::clone(&store) as Arc<dyn SlackSecretVault>,
            Arc::clone(&whatsapp_phone),
            Vec::new(),
        );
        bind_discord_after_hydrate(&store, &host);

        let deadline = Instant::now() + WAIT;
        let mut saw_missing = false;
        while !saw_missing {
            for event in host.poll_events() {
                if let AdapterEvent::Status { detail, .. } = &event {
                    assert!(!detail.contains("fixture-bot-token"));
                    if detail.contains("bot token is not in the OS keychain") {
                        saw_missing = true;
                    }
                }
            }
            if saw_missing {
                break;
            }
            if Instant::now() > deadline {
                panic!("discord started without reporting a missing token");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        store.complete_discord_hydrate_for_test(Some("fixture-bot-token"));

        let deadline = Instant::now() + WAIT;
        loop {
            for event in host.poll_events() {
                if let AdapterEvent::Status { status, detail, .. } = &event {
                    assert!(!detail.contains("fixture-bot-token"));
                    if *status == AdapterStatus::Connecting
                        && detail.contains("bot token is in the OS keychain")
                        && !detail.contains("not in the OS keychain")
                    {
                        return;
                    }
                }
            }
            if Instant::now() > deadline {
                panic!("discord did not arm after keychain hydrate");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn shutdown_reaches_every_adapter_and_each_reports_stopped() {
        let store = Arc::new(SecretStore::memory());
        let whatsapp_phone = Arc::new(WhatsAppPhoneVault::new());
        let mut host = AdapterHost::spawn(
            &Handle::current(),
            Arc::clone(&store) as Arc<dyn TelegramSecretVault>,
            Arc::clone(&store) as Arc<dyn DiscordSecretVault>,
            Arc::clone(&store) as Arc<dyn SlackSecretVault>,
            whatsapp_phone,
            Vec::new(),
        );
        for caps in thinwire_protocol::catalog() {
            host.send(AdapterCommand::Shutdown { protocol: caps.id });
        }
        let mut snapshot = Snapshot::new();
        let deadline = Instant::now() + WAIT;
        while !snapshot.all_stopped() {
            for event in host.poll_events() {
                snapshot.apply(event);
            }
            assert!(
                Instant::now() < deadline,
                "every adapter must answer Shutdown with Stopped"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let src = include_str!("core.rs");
        let shutdown = &src[src.find("fn shutdown(&mut self)").expect("shutdown")..];
        let shutdown = &shutdown[..shutdown.find("\n    }\n").expect("end")];
        assert!(shutdown.contains("for account in self.state.account_ids()"));
        let stopped = &src[src.find("pub fn stopped(").expect("stopped")..];
        let stopped = &stopped[..stopped.find("\n    }\n").expect("end")];
        assert!(stopped.contains("self.state.all_stopped()"));
    }

    #[test]
    fn secret_store_status_stays_calm_across_backend_attach() {
        let current = secret_store_status_text("memory");
        assert_eq!(current, "Sign in with Telegram to get started.");
        assert_eq!(refreshed_secret_store_status(&current, "os-keychain"), None);
    }

    #[test]
    fn secret_store_status_does_not_clobber_auth_copy() {
        assert_eq!(
            refreshed_secret_store_status("Telegram: enter a phone number.", "os-keychain"),
            None
        );
    }

    /// qa M2: the attach ends right after a wake. One more wake must come
    /// after the watch saw the end, or the resume frame never runs.
    #[tokio::test]
    async fn keychain_watch_wakes_again_after_the_attach_ends() {
        let (notifier, mut signal) = change_channel();
        let probe = notifier.subscribe();
        let seen_at = Arc::new(std::sync::Mutex::new(None));
        let record = Arc::clone(&seen_at);
        let checks = std::sync::atomic::AtomicU32::new(0);
        let settled = move || {
            // Not settled at the first check; the attach ends before the second.
            let done = checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1;
            if done {
                let mut probe = probe.clone();
                *record.lock().expect("lock") = Some(probe.mark_seen());
            }
            done
        };
        tokio::time::timeout(
            WAIT,
            watch_until(settled, notifier.downgrade(), Duration::from_millis(1)),
        )
        .await
        .expect("watch ends");
        let seen = seen_at.lock().expect("lock").expect("saw the end");
        let last = signal.mark_seen();
        assert!(
            last > seen,
            "no wake after the end: seen {seen}, last {last}"
        );
    }

    #[test]
    fn ready_attach_sets_the_backend_under_the_same_lock() {
        let store = SecretStore::detached_for_test();
        let _ = store.finish_ready(
            std::collections::HashMap::new(),
            Some(crate::secrets::OsBackend::KernelKeyring),
        );
        assert!(store.attach_settled());
        assert_eq!(
            store.persistence(),
            crate::secrets::Persistence::UntilRestart
        );
    }

    /// qa L2: Escape and a typed key in one frame. `Cancel` applies first, so
    /// the late `SetField` must not refill the cleared field.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_field_edit_after_cancel_is_dropped() {
        let mut core = memory_core();
        core.state.auth = AuthScreen::TelegramPhone;
        core.dispatch(Intent::Telegram(TelegramIntent::SetField(
            AuthField::Phone,
            "+1555".into(),
        )));
        assert_eq!(core.view().telegram_phone, "+1555");
        core.dispatch(Intent::Telegram(TelegramIntent::Cancel));
        core.dispatch(Intent::Telegram(TelegramIntent::SetField(
            AuthField::Phone,
            "+15550".into(),
        )));
        assert_eq!(core.view().auth, AuthScreen::Idle);
        assert!(core.view().telegram_phone.is_empty());
    }

    /// qa L4: after `Shutdown`, a later intent sends nothing to the host.
    #[tokio::test(flavor = "multi_thread")]
    async fn closing_drops_commands_from_later_intents() {
        let mut core = memory_core();
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);

        core.dispatch(Intent::Refresh);
        assert!(
            sent.try_recv().is_ok(),
            "before close, Refresh reaches the host"
        );
        while sent.try_recv().is_ok() {}

        core.dispatch(Intent::Shutdown);
        for caps in thinwire_protocol::catalog() {
            assert_eq!(
                sent.try_recv().ok(),
                Some(AdapterCommand::Shutdown { protocol: caps.id }),
                "one Shutdown per adapter"
            );
        }
        core.dispatch(Intent::Refresh);
        core.dispatch(Intent::Discord(DiscordIntent::Connect));
        core.dispatch(Intent::Shutdown);
        core.pump();
        assert!(
            sent.try_recv().is_err(),
            "no command reaches the host while closing"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn slack_connect_and_cancel_reach_the_adapter() {
        let mut core = memory_core();
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        core.dispatch(Intent::Slack(SlackIntent::Connect));
        assert_eq!(
            sent.try_recv().ok(),
            Some(AdapterCommand::Connect {
                protocol: ProtocolId::Slack,
            })
        );
        core.dispatch(Intent::Slack(SlackIntent::Cancel));
        assert_eq!(
            sent.try_recv().ok(),
            Some(AdapterCommand::Disconnect {
                protocol: ProtocolId::Slack,
            })
        );
    }

    /// PR #48 review (P1): a headless frontend that skips the WhatsApp ban
    /// gate cannot start pairing. The normal order still works.
    #[tokio::test(flavor = "multi_thread")]
    async fn whatsapp_intents_without_the_gate_reach_no_adapter() {
        let mut core = memory_core();
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);

        core.dispatch(Intent::WhatsApp(WhatsAppIntent::AcknowledgeRisk));
        core.dispatch(Intent::WhatsApp(WhatsAppIntent::SetPhone(
            "15550100".into(),
        )));
        core.dispatch(Intent::WhatsApp(WhatsAppIntent::BeginLink));
        assert!(
            sent.try_recv().is_err(),
            "no pairing command without the risk gate"
        );

        core.dispatch(Intent::WhatsApp(WhatsAppIntent::OpenRiskGate));
        core.dispatch(Intent::WhatsApp(WhatsAppIntent::AcknowledgeRisk));
        core.dispatch(Intent::WhatsApp(WhatsAppIntent::BeginLink));
        let mut got = Vec::new();
        while let Ok(command) = sent.try_recv() {
            got.push(command);
        }
        if cfg!(feature = "whatsapp-web") {
            assert!(matches!(
                got.as_slice(),
                [
                    AdapterCommand::WhatsAppAcknowledgeRisk,
                    AdapterCommand::WhatsAppBeginLink { .. }
                ]
            ));
        } else {
            assert!(got.is_empty(), "feature off: WhatsApp intents do nothing");
        }
    }

    /// #246 UX: Restart on a stopped helper's account row sends one
    /// `RestartHelper` to that protocol's adapter, and nothing while the
    /// helper runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn restart_helper_reaches_the_adapter_only_for_a_stopped_helper() {
        let mut core = memory_core();
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let protocol = ProtocolId::WhatsApp;

        core.dispatch(Intent::RestartHelper(protocol));
        assert!(sent.try_recv().is_err(), "no helper stopped");

        core.state.apply(AdapterEvent::Helper {
            protocol,
            state: thinwire_protocol::HelperState::Stopped(thinwire_protocol::HelperFault::Crashed),
        });
        core.dispatch(Intent::RestartHelper(protocol));
        assert_eq!(
            sent.try_recv().ok(),
            Some(AdapterCommand::RestartHelper { protocol })
        );
        assert!(sent.try_recv().is_err(), "one command for one click");
    }

    /// A frontend that skips the Signal notice cannot start linking.
    /// Acknowledge only while the notice shows. Link only after that.
    #[tokio::test(flavor = "multi_thread")]
    async fn signal_intents_without_the_notice_reach_no_adapter() {
        let mut core = memory_core();
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);

        core.dispatch(Intent::Signal(SignalIntent::AcknowledgeNotice));
        core.dispatch(Intent::Signal(SignalIntent::BeginLink));
        assert!(
            sent.try_recv().is_err(),
            "no link command without the notice"
        );

        core.dispatch(Intent::Signal(SignalIntent::OpenNotice));
        core.dispatch(Intent::Signal(SignalIntent::BeginLink));
        assert!(
            sent.try_recv().is_err(),
            "link stays blocked until the notice is accepted"
        );

        core.dispatch(Intent::Signal(SignalIntent::AcknowledgeNotice));
        core.dispatch(Intent::Signal(SignalIntent::BeginLink));
        let mut got = Vec::new();
        while let Ok(command) = sent.try_recv() {
            got.push(command);
        }
        if cfg!(feature = "signal-local") {
            assert_eq!(
                got,
                vec![
                    AdapterCommand::SignalAcknowledgeNotice,
                    AdapterCommand::SignalBeginLink { generation: 1 }
                ]
            );
        } else {
            assert!(got.is_empty(), "feature off: Signal intents do nothing");
        }
    }

    /// #385: an accepted Signal notice is still accepted after a reload, and
    /// the helper start does not wait for the notice. A different notice
    /// version shows the notice again. Cancel and an explicit re-show clear
    /// the saved acceptance. A session end does not.
    #[cfg(feature = "signal-local")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_signal_notice_survives_reload_and_a_new_version_shows_it_again() {
        use crate::state::SignalScreen;

        let current = crate::signal_notice::SIGNAL_NOTICE_VERSION;
        let mut core = core_with_signal_notice(current);
        assert!(
            core.view().signal_notice_acknowledged(),
            "the saved acceptance is loaded"
        );
        assert_eq!(core.view().signal_screen, SignalScreen::Hidden);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (_events_tx, events) = unbounded_channel();
        core.events = events;
        core.pump();
        assert_eq!(
            std::iter::from_fn(|| sent.try_recv().ok()).collect::<Vec<_>>(),
            vec![AdapterCommand::SignalAcknowledgeNotice],
            "the helper starts without the notice"
        );

        let mut core = core_with_signal_notice(current.wrapping_add(1));
        assert!(
            !core.view().signal_notice_acknowledged(),
            "a different notice version is not accepted"
        );
        assert_eq!(
            core.view().signal_screen,
            SignalScreen::Notice,
            "a changed notice version shows the notice again"
        );
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (_events_tx, events) = unbounded_channel();
        core.events = events;
        core.pump();
        assert!(
            sent.try_recv().is_err(),
            "the helper waits for the new notice"
        );
        core.dispatch(Intent::Signal(SignalIntent::BeginLink));
        assert!(
            sent.try_recv().is_err(),
            "the first link of this notice still needs it"
        );
        assert_eq!(
            core.settings.signal_notice_version(),
            current.wrapping_add(1),
            "the automatic show keeps the old version until the user accepts or clears"
        );
        core.dispatch(Intent::Signal(SignalIntent::AcknowledgeNotice));
        assert!(core.view().signal_notice_acknowledged());
        assert_eq!(core.settings.signal_notice_version(), current);

        core.dispatch(Intent::Signal(SignalIntent::CancelLink));
        assert!(!core.view().signal_notice_acknowledged());
        assert_eq!(core.settings.signal_notice_version(), 0, "cancel clears it");

        core.dispatch(Intent::Signal(SignalIntent::OpenNotice));
        core.dispatch(Intent::Signal(SignalIntent::AcknowledgeNotice));
        assert_eq!(core.settings.signal_notice_version(), current);
        core.dispatch(Intent::Signal(SignalIntent::OpenNotice));
        assert_eq!(core.view().signal_screen, SignalScreen::Notice);
        assert_eq!(
            core.settings.signal_notice_version(),
            0,
            "showing the notice again clears it"
        );

        core.dispatch(Intent::Signal(SignalIntent::AcknowledgeNotice));
        assert_eq!(core.settings.signal_notice_version(), current);
    }

    /// A saved acceptance of the WhatsApp ban gate starts the helper at app
    /// start, so the saved session opens with no click. No screen opens. A
    /// different saved copy starts nothing. Accept saves the gate, and
    /// Cancel clears it.
    #[cfg(feature = "whatsapp-web")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_whatsapp_gate_resumes_the_session_at_start() {
        use crate::WhatsAppIntent;
        use crate::state::{WHATSAPP_GATE_VERSION, WhatsAppScreen};

        let start = |label: &str, version: u64| {
            let path = std::env::temp_dir()
                .join("thinwire-core-tests")
                .join(format!(
                    "whatsapp-gate-{}-{:?}-{label}",
                    std::process::id(),
                    std::thread::current().id()
                ))
                .join("settings.toml");
            let mut settings = Settings::load_from(path.clone());
            settings.set_whatsapp_gate_version(version);
            if let Some(job) = settings.take_persist_job() {
                job.run();
            }
            let mut core = Core::new(
                &Handle::current(),
                CoreConfig::new(Settings::load_from(path)).with_memory_secrets(),
            );
            let (probe, sent) = unbounded_channel();
            core.commands = HostSender::for_test(probe);
            let (_events_tx, events) = unbounded_channel();
            core.events = events;
            core.pump();
            (core, sent, _events_tx)
        };

        let (core, mut sent, _keep) = start("saved", WHATSAPP_GATE_VERSION);
        assert_eq!(
            std::iter::from_fn(|| sent.try_recv().ok()).collect::<Vec<_>>(),
            vec![AdapterCommand::WhatsAppAcknowledgeRisk],
            "the helper starts and opens the saved session"
        );
        assert_eq!(core.view().whatsapp_screen, WhatsAppScreen::Hidden);
        assert!(
            !core.view().whatsapp_gate_accepted(),
            "a new link still shows the gate"
        );

        let (mut core, mut sent, _keep) = start("other", WHATSAPP_GATE_VERSION.wrapping_add(1));
        assert!(sent.try_recv().is_err(), "another gate copy starts nothing");
        core.dispatch(Intent::WhatsApp(WhatsAppIntent::OpenRiskGate));
        core.dispatch(Intent::WhatsApp(WhatsAppIntent::AcknowledgeRisk));
        assert_eq!(core.settings.whatsapp_gate_version(), WHATSAPP_GATE_VERSION);
        core.dispatch(Intent::WhatsApp(WhatsAppIntent::CancelLink));
        assert_eq!(core.settings.whatsapp_gate_version(), 0, "cancel clears it");
        core.dispatch(Intent::WhatsApp(WhatsAppIntent::OpenRiskGate));
        core.dispatch(Intent::WhatsApp(WhatsAppIntent::AcknowledgeRisk));
        core.dispatch(Intent::WhatsApp(WhatsAppIntent::CloseGate));
        assert_eq!(
            core.settings.whatsapp_gate_version(),
            0,
            "a close after the acceptance is Cancel"
        );
        let (_core, mut sent, _keep) = start("none", 0);
        assert!(sent.try_recv().is_err(), "no saved gate starts nothing");
    }

    /// A network reconnect and a helper restart keep the saved notice hash.
    /// Those events do not end the acceptance.
    #[cfg(feature = "signal-local")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_signal_reconnect_or_helper_restart_keeps_the_saved_notice() {
        use thinwire_protocol::{AccountState, AdapterEvent, HelperState};

        let current = crate::signal_notice::SIGNAL_NOTICE_VERSION;
        let mut core = core_with_signal_notice(current);
        let (probe, _sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        core.pump();
        events_tx
            .send(AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Linked,
            })
            .expect("linked");
        events_tx
            .send(AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Linking,
            })
            .expect("reconnect");
        events_tx
            .send(AdapterEvent::Helper {
                protocol: ProtocolId::Signal,
                state: HelperState::Restarting,
            })
            .expect("helper restart");
        core.pump();
        assert!(
            core.view().signal_notice_acknowledged(),
            "a reconnect leaves the in-memory acceptance"
        );
        assert_eq!(core.settings.signal_notice_version(), current);
    }

    /// A keychain denial, Retry, and a helper restart keep the saved notice.
    /// The denial can arrive before the account is linked. Link on that row
    /// must not clear the hash. Cancel still does.
    #[cfg(feature = "signal-local")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_access_failure_keeps_the_saved_signal_notice() {
        use crate::state::SignalScreen;
        use thinwire_protocol::{AccountState, AdapterEvent, HelperState, StoreAccessReason};

        let current = crate::signal_notice::SIGNAL_NOTICE_VERSION;
        let mut core = core_with_signal_notice(current);
        let (probe, _sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        core.pump();
        assert!(core.view().signal_notice_acknowledged());

        events_tx
            .send(AdapterEvent::StoreAccess {
                protocol: ProtocolId::Signal,
                reason: StoreAccessReason::KeychainDenied,
            })
            .expect("keychain");
        core.pump();
        assert_eq!(core.settings.signal_notice_version(), current);
        assert!(
            core.view().signal_notice_acknowledged(),
            "a keychain denial before Linked keeps the acceptance"
        );

        core.dispatch(Intent::Signal(SignalIntent::OpenNotice));
        assert_eq!(core.view().signal_screen, SignalScreen::Link);
        assert_eq!(core.settings.signal_notice_version(), current);
        assert!(core.view().signal_notice_acknowledged());

        events_tx
            .send(AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Linked,
            })
            .expect("linked");
        events_tx
            .send(AdapterEvent::StoreAccess {
                protocol: ProtocolId::Signal,
                reason: StoreAccessReason::KeychainDenied,
            })
            .expect("keychain while linked");
        events_tx
            .send(AdapterEvent::Helper {
                protocol: ProtocolId::Signal,
                state: HelperState::Restarting,
            })
            .expect("helper restart");
        core.pump();
        core.dispatch(Intent::RetryStoreKey(ProtocolId::Signal));
        assert_eq!(core.settings.signal_notice_version(), current);
        assert!(
            core.view().signal_notice_acknowledged(),
            "Retry and a helper restart keep the acceptance"
        );
    }

    /// The app keychain is already settled. A saved-account denial does not
    /// send `RetryStoreKey` by itself. The user's Retry click does. A second
    /// denial still waits for that click. Link does not show the notice
    /// again. Cancel still clears the saved hash.
    #[cfg(feature = "signal-local")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_denied_saved_signal_key_waits_for_the_retry_click() {
        use crate::state::SignalScreen;
        use thinwire_protocol::{AccountState, AdapterEvent, StoreAccessReason};

        let current = crate::signal_notice::SIGNAL_NOTICE_VERSION;
        let mut core = core_with_signal_notice(current);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        core.pump();
        while sent.try_recv().is_ok() {}

        let deny = || {
            events_tx
                .send(AdapterEvent::Account {
                    protocol: ProtocolId::Signal,
                    state: AccountState::Linked,
                })
                .expect("linked");
            events_tx
                .send(AdapterEvent::StoreAccess {
                    protocol: ProtocolId::Signal,
                    reason: StoreAccessReason::KeychainDenied,
                })
                .expect("denied");
        };
        let pumps =
            |core: &mut Core, sent: &mut tokio::sync::mpsc::UnboundedReceiver<AdapterCommand>| {
                let mut commands = Vec::new();
                for _ in 0..5 {
                    core.pump();
                    commands.extend(std::iter::from_fn(|| sent.try_recv().ok()));
                }
                commands
            };

        deny();
        let idle = pumps(&mut core, &mut sent);
        assert!(
            !idle.iter().any(|command| matches!(
                command,
                AdapterCommand::RetryStoreKey { .. } | AdapterCommand::SignalBeginLink { .. }
            )),
            "a settled keychain does not retry on its own: {idle:?}"
        );
        assert!(
            core.view()
                .accounts
                .iter()
                .any(|row| row.caps.id == ProtocolId::Signal && row.linked()),
            "a saved account stays linked"
        );
        assert_ne!(core.view().signal_screen, SignalScreen::Notice);
        assert_eq!(core.settings.signal_notice_version(), current);

        core.dispatch(Intent::RetryStoreKey(ProtocolId::Signal));
        let clicked: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert_eq!(
            clicked
                .iter()
                .filter(|command| matches!(
                    command,
                    AdapterCommand::RetryStoreKey {
                        protocol: ProtocolId::Signal
                    }
                ))
                .count(),
            1,
            "the Retry click sends one read: {clicked:?}"
        );
        assert!(
            !clicked
                .iter()
                .any(|command| matches!(command, AdapterCommand::SignalBeginLink { .. })),
            "Retry is not a new link: {clicked:?}"
        );

        deny();
        let again = pumps(&mut core, &mut sent);
        assert!(
            !again.iter().any(|command| matches!(
                command,
                AdapterCommand::RetryStoreKey { .. } | AdapterCommand::SignalBeginLink { .. }
            )),
            "a second denial waits for another click: {again:?}"
        );
        core.dispatch(Intent::RetryStoreKey(ProtocolId::Signal));
        let second: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert_eq!(
            second
                .iter()
                .filter(|command| matches!(command, AdapterCommand::RetryStoreKey { .. }))
                .count(),
            1,
            "the next Retry click still sends one read: {second:?}"
        );

        events_tx
            .send(AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Unlinked,
            })
            .expect("unlinked");
        core.pump();
        assert!(!core.view().signal_notice_acknowledged());
        assert_eq!(core.settings.signal_notice_version(), current);
        core.dispatch(Intent::Signal(SignalIntent::OpenNotice));
        assert_ne!(
            core.view().signal_screen,
            SignalScreen::Notice,
            "a saved acceptance does not show the notice again"
        );
        assert_eq!(core.settings.signal_notice_version(), current);
        assert!(core.view().signal_notice_acknowledged());
        core.dispatch(Intent::Signal(SignalIntent::CancelLink));
        assert!(!core.view().signal_notice_acknowledged());
        assert_eq!(
            core.settings.signal_notice_version(),
            0,
            "Cancel still clears the saved hash"
        );
    }

    /// A first link has no saved session. A key denial does not resume it
    /// and does not mark it linked.
    #[cfg(feature = "signal-local")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_first_link_key_denial_does_not_resume_the_session() {
        use thinwire_protocol::{AdapterEvent, StoreAccessReason};

        let current = crate::signal_notice::SIGNAL_NOTICE_VERSION;
        let mut core = core_with_signal_notice(current);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        core.pump();
        while sent.try_recv().is_ok() {}

        events_tx
            .send(AdapterEvent::StoreAccess {
                protocol: ProtocolId::Signal,
                reason: StoreAccessReason::KeychainDenied,
            })
            .expect("denied");
        core.pump();
        let commands: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert!(
            !commands.iter().any(|command| matches!(
                command,
                AdapterCommand::RetryStoreKey { .. } | AdapterCommand::SignalBeginLink { .. }
            )),
            "a first link does not resume: {commands:?}"
        );
        assert!(
            !core
                .view()
                .accounts
                .iter()
                .any(|row| row.caps.id == ProtocolId::Signal && row.linked())
        );
    }

    /// The keychain is still denied when the helper reports the failure.
    /// After the keychain can be read, the saved session is opened again.
    /// The command is `RetryStoreKey`, not `BeginLink`.
    #[cfg(feature = "signal-local")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_key_denial_waits_until_the_keychain_can_be_read() {
        use thinwire_protocol::{AccountState, AdapterEvent, StoreAccessReason};

        let current = crate::signal_notice::SIGNAL_NOTICE_VERSION;
        let path = notice_settings_path("defer-key");
        let mut settings = Settings::load_from(path.clone());
        settings.set_signal_notice_version(current);
        if let Some(job) = settings.take_persist_job() {
            job.run();
        }
        let secrets = SecretStore::detached_for_test();
        let mut core = Core::with_store(
            &Handle::current(),
            CoreConfig::new(Settings::load_from(path)),
            std::sync::Arc::clone(&secrets),
            std::sync::Arc::new(WhatsAppPhoneVault::new()),
            Vec::new(),
        );
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        core.pump();
        while sent.try_recv().is_ok() {}

        events_tx
            .send(AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Linked,
            })
            .expect("linked");
        events_tx
            .send(AdapterEvent::StoreAccess {
                protocol: ProtocolId::Signal,
                reason: StoreAccessReason::KeychainDenied,
            })
            .expect("denied");
        core.pump();
        let early: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert!(
            !early.iter().any(|command| matches!(
                command,
                AdapterCommand::RetryStoreKey { .. } | AdapterCommand::SignalBeginLink { .. }
            )),
            "no resume while the keychain cannot be read: {early:?}"
        );

        secrets.complete_ready_attach_for_test(&[]);
        core.pump();
        let commands: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert!(
            commands.iter().any(|command| matches!(
                command,
                AdapterCommand::RetryStoreKey {
                    protocol: ProtocolId::Signal
                }
            )),
            "Allow opens the saved session: {commands:?}"
        );
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, AdapterCommand::SignalBeginLink { .. })),
            "Allow does not start a new link: {commands:?}"
        );
        assert_eq!(core.settings.signal_notice_version(), current);
        assert_ne!(
            core.view().signal_screen,
            crate::state::SignalScreen::Notice
        );

        events_tx
            .send(AdapterEvent::StoreAccess {
                protocol: ProtocolId::Signal,
                reason: StoreAccessReason::KeychainDenied,
            })
            .expect("second denial");
        let mut later = Vec::new();
        for _ in 0..5 {
            core.pump();
            later.extend(std::iter::from_fn(|| sent.try_recv().ok()));
        }
        assert!(
            !later.iter().any(|command| matches!(
                command,
                AdapterCommand::RetryStoreKey { .. } | AdapterCommand::SignalBeginLink { .. }
            )),
            "a denial after the keychain is ready waits for Retry: {later:?}"
        );
        core.dispatch(Intent::RetryStoreKey(ProtocolId::Signal));
        let clicked: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert_eq!(
            clicked
                .iter()
                .filter(|command| matches!(command, AdapterCommand::RetryStoreKey { .. }))
                .count(),
            1,
            "the Retry click still sends one read: {clicked:?}"
        );
    }

    /// An unlink and a device removal clear no saved hash. The next launch
    /// starts the helper without the notice. Retained rows need #384, which
    /// is not on main.
    #[cfg(feature = "signal-local")]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unlinked_or_removed_signal_keeps_the_notice_for_the_next_launch() {
        use crate::state::SignalScreen;
        use thinwire_protocol::{AccountState, AdapterEvent};

        let current = crate::signal_notice::SIGNAL_NOTICE_VERSION;

        let path = notice_settings_path("unlink");
        let mut core = core_with_notice_at(&path, current);
        let (probe, _sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        core.pump();
        events_tx
            .send(AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Linked,
            })
            .expect("linked");
        events_tx
            .send(AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Unlinked,
            })
            .expect("unlinked");
        core.pump();
        assert!(
            !core.view().signal_notice_acknowledged(),
            "an unlink still clears the in-memory flag"
        );
        assert_eq!(core.settings.signal_notice_version(), current);
        drop(core);

        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(Settings::load_from(path)).with_memory_secrets(),
        );
        assert!(core.view().signal_notice_acknowledged());
        assert_eq!(core.view().signal_screen, SignalScreen::Hidden);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (_events_tx, events) = unbounded_channel();
        core.events = events;
        core.pump();
        assert_eq!(
            std::iter::from_fn(|| sent.try_recv().ok()).collect::<Vec<_>>(),
            vec![AdapterCommand::SignalAcknowledgeNotice],
            "after an unlink, the next launch starts the helper without the notice"
        );

        let path = notice_settings_path("removed");
        let mut core = core_with_notice_at(&path, current);
        let (probe, _sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        core.pump();
        events_tx
            .send(AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Linked,
            })
            .expect("linked");
        events_tx
            .send(AdapterEvent::AccountEnded {
                protocol: ProtocolId::Signal,
            })
            .expect("removed");
        events_tx
            .send(AdapterEvent::Account {
                protocol: ProtocolId::Signal,
                state: AccountState::Unlinked,
            })
            .expect("unlinked after removal");
        core.pump();
        assert!(
            core.view().signal_notice_acknowledged(),
            "device removal parks the row and keeps the in-memory acceptance"
        );
        assert_eq!(core.settings.signal_notice_version(), current);
        drop(core);

        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(Settings::load_from(path)).with_memory_secrets(),
        );
        assert!(core.view().signal_notice_acknowledged());
        assert_eq!(core.view().signal_screen, SignalScreen::Hidden);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (_events_tx, events) = unbounded_channel();
        core.events = events;
        core.pump();
        assert_eq!(
            std::iter::from_fn(|| sent.try_recv().ok()).collect::<Vec<_>>(),
            vec![AdapterCommand::SignalAcknowledgeNotice],
            "after device removal, the next launch starts the helper without the notice"
        );
    }

    #[cfg(feature = "signal-local")]
    fn notice_settings_path(label: &str) -> std::path::PathBuf {
        std::env::temp_dir()
            .join("thinwire-core-tests")
            .join(format!(
                "notice-{}-{:?}-{label}",
                std::process::id(),
                std::thread::current().id()
            ))
            .join("settings.toml")
    }

    #[cfg(feature = "signal-local")]
    fn core_with_signal_notice(version: u64) -> Core {
        core_with_notice_at(&notice_settings_path(&version.to_string()), version)
    }

    #[cfg(feature = "signal-local")]
    fn core_with_notice_at(path: &std::path::Path, version: u64) -> Core {
        let mut settings = Settings::load_from(path.to_path_buf());
        settings.set_signal_notice_version(version);
        if let Some(job) = settings.take_persist_job() {
            job.run();
        }
        Core::new(
            &Handle::current(),
            CoreConfig::new(Settings::load_from(path.to_path_buf())).with_memory_secrets(),
        )
    }

    /// PR #48 review: the keychain watch must not outlive the core. After a
    /// drop, the change signal ends (no task keeps a strong notifier).
    #[tokio::test(flavor = "multi_thread")]
    async fn keychain_watch_stops_when_the_core_is_dropped() {
        // A detached store never settles and never fails: the watch loops.
        let store = SecretStore::detached_for_test();
        let core = Core::with_store(
            &Handle::current(),
            CoreConfig::new(temp_settings()),
            Arc::clone(&store),
            Arc::new(WhatsAppPhoneVault::new()),
            Vec::new(),
        );
        let mut signal = core.signal();
        drop(core);
        let ended = tokio::time::timeout(WAIT, async { while signal.changed().await {} }).await;
        assert!(ended.is_ok(), "a detached task still holds the notifier");
        assert!(!store.attach_settled(), "the watch had no end but the drop");
    }

    /// A stand-in for a replacement adapter: only its id and caps matter.
    struct Replacement(thinwire_protocol::ProtocolCapabilities);

    impl ProtocolAdapter for Replacement {
        fn id(&self) -> ProtocolId {
            self.0.id
        }
        fn capabilities(&self) -> thinwire_protocol::ProtocolCapabilities {
            self.0
        }
        fn start(&mut self, _events: thinwire_protocol::EventTx) {}
        fn handle(
            &mut self,
            _command: AdapterCommand,
            _events: &thinwire_protocol::EventTx,
        ) -> Result<(), thinwire_protocol::AdapterError> {
            Ok(())
        }
    }

    /// #186: `Core::new` is `with_replacement_adapters` with no replacement:
    /// the same account rows and a memory store.
    #[tokio::test]
    async fn new_matches_the_replacement_constructor_with_no_replacement() {
        let config = || CoreConfig::new(temp_settings()).with_memory_secrets();
        let plain = Core::new(&Handle::current(), config());
        let empty =
            Core::with_replacement_adapters(&Handle::current(), config(), |_, _| Vec::new());
        // `AccountRow` has no `PartialEq`: its debug text holds every field.
        let rows = |core: &Core| format!("{:?}", core.state.accounts);
        assert_eq!(rows(&plain), rows(&empty));
        for core in [&plain, &empty] {
            assert_eq!(core.secrets.backend_name(), "memory");
            assert!(
                core.secrets.attach_settled(),
                "a memory store, not a keychain attach"
            );
        }
    }

    /// #77: the builder gets the core's own phone vault, and a replacement's
    /// capabilities replace the account row's.
    #[tokio::test(flavor = "multi_thread")]
    async fn replacement_adapters_share_the_phone_vault_and_set_the_row() {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let seen_in_build = Arc::clone(&seen);
        let core = Core::with_replacement_adapters(
            &Handle::current(),
            CoreConfig::new(temp_settings()).with_memory_secrets(),
            move |phone, _settings| {
                *seen_in_build.lock().expect("lock") = Some(Arc::clone(phone));
                let caps = thinwire_protocol::ProtocolCapabilities {
                    detail: "local-only replacement",
                    ..thinwire_protocol::WhatsAppAdapter::capabilities()
                };
                vec![Box::new(Replacement(caps))]
            },
        );
        let seen = seen.lock().expect("lock").clone().expect("builder ran");
        assert!(Arc::ptr_eq(&seen, &core.whatsapp_phone));
        let row = core
            .state
            .accounts
            .iter()
            .find(|row| row.caps.id == ProtocolId::WhatsApp)
            .expect("whatsapp row");
        assert_eq!(row.caps.detail, "local-only replacement");
    }

    /// PR #48 review: a failed read ends the watch after one last wake.
    #[tokio::test]
    async fn keychain_watch_stops_at_a_failed_read() {
        let store = SecretStore::detached_for_test();
        store.fail_attach_for_test();
        let (notifier, mut signal) = change_channel();
        let watched = Arc::clone(&store);
        tokio::time::timeout(
            WAIT,
            watch_until(
                move || watched.attach_settled() || watched.read_failed(),
                notifier.downgrade(),
                Duration::from_millis(1),
            ),
        )
        .await
        .expect("the watch ends at ReadFailed");
        assert!(signal.has_changed(), "one last wake shows Try again");
        assert_eq!(signal.mark_seen(), 1, "no wake loop after the failure");
    }

    /// Try again leaves `ReadFailed` at once and starts a fresh watch.
    #[test]
    fn keychain_retry_starts_a_fresh_watch() {
        let src = include_str!("core.rs");
        let retry = &src[src.find("take_keychain_retry()").expect("retry")..];
        let retry = &retry[..retry.find("\n        }").expect("end")];
        let attach = retry.find("spawn_os_retry(").expect("retry attach");
        let watch = retry.find("watch_keychain(").expect("fresh watch");
        assert!(
            attach < watch,
            "the phase leaves ReadFailed before the watch"
        );
    }

    /// PR #49 through the core path: a login event that an old client queued
    /// before Cancel is dropped when the core applies it. A login event of
    /// the current epoch still applies.
    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_drops_an_old_epoch_login_event_in_the_core() {
        use thinwire_protocol::TelegramAuthPhase;

        let mut core = memory_core();
        let (queue, events) = unbounded_channel();
        core.events = events;
        let stamped = |epoch, phase| AdapterEvent::Login {
            epoch,
            event: Box::new(AdapterEvent::TelegramAuth { phase }),
        };

        // Queued by the old client before the user pressed Cancel.
        queue
            .send(stamped(0, TelegramAuthPhase::Ready))
            .expect("queue");
        core.dispatch(Intent::Telegram(TelegramIntent::Cancel));
        core.pump();
        assert!(
            !core.view().telegram_authorized,
            "an old-epoch Ready must not sign in after Cancel"
        );

        // The next client runs under the bumped epoch: its events apply.
        queue
            .send(stamped(1, TelegramAuthPhase::Ready))
            .expect("queue");
        core.pump();
        assert!(core.view().telegram_authorized);
    }

    /// L6 live test: a resumed Telegram session (no login form) notifies.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_resumed_telegram_session_notifies() {
        use crate::notify::NotifyCommand;
        use crate::secrets::SecretKey;
        use crate::state::CenterView;
        use crate::state::test_support::{seed_override, telegram_chat};
        use thinwire_protocol::{Delivery, TelegramAuthPhase};

        // A saved session: the app resumes with no login form (L6 live test).
        let mut core = memory_core();
        seed_override(&core.secrets);
        core.secrets
            .set(SecretKey::Session, "tdlib-ready")
            .expect("session marker");
        core.state.resume_for_test(&core.secrets);
        assert_eq!(
            core.view().center_view(),
            CenterView::Resuming { connecting: true }
        );
        core.state.apply(AdapterEvent::TelegramAuth {
            phase: TelegramAuthPhase::Ready,
        });
        assert!(
            core.view().has_session(ProtocolId::Telegram),
            "Ready starts the session"
        );
        for (id, title) in [(1, "Ada"), (2, "Bob")] {
            core.state.apply(AdapterEvent::ConversationUpsert {
                conversation: telegram_chat(id, title, 10 - id),
            });
        }
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        let _ = core.take_notify();
        core.notify_message(&ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:2".into(),
            id: "telegram:2:5".into(),
            body: "hi".into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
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
            sender_id: Some(thinwire_protocol::UserId::new("Bob")),
            mentions_me: false,
        });
        assert!(
            matches!(&core.take_notify()[..], [NotifyCommand::Show(note)] if note.title == "Bob"),
            "a resumed session notifies"
        );
    }

    /// Showing a notification does not open that chat or scroll the inbox.
    /// A click does both.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shown_notification_does_not_open_its_chat() {
        use crate::notify::{NotifyCommand, NotifyKey};
        use crate::state::test_support::ready_with_chats;
        use thinwire_protocol::{Arrival, Delivery};

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        core.state.pane.compose = "draft for Ada".into();
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        assert!(core.state.take_scroll_to_selected());
        assert!(core.state.take_focus_compose());
        let live = ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:2".into(),
            id: "telegram:2:9".into(),
            body: "hello".into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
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
            sender_id: Some(thinwire_protocol::UserId::new("Bob")),
            mentions_me: false,
        };
        core.notify_message(&live);
        assert!(
            matches!(&core.take_notify()[..], [NotifyCommand::Show(_)]),
            "the message is shown, not opened"
        );
        assert_eq!(core.view().pane.conversation.as_deref(), Some("telegram:1"));
        assert_eq!(core.view().pane.compose, "draft for Ada");
        assert!(!core.view().wants_scroll_to_selected());
        assert!(!core.view().wants_focus_compose());

        let key = NotifyKey {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:2".into(),
            topic: None,
        };
        core.dispatch(Intent::OpenFromNotification(key));
        assert_eq!(core.view().pane.conversation.as_deref(), Some("telegram:2"));
        assert!(
            core.view().wants_scroll_to_selected(),
            "a click scrolls that chat into view"
        );
    }

    /// #32: a live message in a chat that the user does not look at queues a
    /// notification. A click opens that chat and dismisses it. The switch
    /// turns it off.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_message_notifies_and_a_click_opens_its_chat() {
        use crate::notify::{NotifyCommand, NotifyKey};
        use crate::state::test_support::ready_with_chats;
        use thinwire_protocol::Delivery;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        let live = |chat: i64, body: &str| ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: format!("telegram:{chat}"),
            id: format!("telegram:{chat}:9"),
            body: body.into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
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
            sender_id: Some(thinwire_protocol::UserId::new("Bob")),
            mentions_me: false,
        };
        // Chat 1 is open and the window has focus: nothing.
        core.notify_message(&live(1, "seen"));
        assert!(core.take_notify().is_empty());
        // Chat 2 is not open.
        core.notify_message(&live(2, "hello"));
        let key = NotifyKey {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:2".into(),
            topic: None,
        };
        let shown = core.take_notify();
        assert!(
            matches!(&shown[..], [NotifyCommand::Show(note)] if note.key == key && note.title == "Bob"),
            "{shown:?}"
        );
        // Without focus, the open chat notifies too.
        core.dispatch(Intent::WindowFocus(false));
        core.notify_message(&live(1, "while away"));
        assert_eq!(core.take_notify().len(), 1);
        // Focus again with chat 1 open: its notification goes.
        core.dispatch(Intent::WindowFocus(true));
        assert!(matches!(
            &core.take_notify()[..],
            [NotifyCommand::Dismiss(_)]
        ));

        core.dispatch(Intent::OpenFromNotification(key.clone()));
        assert!(
            core.view()
                .is_selected_chat(ProtocolId::Telegram, "telegram:2")
        );
        assert_eq!(core.take_notify(), vec![NotifyCommand::Dismiss(key)]);

        core.dispatch(Intent::SetNotifications(false));
        assert!(!core.view().notifications());
        core.notify_message(&live(1, "off"));
        assert!(core.take_notify().is_empty(), "the switch is off");
    }

    /// A muted topic does not notify. An open topic is named "Group › Topic".
    /// A click for a topic that is not loaded yet opens the chat.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_topic_notifies_with_its_name_and_a_missing_topic_opens_the_chat() {
        use crate::notify::{NotifyCommand, NotifyKey};
        use crate::state::test_support::{ready_with_chats, telegram_chat};
        use thinwire_protocol::{ChatTopic, Delivery, MessageTopic};

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let mut camp = telegram_chat(9, "Camp forum", 30);
        camp.has_topics = true;
        camp.is_group = true;
        core.state
            .apply(AdapterEvent::ConversationUpsert { conversation: camp });
        let topic = |id, name: &str, muted: bool| ChatTopic {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            topic: MessageTopic::Forum(id),
            name: name.into(),
            unread: 1,
            last_at: id,
            general: false,
            hidden: false,
            closed: false,
            muted,
        };
        core.state.apply(AdapterEvent::TopicUpsert {
            topic: topic(2, "Trail", false),
        });
        core.state.apply(AdapterEvent::TopicUpsert {
            topic: topic(3, "Quiet", true),
        });
        let live = |id: i64, topic_id: i64, body: &str| ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            id: format!("telegram:9:{id}"),
            body: body.into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
            topic: Some(MessageTopic::Forum(topic_id)),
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
            sender_id: Some(thinwire_protocol::UserId::new("Ada")),
            mentions_me: false,
        };
        core.notify_message(&live(1, 3, "secret"));
        assert!(
            core.take_notify().is_empty(),
            "a muted topic does not notify"
        );
        core.notify_message(&live(2, 2, "hello"));
        let shown = core.take_notify();
        assert!(
            matches!(
                &shown[..],
                [NotifyCommand::Show(note)] if note.title == "Camp forum › Trail"
            ),
            "{shown:?}"
        );

        let missing = NotifyKey {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            topic: Some(MessageTopic::Forum(8)),
        };
        core.dispatch(Intent::OpenFromNotification(missing));
        assert_eq!(core.view().pane.conversation.as_deref(), Some("telegram:9"));
        assert!(core.view().pane.topic.is_none());
        let known = NotifyKey {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            topic: Some(MessageTopic::Forum(2)),
        };
        core.dispatch(Intent::OpenFromNotification(known));
        assert_eq!(core.view().pane.topic, Some(MessageTopic::Forum(2)));
    }

    /// A topic muted in Telegram does not notify, and an open topic is named
    /// in the title, even when that forum was never opened. The topic row can
    /// arrive before the message or after it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_muted_topic_does_not_notify_before_its_forum_is_opened() {
        use crate::notify::NotifyCommand;
        use crate::state::test_support::{ready_with_chats, telegram_chat};
        use thinwire_protocol::{ChatTopic, Delivery, MessageTopic};

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let mut camp = telegram_chat(9, "Camp forum", 30);
        camp.has_topics = true;
        camp.is_group = true;
        core.state
            .apply(AdapterEvent::ConversationUpsert { conversation: camp });
        assert_ne!(
            core.view().pane.conversation.as_deref(),
            Some("telegram:9"),
            "the forum stays closed"
        );
        let (queue, events) = unbounded_channel();
        core.events = events;
        let topic = |id, name: &str, muted: bool| ChatTopic {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            topic: MessageTopic::Forum(id),
            name: name.into(),
            unread: 1,
            last_at: id,
            general: false,
            hidden: false,
            closed: false,
            muted,
        };
        let live = |id: i64, topic_id: i64| ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            id: format!("telegram:9:{id}"),
            body: "hello".into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
            topic: Some(MessageTopic::Forum(topic_id)),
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
            sender_id: Some(thinwire_protocol::UserId::new("Ada")),
            mentions_me: false,
        };
        let pump = |core: &mut Core, events: Vec<AdapterEvent>| {
            for event in events {
                queue.send(event).expect("queue");
            }
            core.pump();
        };

        // The worker's order: the topic row, then the live message.
        pump(
            &mut core,
            vec![
                AdapterEvent::TopicUpsert {
                    topic: topic(3, "Quiet", true),
                },
                AdapterEvent::MessageReceived {
                    message: live(1, 3),
                },
            ],
        );
        assert!(
            core.take_notify().is_empty(),
            "a muted topic does not notify"
        );

        // The message can be applied before the row. It waits.
        pump(
            &mut core,
            vec![AdapterEvent::MessageReceived {
                message: live(2, 4),
            }],
        );
        assert!(
            core.take_notify().is_empty(),
            "no notification before the topic row"
        );
        pump(
            &mut core,
            vec![AdapterEvent::TopicUpsert {
                topic: topic(4, "Archive", true),
            }],
        );
        assert!(
            core.take_notify().is_empty(),
            "a late muted row does not notify"
        );

        pump(
            &mut core,
            vec![
                AdapterEvent::MessageReceived {
                    message: live(3, 2),
                },
                AdapterEvent::MessageReceived {
                    message: live(4, 2),
                },
            ],
        );
        assert!(core.take_notify().is_empty());
        pump(
            &mut core,
            vec![AdapterEvent::TopicUpsert {
                topic: topic(2, "Trail", false),
            }],
        );
        let shown = core.take_notify();
        assert!(
            matches!(
                &shown[..],
                [NotifyCommand::Show(note)]
                    if note.title == "Camp forum › Trail" && note.count == 2
            ),
            "{shown:?}"
        );
        assert_ne!(
            core.view().pane.conversation.as_deref(),
            Some("telegram:9"),
            "notifying does not open the forum"
        );
    }

    /// #502, #503, #506: a mention in a muted Telegram group notifies, and in
    /// a group or a channel with "Only mentions". A normal message there does
    /// not. A chat with "Only mentions" stays in the unread badge.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_mention_notifies_where_a_normal_message_does_not() {
        use crate::state::test_support::{ready_with_chats, telegram_chat};
        use thinwire_protocol::{Conversation, Delivery};

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        for protocol in [ProtocolId::WhatsApp, ProtocolId::Slack] {
            core.state.apply(AdapterEvent::Account {
                protocol,
                state: thinwire_protocol::AccountState::Linked,
            });
        }
        let group = |protocol, id: &str| Conversation {
            protocol,
            id: id.into(),
            is_group: true,
            mentions_notify: protocol == ProtocolId::Telegram,
            unread: 1,
            ..telegram_chat(1, "Team", 30)
        };
        let live = |protocol, chat: &str, mentions_me| ChatMessage {
            protocol,
            conversation_id: chat.into(),
            id: format!("{chat}:{mentions_me}"),
            body: "hello".into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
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
            sender_id: Some(thinwire_protocol::UserId::new("Ada")),
            mentions_me,
        };
        let badge = core.view().unread_total();
        for (protocol, id, muted) in [
            (ProtocolId::Telegram, "telegram:9", true),
            (ProtocolId::WhatsApp, "whatsapp:9@g.us", false),
            (ProtocolId::Slack, "slack:C9", false),
        ] {
            core.state.apply(AdapterEvent::ConversationUpsert {
                conversation: Conversation {
                    muted,
                    ..group(protocol, id)
                },
            });
            if !muted {
                core.dispatch(Intent::SetNotifyLevel {
                    protocol,
                    conversation_id: id.into(),
                    level: NotifyLevel::Mentions,
                });
            }
            core.notify_message(&live(protocol, id, false));
            assert!(core.take_notify().is_empty(), "{id}: no mention");
            core.notify_message(&live(protocol, id, true));
            assert_eq!(core.take_notify().len(), 1, "{id}: a mention");
        }
        assert_eq!(
            core.view().unread_total(),
            badge + 2,
            "the muted chat is out, and the chats with only mentions count"
        );

        core.dispatch(Intent::SetNotifyLevel {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            level: NotifyLevel::Nothing,
        });
        let _ = core.take_notify();
        core.notify_message(&live(ProtocolId::Telegram, "telegram:9", true));
        assert!(core.take_notify().is_empty(), "Nothing stops a mention");
    }

    /// #502: a mention in a topic of a muted forum waits for the topic row,
    /// and a later message with no mention does not hide it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_held_mention_of_a_muted_forum_is_not_lost() {
        use crate::notify::NotifyCommand;
        use crate::state::test_support::{ready_with_chats, telegram_chat};
        use thinwire_protocol::{Delivery, MessageTopic};

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let mut camp = telegram_chat(9, "Camp forum", 30);
        camp.has_topics = true;
        camp.is_group = true;
        camp.muted = true;
        camp.mentions_notify = true;
        core.state
            .apply(AdapterEvent::ConversationUpsert { conversation: camp });
        for (id, body, mentions_me) in [
            (1, "one", false),
            (2, "you there?", true),
            (3, "three", false),
        ] {
            core.notify_message(&ChatMessage {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:9".into(),
                id: format!("telegram:9:{id}"),
                body: body.into(),
                outbound: false,
                delivery: Delivery::Sent,
                sent_at: unix_now(),
                arrival: Arrival::Live,
                topic: Some(MessageTopic::Forum(2)),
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
                sender_id: Some(thinwire_protocol::UserId::new("Ada")),
                mentions_me,
            });
        }
        assert!(core.take_notify().is_empty(), "the topic row is not here");
        for held in &mut core.held_topic_notices {
            held.held_at = Instant::now()
                .checked_sub(HELD_TOPIC_NOTICE_WAIT)
                .expect("the wait fits");
        }
        core.release_held_topic_notices();
        let shown = core.take_notify();
        assert!(
            matches!(
                &shown[..],
                [NotifyCommand::Show(note)] if note.count == 1 && note.preview == "you there?"
            ),
            "{shown:?}"
        );
    }

    /// A topic row that never arrives must not swallow the notice. After the
    /// wait, the next pump uses the group title. Each topic keeps its own
    /// count. A row that shows up in that same pump still decides the mute.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_held_forum_notice_uses_the_group_title_when_the_row_does_not_arrive() {
        use crate::notify::NotifyCommand;
        use crate::state::test_support::{ready_with_chats, telegram_chat};
        use thinwire_protocol::{ChatTopic, Delivery, MessageTopic};

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let mut camp = telegram_chat(9, "Camp forum", 30);
        camp.has_topics = true;
        camp.is_group = true;
        core.state
            .apply(AdapterEvent::ConversationUpsert { conversation: camp });
        let (queue, events) = unbounded_channel();
        core.events = events;
        let live = |id: i64, topic_id: i64| ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            id: format!("telegram:9:{id}"),
            body: "hello".into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
            topic: Some(MessageTopic::Forum(topic_id)),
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
            sender_id: Some(thinwire_protocol::UserId::new("Ada")),
            mentions_me: false,
        };
        let pump = |core: &mut Core, events: Vec<AdapterEvent>| {
            for event in events {
                queue.send(event).expect("queue");
            }
            core.pump();
        };
        let expire = |core: &mut Core| {
            let start = Instant::now()
                .checked_sub(HELD_TOPIC_NOTICE_WAIT)
                .expect("the wait fits");
            for held in &mut core.held_topic_notices {
                held.held_at = start;
            }
        };

        // Two messages in Trail, one in Food. Neither row arrives.
        pump(
            &mut core,
            vec![
                AdapterEvent::MessageReceived {
                    message: live(1, 2),
                },
                AdapterEvent::MessageReceived {
                    message: live(2, 2),
                },
                AdapterEvent::MessageReceived {
                    message: live(3, 5),
                },
            ],
        );
        assert!(core.take_notify().is_empty(), "still inside the wait");
        assert!(
            !core.pump(),
            "a pump before the wait does not release the hold"
        );
        assert!(core.take_notify().is_empty());
        expire(&mut core);
        assert!(core.pump(), "the wait releases the hold");
        let shown = core.take_notify();
        assert_eq!(shown.len(), 2, "one notification per topic: {shown:?}");
        let NotifyCommand::Show(trail) = &shown[0] else {
            panic!("{shown:?}");
        };
        let NotifyCommand::Show(food) = &shown[1] else {
            panic!("{shown:?}");
        };
        assert_eq!(trail.title, "Camp forum");
        assert_eq!(trail.count, 2);
        assert_eq!(trail.key.topic, Some(MessageTopic::Forum(2)));
        assert_eq!(food.title, "Camp forum");
        assert_eq!(food.count, 1);
        assert_eq!(food.key.topic, Some(MessageTopic::Forum(5)));
        assert!(
            !shown
                .iter()
                .any(|command| matches!(command, NotifyCommand::Dismiss(_))),
            "the group-title fallback stays on screen: {shown:?}"
        );

        // The row can arrive after the fallback. The shown title stays.
        pump(
            &mut core,
            vec![AdapterEvent::TopicUpsert {
                topic: ChatTopic {
                    protocol: ProtocolId::Telegram,
                    conversation_id: "telegram:9".into(),
                    topic: MessageTopic::Forum(2),
                    name: "Trail".into(),
                    unread: 1,
                    last_at: 2,
                    general: false,
                    hidden: false,
                    closed: false,
                    muted: false,
                },
            }],
        );
        assert!(
            core.take_notify().is_empty(),
            "a row after the wait keeps the group title"
        );

        // The wait has passed, but the row is in this pump. The mute wins.
        pump(
            &mut core,
            vec![AdapterEvent::MessageReceived {
                message: live(4, 7),
            }],
        );
        assert!(core.take_notify().is_empty());
        expire(&mut core);
        pump(
            &mut core,
            vec![AdapterEvent::TopicUpsert {
                topic: ChatTopic {
                    protocol: ProtocolId::Telegram,
                    conversation_id: "telegram:9".into(),
                    topic: MessageTopic::Forum(7),
                    name: "Quiet".into(),
                    unread: 1,
                    last_at: 7,
                    general: false,
                    hidden: false,
                    closed: false,
                    muted: true,
                },
            }],
        );
        assert!(
            core.take_notify().is_empty(),
            "a row in the same pump still mutes, after the wait"
        );
    }

    /// A hidden General row still decides the mute. `Forum(1)` waits for
    /// that row the same way any other topic does, including when the row
    /// is hidden and the center pane does not show it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hidden_general_topic_row_keeps_its_mute() {
        use crate::notify::NotifyCommand;
        use crate::state::test_support::{ready_with_chats, telegram_chat};
        use thinwire_protocol::{ChatTopic, Delivery, MessageTopic};

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let mut camp = telegram_chat(9, "Camp forum", 30);
        camp.has_topics = true;
        camp.is_group = true;
        core.state
            .apply(AdapterEvent::ConversationUpsert { conversation: camp });
        let (queue, events) = unbounded_channel();
        core.events = events;
        let live = |id: i64| ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            id: format!("telegram:9:{id}"),
            body: "hello".into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
            topic: Some(MessageTopic::Forum(1)),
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
            sender_id: Some(thinwire_protocol::UserId::new("Ada")),
            mentions_me: false,
        };
        let general = |muted: bool| ChatTopic {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            topic: MessageTopic::Forum(1),
            name: "General".into(),
            unread: 1,
            last_at: 1,
            general: true,
            hidden: true,
            closed: true,
            muted,
        };
        let pump = |core: &mut Core, events: Vec<AdapterEvent>| {
            for event in events {
                queue.send(event).expect("queue");
            }
            core.pump();
        };

        pump(
            &mut core,
            vec![AdapterEvent::MessageReceived { message: live(1) }],
        );
        assert!(
            core.take_notify().is_empty(),
            "General waits for its row, hidden or not"
        );
        pump(
            &mut core,
            vec![AdapterEvent::TopicUpsert {
                topic: general(true),
            }],
        );
        assert!(
            core.take_notify().is_empty(),
            "a muted hidden General does not notify"
        );
        assert!(
            core.view()
                .topic(ProtocolId::Telegram, "telegram:9", MessageTopic::Forum(1))
                .is_some_and(|row| row.hidden && row.general),
            "the hidden row is in state"
        );

        pump(
            &mut core,
            vec![
                AdapterEvent::TopicUpsert {
                    topic: general(false),
                },
                AdapterEvent::MessageReceived { message: live(2) },
            ],
        );
        let shown = core.take_notify();
        assert!(
            matches!(
                &shown[..],
                [NotifyCommand::Show(note)]
                    if note.title == "Camp forum › General" && note.count == 1
            ),
            "{shown:?}"
        );
    }

    /// Muting one topic removes its unread from the sidebar badge and the
    /// account chip. The other topics stay.
    #[tokio::test(flavor = "multi_thread")]
    async fn muting_one_topic_drops_it_from_the_sidebar_badge() {
        use crate::mutes::ChatMute;
        use crate::state::test_support::{ready_with_chats, telegram_chat};
        use thinwire_protocol::{ChatTopic, MessageTopic, topic_mute_id};

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let mut camp = telegram_chat(9, "Camp forum", 30);
        camp.has_topics = true;
        camp.unread = 30;
        core.state
            .apply(AdapterEvent::ConversationUpsert { conversation: camp });
        let row = |id, name: &str, unread: u32, muted: bool| ChatTopic {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            topic: MessageTopic::Forum(id),
            name: name.into(),
            unread,
            last_at: id,
            general: id == 1,
            hidden: false,
            closed: false,
            muted,
        };
        for topic in [
            row(1, "General", 1, false),
            row(2, "Trail", 2, false),
            row(3, "Food", 4, false),
            row(4, "Archive", 7, true),
        ] {
            core.state.apply(AdapterEvent::TopicUpsert { topic });
        }
        let badges = |core: &Core| {
            let view = core.view();
            let camp = view
                .conversation(ProtocolId::Telegram, "telegram:9")
                .expect("camp")
                .clone();
            (
                view.display_unread(&camp),
                view.account_unread(ProtocolId::Telegram),
            )
        };
        // General 1 + Trail 2 + Food 4. Archive is muted in Telegram.
        // The chat's own unread is not the badge. The account chip counts
        // the forum as one unread chat.
        assert_eq!(badges(&core), (7, 1));
        core.dispatch(Intent::SetNotifyLevel {
            protocol: ProtocolId::Telegram,
            conversation_id: topic_mute_id("telegram:9", MessageTopic::Forum(3)),
            level: NotifyLevel::Nothing,
        });
        assert_eq!(badges(&core), (3, 1), "Food leaves the badge");
        {
            let view = core.view();
            let food = view
                .topic(ProtocolId::Telegram, "telegram:9", MessageTopic::Forum(3))
                .expect("food");
            assert_eq!(view.topic_mute(food), ChatMute::Here);
            let trail = view
                .topic(ProtocolId::Telegram, "telegram:9", MessageTopic::Forum(2))
                .expect("trail");
            assert_eq!(view.topic_mute(trail), ChatMute::None);
            let archive = view
                .topic(ProtocolId::Telegram, "telegram:9", MessageTopic::Forum(4))
                .expect("archive");
            assert_eq!(view.topic_mute(archive), ChatMute::Protocol);
        }
        core.dispatch(Intent::SetNotifyLevel {
            protocol: ProtocolId::Telegram,
            conversation_id: topic_mute_id("telegram:9", MessageTopic::Forum(3)),
            level: NotifyLevel::All,
        });
        assert_eq!(badges(&core), (7, 1), "unmuting Food puts it back");
    }

    /// Escape leaves the open topic and shows its topic list. The draft
    /// stays with that topic.
    #[tokio::test(flavor = "multi_thread")]
    async fn escape_returns_to_the_topic_list_and_keeps_the_topic_draft() {
        use crate::state::test_support::{ready_with_chats, telegram_chat};
        use thinwire_protocol::{ChatTopic, MessageTopic};

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let mut camp = telegram_chat(9, "Camp forum", 30);
        camp.has_topics = true;
        core.state
            .apply(AdapterEvent::ConversationUpsert { conversation: camp });
        let trail = MessageTopic::Forum(2);
        core.state.apply(AdapterEvent::TopicUpsert {
            topic: ChatTopic {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:9".into(),
                topic: trail,
                name: "Trail".into(),
                unread: 0,
                last_at: 1,
                general: false,
                hidden: false,
                closed: false,
                muted: false,
            },
        });
        core.dispatch(Intent::SelectConversation {
            id: "telegram:9".into(),
        });
        core.dispatch(Intent::SelectTopic {
            conversation_id: "telegram:9".into(),
            topic: trail,
        });
        assert_eq!(
            core.view().open_topic().map(|topic| topic.name.as_str()),
            Some("Trail")
        );
        core.dispatch(Intent::SetDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            topic: Some(trail),
            text: "bring water".into(),
        });
        assert_eq!(core.view().pane.compose, "bring water");
        core.dispatch(Intent::Key(crate::AuthKey::Escape));
        assert!(core.view().showing_topic_list());
        assert!(core.view().pane.topic.is_none());
        assert_eq!(core.view().pane.compose, "");
        core.dispatch(Intent::SelectTopic {
            conversation_id: "telegram:9".into(),
            topic: trail,
        });
        assert_eq!(core.view().pane.compose, "bring water");
        assert_eq!(core.view().pane.topic, Some(trail));

        // The breadcrumb goes back to the topic list too. A close for
        // another chat does nothing.
        core.dispatch(Intent::CloseTopic {
            conversation_id: "telegram:1".into(),
        });
        assert_eq!(core.view().pane.topic, Some(trail));
        core.dispatch(Intent::CloseTopic {
            conversation_id: "telegram:9".into(),
        });
        assert!(core.view().showing_topic_list());
        assert_eq!(core.view().pane.conversation.as_deref(), Some("telegram:9"));
    }

    /// A notification for a topic opens the forum when that forum's topics
    /// have not been loaded. The click does not invent a topic row.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_notification_click_opens_a_forum_whose_topics_are_not_loaded() {
        use crate::notify::NotifyKey;
        use crate::state::test_support::{ready_with_chats, telegram_chat};
        use thinwire_protocol::MessageTopic;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let mut camp = telegram_chat(9, "Camp forum", 30);
        camp.has_topics = true;
        core.state
            .apply(AdapterEvent::ConversationUpsert { conversation: camp });
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        assert_eq!(core.view().pane.conversation.as_deref(), Some("telegram:1"));
        core.dispatch(Intent::OpenFromNotification(NotifyKey {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:9".into(),
            topic: Some(MessageTopic::Forum(2)),
        }));
        assert_eq!(core.view().pane.conversation.as_deref(), Some("telegram:9"));
        assert!(core.view().pane.topic.is_none());
        assert!(core.view().showing_topic_list());
        assert!(
            core.view()
                .topic(ProtocolId::Telegram, "telegram:9", MessageTopic::Forum(2))
                .is_none(),
            "the click does not invent the topic"
        );
    }

    /// #153: a chat muted in thinwire does not notify, and its shown
    /// notification goes. The mute stays when the adapter sends the row
    /// again. A protocol mute wins: an unmute here does not unmute it. The
    /// file is written off the caller thread.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_chat_muted_in_thinwire_does_not_notify() {
        use crate::mutes::{ChatMute, ChatMutes};
        use crate::notify::{NotifyCommand, NotifyKey};
        use crate::state::test_support::ready_with_chats;
        use thinwire_protocol::{Conversation, Delivery};

        let path = std::env::temp_dir()
            .join("thinwire-core-tests")
            .join(format!("{}-mute", std::process::id()))
            .join("muted_chats");
        let _ = std::fs::remove_file(&path);
        let settings = temp_settings().with_chat_mutes(ChatMutes::load_from(path.clone()));
        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(settings).with_memory_secrets(),
        );
        core.state = ready_with_chats(&core.secrets);
        core.dispatch(Intent::WindowFocus(false));
        let live = ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:2".into(),
            id: "telegram:2:9".into(),
            body: "hi".into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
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
            sender_id: Some(thinwire_protocol::UserId::new("Bob")),
            mentions_me: false,
        };
        let key = NotifyKey {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:2".into(),
            topic: None,
        };
        let set_level = |level| Intent::SetNotifyLevel {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:2".into(),
            level,
        };
        core.notify_message(&live);
        assert_eq!(core.take_notify().len(), 1);

        core.dispatch(set_level(NotifyLevel::Nothing));
        assert_eq!(
            core.take_notify(),
            vec![NotifyCommand::Dismiss(key)],
            "the shown notification goes"
        );
        assert_eq!(
            core.view().chat_mute(ProtocolId::Telegram, "telegram:2"),
            ChatMute::Here
        );
        core.notify_message(&live);
        assert!(core.take_notify().is_empty(), "muted in thinwire");

        // The written file has the mute. The write runs on a worker.
        let deadline = Instant::now() + FILE_WAIT;
        while !ChatMutes::load_from(path.clone()).contains(ProtocolId::Telegram, "telegram:2") {
            assert!(Instant::now() < deadline, "the mute was not written");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // The adapter sends the row again, with no protocol mute.
        let row = core
            .state
            .conversation(ProtocolId::Telegram, "telegram:2")
            .cloned()
            .expect("row");
        core.state.apply(AdapterEvent::ConversationUpsert {
            conversation: Conversation {
                muted: false,
                ..row.clone()
            },
        });
        assert_eq!(
            core.view().chat_mute(ProtocolId::Telegram, "telegram:2"),
            ChatMute::Here,
            "a row update keeps the thinwire mute"
        );

        // The protocol mutes it too, and wins over an unmute here.
        core.state.apply(AdapterEvent::ConversationUpsert {
            conversation: Conversation { muted: true, ..row },
        });
        core.dispatch(set_level(NotifyLevel::All));
        assert_eq!(
            core.view().chat_mute(ProtocolId::Telegram, "telegram:2"),
            ChatMute::Protocol
        );
        core.notify_message(&live);
        assert!(core.take_notify().is_empty(), "muted in the protocol");
    }

    /// A core whose thinwire mutes live in a file under the temp dir, with
    /// Telegram ready, `telegram:2` and `slack:C1` muted, and the file
    /// written. Events go in through the returned sender.
    async fn core_with_written_mutes(
        name: &str,
    ) -> (
        Core,
        tokio::sync::mpsc::UnboundedSender<AdapterEvent>,
        std::path::PathBuf,
    ) {
        use crate::mutes::ChatMutes;
        use crate::state::test_support::ready_with_chats;

        let path = std::env::temp_dir()
            .join("thinwire-core-tests")
            .join(format!("{}-{name}", std::process::id()))
            .join("muted_chats");
        let _ = std::fs::remove_file(&path);
        let settings = temp_settings().with_chat_mutes(ChatMutes::load_from(path.clone()));
        let mut core = Core::new(
            &Handle::current(),
            CoreConfig::new(settings).with_memory_secrets(),
        );
        core.state = ready_with_chats(&core.secrets);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        for (protocol, id) in [
            (ProtocolId::Telegram, "telegram:2"),
            (ProtocolId::Slack, "slack:C1"),
        ] {
            core.dispatch(Intent::SetNotifyLevel {
                protocol,
                conversation_id: id.into(),
                level: NotifyLevel::Nothing,
            });
        }
        wait_for_mutes(&path, |mutes| {
            mutes.contains(ProtocolId::Telegram, "telegram:2")
                && mutes.contains(ProtocolId::Slack, "slack:C1")
        })
        .await;
        (core, events_tx, path)
    }

    /// Wait until the mutes file on disk passes `check`. Writes run on a worker.
    async fn wait_for_mutes(
        path: &std::path::Path,
        check: impl Fn(&crate::mutes::ChatMutes) -> bool,
    ) {
        let deadline = Instant::now() + FILE_WAIT;
        while !check(&crate::mutes::ChatMutes::load_from(path.to_path_buf())) {
            assert!(Instant::now() < deadline, "the mutes file did not change");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// #153 review (Codex r4138993074, qa B): a Telegram session that ends
    /// for good drops the Telegram mutes, on screen and in the file. The
    /// next account must not get them. Other protocols keep theirs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_telegram_session_end_drops_the_telegram_mutes() {
        use crate::mutes::ChatMute;

        let (mut core, events_tx, path) = core_with_written_mutes("session-end").await;
        events_tx
            .send(AdapterEvent::TelegramSessionEnded)
            .expect("queue");
        assert!(core.pump());
        assert_eq!(
            core.view().chat_mute(ProtocolId::Telegram, "telegram:2"),
            ChatMute::None
        );
        assert_eq!(
            core.view().chat_mute(ProtocolId::Slack, "slack:C1"),
            ChatMute::Here
        );
        wait_for_mutes(&path, |mutes| {
            !mutes.contains(ProtocolId::Telegram, "telegram:2")
        })
        .await;
        let text = std::fs::read_to_string(&path).expect("file");
        assert!(
            !text.lines().any(|line| line.starts_with("telegram ")),
            "no telegram line"
        );
        assert!(text.lines().any(|line| line == "slack slack:C1"));
    }

    /// The thinwire mute of a chat goes to its new id, also in the file.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_mute_moves_with_its_chat() {
        let (mut core, events, path) = core_with_written_mutes("moved").await;
        events
            .send(AdapterEvent::ConversationMoved {
                protocol: ProtocolId::Telegram,
                from: "telegram:2".into(),
                to: "telegram:1".into(),
            })
            .expect("event");
        core.pump();
        let mutes = core.settings.chat_mutes();
        assert!(mutes.contains(ProtocolId::Telegram, "telegram:1"));
        assert!(!mutes.contains(ProtocolId::Telegram, "telegram:2"));
        wait_for_mutes(&path, |mutes| {
            mutes.contains(ProtocolId::Telegram, "telegram:1")
                && !mutes.contains(ProtocolId::Telegram, "telegram:2")
        })
        .await;
    }

    /// #201 qa B: a WhatsApp logout on the phone (`AccountEnded`) drops the
    /// WhatsApp mutes only, on screen and in the file.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_ended_account_drops_only_its_protocol_mutes() {
        use crate::mutes::ChatMute;

        let (mut core, events_tx, path) = core_with_written_mutes("account-ended").await;
        let jid = "whatsapp:4915550100@s.whatsapp.net";
        core.dispatch(Intent::SetNotifyLevel {
            protocol: ProtocolId::WhatsApp,
            conversation_id: jid.into(),
            level: NotifyLevel::Nothing,
        });
        wait_for_mutes(&path, |mutes| mutes.contains(ProtocolId::WhatsApp, jid)).await;
        events_tx
            .send(AdapterEvent::AccountEnded {
                protocol: ProtocolId::WhatsApp,
            })
            .expect("queue");
        assert!(core.pump());
        assert_eq!(
            core.view().chat_mute(ProtocolId::WhatsApp, jid),
            ChatMute::None
        );
        assert_eq!(
            core.view().chat_mute(ProtocolId::Telegram, "telegram:2"),
            ChatMute::Here
        );
        assert_eq!(
            core.view().chat_mute(ProtocolId::Slack, "slack:C1"),
            ChatMute::Here
        );
        wait_for_mutes(&path, |mutes| !mutes.contains(ProtocolId::WhatsApp, jid)).await;
        let text = std::fs::read_to_string(&path).expect("file");
        assert!(
            !text.lines().any(|line| line.starts_with("whatsapp ")),
            "no whatsapp line"
        );
        assert!(text.lines().any(|line| line == "telegram telegram:2"));
        assert!(text.lines().any(|line| line == "slack slack:C1"));
    }

    /// #201 review (Codex r4139252378): a saved Telegram session that ended
    /// while the app was closed comes back as the phone step of a resume,
    /// or as the phone step after a data reset. Both drop the Telegram
    /// mutes, on screen and in the file. A Slack mute stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_that_ended_while_closed_drops_the_telegram_mutes() {
        use crate::mutes::ChatMute;
        use thinwire_protocol::TelegramAuthPhase;

        for case in ["resume", "data-reset"] {
            let (mut core, events_tx, path) =
                core_with_written_mutes(&format!("closed-{case}")).await;
            if case == "resume" {
                core.state.resume_connecting_for_test();
            } else {
                events_tx
                    .send(AdapterEvent::TelegramDataReset {
                        moved_to: "tdlib.stale-1".into(),
                    })
                    .expect("queue");
            }
            events_tx
                .send(AdapterEvent::TelegramAuth {
                    phase: TelegramAuthPhase::NeedPhone,
                })
                .expect("queue");
            assert!(core.pump());
            assert_eq!(
                core.view().chat_mute(ProtocolId::Telegram, "telegram:2"),
                ChatMute::None,
                "{case}"
            );
            assert_eq!(
                core.view().chat_mute(ProtocolId::Slack, "slack:C1"),
                ChatMute::Here,
                "{case}"
            );
            wait_for_mutes(&path, |mutes| {
                !mutes.contains(ProtocolId::Telegram, "telegram:2")
                    && mutes.contains(ProtocolId::Slack, "slack:C1")
            })
            .await;
        }
    }

    /// #201 review: the phone step of a first login (no resume, no data
    /// reset) keeps every mute.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_first_run_phone_step_keeps_the_mutes() {
        use crate::mutes::ChatMute;
        use thinwire_protocol::TelegramAuthPhase;

        let (mut core, events_tx, path) = core_with_written_mutes("first-run").await;
        events_tx
            .send(AdapterEvent::TelegramAuth {
                phase: TelegramAuthPhase::NeedPhone,
            })
            .expect("queue");
        assert!(core.pump());
        assert_eq!(
            core.view().chat_mute(ProtocolId::Telegram, "telegram:2"),
            ChatMute::Here
        );
        drop(core);
        let mutes = crate::mutes::ChatMutes::load_from(path);
        assert!(mutes.contains(ProtocolId::Telegram, "telegram:2"));
        assert!(mutes.contains(ProtocolId::Slack, "slack:C1"));
    }

    /// #153 review: a reconnect, an adapter stop, and an app shutdown never
    /// drop a mute.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reconnect_or_a_shutdown_keeps_the_mutes() {
        use crate::mutes::ChatMute;
        use thinwire_protocol::AccountState;

        let (mut core, events_tx, path) = core_with_written_mutes("reconnect").await;
        for protocol in [ProtocolId::Telegram, ProtocolId::Slack] {
            for state in [AccountState::Linking, AccountState::Unlinked] {
                events_tx
                    .send(AdapterEvent::Account { protocol, state })
                    .expect("queue");
            }
            events_tx
                .send(AdapterEvent::Stopped { protocol })
                .expect("queue");
        }
        assert!(core.pump());
        core.dispatch(Intent::Shutdown);
        core.pump();
        assert_eq!(
            core.view().chat_mute(ProtocolId::Telegram, "telegram:2"),
            ChatMute::Here
        );
        assert_eq!(
            core.view().chat_mute(ProtocolId::Slack, "slack:C1"),
            ChatMute::Here
        );
        drop(core);
        let mutes = crate::mutes::ChatMutes::load_from(path);
        assert!(mutes.contains(ProtocolId::Telegram, "telegram:2"));
        assert!(mutes.contains(ProtocolId::Slack, "slack:C1"));
    }

    /// qa L5 and #87 review: a click opens a chat only in its own protocol;
    /// the switches remove or hide what already shows; Shutdown dismisses.
    #[tokio::test(flavor = "multi_thread")]
    async fn clicks_switches_and_shutdown_handle_shown_notifications() {
        use crate::notify::{HIDDEN_PREVIEW, NotifyCommand, NotifyKey};
        use crate::state::test_support::ready_with_chats;
        use thinwire_protocol::Delivery;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        core.dispatch(Intent::WindowFocus(false));
        let live = |chat: i64| ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: format!("telegram:{chat}"),
            id: format!("telegram:{chat}:9"),
            body: "private words".into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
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
            sender_id: Some(thinwire_protocol::UserId::new("Bob")),
            mentions_me: false,
        };
        core.notify_message(&live(2));
        assert_eq!(core.take_notify().len(), 1);

        // Hide the text: the shown notification gets an `Update`, never a
        // second `Show` (a backend with no replace ignores the update).
        core.dispatch(Intent::SetNotificationPreview(false));
        let hidden = core.take_notify();
        assert!(
            matches!(&hidden[..], [NotifyCommand::Update(note)] if note.preview == HIDDEN_PREVIEW),
            "{hidden:?}"
        );

        // A click for a protocol with no session changes no selection.
        let selected = core.view().pane.conversation.clone();
        core.dispatch(Intent::OpenFromNotification(NotifyKey {
            protocol: ProtocolId::Slack,
            conversation_id: "telegram:2".into(),
            topic: None,
        }));
        assert_eq!(core.view().pane.protocol, ProtocolId::Telegram);
        assert_eq!(core.view().pane.conversation, selected);

        // Shutdown: the shown notification gets its dismiss.
        core.dispatch(Intent::Shutdown);
        let key = NotifyKey {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:2".into(),
            topic: None,
        };
        assert_eq!(core.take_notify(), vec![NotifyCommand::Dismiss(key)]);
    }

    /// #174 item 3: an unfocused open chat still notifies, and its badge
    /// stays until the window is focused.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unfocused_open_chat_keeps_its_badge_until_focus() {
        use crate::state::test_support::{ready_with_chats, telegram_chat};
        use thinwire_protocol::Delivery;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        core.dispatch(Intent::WindowFocus(false));
        let _ = core.take_notify();
        let mut row = telegram_chat(1, "Ada", 10);
        row.unread = 4;
        row.preview = "while away".into();
        core.state
            .apply(AdapterEvent::ConversationUpsert { conversation: row });
        core.notify_message(&ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            id: "telegram:1:9".into(),
            body: "while away".into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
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
            sender_id: Some(thinwire_protocol::UserId::new("Ada")),
            mentions_me: false,
        });
        assert_eq!(
            core.take_notify().len(),
            1,
            "an unfocused open chat notifies"
        );
        assert_eq!(
            core.view().unread_for(ProtocolId::Telegram),
            4,
            "the badge stays until focus"
        );
        core.dispatch(Intent::WindowFocus(true));
        assert_eq!(core.view().unread_for(ProtocolId::Telegram), 0);
    }

    /// Messages that came while the window had no focus stay unread after
    /// focus, until the thread shows the newest message (2026-12-10).
    #[tokio::test(flavor = "multi_thread")]
    async fn messages_from_a_blur_stay_unread_until_the_user_scrolls_to_them() {
        use crate::state::test_support::{ready_with_chats, telegram_chat};
        use thinwire_protocol::Delivery;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        core.dispatch(Intent::WindowFocus(false));
        let live = |id: u32| ChatMessage {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            id: format!("telegram:1:{id}"),
            body: "while away".into(),
            outbound: false,
            delivery: Delivery::Sent,
            sent_at: unix_now(),
            arrival: Arrival::Live,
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
            sender_id: Some(thinwire_protocol::UserId::new("Ada")),
            mentions_me: false,
        };
        for id in [90, 91] {
            core.apply_event(AdapterEvent::MessageReceived { message: live(id) });
        }
        let mut row = telegram_chat(1, "Ada", 10);
        row.unread = 2;
        core.apply_event(AdapterEvent::ConversationUpsert { conversation: row });
        assert_eq!(core.view().unseen_in_open_thread(), Some("telegram:1:90"));
        core.dispatch(Intent::SeenNewest);
        assert!(
            core.view().unseen_in_open_thread().is_some(),
            "a window with no focus sees nothing"
        );
        while sent.try_recv().is_ok() {}

        core.dispatch(Intent::WindowFocus(true));
        let views = |sent: &mut tokio::sync::mpsc::UnboundedReceiver<_>| {
            let mut views = Vec::new();
            while let Ok(command) = sent.try_recv() {
                if let AdapterCommand::ViewChat {
                    conversation_id, ..
                } = command
                {
                    views.push(conversation_id);
                }
            }
            views
        };
        assert!(views(&mut sent).is_empty(), "focus does not view the chat");
        assert_eq!(core.view().unread_for(ProtocolId::Telegram), 2);

        core.dispatch(Intent::SeenNewest);
        assert_eq!(views(&mut sent), vec![Some("telegram:1".to_owned())]);
        assert_eq!(core.view().unseen_in_open_thread(), None);
        assert_eq!(core.view().unread_for(ProtocolId::Telegram), 0);
    }

    /// Codex P1 on #177: blur sends `ViewChat(None)` and focus sends the chat
    /// again, so adapters stop treating a blurred chat as viewed.
    #[tokio::test(flavor = "multi_thread")]
    async fn blur_sends_view_chat_none_and_focus_restores_the_chat() {
        use crate::state::test_support::ready_with_chats;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        while sent.try_recv().is_ok() {}

        core.dispatch(Intent::WindowFocus(false));
        let mut views = Vec::new();
        while let Ok(command) = sent.try_recv() {
            if let AdapterCommand::ViewChat {
                conversation_id, ..
            } = command
            {
                views.push(conversation_id);
            }
        }
        assert_eq!(views, vec![None]);

        core.dispatch(Intent::WindowFocus(true));
        views.clear();
        while let Ok(command) = sent.try_recv() {
            if let AdapterCommand::ViewChat {
                conversation_id, ..
            } = command
            {
                views.push(conversation_id);
            }
        }
        assert_eq!(views, vec![Some("telegram:1".to_owned())]);
    }

    /// PR #48 review (P1): one frame with a click on chat B and an edit of
    /// chat A. The frontend sends `SelectConversation(B)` first, then the
    /// edit. The edit must stay with A.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_same_frame_edit_and_select_keep_each_draft_in_its_chat() {
        use crate::state::test_support::ready_with_chats;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        // The same frame: click on chat 2, then the key typed in chat 1.
        core.dispatch(Intent::SelectConversation {
            id: "telegram:2".into(),
        });
        core.dispatch(Intent::SetDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            text: "for Ada only".into(),
            topic: None,
        });
        assert_eq!(
            core.view().pane.compose,
            "",
            "chat 2 gets no text from chat 1"
        );

        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        assert_eq!(
            core.view().pane.compose,
            "for Ada only",
            "chat 1 keeps its draft"
        );
    }

    /// The badge count (#513) is the unread count of the chats that are
    /// not muted. The switch off gives 0, and on gives the count again.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_badge_count_skips_muted_chats_and_follows_its_switch() {
        use crate::state::test_support::{ready_with_chats, telegram_chat};

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        assert_eq!(core.view().badge_count(), 0, "nothing is unread");
        // Chat 1 is open, so chats 2 to 4 have the unread messages.
        for (id, unread, muted) in [(2, 3, false), (3, 4, false), (4, 5, true)] {
            let mut chat = telegram_chat(id, "Chat", 10 - id);
            chat.unread = unread;
            chat.muted = muted;
            core.state
                .apply(AdapterEvent::ConversationUpsert { conversation: chat });
        }
        assert!(core.view().unread_badge(), "the default is on");
        // Two unread chats: the badge counts chats, not messages.
        assert_eq!(core.view().badge_count(), 2, "a protocol mute is out");
        core.dispatch(Intent::SetNotifyLevel {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:3".into(),
            level: NotifyLevel::Nothing,
        });
        assert_eq!(core.view().badge_count(), 1, "a thinwire mute is out");
        core.dispatch(Intent::SetUnreadBadge(false));
        assert!(!core.view().unread_badge());
        assert_eq!(core.view().badge_count(), 0, "off shows no badge");
        assert_eq!(core.view().unread_total(), 1, "the title keeps its count");
        core.dispatch(Intent::SetUnreadBadge(true));
        assert_eq!(core.view().badge_count(), 1);
    }

    /// The typing switch (#510): on, a draft of the open chat sends
    /// "typing". Off sends a stop at once, and later drafts send nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_typing_switch_turns_the_typing_state_off() {
        use crate::state::test_support::ready_with_chats;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        let draft = |text: &str| Intent::SetDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            text: text.into(),
            topic: None,
        };
        let mut typing = move || {
            let mut states = Vec::new();
            while let Ok(command) = sent.try_recv() {
                if let AdapterCommand::SetTyping {
                    conversation_id,
                    typing,
                    ..
                } = command
                {
                    states.push((conversation_id, typing));
                }
            }
            states
        };
        assert!(core.view().send_typing());
        core.dispatch(draft("H"));
        assert_eq!(typing(), [("telegram:1".to_string(), true)]);
        core.dispatch(Intent::SetSendTyping(false));
        assert!(!core.view().send_typing());
        assert_eq!(typing(), [("telegram:1".to_string(), false)]);
        core.dispatch(draft("Hi"));
        core.dispatch(draft(""));
        assert_eq!(typing(), []);
    }

    /// The first "@" in the draft of an open group asks the adapter for the
    /// people of the chat, one time.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_at_sign_in_a_group_draft_asks_the_adapter_for_the_members() {
        use crate::state::test_support::{ready_with_chats, telegram_chat};

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let mut group = telegram_chat(1, "Book club", 10);
        group.is_group = true;
        core.state.apply(AdapterEvent::ConversationUpsert {
            conversation: group,
        });
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        let draft = |text: &str| Intent::SetDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            text: text.into(),
            topic: None,
        };
        let mut asked = move || {
            let mut chats = Vec::new();
            while let Ok(command) = sent.try_recv() {
                if let AdapterCommand::LoadMembers {
                    conversation_id, ..
                } = command
                {
                    chats.push(conversation_id);
                }
            }
            chats
        };
        core.dispatch(draft("hi"));
        assert!(asked().is_empty(), "no @");
        core.dispatch(draft("hi @"));
        assert_eq!(asked(), ["telegram:1".to_string()]);
        core.dispatch(draft("hi @a"));
        assert!(asked().is_empty(), "one request for each chat");
    }

    /// The search field searches the text of messages (#514): no request
    /// goes out with the key press. A wake is armed for the end of the
    /// wait, and the pump after it sends one request with the last text.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_text_sends_one_request_after_the_text_stops() {
        use crate::state::test_support::ready_with_chats;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let mut asked = move || {
            let mut texts = Vec::new();
            while let Ok(command) = sent.try_recv() {
                if let AdapterCommand::SearchMessages { query, .. } = command {
                    texts.push(query.as_str().to_owned());
                }
            }
            texts
        };
        core.dispatch(Intent::SetSearch("te".into()));
        core.dispatch(Intent::SetSearch("tea".into()));
        // No pump here: a slow machine must not reach the end of the wait.
        assert!(asked().is_empty(), "a key press is not a request");
        assert!(
            core.search_wake.is_some(),
            "a wake is armed for the request"
        );
        let mut texts = Vec::new();
        pump_until(&mut core, |_| {
            texts.extend(asked());
            !texts.is_empty()
        })
        .await;
        assert_eq!(texts, ["tea".to_string()]);
        assert!(core.search_wake.is_none(), "no wake after the request");
        // A cleared field asks nothing more.
        core.dispatch(Intent::SetSearch("".into()));
        core.pump();
        assert!(core.search_wake.is_none());
        assert!(matches!(
            core.view().message_search(),
            crate::MessageSearchView::Off
        ));
    }

    /// PR #48 review (P1): a send named for chat A after a click on chat B
    /// sends nothing to B.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_send_for_another_chat_is_dropped() {
        use crate::state::test_support::ready_with_chats;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        core.dispatch(Intent::SetDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            text: "for Ada only".into(),
            topic: None,
        });
        core.dispatch(Intent::SelectConversation {
            id: "telegram:2".into(),
        });
        while sent.try_recv().is_ok() {}

        core.dispatch(Intent::SendDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            topic: None,
        });
        let mut commands = Vec::new();
        while let Ok(command) = sent.try_recv() {
            commands.push(command);
        }
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, AdapterCommand::SendText { .. })),
            "no send after the selection moved: {commands:?}"
        );

        // Back on chat 1, the same send goes to chat 1.
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        core.dispatch(Intent::SendDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            topic: None,
        });
        let mut sends = Vec::new();
        while let Ok(command) = sent.try_recv() {
            if let AdapterCommand::SendText {
                conversation_id, ..
            } = command
            {
                sends.push(conversation_id);
            }
        }
        assert_eq!(sends, vec!["telegram:1".to_owned()]);
    }

    /// Plan item 9 through the core: a click sends `ViewChat`, and nothing
    /// goes out after `Shutdown`.
    #[tokio::test(flavor = "multi_thread")]
    async fn view_chat_goes_out_on_selection_and_not_after_shutdown() {
        use crate::state::test_support::ready_with_chats;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        core.dispatch(Intent::SelectConversation {
            id: "telegram:2".into(),
        });
        let mut views = Vec::new();
        while let Ok(command) = sent.try_recv() {
            if let AdapterCommand::ViewChat {
                conversation_id, ..
            } = command
            {
                views.push(conversation_id);
            }
        }
        assert_eq!(views, vec![Some("telegram:2".to_owned())]);

        core.dispatch(Intent::Shutdown);
        while sent.try_recv().is_ok() {}
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        assert!(
            sent.try_recv().is_err(),
            "no ViewChat while the clients close"
        );
    }

    /// PR #81 review: a frontend that only waits on the change signal gets a
    /// wake at the send deadline, and `pump()` reports the expiry.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unanswered_send_wakes_the_core_and_unlocks_at_the_deadline() {
        use crate::sends::SEND_TIMEOUT;
        use crate::state::test_support::ready_with_chats;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        // No adapter answers: commands go to a probe, and no adapter event
        // comes in, so `pump()` reports only the expiry.
        let (probe, _sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (_quiet, events) = unbounded_channel();
        core.events = events;
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        core.dispatch(Intent::SetDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            text: "hello".into(),
            topic: None,
        });
        core.dispatch(Intent::SendDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            topic: None,
        });
        assert!(core.send_wake.is_some(), "a wake is armed for the deadline");
        assert!(
            !core.view().can_send(),
            "locked while the send is in flight"
        );
        assert!(!core.pump(), "nothing changed yet");

        // The deadline passes with no traffic at all.
        let mut signal = core.signal();
        signal.mark_seen();
        core.state.age_sends_for_test(SEND_TIMEOUT);
        core.arm_send_wake();
        let woke = tokio::time::timeout(WAIT, signal.changed()).await;
        assert_eq!(woke.ok(), Some(true), "the wake fired the change signal");
        assert!(core.pump(), "pump reports the expiry");
        assert!(core.view().can_send(), "the chat is unlocked");
        assert_eq!(core.view().pane.compose, "hello", "the text stays");
        assert!(core.send_wake.is_none(), "no send left, no wake");
    }

    /// Close while a message is sending. The send went to the host before
    /// the Shutdown commands, so each adapter reads it first and finishes it
    /// inside its own close limit. The text stays in the compose field until
    /// the answer, and an answer that comes after Shutdown still settles it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_send_in_flight_at_close_reaches_the_adapter_first_and_still_settles() {
        use crate::state::test_support::ready_with_chats;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        core.dispatch(Intent::SetDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            text: "hello".into(),
            topic: None,
        });
        core.dispatch(Intent::SendDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            topic: None,
        });
        assert!(core.sending());
        core.dispatch(Intent::Shutdown);

        let commands: Vec<AdapterCommand> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        let send_at = commands
            .iter()
            .position(|command| matches!(command, AdapterCommand::SendText { .. }))
            .expect("a SendText");
        let shutdown_at = commands
            .iter()
            .position(|command| matches!(command, AdapterCommand::Shutdown { .. }))
            .expect("a Shutdown");
        assert!(send_at < shutdown_at, "the send goes out before Shutdown");
        let AdapterCommand::SendText { request, .. } = commands[send_at] else {
            unreachable!("matched above");
        };
        assert!(core.sending(), "Shutdown does not drop the send");
        assert_eq!(core.view().pane.compose, "hello", "kept until the answer");

        events_tx.send(answer(true, request)).expect("queue");
        assert!(core.pump());
        assert_eq!(
            core.view().pane.compose,
            "",
            "the accept after Shutdown settles it"
        );
        assert!(core.view().error.is_none());
    }

    /// A thread with no subscriber of its own can rebuild the callsite cache
    /// and store "never" for every line. This subscriber is the global one
    /// the bare thread asks. `sometimes` keeps that rebuild from storing
    /// "never", and each event then asks the subscriber on the thread that
    /// logs. `always` would skip that check and leave the line enabled on
    /// every thread.
    ///
    /// Keep this copy in sync with the other `keep_callsite_interest` copies.
    fn keep_callsite_interest() {
        struct Fallback;

        impl tracing::Subscriber for Fallback {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }

            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }

            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

            fn event(&self, _: &tracing::Event<'_>) {}

            fn enter(&self, _: &tracing::span::Id) {}

            fn exit(&self, _: &tracing::span::Id) {}

            fn register_callsite(
                &self,
                _: &'static tracing::Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                tracing::subscriber::Interest::sometimes()
            }
        }

        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // Intentional. The first caller wins, and a later call fails.
            let _ = tracing::subscriber::set_global_default(Fallback);
        });
    }

    /// Log lines of this thread while the guard lives. Plain text, no ANSI.
    fn capture_logs() -> (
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
        keep_callsite_interest();
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = Buf(std::sync::Arc::clone(&bytes));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        fresh_interest();
        (bytes, guard)
    }

    /// Another test thread may register a callsite at the same time as the
    /// capture starts, and cache "no subscriber wants it". Read every
    /// callsite's interest again right before the step that logs.
    fn fresh_interest() {
        tracing::callsite::rebuild_interest_cache();
    }

    fn logged(bytes: &std::sync::Mutex<Vec<u8>>) -> String {
        String::from_utf8_lossy(
            &bytes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_owned()
    }

    /// #238: a send that fails or gets no answer while the app closes is
    /// logged with its protocol and chat id, never with its text.
    /// A chat id as the shutdown log lines show it (redacted, #238).
    fn shown(id: &str) -> String {
        thinwire_protocol::LogChatId(id).to_string()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_send_that_fails_or_is_abandoned_at_close_is_logged_without_its_text() {
        use crate::state::test_support::ready_with_chats;

        let (bytes, _guard) = capture_logs();
        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        let mut requests = Vec::new();
        for (chat, text) in [("telegram:1", "secret one"), ("telegram:2", "secret two")] {
            core.dispatch(Intent::SelectConversation { id: chat.into() });
            core.dispatch(Intent::SetDraft {
                protocol: ProtocolId::Telegram,
                conversation_id: chat.into(),
                text: text.into(),
                topic: None,
            });
            core.dispatch(Intent::SendDraft {
                protocol: ProtocolId::Telegram,
                conversation_id: chat.into(),
                topic: None,
            });
            let request = std::iter::from_fn(|| sent.try_recv().ok())
                .find_map(|command| match command {
                    AdapterCommand::SendText { request, .. } => Some(request),
                    _ => None,
                })
                .expect("a SendText");
            requests.push(request);
        }

        fresh_interest();
        core.dispatch(Intent::Shutdown);
        let at_close = logged(&bytes);
        assert!(
            at_close.contains("send in flight at close") && at_close.contains(&shown("telegram:1")),
            "{at_close}"
        );
        assert!(at_close.contains(&shown("telegram:2")), "{at_close}");

        // The adapter rejects the first one while it closes.
        events_tx
            .send(AdapterEvent::SendRejected {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:1".into(),
                request: requests[0],
            })
            .expect("queue");
        fresh_interest();
        core.pump();
        let failed = logged(&bytes);
        let line = failed
            .lines()
            .find(|line| line.contains("send failed while closing"))
            .unwrap_or_else(|| panic!("no failure line: {failed}"));
        assert!(
            line.contains("WARN") && line.contains(&shown("telegram:1")),
            "{line}"
        );

        // The second one never gets an answer: the exit names it.
        fresh_interest();
        core.log_unfinished_sends();
        let exit = logged(&bytes);
        let abandoned: Vec<&str> = exit
            .lines()
            .filter(|line| line.contains("send abandoned at exit"))
            .collect();
        assert_eq!(abandoned.len(), 1, "{exit}");
        assert!(
            abandoned[0].contains("WARN") && abandoned[0].contains(&shown("telegram:2")),
            "{exit}"
        );
        assert!(!exit.contains("secret"), "never the text: {exit}");
    }

    /// A Telegram send that TDLib took but the server did not confirm is
    /// named at exit too.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unconfirmed_telegram_send_is_logged_at_exit() {
        use crate::state::test_support::ready_with_chats;

        let (bytes, _guard) = capture_logs();
        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        core.dispatch(Intent::SetDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            text: "secret".into(),
            topic: None,
        });
        core.dispatch(Intent::SendDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            topic: None,
        });
        let request = std::iter::from_fn(|| sent.try_recv().ok())
            .find_map(|command| match command {
                AdapterCommand::SendText { request, .. } => Some(request),
                _ => None,
            })
            .expect("a SendText");
        events_tx.send(answer(true, request)).expect("queue");
        core.pump();
        assert!(core.sending(), "accepted, not yet confirmed");
        core.dispatch(Intent::Shutdown);
        fresh_interest();
        core.log_unfinished_sends();
        let exit = logged(&bytes);
        let line = exit
            .lines()
            .find(|line| line.contains("not confirmed by the server at exit"))
            .unwrap_or_else(|| panic!("no unconfirmed line: {exit}"));
        assert!(line.contains(&shown("telegram:1")), "{line}");
        assert!(!exit.contains("secret"), "never the text: {exit}");
    }

    #[test]
    fn a_captured_line_stays_when_another_thread_rebuilds_interest() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct StopOnDrop(Arc<AtomicBool>);
        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let rebuilds = Arc::new(AtomicUsize::new(0));
        let flag = Arc::clone(&stop);
        let rebuilds_in_hammer = Arc::clone(&rebuilds);
        let hammer = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                tracing::callsite::rebuild_interest_cache();
                rebuilds_in_hammer.fetch_add(1, Ordering::Release);
            }
        });
        let mut missed = 0;
        {
            let _stop_on_drop = StopOnDrop(Arc::clone(&stop));
            while rebuilds.load(Ordering::Acquire) == 0 {
                if hammer.is_finished() {
                    panic!("the hammer ended before it rebuilt interest");
                }
                std::thread::yield_now();
            }
            for _ in 0..16 {
                let (bytes, _guard) = capture_logs();
                fresh_interest();
                tracing::info!("send in flight at close");
                if !logged(&bytes).contains("send in flight at close") {
                    missed += 1;
                }
            }
        }
        hammer.join().expect("hammer");
        assert_eq!(missed, 0, "hidden lines: {missed}");
    }

    /// Sends "hello" through a core with no adapter answers. Returns the
    /// core, the adapter event sender, and the request id.
    fn core_with_unanswered_send() -> (Core, tokio::sync::mpsc::UnboundedSender<AdapterEvent>, u64)
    {
        use crate::state::test_support::ready_with_chats;

        let mut core = memory_core();
        core.state = ready_with_chats(&core.secrets);
        let (probe, mut sent) = unbounded_channel();
        core.commands = HostSender::for_test(probe);
        let (events_tx, events) = unbounded_channel();
        core.events = events;
        core.dispatch(Intent::SelectConversation {
            id: "telegram:1".into(),
        });
        core.dispatch(Intent::SetDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            text: "hello".into(),
            topic: None,
        });
        core.dispatch(Intent::SendDraft {
            protocol: ProtocolId::Telegram,
            conversation_id: "telegram:1".into(),
            topic: None,
        });
        let mut request = None;
        while let Ok(command) = sent.try_recv() {
            if let AdapterCommand::SendText { request: id, .. } = command {
                request = Some(id);
            }
        }
        (core, events_tx, request.expect("a SendText"))
    }

    fn answer(accepted: bool, request: u64) -> AdapterEvent {
        let protocol = ProtocolId::Telegram;
        let conversation_id = "telegram:1".to_owned();
        if accepted {
            AdapterEvent::SendAccepted {
                protocol,
                conversation_id,
                request,
            }
        } else {
            AdapterEvent::SendRejected {
                protocol,
                conversation_id,
                request,
            }
        }
    }

    /// PR #81 review: an accept queued before the deadline and pumped after
    /// it. `pump` expires first, then applies the accept as a late accept:
    /// the sent text still leaves the compose field.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_accept_queued_before_the_expiry_still_clears_the_text() {
        let (mut core, events_tx, request) = core_with_unanswered_send();
        events_tx.send(answer(true, request)).expect("queue");
        core.state.age_sends_for_test(crate::sends::SEND_TIMEOUT);
        assert!(core.pump());
        assert_eq!(core.view().pane.compose, "", "the sent text is cleared");
        assert!(core.view().error.is_none(), "no timeout error stays");
    }

    /// PR #81 review: a reject queued before the deadline and pumped after
    /// it changes nothing more than the expiry.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reject_queued_before_the_expiry_keeps_the_text() {
        let (mut core, events_tx, request) = core_with_unanswered_send();
        events_tx.send(answer(false, request)).expect("queue");
        core.state.age_sends_for_test(crate::sends::SEND_TIMEOUT);
        assert!(core.pump());
        assert_eq!(core.view().pane.compose, "hello", "the text stays");
        assert_eq!(
            core.view().error.as_ref().map(|error| error.why.as_str()),
            Some("Telegram did not answer in time.")
        );
        assert!(core.view().can_send());
    }

    /// #90 item 3: an accept queued in time is applied before the core
    /// forgets old timed-out sends. The frontend was busy until after the
    /// keep window, but the sent text still leaves the compose field.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_accept_queued_in_time_is_applied_before_the_prune() {
        let (mut core, events_tx, request) = core_with_unanswered_send();
        core.state.age_sends_for_test(crate::sends::SEND_TIMEOUT);
        assert!(core.pump(), "the send expired");
        assert_eq!(core.view().pane.compose, "hello");
        events_tx.send(answer(true, request)).expect("queue");
        core.state.age_sends_for_test(crate::sends::EXPIRED_KEEP);
        assert!(core.pump());
        assert_eq!(core.view().pane.compose, "", "the sent text is cleared");
    }

    /// An accept before the deadline settles the send the normal way. Its
    /// sent row ends the Telegram hold.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_accept_before_the_deadline_clears_the_text() {
        use thinwire_protocol::Delivery;

        let (mut core, events_tx, request) = core_with_unanswered_send();
        let row = |delivery| AdapterEvent::MessageReceived {
            message: ChatMessage {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:1".into(),
                id: "telegram:1:9".into(),
                body: "hello".into(),
                outbound: true,
                delivery,
                sent_at: unix_now(),
                arrival: Arrival::History,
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
                sender_id: None,
                mentions_me: false,
            },
        };
        events_tx.send(row(Delivery::Pending)).expect("queue");
        events_tx.send(answer(true, request)).expect("queue");
        assert!(core.pump());
        assert_eq!(core.view().pane.compose, "");
        assert!(core.view().error.is_none());
        events_tx.send(row(Delivery::Sent)).expect("queue");
        events_tx
            .send(AdapterEvent::Status {
                protocol: ProtocolId::Telegram,
                status: AdapterStatus::Ready,
                detail: "Message sent.".into(),
            })
            .expect("queue");
        assert!(core.pump());
        core.state.age_sends_for_test(crate::sends::SEND_TIMEOUT);
        assert!(!core.state.expire_sends(), "nothing left to expire");
    }

    /// An accepted Telegram send is no longer in the tracker, but its 30 s
    /// deadline still wakes a frontend that waits only on the change signal.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_accepted_telegram_send_wakes_at_its_deadline() {
        use crate::sends::SEND_TIMEOUT;
        use crate::state::SENDING_STATUS;

        let (mut core, events_tx, request) = core_with_unanswered_send();
        events_tx.send(answer(true, request)).expect("queue");
        events_tx
            .send(AdapterEvent::ChatListLoaded {
                protocol: ProtocolId::Telegram,
            })
            .expect("queue");
        events_tx
            .send(AdapterEvent::HistoryLoaded {
                protocol: ProtocolId::Telegram,
                conversation_id: "telegram:1".into(),
                store_cursor: None,
            })
            .expect("queue");
        assert!(core.pump());
        assert_eq!(core.state.status_line(), SENDING_STATUS);
        assert!(
            core.send_wake.is_some(),
            "a wake is armed for the accepted send"
        );

        let mut signal = core.signal();
        signal.mark_seen();
        core.state.age_sends_for_test(SEND_TIMEOUT);
        core.arm_send_wake();
        let woke = tokio::time::timeout(WAIT, signal.changed()).await;
        assert_eq!(woke.ok(), Some(true), "the wake fired the change signal");
        assert!(core.pump(), "pump reports the expiry");
        assert_ne!(core.state.status_line(), SENDING_STATUS);
        assert!(core.send_wake.is_none(), "no send left, no wake");
    }
}
