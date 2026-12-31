//! Slack official OAuth workspace app. Not a personal desktop clone.
//!
//! Default builds keep feature `slack-oauth` off and register the
//! [`SlackAdapter`] stub, which opens no network session. With the feature on,
//! the registry uses [`SlackInbox`] with the `slack-morphism` client
//! (`live.rs`): OAuth v2 install on a loopback redirect, Socket Mode events,
//! channel list, history, and send as the app. The inbox logic is compiled in
//! every build so default CI runs its tests against fakes.

mod api;
mod audio;
mod credentials;
#[cfg(test)]
mod fake;
mod install;
#[cfg(feature = "slack-oauth")]
mod live;
mod loopback;
#[cfg(feature = "slack-oauth")]
mod morphism;
mod secrets;
mod session;

use credentials::require_slack_client;

pub use api::{
    SlackApiError, SlackAppToken, SlackBotToken, SlackBrowser, SlackChannel, SlackChannelKind,
    SlackChannelPage, SlackCodeExchange, SlackEventSource, SlackEventStream, SlackHistoryPage,
    SlackInbound, SlackInstallGrant, SlackPost, SlackWebApi,
};
pub use credentials::{
    SlackApiOrigin, SlackApiSource, resolve_slack_app_token, resolve_slack_client,
};
pub use install::{
    SLACK_OAUTH_CALLBACK_PATH, SLACK_OAUTH_LOOPBACK_PORT, SlackCallbackError,
    SlackInstalledWorkspace, WORKSPACE_BOT_SCOPES, authorize_url, loopback_redirect_uri,
    new_oauth_state, parse_loopback_callback,
};
pub use loopback::SlackLoopback;
#[cfg(feature = "slack-oauth")]
pub use morphism::{oauth_v2_access_request, socket_mode_config, workspace_bot_token};
pub use secrets::{MemorySlackVault, SLACK_SECRET_SERVICE, SlackSecretKey, SlackSecretVault};
pub use session::{DEDUP_FRESH_SECS, SlackDeps, SlackInbox};

/// Adapter the host registers. Feature on: the live workspace-app inbox.
/// The vault is the core secret store, so an install survives a restart.
pub(crate) fn registry_adapter(
    vault: std::sync::Arc<dyn SlackSecretVault>,
) -> Box<dyn ProtocolAdapter> {
    registry_adapter_for(vault, 0)
}

pub(crate) fn registry_adapter_for(
    vault: std::sync::Arc<dyn SlackSecretVault>,
    slot: u8,
) -> Box<dyn ProtocolAdapter> {
    #[cfg(feature = "slack-oauth")]
    {
        match live::hyper_client() {
            Ok(client) => {
                return Box::new(
                    SlackInbox::new(SlackDeps::new(
                        live::MorphismWebApi::new(std::sync::Arc::clone(&client)),
                        live::MorphismSocket::new(client),
                        live::SystemBrowser,
                        vault,
                        SlackApiSource::from_build(),
                    ))
                    .for_slot(slot),
                );
            }
            Err(error) => tracing::warn!(%error, "slack https client did not start"),
        }
    }
    #[cfg(not(feature = "slack-oauth"))]
    {
        let _ = (vault, slot);
    }
    Box::new(SlackAdapter)
}

/// Conversation ids are `slack:<channel id>`. Message ids add `:<ts>`.
pub const SLACK_CONVERSATION_PREFIX: &str = "slack:";

use super::adapter::{
    AdapterCommand, AdapterError, AdapterStatus, ChatMessage, Conversation, Delivery, EventTx,
    ProtocolAdapter, ProtocolCapabilities, ProtocolId, SupportClass, emit_conversation,
    emit_message, emit_status,
};

#[cfg(feature = "slack-oauth")]
const CAPABILITY_DETAIL: &str = "Official Slack OAuth / workspace app (slack-morphism). Supported goal. Not a personal desktop clone. OAuth types compiled. No live install. No token in the repo.";

