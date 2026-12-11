//! A small, tolerant reader of the `<meta>` tags and the `<title>` of a web
//! page: Open Graph (`og:*`), Twitter cards (`twitter:*`), and the plain
//! description. It reads the page as text and builds no tree.

/// What the head of a page says about the page. Each value is the first
/// that the page gives, with its HTML entities decoded.
#[derive(Default, PartialEq, Eq)]
pub(super) struct PageMeta {
    pub title: String,
    pub description: String,
    pub site_name: String,
    /// The address of the picture, maybe relative to the page.
    pub image: Option<String>,
    pub image_width: Option<u32>,
    pub image_height: Option<u32>,
    /// `og:type`, in lower case.
    pub kind: String,
    /// The page names a video player or a video file.
    pub has_video: bool,
}

impl std::fmt::Debug for PageMeta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageMeta")
            .field("title", &!self.title.is_empty())
            .field("image", &self.image.is_some())
            .field("has_video", &self.has_video)
            .finish_non_exhaustive()
    }
}

impl PageMeta {
    /// The page is a video: its `og:type` is `video.*`, or it names a
    /// player.
    pub(super) fn is_video(&self) -> bool {
        self.kind.starts_with("video") || self.has_video
    }
}

/// Reads the tags of `html`. A page with no tags gives an empty value.
pub(super) fn parse(html: &str) -> PageMeta {
    let mut meta = PageMeta::default();
    let mut description = String::new();
    let mut twitter = Twitter::default();
    let lower = html.to_ascii_lowercase();
    let mut at = 0usize;
    while let Some(found) = lower[at..].find("<meta") {
        let start = at + found + "<meta".len();
        let Some(end) = tag_end(html, start) else {
            break;
        };
        let attributes = attributes(&html[start..end]);
        at = end;
        let key = attributes
            .iter()
            .find(|(name, _)| name == "property" || name == "name" || name == "itemprop")
            .map(|(_, value)| value.trim().to_ascii_lowercase());
        let content = attributes
            .iter()
            .find(|(name, _)| name == "content")
            .map(|(_, value)| decode_entities(value.trim()));
        let (Some(key), Some(content)) = (key, content) else {
            continue;
        };
        if content.is_empty() {
            continue;
        }
        match key.as_str() {
            "og:title" => first(&mut meta.title, content),
            "og:description" => first(&mut meta.description, content),
            "og:site_name" => first(&mut meta.site_name, content),
            "og:image" | "og:image:url" | "og:image:secure_url" => {
                if meta.image.is_none() {
                    meta.image = Some(content);
                }
            }
            "og:image:width" => {
                meta.image_width = meta.image_width.or_else(|| content.parse().ok());
            }
            "og:image:height" => {
                meta.image_height = meta.image_height.or_else(|| content.parse().ok());
            }
            "og:type" => first(&mut meta.kind, content.to_ascii_lowercase()),
            "og:video" | "og:video:url" | "og:video:secure_url" => meta.has_video = true,
            "twitter:title" => first(&mut twitter.title, content),
            "twitter:description" => first(&mut twitter.description, content),
            "twitter:image" | "twitter:image:src" => {
                if twitter.image.is_none() {
                    twitter.image = Some(content);
                }
            }
            "twitter:card" => {
                if content.eq_ignore_ascii_case("player") {
                    meta.has_video = true;
                }
            }
            "description" => first(&mut description, content),
            _ => {}
        }
    }
    first(&mut meta.title, twitter.title);
    if meta.title.is_empty() {
        meta.title = title_tag(html, &lower);
    }
    first(&mut meta.description, twitter.description);
    first(&mut meta.description, description);
    if meta.image.is_none() {
        meta.image = twitter.image;
    }
    meta
}

#[derive(Default)]
struct Twitter {
    title: String,
    description: String,
    image: Option<String>,
}

fn first(slot: &mut String, value: String) {
    if slot.is_empty() {
        *slot = value;
    }
}

/// The text of the first `<title>` element.
fn title_tag(html: &str, lower: &str) -> String {
    let Some(open) = lower.find("<title") else {
        return String::new();
    };
    let Some(start) = tag_end(html, open + "<title".len()).map(|end| end + 1) else {
        return String::new();
    };
    let Some(length) = lower.get(start..).and_then(|rest| rest.find("</title")) else {
        return String::new();
    };
    decode_entities(html[start..start + length].trim())
}

/// The index of the `>` that ends the tag that starts before `from`. A `>`
/// inside quotes does not end it.
fn tag_end(html: &str, from: usize) -> Option<usize> {
    let mut quote = None;
    for (offset, byte) in html.as_bytes().get(from..)?.iter().enumerate() {
        match (quote, *byte) {
            (None, b'"' | b'\'') => quote = Some(*byte),
            (Some(open), close) if open == close => quote = None,
            (None, b'>') => return Some(from + offset),
            _ => {}
        }
    }
    None
}

