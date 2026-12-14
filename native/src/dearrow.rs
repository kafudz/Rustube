//! DeArrow branding lookup (crowdsourced titles/thumbnails).
//!
//! Protocol (https://wiki.sponsor.ajay.app/w/API_Docs/DeArrow):
//! - Branding data is bulk-fetched by 4-hex-char SHA-256 prefix of the
//!   video ID: `GET https://sponsor.ajay.app/api/branding/<prefix>`
//!   returns `{videoID: {titles: [...], thumbnails: [...]}}`.
//! - A thumbnail entry is a timestamp; the image itself comes from
//!   `GET https://dearrow-thumb.ajay.app/api/v1/getThumbnail?videoID=..&time=..`
//!   (WebP).
//!
//! Selection mirrors the extension: locked entries win, then votes;
//! entries marked `original: true` mean "use YouTube's own" and are skipped.

use anyhow::{bail, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Default)]
pub struct Branding {
    pub title: Option<String>,
    pub thumbnail_url: Option<String>,
}

/// First 4 hex chars of SHA-256(videoID) — the bulk lookup key.
pub fn hash_prefix(video_id: &str) -> String {
    let digest = Sha256::digest(video_id.as_bytes());
    format!("{:02x}{:02x}", digest[0], digest[1])
}

pub fn thumbnail_url(video_id: &str, timestamp: f64) -> String {
    format!(
        "https://dearrow-thumb.ajay.app/api/v1/getThumbnail?videoID={video_id}&time={timestamp}"
    )
}

fn pick_best<'a>(entries: &'a [Value], field: &str) -> Option<&'a Value> {
    entries
        .iter()
        .filter(|e| {
            e.get(field)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                && e.get("original").and_then(Value::as_bool) != Some(true)
        })
        .max_by_key(|e| {
            (
                e.get("locked").and_then(Value::as_bool).unwrap_or(false),
                e.get("votes").and_then(Value::as_i64).unwrap_or(0),
            )
        })
}

/// Parse a bulk branding response into the entry for `video_id`.
pub fn parse_branding(response: &Value, video_id: &str) -> Branding {
    let Some(video) = response.get(video_id) else {
        return Branding::default();
    };
    let title = video
        .get("titles")
        .and_then(Value::as_array)
        .and_then(|titles| pick_best(titles, "title"))
        .and_then(|e| e.get("title").and_then(Value::as_str))
        .map(ToOwned::to_owned);

    let thumbnail_url = video
        .get("thumbnails")
        .and_then(Value::as_array)
        .and_then(|thumbs| {
            thumbs
                .iter()
                .filter(|e| {
                    e.get("timestamp").is_some()
                        && e.get("original").and_then(Value::as_bool) != Some(true)
                })
                .max_by_key(|e| {
                    (
                        e.get("locked").and_then(Value::as_bool).unwrap_or(false),
                        e.get("votes").and_then(Value::as_i64).unwrap_or(0),
                    )
                })
        })
        .and_then(|e| e.get("timestamp").and_then(Value::as_f64))
        .map(|ts| thumbnail_url(video_id, ts));

    Branding {
        title,
        thumbnail_url,
    }
}

/// Fetch branding for one video. Returns `None`-filled branding when the
/// video has no submissions. Network errors are returned as `Err`.
pub fn fetch(video_id: &str) -> Result<Branding> {
    if !crate::ytdlp::is_valid_video_id(video_id) {
        bail!("invalid video ID for DeArrow lookup");
    }
    let url = format!(
        "https://sponsor.ajay.app/api/branding/{}",
        hash_prefix(video_id)
    );
    let bytes =
        crate::ytdlp::http_get(&url, 15, 1_048_576).context("DeArrow branding request failed")?;
    let value: Value = serde_json::from_slice(&bytes).context("DeArrow returned invalid JSON")?;
    Ok(parse_branding(&value, video_id))
}

#[cfg(test)]
mod tests {
    use super::{hash_prefix, parse_branding};

    #[test]
    fn hash_prefix_matches_known_vector() {
        // SHA-256("dQw4w9WgXcQ") starts 5f6b…
        assert_eq!(hash_prefix("dQw4w9WgXcQ"), "5f6b");
    }

    #[test]
    fn parse_picks_locked_then_votes_and_skips_original() {
        let response: serde_json::Value = serde_json::from_str(
            r#"{"vid1234567": {
                "titles": [
                    {"title":"Original","original":true,"locked":true,"votes":99},
                    {"title":"Low","locked":false,"votes":1},
                    {"title":"Best","locked":true,"votes":5}
                ],
                "thumbnails": [
                    {"timestamp":1.5,"original":true,"locked":true,"votes":50},
                    {"timestamp":3.25,"original":false,"locked":false,"votes":7}
                ]}}"#,
        )
        .unwrap();
        let branding = parse_branding(&response, "vid1234567");
        assert_eq!(branding.title.as_deref(), Some("Best"));
        let url = branding.thumbnail_url.expect("thumbnail url");
        assert!(url.contains("videoID=vid1234567"), "{url}");
        assert!(url.contains("time=3.25"), "{url}");
        // Unknown video -> empty branding.
        let none = parse_branding(&response, "other12345");
        assert!(none.title.is_none() && none.thumbnail_url.is_none());
    }
}
