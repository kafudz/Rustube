use crate::model::{Chapter, Comment, DownloadEvent, Video};
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::{
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc,
    },
    time::{Duration, Instant},
};
use url::Url;

/// How long a foreground yt-dlp invocation may run before we kill it.
/// Without a deadline a stalled network read (bot wall, dead connection)
/// leaves the UI in "Searching…" forever with a live child process.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(60);
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// yt-dlp format selector, tuned for Intel integrated GPUs.
///
/// The untuned `bv*+ba/b` prefers the highest-resolution stream by yt-dlp's
/// default sort, which today is frequently AV1 or VP9 4K. Intel iGPUs before
/// Alder Lake have no AV1 decode and only partial VP9 10-bit accel, so mpv
/// falls back to software decoding and pegs several cores. Prefer H.264
/// (`avc1`, hardware-decoded by every Intel iGPU since Haswell) at or below
/// the user's height cap, then any codec at the cap, then anything.
pub fn format_selector(max_height: u32) -> String {
    if max_height == 0 {
        "bv*+ba/b".to_owned()
    } else {
        format!(
            "bv*[height<={max_height}][vcodec^=avc1]+ba/b[height<={max_height}]/bv*[height<={max_height}]+ba/b/b"
        )
    }
}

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
    #[serde(default)]
    channel_id: Option<String>,
    duration: Option<f64>,
    thumbnail: Option<String>,
    #[serde(default)]
    view_count: Option<u64>,
    #[serde(default)]
    timestamp: Option<i64>,
    #[serde(default)]
    chapters: Option<Vec<ChapterDump>>,
    /// Subtitle tracks by language code (full dumps only). Keys are what we
    /// keep; track details are yt-dlp's business.
    #[serde(default)]
    subtitles: Option<std::collections::BTreeMap<String, serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
struct ChapterDump {
    title: Option<String>,
    start_time: Option<f64>,
    end_time: Option<f64>,
}

/// Knobs for a download invocation (grouped so the signature stays small).
#[derive(Clone, Copy, Debug, Default)]
pub struct DownloadOptions {
    pub max_height: u32,
    pub sponsorblock: bool,
}

/// Effective playback format for a quality preference:
/// `"auto"` → the settings height cap, `"audio"` → audio-only,
/// otherwise a numeric height cap (`"1080"`, `"720"`, …).
/// Unparseable values fall back to the settings cap.
pub fn player_format(quality: &str, settings_max_height: u32) -> String {
    match quality.trim() {
        "audio" => "ba/b".to_owned(),
        "auto" | "" => format_selector(settings_max_height),
        other => match other.parse::<u32>() {
            Ok(height) if height > 0 => format_selector(height),
            _ => format_selector(settings_max_height),
        },
    }
}

/// SponsorBlock arguments for yt-dlp (`--sponsorblock-mark all` annotates
/// downloaded files with segment chapters). Empty when disabled.
pub fn sponsorblock_args(enabled: bool) -> Vec<String> {
    if enabled {
        vec!["--sponsorblock-mark".to_owned(), "all".to_owned()]
    } else {
        Vec::new()
    }
}

pub(crate) fn is_valid_channel_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn entries_to_videos(entries: Vec<Option<VideoDump>>) -> Vec<Video> {
    entries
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
            // Flat search/channel entries omit thumbnails; fall back to
            // the canonical i.ytimg.com pattern for the validated ID.
            let thumbnail = entry
                .thumbnail
                .or_else(|| Some(crate::model::canonical_thumbnail_url(&id)));
            Some(Video {
                id,
                title,
                url,
                uploader: entry.uploader.or(entry.channel).unwrap_or_default(),
                duration: entry.duration,
                thumbnail,
                channel_id: entry.channel_id,
                view_count: entry.view_count,
                timestamp: entry.timestamp,
                chapters: entry
                    .chapters
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|c| {
                        Some(Chapter {
                            title: c.title?,
                            start: c.start_time?,
                            end: c.end_time?,
                        })
                    })
                    .collect(),
                caption_languages: entry
                    .subtitles
                    .map(|subs| subs.into_keys().collect())
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// Ask the kernel to kill the child when the spawning thread dies
/// (Linux `PR_SET_PDEATHSIG`). Covers SIGKILL of veytune, where `on_exit`
/// never runs and yt-dlp/mpv would otherwise be orphaned. No-op elsewhere.
pub fn set_pdeathsig(cmd: &mut std::process::Command) {
    set_pdeathsig_with_signal(cmd, libc::SIGTERM);
}

pub fn set_pdeathsig_with_signal(cmd: &mut std::process::Command, signal: i32) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: the closure only calls async-signal-safe `prctl` between
        // fork and exec, as pre_exec requires.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, signal) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cmd, signal);
    }
}

