//! Experimental embedded-JS backend: runs the youtubei.js browser
//! bundle (MIT, LuanRT/YouTube.js 18.3.0; see assets/youtubei-LICENSE.txt)
//! in-process via rustyscript (Deno/V8) for search, single-video basic
//! info, and comments — no yt-dlp subprocess on those paths.
//!
//! A dedicated worker thread owns the runtime (JS runtimes are
//! single-threaded). Every failure there (runtime init, JS exception,
//! unparsable result) falls back to the equivalent yt-dlp call, so
//! enabling this backend can only change behavior where it succeeds.
//! Playback and downloads always stay on yt-dlp; PO-token minting is
//! NOT done here (yt-dlp uses an external Deno/Node runtime for that).

use crate::model::{Comment, Video};
use crate::storage;
use crate::ytdlp::YtDlp;
use rustyscript::{Module, ModuleHandle, Runtime, RuntimeOptions};
use serde_json::{json, Value as JsonValue};
use std::sync::{
    atomic::AtomicBool,
    mpsc::{Receiver, Sender},
};
use std::time::Duration;

/// youtubei.js single-file browser bundle (deps inlined), written to
/// the private runtime dir on first use and imported by the driver.
const BUNDLE: &str = include_str!("../assets/youtubei.bundle.js");

/// Driver module: thin async wrappers returning plain JSON-able data.
const DRIVER: &str = r#"
import { Innertube, UniversalCache } from "./youtubei.bundle.js";

let __vtSession = null;
async function __vtInit() {
  if (!__vtSession) {
    __vtSession = await Innertube.create({ cache: new UniversalCache(false) });
  }
  return __vtSession;
}

function __vtCount(v) {
  if (typeof v === "number") return v;
  const t = String((v && (v.text || v.label)) || v || "");
  const m = t.replace(/,/g, "").match(/([\d.]+)\s*([KMB])?/i);
  if (!m) return null;
  const mult = { K: 1e3, M: 1e6, B: 1e9 }[(m[2] || "").toUpperCase()] || 1;
  const n = Math.round(parseFloat(m[1]) * mult);
  return isNaN(n) ? null : n;
}

function __vtDuration(d) {
  if (typeof d === "number") return d;
  if (d && typeof d.seconds === "number") return d.seconds;
  if (d && typeof d.text === "string") {
    const p = d.text.split(":").map(Number);
    if (p.length && p.every((n) => !isNaN(n))) return p.reduce((a, b) => a * 60 + b, 0);
  }
  return null;
}

function __vtPublished(v) {
  const t = v.published && v.published.text;
  if (typeof t !== "string") return null;
  const m = t.match(/(\d+)\s*(second|minute|hour|day|week|month|year)/i);
  if (!m) return null;
  const mult = { second: 1, minute: 60, hour: 3600, day: 86400, week: 604800, month: 2592000, year: 31536000 }[
    m[2].toLowerCase()
  ];
  return Math.floor(Date.now() / 1000) - Number(m[1]) * mult;
}

function __vtVideo(v) {
  return {
    id: v.id,
    title: String(v.title || ""),
    uploader: (v.author && v.author.name) || "",
    channel_id: (v.author && v.author.id) || null,
    duration: __vtDuration(v.duration),
    view_count: __vtCount(v.view_count) ?? __vtCount(v.short_view_count),
    timestamp: __vtPublished(v) ?? (v.publish_date ? Math.floor(Date.parse(v.publish_date) / 1000) : null),
    thumbnail: (v.thumbnails && v.thumbnails.length
      ? v.thumbnails[v.thumbnails.length - 1].url
      : null),
  };
}

function __vtExtractId(input) {
  const s = String(input || "");
  const m = s.match(/(?:v=|youtu\.be\/|shorts\/|embed\/)([\w-]{11})/);
  if (m) return m[1];
  return s.trim();
}

export async function __veytune_search(query) {
  const it = await __vtInit();
  const res = await it.search(query, { type: "video" });
  return (res.results || [])
    .filter((r) => r.type === "Video")
    .slice(0, 20)
    .map(__vtVideo);
}

export async function __veytune_basic_info(urlOrId) {
  const it = await __vtInit();
  const info = await it.getBasicInfo(__vtExtractId(urlOrId));
  const bi = info.basic_info;
  return __vtVideo({
    id: bi.id,
    title: bi.title,
    author: bi.channel,
    duration: bi.duration,
    view_count: bi.view_count,
    publish_date: bi.publish_date || null,
    thumbnails: bi.thumbnails,
  });
}

