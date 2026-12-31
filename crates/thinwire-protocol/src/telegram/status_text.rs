//! Status text of the Telegram worker that the window can show.
//!
//! Plain words only: no library name and no error code. The code of each
//! failure goes to the log (`log_tdlib_error` in `tdlib.rs`).

#![cfg_attr(not(feature = "telegram-tdlib"), allow(dead_code))]

/// The chat list did not load.
pub const TELEGRAM_CHATS_NOT_LOADED: &str = "Could not load chats.";
/// The newest page of a chat did not load.
pub const TELEGRAM_MESSAGES_NOT_LOADED: &str = "Could not load messages.";
/// The read mark of a chat did not reach the server.
pub const TELEGRAM_NOT_MARKED_READ: &str = "Could not mark messages read.";

pub(super) const CONNECTING: &str = "Connecting to Telegram.";
pub(super) const OLDER_NOT_LOADED: &str = "Could not load older messages.";
pub(super) const MESSAGE_NOT_SENT: &str = "Telegram did not send the message.";
pub(super) const NOT_STARTED: &str = "Telegram could not start.";
/// The reason of each refused command in a build with no live client.
#[cfg_attr(feature = "telegram-tdlib", allow(dead_code))]
pub(super) const NO_CLIENT: &str = "this build has no Telegram client";

const MEDIA_NOT_SENT: &str = "Telegram did not send the photos or videos";

/// A failure that the window already shows in the error block or at the
/// message ("Not sent."). The status strip does not show it a second time.
#[must_use]
pub fn telegram_failure_shown_elsewhere(text: &str) -> bool {
    [MESSAGE_NOT_SENT, NOT_STARTED].contains(&text) || text.starts_with(MEDIA_NOT_SENT)
}

/// Longest reason of Telegram that the window shows.
const SHOWN_REASON_CHARS: usize = 120;

/// Why Telegram refused a send of photos or videos, for the user. The reason
/// that Telegram gives shows when it is short and has no file path.
pub(super) fn media_send_failure(reason: &str) -> String {
    let reason = reason.trim();
    let shown = !reason.is_empty()
        && reason.chars().count() <= SHOWN_REASON_CHARS
        && !reason.contains(['/', '\\']);
    if shown {
        format!("{MEDIA_NOT_SENT}: {reason}.")
    } else {
        format!("{MEDIA_NOT_SENT}.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_status_text_has_no_library_name_and_no_code() {
        for text in [
            TELEGRAM_CHATS_NOT_LOADED,
            TELEGRAM_MESSAGES_NOT_LOADED,
            TELEGRAM_NOT_MARKED_READ,
            CONNECTING,
            OLDER_NOT_LOADED,
            MESSAGE_NOT_SENT,
            NOT_STARTED,
            NO_CLIENT,
            &media_send_failure(""),
        ] {
            assert!(!text.to_ascii_lowercase().contains("tdlib"), "{text}");
            assert!(!text.chars().any(|c| c.is_ascii_digit()), "{text}");
        }
    }

    /// A new string of the worker follows the same rule: no literal names
    /// the library, and an error code goes only to the log or to a check.
    #[test]
    fn the_worker_puts_no_library_name_and_no_code_in_a_string() {
        let src = include_str!("tdlib.rs");
        let worker = &src[..src.find("#[cfg(test)]\nmod ").expect("tests")];
        for line in worker.lines().map(str::trim) {
            if line.starts_with("//") {
                continue;
            }
            if let Some((_, literal)) = line.split_once('"') {
                assert!(!literal.contains("TDLib"), "{line}");
            }
            if line.contains("error.code") {
                assert!(
                    [
                        "tracing::warn!(",
                        "auth_error_from_tdlib(",
                        "is_end_of_chat_list(",
                        "is_wrong_key_error(",
                    ]
                    .iter()
                    .any(|user| line.contains(user)),
                    "{line}"
                );
            }
        }
    }

    #[test]
    fn a_failure_with_its_own_notice_is_not_a_load_failure() {
        for text in [
            MESSAGE_NOT_SENT,
            NOT_STARTED,
            &media_send_failure(""),
            &media_send_failure("PHOTO_INVALID_DIMENSIONS"),
        ] {
            assert!(telegram_failure_shown_elsewhere(text), "{text}");
        }
        for text in [
            TELEGRAM_CHATS_NOT_LOADED,
            TELEGRAM_MESSAGES_NOT_LOADED,
            TELEGRAM_NOT_MARKED_READ,
        ] {
            assert!(!telegram_failure_shown_elsewhere(text), "{text}");
        }
    }

    /// The reason of a refused media send shows the text of Telegram, but
    /// never a file path.
    #[test]
    fn a_refused_media_send_names_its_reason_without_a_path() {
        assert_eq!(
            media_send_failure("PHOTO_INVALID_DIMENSIONS"),
            "Telegram did not send the photos or videos: PHOTO_INVALID_DIMENSIONS."
        );
        for hidden in [
            "",
            "File \"/Users/ada/cat.png\" is too big",
            &"x".repeat(200),
        ] {
            assert_eq!(
                media_send_failure(hidden),
                "Telegram did not send the photos or videos."
            );
        }
    }
}
