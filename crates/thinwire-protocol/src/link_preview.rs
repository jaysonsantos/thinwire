//! The preview card of a web link in a message.
//!
//! A protocol can send the card with the message: Telegram and WhatsApp do.
//! The app can also make one from the page of the link (`app::link_preview`).
//! `Debug` shows no address, no title, and no text.

use std::fmt;

use crate::media::MessagePhoto;

/// The most characters of a title that the card keeps.
pub const TITLE_MAX_CHARS: usize = 300;
/// The most characters of a description that the card keeps.
pub const DESCRIPTION_MAX_CHARS: usize = 600;

/// A preview card of a web link: an image, a title, a description, and the
/// site. A click on the card opens [`Self::url`]. The card shows the host of
/// that address, not [`Self::site_name`], so a page cannot name another site.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct LinkPreview {
    /// The address that a click opens.
    pub url: String,
    /// The name of the site that the page or the protocol gives. It can be
    /// empty.
    pub site_name: String,
    pub title: String,
    pub description: String,
    /// The picture of the page. A Telegram photo downloads as the photo of
    /// a message does. Other sources give the bytes.
    pub photo: Option<MessagePhoto>,
    /// The page is a video, a reel, or a short: the card draws a play mark
    /// over the picture.
    pub is_video: bool,
}

impl LinkPreview {
    /// A card with no title, no description, and no picture shows nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.title.trim().is_empty() && self.description.trim().is_empty() && self.photo.is_none()
    }

    /// The card with the title and the description cut to their limits and
    /// with no line breaks in the title.
    #[must_use]
    pub fn trimmed(mut self) -> Self {
        self.title = clip(&one_line(&self.title), TITLE_MAX_CHARS);
        self.description = clip(self.description.trim(), DESCRIPTION_MAX_CHARS);
        self.site_name = clip(&one_line(&self.site_name), TITLE_MAX_CHARS);
        self
    }
}

impl fmt::Debug for LinkPreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkPreview")
            .field("title", &!self.title.is_empty())
            .field("description", &!self.description.is_empty())
            .field("photo", &self.photo)
            .field("is_video", &self.is_video)
            .finish_non_exhaustive()
    }
}

/// White space, line breaks included, becomes one space.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first `max` characters of `text`, with "…" when it is longer.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_shows_no_address_title_or_text() {
        let preview = LinkPreview {
            url: "https://example.com/secret-path".into(),
            site_name: "Example".into(),
            title: "Private title".into(),
            description: "Private text".into(),
            photo: None,
            is_video: true,
        };
        let shown = format!("{preview:?}");
        for word in ["example", "secret", "Private", "Example"] {
            assert!(!shown.contains(word), "{shown}");
        }
    }

    #[test]
    fn trimmed_cuts_long_text_and_joins_lines() {
        let preview = LinkPreview {
            title: format!("A\n  title {}", "x".repeat(400)),
            description: "y".repeat(700),
            ..LinkPreview::default()
        }
        .trimmed();
        assert!(preview.title.starts_with("A title "));
        assert_eq!(preview.title.chars().count(), TITLE_MAX_CHARS);
        assert!(preview.title.ends_with('…'));
        assert_eq!(preview.description.chars().count(), DESCRIPTION_MAX_CHARS);
    }

    #[test]
    fn a_card_with_no_title_text_or_picture_is_empty() {
        assert!(LinkPreview::default().is_empty());
        let titled = LinkPreview {
            title: "T".into(),
            ..LinkPreview::default()
        };
        assert!(!titled.is_empty());
    }
}