export async function __veytune_comments(videoId) {
  const it = await __vtInit();
  const section = await it.getComments(videoId);
  return (section.contents || [])
    .filter((n) => n.type === "CommentThread" && n.comment)
    .slice(0, 20)
    .map((n) => {
      const cm = n.comment;
      return {
        author: (cm.author && cm.author.name) || "",
        text: String((cm.content && cm.content.text) || ""),
        likes: __vtCount(cm.like_count),
      };
    });
}
"#;

/// Work queued to the embedded-JS worker thread. Replies reuse the
/// exact channel shapes the app already polls for yt-dlp jobs.
pub enum YtJsJob {
    Search {
        generation: u64,
        query: String,
        /// Resolved URL when the pill input was an address, else None.
        url: Option<String>,
        cancel: std::sync::Arc<AtomicBool>,
        ytdlp: YtDlp,
        reply: Sender<(u64, Result<Vec<Video>, String>)>,
    },
    Comments {
        video_id: String,
        /// Watch-page URL, for the yt-dlp fallback.
        url: String,
        ytdlp: YtDlp,
        reply: Sender<(String, Result<Vec<Comment>, String>)>,
    },
}

struct Session {
    runtime: Runtime,
    module: ModuleHandle,
}

fn write_bundle(dir: &std::path::Path) -> Result<(), String> {
    let bundle_path = dir.join("youtubei.bundle.js");
    let stale = std::fs::metadata(&bundle_path)
        .map(|m| m.len() != BUNDLE.len() as u64)
        .unwrap_or(true);
    if stale {
        std::fs::write(&bundle_path, BUNDLE)
            .map_err(|e| format!("could not write youtubei bundle: {e}"))?;
    }
    Ok(())
}

fn ensure_session(slot: &mut Option<Session>) -> Result<&mut Session, String> {
    if slot.is_none() {
        let dir = storage::private_runtime_dir()
            .ok_or_else(|| "no private runtime dir for youtubei bundle".to_owned())?;
        write_bundle(&dir)?;
        std::fs::write(dir.join("ytjs-driver.js"), DRIVER)
            .map_err(|e| format!("could not write ytjs driver: {e}"))?;
        let module = Module::new(
            dir.join("ytjs-driver.js").to_string_lossy().into_owned(),
            DRIVER,
        );
        let options = RuntimeOptions {
            timeout: Duration::from_secs(120),
            ..Default::default()
        };
        let mut runtime =
            Runtime::new(options).map_err(|e| format!("JS runtime init failed: {e}"))?;
        let handle = runtime
            .load_module(&module)
            .map_err(|e| format!("youtubei.js load failed: {e}"))?;
        *slot = Some(Session {
            runtime,
            module: handle,
        });
    }
    Ok(slot.as_mut().expect("session just created"))
}

fn call(session: &mut Session, name: &str, args: JsonValue) -> Result<JsonValue, String> {
    session
        .runtime
        .call_function(Some(&session.module), name, &args)
        .map_err(|e| e.to_string())
}

fn video_from_json(v: &JsonValue) -> Option<Video> {
    let id = v.get("id")?.as_str()?;
    if id.is_empty() {
        return None;
    }
    let text = |key: &str| {
        v.get(key)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_owned()
    };
    Some(Video {
        id: id.to_owned(),
        title: text("title"),
        url: String::new(),
        uploader: text("uploader"),
        duration: v.get("duration").and_then(|d| d.as_f64()),
        thumbnail: v
            .get("thumbnail")
            .and_then(|t| t.as_str())
            .map(str::to_owned),
        channel_id: v
            .get("channel_id")
            .and_then(|c| c.as_str())
            .map(str::to_owned),
        view_count: v
            .get("view_count")
            .and_then(|c| c.as_f64())
            .map(|f| f as u64),
        timestamp: v.get("timestamp").and_then(|t| t.as_i64()),
        chapters: Vec::new(),
        caption_languages: Vec::new(),
    })
}

fn comment_from_json(v: &JsonValue) -> Option<Comment> {
    let text = v.get("text")?.as_str()?;
    Some(Comment {
        author: v
            .get("author")
            .and_then(|a| a.as_str())
            .unwrap_or_default()
            .to_owned(),
        text: text.to_owned(),
        likes: v.get("likes").and_then(|l| l.as_f64()).map(|f| f as u64),
        // youtubei.js reports relative times ("4 days ago"); the model
        // holds unix seconds (yt-dlp path). Leave unset rather than guess.
        time: None,
    })
}

