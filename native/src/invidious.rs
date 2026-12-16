//! Minimal Invidious API client (search + channel videos) as an
//! alternative to yt-dlp extraction. Enabled per-user in Settings with a
//! self-chosen instance; disabled by default — instances are public
//! infrastructure and query them only when the user opts in.

use crate::model::Video;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use url::Url;

/// Validate/normalise a user-entered instance (host or full https URL).
/// Returns the base URL (no trailing slash) or an error.
pub fn normalize_instance(input: &str) -> Result<String> {
    let input = input.trim().trim_end_matches('/');
    if input.is_empty() {
        bail!("Invidious instance is empty");
    }
    if input.chars().any(char::is_whitespace) {
        bail!("Invidious instance contains whitespace");
    }
    let with_scheme = if input.starts_with("https://") {
        input.to_owned()
    } else if input.starts_with("http://") {
        bail!("Invidious instance must use https");
    } else {
        format!("https://{input}")
    };
    let parsed = Url::parse(&with_scheme).context("invalid Invidious instance URL")?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none_or(|h| h.is_empty())
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        bail!("Invidious instance must be an https host without credentials");
    }
    Ok(parsed.to_string().trim_end_matches('/').to_owned())
}

fn fields() -> &'static str {
    "videoId,title,author,authorId,lengthSeconds,viewCount,published,publishedText"
}

fn get_json(url: &str) -> Result<Value> {
    let bytes = crate::ytdlp::http_get(url, 30, 4_194_304)
        .with_context(|| format!("Invidious request failed: {url}"))?;
    serde_json::from_slice(&bytes).context("Invidious returned invalid JSON")
}

fn entry_to_video(entry: &Value) -> Option<Video> {
    let id = entry.get("videoId")?.as_str()?.trim().to_owned();
    let title = entry.get("title")?.as_str()?.trim().to_owned();
    if !crate::ytdlp::is_valid_video_id(&id) || title.is_empty() {
        return None;
    }
    Some(Video {
        id: id.clone(),
        title,
        url: format!("https://www.youtube.com/watch?v={id}"),
        uploader: entry
            .get("author")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        duration: entry.get("lengthSeconds").and_then(Value::as_f64),
        thumbnail: Some(crate::model::canonical_thumbnail_url(&id)),
        channel_id: entry
            .get("authorId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        view_count: entry.get("viewCount").and_then(Value::as_u64),
        timestamp: entry.get("published").and_then(Value::as_i64),
        ..Video::default()
    })
}

pub fn parse_search_response(value: &Value) -> Vec<Video> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(entry_to_video).collect())
        .unwrap_or_default()
}

pub fn parse_channel_response(value: &Value) -> Vec<Video> {
    value
        .get("videos")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(entry_to_video).collect())
        .unwrap_or_default()
}

pub fn search(instance: &str, query: &str, limit: usize) -> Result<Vec<Video>> {
    let base = normalize_instance(instance)?;
    let query = query.trim();
    if query.is_empty() {
        bail!("Enter a search term first");
    }
    let url = format!(
        "{base}/api/v1/search?q={}&type=video&page=1&fields={}",
        urlencoding(query),
        fields()
    );
    let value = get_json(&url)?;
    let mut videos = parse_search_response(&value);
    videos.truncate(limit.clamp(1, 50));
    Ok(videos)
}

/// Default region for category trending (ISO country code).
pub const DEFAULT_REGION: &str = "US";

fn category_url(base: &str, kind: &str, region: &str) -> String {
    format!(
        "{base}/api/v1/trending?type={kind}&region={region}&fields={}",
        fields()
    )
}

fn category(instance: &str, kind: &str, limit: usize) -> Result<Vec<Video>> {
    let base = normalize_instance(instance)?;
    let url = category_url(&base, kind, DEFAULT_REGION);
    let value = get_json(&url)?;
    let mut videos = parse_search_response(&value);
    videos.truncate(limit.clamp(1, 50));
    Ok(videos)
}

/// Trending music videos (`type=music&region=US`).
pub fn music(instance: &str, limit: usize) -> Result<Vec<Video>> {
    category(instance, "music", limit)
}

/// Trending gaming videos (`type=gaming&region=US`).
pub fn gaming(instance: &str, limit: usize) -> Result<Vec<Video>> {
    category(instance, "gaming", limit)
}

/// Trending movie videos (`type=movies&region=US`).
pub fn movies(instance: &str, limit: usize) -> Result<Vec<Video>> {
    category(instance, "movies", limit)
}

pub fn channel_videos(instance: &str, channel_id: &str, limit: usize) -> Result<Vec<Video>> {
    if !crate::ytdlp::is_valid_channel_id(channel_id) {
        bail!("Invalid channel ID");
    }
    let base = normalize_instance(instance)?;
    let url = format!(
        "{base}/api/v1/channels/{channel_id}/videos?fields=videos&sort_by=newest",
        channel_id = channel_id
    );
    let value = get_json(&url)?;
    let mut videos = parse_channel_response(&value);
    videos.truncate(limit.clamp(1, 50));
    Ok(videos)
}

/// Minimal percent-encoding for query values (unreserved kept, rest %XX).
fn urlencoding(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        category_url, normalize_instance, parse_channel_response, parse_search_response,
        DEFAULT_REGION,
    };

    #[test]
    fn category_urls_use_kind_and_us_region() {
        assert_eq!(DEFAULT_REGION, "US");
        for kind in ["music", "gaming", "movies"] {
            let url = category_url("https://inv.example.org", kind, DEFAULT_REGION);
            assert!(
                url.starts_with(&format!(
                    "https://inv.example.org/api/v1/trending?type={kind}&region=US&"
                )),
                "{url}"
            );
        }
    }

    #[test]
    fn instance_normalisation() {
        assert_eq!(
            normalize_instance("inv.nadeko.net").unwrap(),
            "https://inv.nadeko.net"
        );
        assert_eq!(
            normalize_instance("https://inv.nadeko.net/").unwrap(),
            "https://inv.nadeko.net"
        );
        assert!(normalize_instance("http://inv.nadeko.net").is_err());
        assert!(normalize_instance("https://user@inv.nadeko.net").is_err());
        assert!(normalize_instance("").is_err());
        assert!(normalize_instance("bad host").is_err());
    }

    #[test]
    fn parses_search_and_channel_fixtures() {
        let entry = r#"{"videoId":"dQw4w9WgXcQ","title":"Song","author":"Chan","authorId":"UCtest1234567890","lengthSeconds":212,"viewCount":1234,"published":1700000000}"#;
        let search: serde_json::Value = serde_json::from_str(&format!(
            "[{entry}, {{\"videoId\":\"bad/id\",\"title\":\"x\"}}]"
        ))
        .unwrap();
        let videos = parse_search_response(&search);
        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].view_count, Some(1234));
        assert_eq!(videos[0].timestamp, Some(1_700_000_000));
        assert!(videos[0]
            .thumbnail
            .as_deref()
            .unwrap()
            .contains("i.ytimg.com"));

        let channel: serde_json::Value =
            serde_json::from_str(&format!(r#"{{"videos":[{entry}]}}"#)).unwrap();
        assert_eq!(parse_channel_response(&channel).len(), 1);
    }
}