#[cfg(not(feature = "slack-oauth"))]
const CAPABILITY_DETAIL: &str = "Official Slack OAuth / workspace app (slack-morphism). Supported goal. Not a personal desktop clone. Feature slack-oauth is off. No token in the repo.";

const CAPABILITIES: ProtocolCapabilities = ProtocolCapabilities {
    id: ProtocolId::Slack,
    support: SupportClass::Supported,
    short_label: "Supported · official workspace app",
    detail: CAPABILITY_DETAIL,
    official_api: true,
    allows_user_account_automation: false,
    sends_text: true,
    pages_history: true,
    sends_media: false,
    message_actions: crate::MessageActions::NONE,
    typing: false,
    mentions: false,
    finds_mentions: true,
    message_search: false,
    mark_read: true,
    calls: false,
    adapter_call_sound: false,
    voice_calls_only: false,
};

/// Official Slack path. Workspace install UI is out of scope for this spike.
#[derive(Debug)]
pub struct SlackAdapter;

impl SlackAdapter {
    #[must_use]
    pub const fn capabilities() -> ProtocolCapabilities {
        CAPABILITIES
    }

    /// True when `slack-oauth` compiled the `slack-morphism` types.
    #[must_use]
    pub const fn slack_oauth_compiled() -> bool {
        cfg!(feature = "slack-oauth")
    }

    /// Authorize URL for a workspace install. Does not include the client secret
    /// and does not contact Slack.
    pub fn install_url(
        vault: &dyn SlackSecretVault,
        source: &SlackApiSource,
        state: &str,
    ) -> Result<String, AdapterError> {
        let (client_id, secret) = require_slack_client(vault, source)?;
        drop(secret);
        Ok(authorize_url(&client_id, state))
    }

    fn seed_placeholders(&self, events: &EventTx) {
        emit_status(
            events,
            ProtocolId::Slack,
            AdapterStatus::Stubbed,
            CAPABILITIES.detail,
        );
        emit_conversation(
            events,
            Conversation {
                protocol: ProtocolId::Slack,
                id: "slack:example-channel".into(),
                title: "#general".into(),
                participant: "workspace".into(),
                preview: "OAuth workspace stub — not connected.".into(),
                unread: 1,
                order: 0,
                last_at: 0,
                is_group: false,
                writable: false,
                placeholder: true,
                muted: false,
                has_topics: false,
                avatar: Default::default(),
                mentions_notify: false,
            },
        );
        emit_message(
            events,
            ChatMessage {
                protocol: ProtocolId::Slack,
                conversation_id: "slack:example-channel".into(),
                id: "slack:example-channel:1".into(),
                body: "Slack is a supported OAuth / workspace-app goal. This pane is placeholder data; no workspace token is stored.".into(),
                outbound: false,
                delivery: Delivery::Sent,
                sent_at: 0,
                arrival: crate::Arrival::History,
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
        );
    }
}

impl ProtocolAdapter for SlackAdapter {
    fn id(&self) -> ProtocolId {
        ProtocolId::Slack
    }

    fn capabilities(&self) -> ProtocolCapabilities {
        CAPABILITIES
    }

    fn start(&mut self, events: EventTx) {
        tracing::info!(
            compiled = Self::slack_oauth_compiled(),
            "slack adapter start (workspace oauth stub)"
        );
        self.seed_placeholders(&events);
    }