fn fallback_search(
    ytdlp: &YtDlp,
    query: &str,
    url: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Vec<Video>, String> {
    if let Some(url) = url {
        ytdlp
            .video_info_with_cancel(url, cancel)
            .map(|video| vec![video])
    } else {
        ytdlp.search_with_cancel(query, 20, cancel)
    }
    .map_err(|error| error.to_string())
}

fn search_with_session(
    session: &mut Session,
    query: &str,
    url: Option<&str>,
) -> Result<Vec<Video>, String> {
    let value = if let Some(url) = url {
        let one = call(session, "__veytune_basic_info", json!([url]))?;
        return match video_from_json(&one) {
            Some(video) => Ok(vec![video]),
            None => Err("youtubei.js basic info returned no video".to_owned()),
        };
    } else {
        call(session, "__veytune_search", json!([query]))?
    };
    let items = value
        .as_array()
        .ok_or_else(|| "youtubei.js search returned non-array".to_owned())?;
    Ok(items.iter().filter_map(video_from_json).collect())
}

/// Worker thread entry: owns the JS runtime for its whole lifetime.
pub fn run_worker(rx: Receiver<YtJsJob>) {
    let mut session: Option<Session> = None;
    while let Ok(job) = rx.recv() {
        match job {
            YtJsJob::Search {
                generation,
                query,
                url,
                cancel,
                ytdlp,
                reply,
            } => {
                let result = (|| -> Result<Vec<Video>, String> {
                    let session = ensure_session(&mut session)?;
                    search_with_session(session, &query, url.as_deref())
                })();
                let result = match result {
                    Ok(videos) => Ok(videos),
                    Err(error) => {
                        eprintln!(
                            "veytune: embedded youtubei.js failed ({error}); falling back to yt-dlp"
                        );
                        fallback_search(&ytdlp, &query, url.as_deref(), &cancel)
                    }
                };
                let _ = reply.send((generation, result));
            }
            YtJsJob::Comments {
                video_id,
                url,
                ytdlp,
                reply,
            } => {
                let result = (|| -> Result<Vec<Comment>, String> {
                    let session = ensure_session(&mut session)?;
                    let value = call(session, "__veytune_comments", json!([video_id]))?;
                    let items = value
                        .as_array()
                        .ok_or_else(|| "youtubei.js comments returned non-array".to_owned())?;
                    Ok(items.iter().filter_map(comment_from_json).collect())
                })();
                let result = match result {
                    Ok(comments) => Ok(comments),
                    Err(error) => {
                        eprintln!(
                            "veytune: embedded youtubei.js comments failed ({error}); falling back to yt-dlp"
                        );
                        ytdlp.comments(&url, 20).map_err(|e| e.to_string())
                    }
                };
                let _ = reply.send((video_id, result));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_mapping_tolerates_missing_fields() {
        let v = json!({
            "id": "dQw4w9W9roE",
            "title": "Never Gonna Give You Up",
            "uploader": "Rick Astley",
            "channel_id": "UCuAXFkgswL7iDtAIVKIGi0g",
            "duration": 213,
            "view_count": 1500000000,
            "thumbnail": "https://i.ytimg.com/vi/dQw4w9W9roE/hqdefault.jpg"
        });
        let video = video_from_json(&v).expect("mapped");
        assert_eq!(video.id, "dQw4w9W9roE");
        assert_eq!(video.uploader, "Rick Astley");
        assert_eq!(video.duration, Some(213.0));
        assert_eq!(video.view_count, Some(1_500_000_000));
        assert_eq!(
            video.channel_id.as_deref(),
            Some("UCuAXFkgswL7iDtAIVKIGi0g")
        );

        let sparse = json!({ "id": "abc" });
        let video = video_from_json(&sparse).expect("sparse maps");
        assert_eq!(video.title, "");
        assert_eq!(video.duration, None);
        assert!(video_from_json(&json!({ "title": "no id" })).is_none());
    }

    #[test]
    fn comment_mapping() {
        let c = json!({ "author": "@someone", "text": "great video", "likes": 42 });
        let comment = comment_from_json(&c).expect("mapped");
        assert_eq!(comment.author, "@someone");
        assert_eq!(comment.text, "great video");
        assert_eq!(comment.likes, Some(42));
        assert_eq!(comment.time, None);
    }
}
