//! Sites that need more than the Open Graph tags of their page.
//!
//! - YouTube, Vimeo, and TikTok: the page is a large script app, so the app
//!   asks their oEmbed endpoint, which gives the title, the author, and the
//!   thumbnail as JSON.
//! - Facebook and Instagram: a share link (`/share/r/…`, `/share/v/…`) gives
//!   a login page or an error to a browser. To the crawler user agent of
//!   Facebook it redirects to the reel and gives its Open Graph tags.
//!
//! Each other address gets its page with a plain user agent.

use url::Url;

/// The user agent for a normal page.
pub(super) const PAGE_AGENT: &str = "Mozilla/5.0 (compatible; Thinwire link preview)";
/// The user agent to which Facebook and Instagram give their tags.
pub(super) const META_CRAWLER_AGENT: &str =
    "facebookexternalhit/1.1 (+http://www.facebook.com/externalhit_uatext.php)";

/// How the app gets the card of one address.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Plan {
    /// Read the tags of the page with this user agent.
    Page { agent: &'static str },
    /// Ask this oEmbed endpoint. The JSON names the thumbnail.
    OEmbed { endpoint: String },
}

/// The plan for `url`.
pub(super) fn plan(url: &Url) -> Plan {
    let host = host(url);
    let encoded: String = url::form_urlencoded::byte_serialize(url.as_str().as_bytes()).collect();
    if is_youtube(&host) {
        return Plan::OEmbed {
            endpoint: format!("https://www.youtube.com/oembed?url={encoded}&format=json"),
        };
    }
    if host == "vimeo.com" || host == "player.vimeo.com" {
        return Plan::OEmbed {
            endpoint: format!("https://vimeo.com/api/oembed.json?url={encoded}"),
        };
    }
    if host == "tiktok.com" || host.ends_with(".tiktok.com") {
        return Plan::OEmbed {
            endpoint: format!("https://www.tiktok.com/oembed?url={encoded}"),
        };
    }
    if is_meta(&host) {
        return Plan::Page {
            agent: META_CRAWLER_AGENT,
        };
    }
    Plan::Page { agent: PAGE_AGENT }
}

/// The address names a video, a reel, or a short, before any fetch.
pub(super) fn is_video_url(url: &Url) -> bool {
    let host = host(url);
    let path = url.path().to_ascii_lowercase();
    if host == "fb.watch" || host == "youtu.be" {
        return true;
    }
    if is_youtube(&host)
        && (path == "/watch" || path.starts_with("/shorts/") || path.starts_with("/live/"))
    {
        return true;
    }
    const VIDEO_PARTS: [&str; 5] = ["/reel/", "/reels/", "/videos/", "/share/r/", "/share/v/"];
    (is_meta(&host) || host.ends_with("tiktok.com"))
        && (VIDEO_PARTS.iter().any(|part| path.contains(part)) || path.contains("/video/"))
}

/// The host of `url` in lower case, with no `www.` or `m.`.
fn host(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    for prefix in ["www.", "m.", "mobile.", "web."] {
        if let Some(rest) = host.strip_prefix(prefix) {
            return rest.to_owned();
        }
    }
    host
}

fn is_youtube(host: &str) -> bool {
    matches!(
        host,
        "youtube.com" | "youtu.be" | "music.youtube.com" | "youtube-nocookie.com"
    )
}

fn is_meta(host: &str) -> bool {
    matches!(
        host,
        "facebook.com" | "fb.com" | "fb.watch" | "instagram.com" | "instagr.am"
    )
}

/// The fields of an oEmbed answer that a card uses.
#[derive(serde::Deserialize, Default)]
pub(super) struct OEmbed {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub author_name: String,
    #[serde(default)]
    pub provider_name: String,
    /// The picture. Its size comes from the decoded image.
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: String,
}

/// Reads an oEmbed answer. `None` when it is not JSON.
pub(super) fn oembed(json: &str) -> Option<OEmbed> {
    serde_json::from_str(json).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).expect("url")
    }

    #[test]
    fn video_sites_use_their_oembed_endpoint() {
        let Plan::OEmbed { endpoint } = plan(&url("https://youtu.be/dQw4w9WgXcQ")) else {
            panic!("youtube");
        };
        assert_eq!(
            endpoint,
            "https://www.youtube.com/oembed?url=https%3A%2F%2Fyoutu.be%2FdQw4w9WgXcQ&format=json"
        );
        assert!(matches!(
            plan(&url("https://www.youtube.com/shorts/abc")),
            Plan::OEmbed { .. }
        ));
        assert!(matches!(
            plan(&url("https://vimeo.com/76979871")),
            Plan::OEmbed { .. }
        ));
        assert!(matches!(
            plan(&url("https://www.tiktok.com/@a/video/1")),
            Plan::OEmbed { .. }
        ));
    }

    #[test]
    fn facebook_and_instagram_get_the_crawler_agent() {
        for link in [
            "https://www.facebook.com/share/r/1FQTZzns4k/",
            "https://fb.watch/abc/",
            "https://www.instagram.com/reel/abc/",
        ] {
            assert_eq!(
                plan(&url(link)),
                Plan::Page {
                    agent: META_CRAWLER_AGENT
                },
                "{link}"
            );
        }
        assert_eq!(
            plan(&url("https://example.com/")),
            Plan::Page { agent: PAGE_AGENT }
        );
        // A host that only ends with the name is another site.
        assert_eq!(
            plan(&url("https://notfacebook.com/")),
            Plan::Page { agent: PAGE_AGENT }
        );
    }

    #[test]
    fn reels_shorts_and_watch_pages_are_videos() {
        for link in [
            "https://www.facebook.com/share/r/1FQTZzns4k/",
            "https://www.facebook.com/share/v/1abc/",
            "https://www.facebook.com/reel/1807948820545370/",
            "https://www.facebook.com/page/videos/123/",
            "https://fb.watch/abc/",
            "https://www.instagram.com/reels/abc/",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://m.youtube.com/shorts/abc",
            "https://youtu.be/abc",
            "https://www.tiktok.com/@a/video/1",
        ] {
            assert!(is_video_url(&url(link)), "{link}");
        }
        for link in [
            "https://www.facebook.com/somepage",
            "https://www.youtube.com/@channel",
            "https://example.com/reel/1",
        ] {
            assert!(!is_video_url(&url(link)), "{link}");
        }
    }

    #[test]
    fn a_youtube_oembed_answer_gives_the_title_and_the_thumbnail() {
        let answer = oembed(include_str!("fixtures/youtube_oembed.json")).expect("json");
        assert_eq!(
            answer.title,
            "Rick Astley - Never Gonna Give You Up (Official Video) (4K Remaster)"
        );
        assert_eq!(answer.author_name, "Rick Astley");
        assert_eq!(answer.provider_name, "YouTube");
        assert_eq!(
            answer.thumbnail_url.as_deref(),
            Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg")
        );
        assert_eq!(answer.kind, "video");
    }

    #[test]
    fn an_answer_that_is_not_json_gives_none() {
        assert!(oembed("<html>").is_none());
        let bare = oembed(r#"{"type":"rich"}"#).expect("json");
        assert!(bare.title.is_empty() && bare.thumbnail_url.is_none());
    }
}