struct CapturedOutput {
    status_success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl YtDlp {
    pub fn new() -> Self {
        // VEYTUNE_YT_DLP_PATH preferred; RUSTUBE_/FREETUBE_ (pre-rename) still honoured.
        let executable = std::env::var_os("VEYTUNE_YT_DLP_PATH")
            .or_else(|| std::env::var_os("RUSTUBE_YT_DLP_PATH"))
            .or_else(|| std::env::var_os("FREETUBE_YT_DLP_PATH"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("yt-dlp"));
        Self { executable }
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// True when the executable is a bare program name (`yt-dlp`) resolved
    /// through `PATH` rather than a filesystem path. Callers handing the
    /// binary to another program (mpv's ytdl hook) can then omit an explicit
    /// path instead of fighting that program's option-value quoting rules.
    pub fn is_bare_name(&self) -> bool {
        self.executable
            .parent()
            .is_none_or(|parent| parent.as_os_str().is_empty())
    }

    #[allow(dead_code)]
    pub(crate) fn with_executable(executable: PathBuf) -> Self {
        Self { executable }
    }

    /// Run yt-dlp capturing stdout/stderr, killing it after `timeout`.
    fn run_capture(&self, args: &[String], timeout: Duration) -> Result<CapturedOutput> {
        self.run_capture_inner(args, timeout, None)
    }

    /// Reader threads drain both pipes concurrently: polling `try_wait`
    /// without reading would deadlock once the child fills a pipe buffer.
    /// When `cancel` is set the child is killed promptly (superseded
    /// searches must not burn a full extraction to completion).
    fn run_capture_inner(
        &self,
        args: &[String],
        timeout: Duration,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<CapturedOutput> {
        let mut command = Command::new(&self.executable);
        set_pdeathsig(&mut command);
        let mut child = command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("could not start {}", self.executable.display()))?;

        let mut out_pipe = child.stdout.take().expect("stdout was piped");
        let out_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out_pipe.read_to_end(&mut buf);
            buf
        });
        let mut err_pipe = child.stderr.take().expect("stderr was piped");
        let err_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err_pipe.read_to_end(&mut buf);
            buf
        });

