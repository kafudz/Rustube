use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Video {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub uploader: String,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    /// Channel ID (`UC…`) when yt-dlp provides one (full metadata, not flat search).
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub view_count: Option<u64>,
    /// Unix timestamp (`timestamp` field of yt-dlp dump).
    #[serde(default)]
    pub timestamp: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Channel {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
}

/// One played/downloaded video, mirroring the legacy NeDB `history` record
/// fields we can populate without an integrated player (no watch progress —
/// mpv is external and does not report position back to us).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HistoryEntry {
    pub video_id: String,
    pub title: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub author_id: String,
    /// Unix time the video was opened/downloaded in this app.
    #[serde(default)]
    pub time_watched: i64,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub view_count: Option<u64>,
}

impl Video {
    pub fn display_url(&self) -> String {
        if !self.url.is_empty() && self.url.starts_with("https://") {
            return self.url.clone();
        }
        format!("https://www.youtube.com/watch?v={}", self.id)
    }

    pub fn duration_label(&self) -> String {
        let Some(seconds) = self
            .duration
            .filter(|value| value.is_finite() && *value >= 0.0)
        else {
            return "Duration unavailable".to_owned();
        };

        let total = seconds.round() as u64;
        let hours = total / 3600;
        let minutes = (total % 3600) / 60;
        let seconds = total % 60;
        if hours > 0 {
            format!("{hours}:{minutes:02}:{seconds:02}")
        } else {
            format!("{minutes}:{seconds:02}")
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadEvent {
    pub task_id: u64,
    pub progress: Option<f32>,
    pub message: String,
    pub finished: bool,
    pub failed: bool,
}

#[cfg(test)]
mod tests {
    use super::Video;

    #[test]
    fn formats_video_duration() {
        let mut video = Video {
            duration: Some(65.0),
            ..Video::default()
        };
        assert_eq!(video.duration_label(), "1:05");
        video.duration = Some(3661.0);
        assert_eq!(video.duration_label(), "1:01:01");
        video.duration = None;
        assert_eq!(video.duration_label(), "Duration unavailable");
    }

    #[test]
    fn non_https_result_uses_safe_canonical_watch_url() {
        let video = Video {
            id: "dQw4w9WgXcQ".to_owned(),
            url: "http://example.com/track".to_owned(),
            ..Video::default()
        };
        assert_eq!(
            video.display_url(),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
    }
}
