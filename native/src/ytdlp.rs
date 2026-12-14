use crate::model::{DownloadEvent, Video};
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc::Sender,
};
use url::Url;

#[derive(Clone, Debug)]
pub struct YtDlp {
    executable: PathBuf,
}

#[derive(Debug, Deserialize)]
struct SearchDump {
    #[serde(default)]
    entries: Vec<Option<VideoDump>>,
}

#[derive(Debug, Deserialize)]
struct VideoDump {
    id: Option<String>,
    title: Option<String>,
    uploader: Option<String>,
    channel: Option<String>,
    duration: Option<f64>,
    thumbnail: Option<String>,
}

impl YtDlp {
    pub fn new() -> Self {
        let executable = std::env::var_os("FREETUBE_YT_DLP_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("yt-dlp"));
        Self { executable }
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    pub fn version(&self) -> Result<String> {
        let output = Command::new(&self.executable)
            .arg("--ignore-config")
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("could not start {}", self.executable.display()))?;
        if !output.status.success() {
            bail!("yt-dlp returned an error while checking its version");
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Video>> {
        let query = query.trim();
        if query.is_empty() {
            bail!("Enter a search term first");
        }
        if query.chars().count() > 200 {
            bail!("Search terms must be 200 characters or fewer");
        }

        let limit = limit.clamp(1, 30);
        let search_target = format!("ytsearch{limit}:{query}");
        let output = Command::new(&self.executable)
            .args([
                "--ignore-config",
                "--dump-single-json",
                "--flat-playlist",
                "--skip-download",
                "--no-warnings",
                "--no-progress",
                "--no-colors",
                "--no-call-home",
                "--ignore-errors",
                "--playlist-end",
            ])
            .arg(limit.to_string())
            .arg(search_target)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| format!("could not start {}", self.executable.display()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let details = stderr.lines().last().unwrap_or("unknown yt-dlp error");
            bail!("Search failed: {details}");
        }

        if output.stdout.iter().all(u8::is_ascii_whitespace) {
            return Ok(Vec::new());
        }
        let dump: SearchDump = serde_json::from_slice(&output.stdout)
            .context("yt-dlp returned invalid JSON for the search results")?;

        Ok(dump
            .entries
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let id = entry.id?.trim().to_owned();
                let title = entry.title?.trim().to_owned();
                if !is_valid_video_id(&id) || title.is_empty() {
                    return None;
                }
                // Always construct a canonical single-video URL from the
                // validated ID; never carry playlist or arbitrary extractor URLs.
                let url = format!("https://www.youtube.com/watch?v={id}");
                Some(Video {
                    id,
                    title,
                    url,
                    uploader: entry.uploader.or(entry.channel).unwrap_or_default(),
                    duration: entry.duration,
                    thumbnail: entry.thumbnail,
                })
            })
            .collect())
    }

    pub fn video_info(&self, url: &str) -> Result<Video> {
        validate_youtube_url(url)?;
        let output = Command::new(&self.executable)
            .args([
                "--ignore-config",
                "--dump-single-json",
                "--skip-download",
                "--no-warnings",
                "--no-progress",
                "--no-colors",
                "--no-call-home",
                "--no-playlist",
                url,
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("could not start yt-dlp")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("Could not read video information: {}", stderr.lines().last().unwrap_or("unknown error"));
        }

        let dump: VideoDump = serde_json::from_slice(&output.stdout)
            .context("yt-dlp returned invalid JSON for this video")?;
        let id = dump.id.ok_or_else(|| anyhow!("video ID is missing"))?;
        if !is_valid_video_id(&id) {
            bail!("yt-dlp returned an invalid video ID");
        }
        let title = dump.title.unwrap_or_else(|| "Untitled video".to_owned());
        // Use the validated video ID instead of retaining playlist parameters
        // or an arbitrary URL supplied by the extractor.
        let canonical_url = format!("https://www.youtube.com/watch?v={id}");
        Ok(Video {
            id,
            title,
            url: canonical_url,
            uploader: dump.uploader.or(dump.channel).unwrap_or_default(),
            duration: dump.duration,
            thumbnail: dump.thumbnail,
        })
    }

    pub fn download(
        &self,
        url: &str,
        destination: &Path,
        task_id: u64,
        events: &Sender<DownloadEvent>,
    ) -> Result<()> {
        validate_youtube_url(url)?;
        if !destination.is_absolute() {
            bail!("Download destination must be an absolute path");
        }
        std::fs::create_dir_all(destination)
            .with_context(|| format!("could not create {}", destination.display()))?;

        let mut child = Command::new(&self.executable)
            .args([
                "--ignore-config",
                "--newline",
                "--progress",
                "--no-colors",
                "--no-warnings",
                "--no-call-home",
                "--continue",
                "--no-overwrites",
                "--no-playlist",
                "--format",
                "bv*+ba/b",
                "--merge-output-format",
                "mkv",
                "--trim-filenames",
                "180",
                "--paths",
            ])
            .arg(destination)
            .arg("--output")
            .arg("%(title).160B [%(id)s].%(ext)s")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start yt-dlp download")?;

        let stderr = child.stderr.take().context("yt-dlp stderr was unavailable")?;
        for line in BufReader::new(stderr).lines() {
            let line = match line {
                Ok(line) => line,
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error).context("could not read yt-dlp download output");
                }
            };
            let progress = parse_progress(&line);
            let clean_message = line.trim();
            if !clean_message.is_empty() {
                let bounded_message = clean_message.chars().take(240).collect::<String>();
                let _ = events.send(DownloadEvent {
                    task_id,
                    progress,
                    message: bounded_message,
                    finished: false,
                    failed: false,
                });
            }
        }

        let status = child.wait().context("could not wait for yt-dlp")?;
        if !status.success() {
            bail!("yt-dlp download failed with status {status}");
        }

        let _ = events.send(DownloadEvent {
            task_id,
            progress: Some(100.0),
            message: "Download completed".to_owned(),
            finished: true,
            failed: false,
        });
        Ok(())
    }
}