/// The attributes of a tag: lower-case names, raw values.
fn attributes(tag: &str) -> Vec<(String, String)> {
    let bytes = tag.as_bytes();
    let mut found = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        while at < bytes.len() && (bytes[at].is_ascii_whitespace() || bytes[at] == b'/') {
            at += 1;
        }
        let name_start = at;
        while at < bytes.len()
            && !bytes[at].is_ascii_whitespace()
            && bytes[at] != b'='
            && bytes[at] != b'/'
        {
            at += 1;
        }
        if name_start == at {
            at += 1;
            continue;
        }
        let name = tag[name_start..at].to_ascii_lowercase();
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if bytes.get(at) != Some(&b'=') {
            found.push((name, String::new()));
            continue;
        }
        at += 1;
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        let value = match bytes.get(at) {
            Some(&quote @ (b'"' | b'\'')) => {
                let start = at + 1;
                let end = tag[start..]
                    .find(quote as char)
                    .map_or(tag.len(), |n| start + n);
                at = (end + 1).min(tag.len());
                &tag[start..end]
            }
            _ => {
                let start = at;
                while at < bytes.len() && !bytes[at].is_ascii_whitespace() {
                    at += 1;
                }
                &tag[start..at]
            }
        };
        found.push((name, value.to_owned()));
    }
    found
}

/// Decodes the named entities that pages use in tags, and each numeric
/// entity. An entity that it does not know stays as it is.
pub(super) fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(semi) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ => numeric(entity),
        };
        if let Some(character) = decoded {
            out.push(character);
            rest = &rest[semi + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

fn numeric(entity: &str) -> Option<char> {
    let digits = entity.strip_prefix('#')?;
    let value = if let Some(hex) = digits.strip_prefix(['x', 'X']) {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        digits.parse().ok()?
    };
    char::from_u32(value).filter(|character| *character != '\0')
}

#[cfg(test)]
mod tests {
    use super::*;

    const FACEBOOK_REEL: &str = include_str!("fixtures/facebook_reel.html");
    const GITHUB_REPO: &str = include_str!("fixtures/github_repo.html");

    #[test]
    fn a_facebook_reel_gives_its_title_picture_and_video_kind() {
        let meta = parse(FACEBOOK_REEL);
        assert_eq!(
            meta.title,
            "1,1\u{a0}Mio.\u{a0}Aufrufe · 34.527\u{a0}Reaktionen | visita al médico 🤣🤣 #comico | Los Chistes del Abuelo"
        );
        assert_eq!(meta.description, "visita al médico 🤣🤣 #comico");
        assert_eq!(meta.kind, "video.other");
        assert!(meta.is_video());
        let image = meta.image.expect("image");
        assert!(image.starts_with("https://scontent-ber1-1.xx.fbcdn.net/v/t15.5256-10/"));
        // `&amp;` in the address is one `&`.
        assert!(image.contains("&_nc_cat=108&ccb=1-7"), "{image}");
        assert!(!image.contains("&amp;"));
    }

    #[test]
    fn a_github_page_gives_the_site_and_the_picture_size() {
        let meta = parse(GITHUB_REPO);
        assert_eq!(meta.site_name, "GitHub");
        assert_eq!(
            meta.title,
            "GitHub - rust-lang/rust: Empowering everyone to build reliable and efficient software."
        );
        assert_eq!(meta.image_width, Some(1200));
        assert_eq!(meta.image_height, Some(600));
        assert!(!meta.is_video());
    }

    #[test]
    fn twitter_tags_and_the_title_element_fill_the_gaps() {
        let html = r#"<html><head><title>Plain &amp; simple</title>
            <meta name="twitter:card" content="player">
            <meta name='twitter:image' content='/pic.png'>
            <meta name=description content="Short text"></head></html>"#;
        let meta = parse(html);
        assert_eq!(meta.title, "Plain & simple");
        assert_eq!(meta.description, "Short text");
        assert_eq!(meta.image.as_deref(), Some("/pic.png"));
        assert!(meta.is_video());
    }

    #[test]
    fn a_greater_than_sign_in_quotes_does_not_end_the_tag() {
        let meta = parse(
            r#"<meta property="og:title" content="a > b"><meta property="og:type" content="article">"#,
        );
        assert_eq!(meta.title, "a > b");
        assert_eq!(meta.kind, "article");
    }

    #[test]
    fn entities_decode_and_unknown_ones_stay() {
        assert_eq!(
            decode_entities("a &amp; b &#x1f923; &#233; &bogus; &"),
            "a & b 🤣 é &bogus; &"
        );
        assert_eq!(decode_entities("&#0;"), "&#0;");
    }

    #[test]
    fn debug_shows_no_page_text() {
        let meta = parse(FACEBOOK_REEL);
        let shown = format!("{meta:?}");
        assert!(
            !shown.contains("Abuelo") && !shown.contains("fbcdn"),
            "{shown}"
        );
    }
}