        let start = Instant::now();
        let (status, timed_out, cancelled) = loop {
            match child.try_wait().context("could not poll yt-dlp")? {
                Some(status) => break (status, false, false),
                None if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) => {
                    let _ = child.kill();
                    let status = child.wait().context("could not wait for yt-dlp")?;
                    break (status, false, true);
                }
                None if start.elapsed() > timeout => {
                    let _ = child.kill();
                    let status = child.wait().context("could not wait for yt-dlp")?;
                    break (status, true, false);
                }
                None => std::thread::sleep(Duration::from_millis(25)),
            }
        };

        // On cancel/timeout the child was killed, but a grandchild (e.g.
        // yt-dlp's js-runtime) may still hold the pipes open — joining the
        // readers would block until it exits. Detach them instead; the
        // captured output is unused on those bail paths anyway.
        let (stdout, stderr) = if cancelled || timed_out {
            (Vec::new(), Vec::new())
        } else {
            (
                out_thread.join().unwrap_or_default(),
                err_thread.join().unwrap_or_default(),
            )
        };
        if cancelled {
            bail!("yt-dlp operation cancelled");
        }
        if timed_out {
            bail!(
                "yt-dlp timed out after {}s (network stall?)",
                timeout.as_secs()
            );
        }
        Ok(CapturedOutput {
            status_success: status.success(),
            stdout,
            stderr,
        })
    }

    pub fn version(&self) -> Result<String> {
        let output = self.run_capture(
            &["--ignore-config".into(), "--version".into()],
            VERSION_TIMEOUT,
        )?;
        if !output.status_success {
            bail!("yt-dlp returned an error while checking its version");
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    #[allow(dead_code)]
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Video>> {
        self.search_inner(query, limit, None, None)
    }

    pub fn search_with_cancel(
        &self,
        query: &str,
        limit: usize,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Vec<Video>> {
        self.search_inner(query, limit, Some(cancel), None)
    }

    fn search_inner(
        &self,
        query: &str,
        limit: usize,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        geo_country: Option<&str>,
    ) -> Result<Vec<Video>> {
        let query = query.trim();
        if query.is_empty() {
            bail!("Enter a search term first");
        }
        if query.chars().count() > 200 {
            bail!("Search terms must be 200 characters or fewer");
        }

        let limit = limit.clamp(1, 30);
        let mut args: Vec<String> = [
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
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.push(limit.to_string());
        if let Some(country) = geo_country {
            args.push("--geo-bypass-country".to_owned());
            args.push(country.to_owned());
        }
        args.push(format!("ytsearch{limit}:{query}"));

        let output = self.run_capture_inner(&args, CAPTURE_TIMEOUT, cancel)?;
        if !output.status_success {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let details = last_line(&stderr).unwrap_or("unknown yt-dlp error");
            bail!("Search failed: {details}");
        }

        if output.stdout.iter().all(u8::is_ascii_whitespace) {
            return Ok(Vec::new());
        }
        let dump: SearchDump = serde_json::from_slice(&output.stdout)
            .context("yt-dlp returned invalid JSON for the search results")?;

        Ok(entries_to_videos(dump.entries))
    }

    /// Merged, deduped US category searches via yt-dlp (YouTube
    /// removed its trending/music-home pages and this yt-dlp build
    /// has no ytmsearch, so search is the remaining path).
    fn merged_search(&self, queries: &[&str], limit: usize) -> Result<Vec<Video>> {
        let limit = limit.clamp(1, 50);
        let per = (limit / queries.len().max(1)).max(1);
        let mut merged: Vec<Video> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut last_err: Option<anyhow::Error> = None;
        for query in queries {
            match self.search_inner(query, per, None, Some("US")) {
                Ok(vids) => {
                    for v in vids {
                        if seen.insert(v.id.clone()) {
                            merged.push(v);
                        }
                    }
                }
                Err(e) => last_err = Some(e),
            }
            if merged.len() >= limit {
                break;
            }
        }
        merged.truncate(limit);
        if merged.is_empty() {
            if let Some(e) = last_err {
                return Err(e);
            }
        }
        Ok(merged)
    }

    /// YouTube Music default feed (US searches, merged).
    pub fn music(&self, limit: usize) -> Result<Vec<Video>> {
        self.merged_search(
            &[
                "top music videos",
                "billboard hot 100",
                "trending songs USA",
            ],
            limit,
        )
    }

    /// YouTube Gaming default feed (US searches, merged).
    pub fn gaming(&self, limit: usize) -> Result<Vec<Video>> {
        self.merged_search(
            &[
                "top gaming videos",
                "trending video games",
                "new game trailers",
            ],
            limit,
        )
    }

    /// YouTube Movies default feed (US searches, merged).
    pub fn movies(&self, limit: usize) -> Result<Vec<Video>> {
        self.merged_search(
            &["official movie trailers", "top movies", "trending movies"],
            limit,
        )
    }

    /// Latest videos from a channel page, via one flat yt-dlp invocation
    /// per channel. Feed refresh calls this sequentially per subscription
    /// and persists results to the cache, so the cost is paid once per
    /// refresh rather than on every view.
    pub fn channel_videos(&self, channel_id: &str, limit: usize) -> Result<Vec<Video>> {
        if !is_valid_channel_id(channel_id) {
            bail!("Invalid channel ID");
        }
        let limit = limit.clamp(1, 30);
        let url = format!("https://www.youtube.com/channel/{channel_id}/videos");
        let mut args: Vec<String> = [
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
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.push(limit.to_string());
        args.push(url);

        let output = self.run_capture(&args, CAPTURE_TIMEOUT)?;
        if !output.status_success {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "Channel fetch failed: {}",
                last_line(&stderr).unwrap_or("unknown yt-dlp error")
            );
        }
        if output.stdout.iter().all(u8::is_ascii_whitespace) {
            return Ok(Vec::new());
        }
        let dump: SearchDump = serde_json::from_slice(&output.stdout)
            .context("yt-dlp returned invalid JSON for the channel videos")?;
        Ok(entries_to_videos(dump.entries))
    }

    #[allow(dead_code)]
    pub fn video_info(&self, url: &str) -> Result<Video> {
        self.video_info_inner(url, None)
    }

    pub fn video_info_with_cancel(
        &self,
        url: &str,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Video> {
        self.video_info_inner(url, Some(cancel))
    }

    fn video_info_inner(
        &self,
        url: &str,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Video> {
        validate_youtube_url(url)?;
        let args: Vec<String> = [
            "--ignore-config",
            "--dump-single-json",
            "--skip-download",
            "--no-warnings",
            "--no-progress",
            "--no-colors",
            "--no-call-home",
            "--no-playlist",
            url,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();

        let output = self.run_capture_inner(&args, CAPTURE_TIMEOUT, cancel)?;
        if !output.status_success {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "Could not read video information: {}",
                last_line(&stderr).unwrap_or("unknown error")
            );
        }

        let dump: VideoDump = serde_json::from_slice(&output.stdout)
            .context("yt-dlp returned invalid JSON for this video")?;
        let id = dump.id.ok_or_else(|| anyhow!("video ID is missing"))?;
        if !is_valid_video_id(&id) {
            bail!("yt-dlp returned an invalid video ID");
        }
        let title = dump
            .title
            .clone()
            .unwrap_or_else(|| "Untitled video".to_owned());
        // Reuse the entry conversion for chapters/captions, then fix the
        // fields whose fallbacks differ for a single-video dump.
        let converted = entries_to_videos(vec![Some(VideoDump {
            id: Some(id.clone()),
            title: Some(title.clone()),
            uploader: dump.uploader.clone(),
            channel: dump.channel.clone(),
            channel_id: dump.channel_id.clone(),
            duration: dump.duration,
            thumbnail: dump.thumbnail.clone(),
            view_count: dump.view_count,
            timestamp: dump.timestamp,
            chapters: dump.chapters,
            subtitles: dump.subtitles,
        })]);
        match converted.into_iter().next() {
            Some(mut video) => {
                video.title = title;
                Ok(video)
            }
            None => bail!("yt-dlp returned an invalid video"),
        }
    }

    /// Download with progress events on `events`.
    ///
    /// Progress/info lines go to **stdout** (verified against yt-dlp
    /// 2026.x: piping stdout to null, as a previous version did, silently
    /// discards every `[download] N%` line and the UI sits at 0% until the
    /// download finishes). Errors go to stderr, drained by a side thread so
    /// the pipe cannot fill and block the child.
    ///
    /// Setting `cancel` kills the child at the next output line.
    pub fn download(
        &self,
        url: &str,
        destination: &Path,
        options: &DownloadOptions,
        task_id: u64,
        events: &Sender<DownloadEvent>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<()> {
        validate_youtube_url(url)?;
        if !destination.is_absolute() {
            bail!("Download destination must be an absolute path");
        }
        std::fs::create_dir_all(destination)
            .with_context(|| format!("could not create {}", destination.display()))?;

        let format = format_selector(options.max_height);
        let mut download_command = Command::new(&self.executable);
        set_pdeathsig(&mut download_command);
        let mut child = download_command
            .args([
                "--ignore-config",
                "--newline",
                "--progress",
                // At most one progress line per second: the default emits
                // per network chunk, flooding the UI channel for nothing
                // egui can repaint that fast.
                "--progress-delta",
                "1",
                "--no-colors",
                "--no-warnings",
                "--no-call-home",
                "--continue",
                "--no-overwrites",
                "--no-playlist",
                "--format",
            ])
            .arg(&format)
            .args(sponsorblock_args(options.sponsorblock))
            .args([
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
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start yt-dlp download")?;

        // Drain stderr on a side thread; forward only ERROR lines (genuine
        // failures) so routine chatter does not overwrite the progress line.
        let err_events = events.clone();
        let mut err_pipe = child
            .stderr
            .take()
            .context("yt-dlp stderr was unavailable")?;
        let err_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(&mut err_pipe);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.starts_with("ERROR") || trimmed.starts_with("error") {
                    let bounded: String = trimmed.chars().take(240).collect();
                    let _ = err_events.send(DownloadEvent {
                        task_id,
                        progress: None,
                        message: bounded,
                        finished: false,
                        failed: false,
                    });
                }
                line.clear();
            }
        });

        let stdout = child
            .stdout
            .take()
            .context("yt-dlp stdout was unavailable")?;
        let mut last_sent_percent: Option<u32> = None;
        for line in BufReader::new(stdout).lines() {
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = err_thread.join();
                bail!("Download cancelled");
            }
            let line = match line {
                Ok(line) => line,
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = err_thread.join();
                    return Err(error).context("could not read yt-dlp download output");
                }
            };
            let clean = line.trim();
            if clean.is_empty() {
                continue;
            }
            let progress = parse_progress(clean);
            // Throttle: forward a progress event only when the integer
            // percent changes; always forward informational lines.
            let send = match progress {
                Some(pct) => {
                    let whole = pct as u32;
                    last_sent_percent != Some(whole) || pct >= 100.0
                }
                None => true,
            };
            if send {
                if let Some(pct) = progress {
                    last_sent_percent = Some(pct as u32);
                }
                let bounded: String = clean.chars().take(240).collect();
                let _ = events.send(DownloadEvent {
                    task_id,
                    progress,
                    message: bounded,
                    finished: false,
                    failed: false,
                });
            }
        }

        let status = child.wait().context("could not wait for yt-dlp")?;
        let _ = err_thread.join();
        if cancel.load(Ordering::Relaxed) {
            bail!("Download cancelled");
        }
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

/// Fetch a URL with curl (argv-only, no shell) and return the body.
/// Used for the Invidious and DeArrow APIs and thumbnail images —
/// callers construct and validate URLs themselves.
pub(crate) fn http_get(url: &str, max_secs: u32, max_bytes: u64) -> Result<Vec<u8>> {
    let mut command = Command::new("curl");
    set_pdeathsig(&mut command);
    let output = command
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-time",
            &max_secs.to_string(),
            "--max-filesize",
            &max_bytes.to_string(),
            url,
        ])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("could not start curl for {url}"))?;
    if !output.status.success() {
        bail!("GET {url} failed with {}", output.status);
    }
    Ok(output.stdout)
}

#[derive(Debug, Deserialize)]
struct CommentsDump {
    #[serde(default)]
    comments: Option<Vec<CommentDump>>,
}

#[derive(Debug, Deserialize)]
struct CommentDump {
    author: Option<String>,
    text: Option<String>,
    like_count: Option<u64>,
    time: Option<i64>,
}

impl YtDlp {
    /// Top comments for a video via yt-dlp comment extraction. This is
    /// markedly slower than metadata/search (it paginates YouTube's
    /// comment API), hence the generous timeout and caller-initiated use.
    pub fn comments(&self, url: &str, limit: usize) -> Result<Vec<Comment>> {
        validate_youtube_url(url)?;
        let limit = limit.clamp(1, 100);
        let args: Vec<String> = [
            "--ignore-config",
            "--write-comments",
            "--skip-download",
            "--dump-single-json",
            "--no-warnings",
            "--no-progress",
            "--no-colors",
            "--no-playlist",
            "--extractor-args",
            &format!("youtube:comment_sort=top;max_comments={limit}"),
            url,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let output = self.run_capture(&args, Duration::from_secs(120))?;
        if !output.status_success {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "Could not load comments: {}",
                last_line(&stderr).unwrap_or("unknown yt-dlp error")
            );
        }
        let dump: CommentsDump = serde_json::from_slice(&output.stdout)
            .context("yt-dlp returned invalid JSON for comments")?;
        Ok(dump
            .comments
            .unwrap_or_default()
            .into_iter()
            .filter_map(|c| {
                let text = c.text?.trim().to_owned();
                if text.is_empty() {
                    return None;
                }
                Some(Comment {
                    author: c.author.unwrap_or_else(|| "Unknown".to_owned()),
                    text,
                    likes: c.like_count,
                    time: c.time,
                })
            })
            .collect())
    }
}

fn last_line(text: &str) -> Option<&str> {
    text.lines().rfind(|line| !line.trim().is_empty())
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

pub(crate) fn is_valid_video_id(value: &str) -> bool {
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
    use super::{
        entries_to_videos, format_selector, is_valid_channel_id, is_valid_video_id, parse_progress,
        player_format, sponsorblock_args, validate_youtube_url,
    };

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

    /// Regression test: yt-dlp writes `[download] N%` progress to stdout,
    /// not stderr. A stub binary reproducing that stream placement must
    /// produce progress events — the previous implementation piped stdout
    /// to null and the UI stayed at 0% for the whole download.
    #[cfg(unix)]
    #[test]
    fn download_parses_progress_from_stdout() {
        use std::sync::{atomic::AtomicBool, mpsc, Arc};

        let dir = std::env::temp_dir().join(format!("veytune-ytdlp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stub = dir.join("yt-dlp-stub");
        std::fs::write(
            &stub,
            "#!/bin/sh\n\
             echo '[youtube] abc123: Downloading webpage'\n\
             echo '[download] Destination: /tmp/x.mkv'\n\
             echo '[download]  34.7% of   10.00MiB at    1.00MiB/s ETA 00:06'\n\
             echo '[download] 100.0% of   10.00MiB in 00:00:10 at    1.00MiB/s'\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::env::set_var("FREETUBE_YT_DLP_PATH", &stub);
        let ytdlp = super::YtDlp::new();
        std::env::remove_var("FREETUBE_YT_DLP_PATH");

        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        ytdlp
            .download(
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                &dir,
                &super::DownloadOptions {
                    max_height: 1080,
                    sponsorblock: false,
                },
                7,
                &tx,
                &cancel,
            )
            .unwrap();

        let mut saw_progress = false;
        let mut saw_finished = false;
        while let Ok(event) = rx.try_recv() {
            assert_eq!(event.task_id, 7);
            if event.progress == Some(34.7) {
                saw_progress = true;
            }
            if event.finished && event.progress == Some(100.0) {
                saw_finished = true;
            }
        }
        assert!(
            saw_progress,
            "stdout progress line was not forwarded as an event"
        );
        assert!(saw_finished, "missing terminal completion event");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn player_format_mapping() {
        assert_eq!(player_format("auto", 1080), format_selector(1080));
        assert_eq!(player_format("", 720), format_selector(720));
        assert_eq!(player_format("480", 1080), format_selector(480));
        assert_eq!(player_format("audio", 1080), "ba/b");
        assert_eq!(player_format("bogus", 720), format_selector(720));
        assert_eq!(player_format("0", 720), format_selector(720));
    }

    /// A superseded search must kill its yt-dlp child promptly instead of
    /// burning a full extraction to completion.
    #[cfg(unix)]
    #[test]
    fn search_cancellation_kills_child_promptly() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let dir = std::env::temp_dir().join(format!("veytune-cancel-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stub = dir.join("yt-dlp-sleep");
        std::fs::write(&stub, "#!/bin/sh\nsleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let ytdlp = super::YtDlp::with_executable(stub);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel2 = cancel.clone();
        let handle = std::thread::spawn(move || ytdlp.search_with_cancel("anything", 5, &cancel2));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let started = std::time::Instant::now();
        cancel.store(true, Ordering::Relaxed);
        let result = handle.join().unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
        assert!(result.is_err(), "cancelled search must error");
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sponsorblock_args_only_when_enabled() {
        assert!(sponsorblock_args(false).is_empty());
        assert_eq!(sponsorblock_args(true), ["--sponsorblock-mark", "all"]);
    }

    #[test]
    fn channel_id_validation() {
        assert!(is_valid_channel_id("UCzIO0iX4yKW2P4NkmmKq1PA"));
        assert!(!is_valid_channel_id("../etc/passwd"));
        assert!(!is_valid_channel_id(""));
        assert!(!is_valid_channel_id("a b"));
    }

    #[test]
    fn entries_parse_chapters_and_captions() {
        let dump: super::SearchDump = serde_json::from_str(
            r#"{"entries":[{"id":"dQw4w9WgXcQ","title":"Song","channel_id":"UCtest1234567890","view_count":42,"timestamp":1700000000,"chapters":[{"title":"Intro","start_time":0.0,"end_time":10.5}],"subtitles":{"en":[],"de":[]}}]}"#,
        )
        .unwrap();
        let videos = entries_to_videos(dump.entries);
        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].chapters.len(), 1);
        assert_eq!(videos[0].chapters[0].title, "Intro");
        assert_eq!(videos[0].caption_languages, ["de", "en"]); // BTreeMap sorts keys
        assert_eq!(videos[0].view_count, Some(42));
    }

    #[test]
    fn format_selector_prefers_hw_decodable_h264_under_cap() {
        let selector = format_selector(1080);
        // H.264 (avc1) preferred first — hardware-decoded on all Intel iGPUs.
        assert!(selector.starts_with("bv*[height<=1080][vcodec^=avc1]+ba/"));
        assert!(selector.contains("[height<=1080]"));
        assert!(
            selector.ends_with("/b"),
            "must fall back to any format: {selector}"
        );
        assert_eq!(format_selector(0), "bv*+ba/b");
    }
}