impl Default for YtDlp {
    fn default() -> Self {
        Self::new()
    }
}

pub fn validate_youtube_url(value: &str) -> Result<Url> {
    if value.len() > 2048 {
        bail!("Video URLs must be 2048 bytes or fewer");
    }
    let parsed = Url::parse(value.trim()).context("Enter a valid HTTPS YouTube URL")?;
    if parsed.scheme() != "https" {
        bail!("Only HTTPS video URLs are accepted");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
        bail!("Credentials and custom ports are not accepted in video URLs");
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let allowed = host == "youtu.be"
        || host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com");
    if !allowed {
        bail!("This build currently accepts YouTube and youtu.be URLs only");
    }
    Ok(parsed)
}

fn is_valid_video_id(value: &str) -> bool {
    (6..=20).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn parse_progress(line: &str) -> Option<f32> {
    for token in line.split_whitespace() {
        let value = token.trim_end_matches('%');
        if token.ends_with('%') {
            if let Ok(progress) = value.parse::<f32>() {
                if progress.is_finite() {
                    return Some(progress.clamp(0.0, 100.0));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{is_valid_video_id, parse_progress, validate_youtube_url};

    #[test]
    fn accepts_youtube_watch_and_short_urls() {
        assert!(validate_youtube_url("https://www.youtube.com/watch?v=abc123").is_ok());
        assert!(validate_youtube_url("https://youtu.be/abc123").is_ok());
    }

    #[test]
    fn rejects_non_youtube_and_non_https_urls() {
        assert!(validate_youtube_url("http://youtube.com/watch?v=abc").is_err());
        assert!(validate_youtube_url("https://example.com/video").is_err());
        assert!(validate_youtube_url("https://youtube.com.attacker.example/video").is_err());
        assert!(validate_youtube_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn rejects_credentials_custom_ports_and_malformed_ids() {
        assert!(validate_youtube_url("https://user@youtube.com/watch?v=abc123").is_err());
        assert!(validate_youtube_url("https://youtube.com:8443/watch?v=abc123").is_err());
        assert!(is_valid_video_id("dQw4w9WgXcQ"));
        assert!(!is_valid_video_id("../etc/passwd"));
    }

    #[test]
    fn parses_download_progress_without_panicking() {
        assert_eq!(parse_progress("[download]  34.7% of 10MiB"), Some(34.7));
        assert_eq!(parse_progress("[download] 100%"), Some(100.0));
        assert_eq!(parse_progress("[download] Destination: file.webm"), None);
    }
}