    fn handle(&mut self, command: AdapterCommand, events: &EventTx) -> Result<(), AdapterError> {
        match command {
            AdapterCommand::Connect {
                protocol: ProtocolId::Slack,
            }
            | AdapterCommand::Disconnect {
                protocol: ProtocolId::Slack,
            }
            | AdapterCommand::Unlink {
                protocol: ProtocolId::Slack,
            } => {
                emit_status(
                    events,
                    ProtocolId::Slack,
                    AdapterStatus::Stubbed,
                    CAPABILITIES.detail,
                );
                Ok(())
            }
            _ => Err(AdapterError::Unavailable {
                protocol: ProtocolId::Slack,
                reason: "command is not handled by the Slack stub",
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_flag_matches_this_build_and_stays_a_workspace_app() {
        assert_eq!(
            SlackAdapter::slack_oauth_compiled(),
            cfg!(feature = "slack-oauth")
        );
        let detail = SlackAdapter::capabilities().detail;
        assert!(detail.contains("workspace app"));
        assert!(detail.contains("slack-morphism"));
        assert!(detail.contains("Not a personal desktop clone"));
        assert!(!detail.to_ascii_lowercase().contains("reliable"));
        assert!(!SlackAdapter::capabilities().allows_user_account_automation);
    }

    #[test]
    fn install_url_omits_client_secret() {
        let vault = MemorySlackVault::new();
        vault.set_secret(SlackSecretKey::ClientId, "client-id-test");
        vault.set_secret(SlackSecretKey::ClientSecret, "client-secret-test");
        let url =
            SlackAdapter::install_url(&vault, &SlackApiSource::empty(), "state-test").expect("url");
        assert!(url.contains("client_id=client-id-test"));
        assert!(!url.contains("client-secret-test"));
        let missing = SlackAdapter::install_url(
            &MemorySlackVault::new(),
            &SlackApiSource::empty(),
            "state-test",
        );
        assert!(missing.is_err());
        let shown = missing.expect_err("missing").to_string();
        assert!(shown.contains("SLACK_CLIENT_ID"));
        assert!(!shown.contains("client-secret"));
    }

    #[test]
    fn default_ci_does_not_enable_slack_oauth() {
        let sources = [
            include_str!("../../Cargo.toml"),
            include_str!("../../../thinwire/Cargo.toml"),
            include_str!("../../../../.github/workflows/ci.yml"),
            include_str!("../../../../.github/workflows/os-zips.yml"),
            include_str!("../../../../scripts/test.sh"),
            include_str!("../../../../scripts/lint.sh"),
        ];
        for src in sources {
            assert!(
                !src.contains("--features slack-oauth"),
                "default scripts must not enable slack-oauth"
            );
            assert!(!src.contains("SLACK_CLIENT_ID"));
            assert!(!src.contains("SLACK_CLIENT_SECRET"));
            assert!(!src.contains("SLACK_APP_TOKEN"));
        }
        let protocol = include_str!("../../Cargo.toml");
        assert!(protocol.contains("slack-oauth = ["));
        // Socket Mode only: no inbound HTTP server (`axum`) for Slack events.
        assert!(!protocol.contains("slack-morphism/axum"));
        let agents = include_str!("../../../../AGENTS.md");
        assert!(agents.contains("`hyper` on from 2026-09-24"));
        assert!(agents.contains("`axum` off"));
        assert!(!agents.contains("`hyper` off"));
        assert!(protocol.contains("default = []"));
        // The library logs the one-time Socket Mode URL; the binary turns it off.
        assert!(include_str!("../../../thinwire/src/main.rs").contains("slack_morphism=off"));
    }

    #[test]
    fn commands_and_ui_do_not_carry_slack_secrets() {
        let adapter = include_str!("../adapter.rs");
        assert!(!adapter.contains("client_secret"));
        assert!(!adapter.contains("bot_token"));
        assert!(!adapter.contains("SlackAuth"));
        let auth = include_str!("../../../thinwire/src/app/auth.rs");
        let ui = include_str!("../../../thinwire/src/app/ui.rs");
        assert!(!auth.contains("Slack"));
        assert!(!auth.contains("SLACK_"));
        assert!(!ui.contains("SLACK_CLIENT"));
        assert!(!ui.contains("oauth/v2"));
        assert!(ui.contains("not ready"));
    }
}
