use crate::{
    importer,
    model::{DownloadEvent, HistoryEntry, Video},
    player::{PlayerEvent, PlayerHandle},
    storage::{self, LibraryState, Settings},
    ytdlp::YtDlp,
};

mod browse;
mod downloads;
mod manage;
mod playback;
mod watch;
use eframe::egui::{self, Align, Color32, Layout, RichText, Stroke, Vec2};
use std::{
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
        Arc,
    },
    thread,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Search,
    Music,
    Gaming,
    Movies,
    Feed,
    Playlists,
    History,
    Downloads,
    Library,
    Settings,
    Watch,
}
struct DownloadTask {
    id: u64,
    video_id: String,
    title: String,
    progress: f32,
    status: String,
    finished: bool,
    failed: bool,
    cancel: Arc<AtomicBool>,
}

/// A search worker reply: `(generation, results)`.
type SearchReply = (u64, Result<Vec<Video>, String>);

/// A feed-refresh worker reply: `(generation, channel_id, videos)`.
type FeedReply = (u64, String, Result<Vec<Video>, String>);

/// One persistent, IPC-controlled mpv process plus its playback state.
/// The video surface is mpv's own window; transport controls and progress
/// live in this app's player bar (see `player` module docs).
/// Registry of every detached worker thread spawned by the UI:
/// version probe, search, downloads, feed refresh, import, thumbnail
/// fetches, and mpv-process reapers. Handles are reaped (joined when
/// finished) during normal operation and joined — bounded by a deadline —
/// in `shutdown` at app exit, so no worker is silently orphaned.
#[derive(Default)]
struct Workers {
    handles: Vec<thread::JoinHandle<()>>,
}

impl Workers {
    fn spawn<F>(&mut self, work: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.handles.push(thread::spawn(work));
    }

    /// Join and drop handles of finished threads; keep running ones.
    fn reap(&mut self) {
        let mut keep = Vec::with_capacity(self.handles.len());
        for handle in self.handles.drain(..) {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                keep.push(handle);
            }
        }
        self.handles = keep;
    }

    /// Wait (up to `timeout` total) for all registered threads to finish.
    /// Stragglers past the deadline are detached with a warning — at app
    /// exit the process ends regardless, and long workers (a yt-dlp call
    /// bounded by its own 60s timeout) cannot block shutdown forever.
    fn shutdown(&mut self, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            self.reap();
            if self.handles.is_empty() || std::time::Instant::now() >= deadline {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        if !self.handles.is_empty() {
            eprintln!(
                "rustube: {} worker thread(s) still running at shutdown; detaching",
                self.handles.len()
            );
            self.handles.clear();
        }
    }
}

/// Outcome of one toolbar render, applied by the caller afterwards
/// (keeps the controls function free of whole-`self` borrows).
#[derive(Default)]
struct PlayerActions {
    pip_toggle: bool,
    perf_toggle: bool,
    quality_toggle: bool,
    stop: bool,
    fullscreen_toggle: bool,
    quality_pick: Option<String>,
    perf_pick: Option<String>,
    pip_size: Option<u32>,
    screenshot_toggle: bool,
    screenshot_pick: Option<u32>,
}

struct PlayerSession {
    handle: PlayerHandle,
    events: std::sync::mpsc::Receiver<PlayerEvent>,
    child: std::process::Child,
    video_id: String,
    title: String,
    position: f64,
    duration: f64,
    paused: bool,
    ended: bool,
    speed: f64,
    loop_on: bool,
    fullscreen: bool,
    video_w: u32,
    video_h: u32,
    /// Seek target applied once the (re)loaded file reports a duration.
    seek_on_load: f64,
    last_saved_progress: f64,
}

/// Thumbnail hosts we are willing to fetch from (HTTPS only, no redirects
/// to elsewhere enforced by curl's host check here on the initial URL).
fn valid_thumbnail_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" || parsed.port().is_some() || !parsed.username().is_empty() {
        return false;
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    host == "i.ytimg.com"
        || host.ends_with(".ytimg.com")
        || host.ends_with(".googleusercontent.com")
        || host.ends_with(".ggpht.com")
        || host == "dearrow-thumb.ajay.app"
}

fn decode_thumbnail(bytes: &[u8]) -> Option<egui::ColorImage> {
    let image = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?
        .to_rgba8();
    let (width, height) = image.dimensions();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        image.as_raw(),
    ))
}

/// YouTube-style compact counts: 999, 1.2K, 3.4M, 1.1B.
pub(super) fn fmt_compact(count: u64) -> String {
    const UNITS: [&str; 4] = ["", "K", "M", "B"];
    let mut value = count as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < 3 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{count}")
    } else if value >= 10.0 {
        format!("{:.0}{}", value, UNITS[unit])
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

/// Relative age for a Unix-seconds timestamp: "3 days ago", "2 months ago".
pub(super) fn age_label(timestamp_secs: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(timestamp_secs);
    let diff = (now - timestamp_secs).max(0);
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    match diff {
        d if d < HOUR => {
            let n = (d / MINUTE).max(1);
            format!("{n} minute{} ago", if n == 1 { "" } else { "s" })
        }
        d if d < DAY => {
            let n = d / HOUR;
            format!("{n} hour{} ago", if n == 1 { "" } else { "s" })
        }
        d if d < 30 * DAY => {
            let n = d / DAY;
            format!("{n} day{} ago", if n == 1 { "" } else { "s" })
        }
        d if d < 365 * DAY => {
            let n = d / (30 * DAY);
            format!("{n} month{} ago", if n == 1 { "" } else { "s" })
        }
        d => {
            let n = d / (365 * DAY);
            format!("{n} year{} ago", if n == 1 { "" } else { "s" })
        }
    }
}

/// Circular channel avatar placeholder: filled circle + initial letter.
pub(super) fn draw_avatar(ui: &mut egui::Ui, name: &str, size: f32) {
    let initial = name.chars().next().unwrap_or('?').to_ascii_uppercase();
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    let painter = ui.painter();
    painter.circle_filled(rect.center(), size / 2.0, Color32::from_rgb(63, 63, 63));
    let text = initial.to_string();
    let galley = painter.layout_no_wrap(
        text,
        egui::FontId::proportional(size * 0.5),
        Color32::from_rgb(241, 241, 241),
    );
    painter.galley(rect.center() - galley.size() / 2.0, galley, Color32::WHITE);
}

/// Cover-crop UVs: centre-crop the source so it fills `dst` without
/// distortion (hqdefault thumbs are 4:3, cards are 16:9).
pub(super) fn cover_uv(src_size: egui::Vec2, dst: egui::Rect) -> egui::Rect {
    if src_size.x <= 0.0 || src_size.y <= 0.0 || dst.height() <= 0.0 {
        return egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    }
    let src_aspect = src_size.x / src_size.y;
    let dst_aspect = dst.width() / dst.height();
    if src_aspect > dst_aspect {
        let keep_w = dst_aspect / src_aspect;
        let x0 = (1.0 - keep_w) / 2.0;
        egui::Rect::from_min_max(egui::pos2(x0, 0.0), egui::pos2(x0 + keep_w, 1.0))
    } else {
        let keep_h = src_aspect / dst_aspect;
        let y0 = (1.0 - keep_h) / 2.0;
        egui::Rect::from_min_max(egui::pos2(0.0, y0), egui::pos2(1.0, y0 + keep_h))
    }
}

/// Thumbnail-only rendering (16:9, duration badge). Returns clicked.
pub(super) fn draw_thumbnail(
    ui: &mut egui::Ui,
    video: &Video,
    texture: Option<(&egui::TextureHandle, egui::Vec2)>,
    width: f32,
) -> bool {
    let mut clicked = false;
    let thumb_h = width * 9.0 / 16.0;
    let (rect, response) =
        ui.allocate_exact_size(egui::Vec2::new(width, thumb_h), egui::Sense::click());
    if response.clicked() {
        clicked = true;
    }
    let painter = ui.painter().clone();
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(3),
        Color32::from_rgb(31, 31, 31),
    );
    match texture {
        Some((texture, size)) => {
            painter.image(texture.id(), rect, cover_uv(size, rect), Color32::WHITE);
        }
        None => {
            let galley = painter.layout_no_wrap(
                "▶".to_owned(),
                egui::FontId::proportional(26.0),
                Color32::from_gray(110),
            );
            painter.galley(
                rect.center() - galley.size() / 2.0,
                galley,
                Color32::from_gray(110),
            );
        }
    }
    // Duration badge (bottom-right, YouTube-style).
    let badge = video.duration_label();
    if badge != "Duration unavailable" {
        let galley =
            painter.layout_no_wrap(badge, egui::FontId::proportional(10.0), Color32::WHITE);
        let badge_rect = egui::Rect::from_min_size(
            egui::pos2(
                rect.right() - galley.size().x - 12.0,
                rect.bottom() - galley.size().y - 10.0,
            ),
            galley.size() + egui::Vec2::new(8.0, 3.0),
        );
        painter.rect_filled(
            badge_rect,
            egui::CornerRadius::same(3),
            Color32::from_black_alpha(200),
        );
        painter.galley(
            badge_rect.center() - galley.size() / 2.0,
            galley,
            Color32::WHITE,
        );
    }
    clicked
}

/// YouTube-style video card: 16:9 thumbnail with duration badge, title,
/// channel row and compact meta. Returns true when clicked.
pub(super) fn draw_video_card(
    ui: &mut egui::Ui,
    video: &Video,
    texture: Option<(&egui::TextureHandle, egui::Vec2)>,
    width: f32,
) -> bool {
    let mut clicked = false;
    ui.vertical(|ui| {
        ui.set_width(width);
        clicked = draw_thumbnail(ui, video, texture, width);
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let channel = if video.uploader.is_empty() {
                "Unknown channel"
            } else {
                &video.uploader
            };
            draw_avatar(ui, channel, 30.0);
            ui.add_space(4.0);
            ui.vertical(|ui| {
                let title_resp = ui.add(
                    egui::Label::new(RichText::new(video.title.as_str()).size(11.0).strong())
                        .sense(egui::Sense::click()),
                );
                if title_resp.clicked() {
                    clicked = true;
                }
                ui.label(
                    RichText::new(channel)
                        .size(9.5)
                        .color(Color32::from_rgb(170, 170, 170)),
                );
                let mut meta = video.duration_label();
                if let Some(views) = video.view_count {
                    meta = format!("{} views", fmt_compact(views));
                }
                if let Some(ts) = video.timestamp {
                    meta.push_str(&format!(" · {}", age_label(ts)));
                }
                ui.label(
                    RichText::new(meta)
                        .size(9.5)
                        .color(Color32::from_rgb(170, 170, 170)),
                );
            });
        });
    });
    clicked
}

/// Shared state for a category-browse feed tab (Music/Gaming/Movies).
#[derive(Default)]
struct CategoryFeed {
    videos: Vec<Video>,
    loading: bool,
    tried: bool,
    error: Option<String>,
    receiver: Option<Receiver<Result<Vec<Video>, String>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CategoryKind {
    Music,
    Gaming,
    Movies,
}

impl CategoryKind {
    fn title(self) -> &'static str {
        match self {
            CategoryKind::Music => "YouTube Music",
            CategoryKind::Gaming => "YouTube Gaming",
            CategoryKind::Movies => "YouTube Movies",
        }
    }
    fn label(self) -> &'static str {
        match self {
            CategoryKind::Music => "music",
            CategoryKind::Gaming => "gaming",
            CategoryKind::Movies => "movies",
        }
    }
}

pub struct RustubeApp {
    ytdlp: YtDlp,
    yt_dlp_version: Option<String>,
    query: String,
    videos: Vec<Video>,
    /// `(generation, result)` — a reply whose generation is no longer
    /// current (superseded by a newer search or cancelled) is discarded,
    /// so a slow stale query cannot overwrite fresh results.
    search_receiver: Option<Receiver<SearchReply>>,
    search_cancel: Option<Arc<AtomicBool>>,
    search_generation: u64,
    download_sender: Sender<DownloadEvent>,
    download_receiver: Receiver<DownloadEvent>,
    /// `None` once the version probe has answered (or its thread died):
    /// polling a disconnected channel every frame is wasted work.
    version_receiver: Option<Receiver<Result<String, String>>>,
    version_checked: bool,
    downloads: Vec<DownloadTask>,
    next_task_id: u64,
    settings: Settings,
    download_directory_edit: String,
    current_tab: Tab,
    busy: bool,
    status_message: String,
    error_message: Option<String>,
    /// Subscriptions + history (native `library.json`, legacy-imported or
    /// recorded locally when a video is played).
    library: LibraryState,
    /// Cached media-file listing for the Library tab. Refreshing this on
    /// every egui frame (the previous behaviour) meant a `read_dir` +
    /// sort + allocations 60×/second; it only changes on refresh events.
    library_files: Vec<PathBuf>,
    import_receiver: Option<Receiver<Result<importer::ImportData, String>>>,
    /// Feed-refresh worker replies: `(generation, channel_id, result)`.
    feed_receiver: Option<Receiver<FeedReply>>,
    feed_cancel: Option<Arc<AtomicBool>>,
    feed_generation: u64,
    feed_status: String,
    feed_done: usize,
    feed_total: usize,
    feed_added: usize,
    feed_failed: usize,
    /// Last submitted search text + whether it was a URL (history rules).
    search_text: String,
    search_was_url: bool,
    /// Integrated mpv session, if one is running.
    player: Option<PlayerSession>,
    /// X11 top-level window ID (for mpv --wid embedding), if on X11.
    x11_parent: Option<u64>,
    /// Embedded mpv child window, if created.
    embed: Option<crate::player::X11Embed>,
    embed_failed: bool,
    /// Physical-pixel rect of the Watch page player area (last frame).
    video_rect: Option<(i32, i32, u32, u32)>,
    /// Hysteresis state for the pinned player (see watch.rs capture):
    /// pin threshold and unpin threshold differ by a dead band so
    /// wheel jitter at the boundary can't flip the state per-frame.
    player_pinned: bool,
    /// Previous frame's tab, for auto-PiP transitions.
    prev_tab: Tab,
    /// Counter for unique mpv IPC socket paths.
    mpv_counter: u64,
    /// Position to seek to after a quality-change respawn.
    pending_seek: f64,
    /// All detached worker threads (see `Workers`).
    workers: Workers,
    /// YouTube-style layout state.
    sidebar_collapsed: bool,
    searched: bool,
    watch: Option<Video>,
    watch_queue: Vec<Video>,
    /// Decoded thumbnail textures by video ID.
    thumbnails: std::collections::HashMap<String, (egui::TextureHandle, egui::Vec2)>,
    thumb_loading: std::collections::HashSet<String>,
    thumb_failed: std::collections::HashSet<String>,
    thumb_sender: Sender<(String, Result<egui::ColorImage, String>)>,
    thumb_receiver: Receiver<(String, Result<egui::ColorImage, String>)>,
    /// Picture-in-picture mode (X11 embed floating window).
    pip: bool,
    /// Embedded fullscreen: app window itself is fullscreen and only
    /// the video surface is drawn (mpv's fullscreen property is a no-op
    /// on a --wid child window).
    player_fullscreen: bool,
    dearrow_sender: Sender<(String, Option<crate::dearrow::Branding>)>,
    dearrow_receiver: Receiver<(String, Option<crate::dearrow::Branding>)>,
    /// Branding for the currently-watched video: `(video_id, branding)`.
    dearrow_state: Option<(String, crate::dearrow::Branding)>,
    comments_sender: Sender<(String, Result<Vec<crate::model::Comment>, String>)>,
    comments_receiver: Receiver<(String, Result<Vec<crate::model::Comment>, String>)>,
    comments: Vec<crate::model::Comment>,
    comments_loading: bool,
    comments_for: Option<String>,
    new_playlist_name: String,
    renaming_playlist: Option<String>,
    rename_text: String,
    delete_confirm: Option<String>,
    invidious_instance_edit: String,
    music_feed: CategoryFeed,
    gaming_feed: CategoryFeed,
    movies_feed: CategoryFeed,
    history_confirm_clear: bool,
    quality_open: bool,
    perf_open: bool,
    screenshot_open: bool,
    screenshot_receiver: Option<Receiver<Result<PathBuf, String>>>,
    egui_ctx: egui::Context,
}

/// Per-user private runtime directory: `$XDG_RUNTIME_DIR/rustube`,
/// created (if needed) with mode 0700 on the subdirectory only —
/// the shared runtime dir itself is never chmodded. Returns None
/// when no runtime dir exists (rare on desktop Linux); callers
/// refuse predictable shared-/tmp paths instead of falling back
/// to them (mpv IPC), or degrade to the public temp dir for
/// inherently ephemeral files (screenshots).
fn private_runtime_dir() -> Option<PathBuf> {
    let dir = dirs::runtime_dir()?.join("rustube");
    #[cfg(unix)]
    {
        use std::io::ErrorKind;
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        // Create with the final mode (no umask window), then enforce
        // it in case the directory pre-existed with looser modes.
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        if std::fs::create_dir_all(&dir).is_err() {
            return None;
        }
    }
    Some(dir)
}

/// Interpret pill input as an address when it looks like one: full or
/// bare YouTube URLs (watch/shorts/embed/live/youtu.be), bare video
/// IDs, or any scheme-ful URL. Returns the URL to resolve, or None to
/// treat the input as search text.
fn normalize_address_input(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.contains(char::is_whitespace) {
        return None;
    }
    let is_id = |s: &str| {
        s.len() == 11
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    // Bare video ID (require a digit/_/-/uppercase so plain 11-letter
    // words still search as text).
    if is_id(t)
        && t.bytes()
            .any(|b| b.is_ascii_digit() || b == b'_' || b == b'-' || b.is_ascii_uppercase())
    {
        return Some(format!("https://www.youtube.com/watch?v={t}"));
    }
    let stripped = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))
        .unwrap_or(t);
    let had_scheme = stripped.len() != t.len();
    let host = stripped
        .split('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let yt_host = matches!(
        host.as_str(),
        "youtube.com"
            | "www.youtube.com"
            | "m.youtube.com"
            | "music.youtube.com"
            | "youtu.be"
            | "www.youtu.be"
            | "youtube-nocookie.com"
            | "www.youtube-nocookie.com"
    );
    if yt_host {
        let path = stripped[host.len()..]
            .split(['?', '#'])
            .next()
            .unwrap_or("");
        let segments: Vec<&str> = path.split('/').collect();
        let mut id: Option<&str> = None;
        if host.contains("youtu.be") {
            id = segments.get(1).copied();
        } else if segments.get(1) == Some(&"watch") {
            id = stripped
                .split('?')
                .nth(1)
                .and_then(|q| q.split('&').find_map(|pair| pair.strip_prefix("v=")));
        } else if matches!(
            segments.get(1).copied(),
            Some("shorts" | "embed" | "live" | "v")
        ) {
            id = segments.get(2).copied();
        }
        if let Some(id) = id.filter(|id| is_id(id)) {
            return Some(format!("https://www.youtube.com/watch?v={id}"));
        }
        return Some(format!("https://{stripped}"));
    }
    if had_scheme {
        Some(t.to_owned())
    } else {
        None
    }
}

impl RustubeApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // Compact, low-contrast dark theme: dense spacing, small radii,
        // thin scrollbars, one restrained red accent used sparingly.
        let mut visuals = egui::Visuals::dark();
        visuals.window_fill = Color32::from_rgb(23, 24, 29);
        visuals.panel_fill = Color32::from_rgb(18, 19, 23);
        visuals.extreme_bg_color = Color32::from_rgb(13, 14, 17);
        visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(27, 28, 34);
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(34, 36, 42);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(45, 47, 55);
        visuals.widgets.active.bg_fill = Color32::from_rgb(56, 59, 69);
        visuals.selection.bg_fill = Color32::from_rgb(172, 44, 54);
        visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(3);
        visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(3);
        visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(3);
        visuals.widgets.active.corner_radius = egui::CornerRadius::same(3);
        cc.egui_ctx.set_visuals(visuals);
        // Default font: Noto Sans (noto-fonts package) when present,
        // first in the proportional family; DejaVu remains as fallback
        // for icon glyphs (⌂ ▦ ♫ …) Noto may lack. Silently skipped
        // where the files are absent.
        {
            let mut fonts = egui::FontDefinitions::default();
            let load_into =
                |fonts: &mut egui::FontDefinitions, name: &str, paths: &[&str]| -> bool {
                    for path in paths {
                        if let Ok(bytes) = std::fs::read(path) {
                            fonts.font_data.insert(
                                name.into(),
                                std::sync::Arc::new(egui::FontData::from_owned(bytes)),
                            );
                            return true;
                        }
                    }
                    false
                };
            let noto = load_into(
                &mut fonts,
                "noto",
                &[
                    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
                    "/usr/share/fonts/TTF/NotoSans-Regular.ttf",
                ],
            );
            let noto_cjk = load_into(
                &mut fonts,
                "noto-cjk",
                &[
                    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
                    "/usr/share/fonts/noto/NotoSansCJK-Regular.ttc",
                    "/usr/share/fonts/TTF/NotoSansCJK-Regular.ttc",
                ],
            );
            let noto_cjk_bold = load_into(
                &mut fonts,
                "noto-cjk-bold",
                &[
                    "/usr/share/fonts/noto-cjk/NotoSansCJK-Bold.ttc",
                    "/usr/share/fonts/noto/NotoSansCJK-Bold.ttc",
                    "/usr/share/fonts/TTF/NotoSansCJK-Bold.ttc",
                ],
            );
            let noto_bold = load_into(
                &mut fonts,
                "noto-bold",
                &[
                    "/usr/share/fonts/noto/NotoSans-Bold.ttf",
                    "/usr/share/fonts/TTF/NotoSans-Bold.ttf",
                ],
            );
            let dejavu = load_into(
                &mut fonts,
                "dejavu",
                &["/usr/share/fonts/TTF/DejaVuSans.ttf"],
            );
            let dejavu_bold = load_into(
                &mut fonts,
                "dejavu-bold",
                &["/usr/share/fonts/TTF/DejaVuSans-Bold.ttf"],
            );
            let noto_mono = load_into(
                &mut fonts,
                "noto-mono",
                &[
                    "/usr/share/fonts/noto/NotoSansMono-Regular.ttf",
                    "/usr/share/fonts/TTF/NotoSansMono-Regular.ttf",
                ],
            );
            let _ = (noto_bold, noto_cjk_bold, dejavu_bold);
            let family = fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default();
            if noto {
                family.insert(0, "noto".into());
            }
            if noto_cjk {
                family.insert(if noto { 1 } else { 0 }, "noto-cjk".into());
            }
            if dejavu {
                family.push("dejavu".into());
            }
            if dejavu_bold {
                family.push("dejavu-bold".into());
            }
            if noto_mono {
                fonts
                    .families
                    .entry(egui::FontFamily::Monospace)
                    .or_default()
                    .insert(0, "noto-mono".into());
            }
            cc.egui_ctx.set_fonts(fonts);
        }
        cc.egui_ctx.style_mut(|style| {
            style
                .text_styles
                .insert(egui::TextStyle::Body, egui::FontId::proportional(11.0));
            style
                .text_styles
                .insert(egui::TextStyle::Button, egui::FontId::proportional(11.0));
            style
                .text_styles
                .insert(egui::TextStyle::Small, egui::FontId::proportional(9.0));
            style.spacing.item_spacing = Vec2::new(8.0, 6.0);
            style.spacing.button_padding = Vec2::new(9.0, 5.0);
            style.visuals.window_stroke = Stroke::new(1.0_f32, Color32::from_rgb(46, 48, 56));
        });

        let x11_parent = {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            cc.window_handle()
                .ok()
                .and_then(|handle| match handle.as_raw() {
                    RawWindowHandle::Xlib(x) => Some(x.window),
                    RawWindowHandle::Xcb(x) => Some(x.window.get() as u64),
                    _ => None,
                })
        };
        let (thumb_tx, thumb_rx) = mpsc::channel();
        let (dearrow_tx, dearrow_rx) = mpsc::channel();
        let (comments_tx, comments_rx) = mpsc::channel();
        let settings = storage::load_settings();
        let download_directory_edit = settings.download_directory.clone();
        let invidious_instance_edit = settings.invidious_instance.clone();
        let (download_sender, download_receiver) = mpsc::channel();
        let ytdlp = YtDlp::new();
        let version_probe = ytdlp.clone();
        let (version_tx, version_rx) = mpsc::channel();
        let mut workers = Workers::default();
        workers.spawn(move || {
            let result = version_probe.version().map_err(|error| error.to_string());
            let _ = version_tx.send(result);
        });

        let library = storage::load_library();

        Self {
            ytdlp,
            yt_dlp_version: None,
            query: String::new(),
            videos: Vec::new(),
            search_receiver: None,
            search_cancel: None,
            search_generation: 0,
            download_sender,
            download_receiver,
            version_receiver: Some(version_rx),
            version_checked: false,
            downloads: Vec::new(),
            next_task_id: 1,
            settings,
            download_directory_edit,
            current_tab: Tab::Search,
            busy: false,
            status_message: "Ready".to_owned(),
            error_message: None,
            library_files: Vec::new(),
            library,
            import_receiver: None,
            feed_receiver: None,
            feed_cancel: None,
            feed_generation: 0,
            feed_status: String::new(),
            feed_done: 0,
            feed_total: 0,
            feed_added: 0,
            feed_failed: 0,
            search_text: String::new(),
            search_was_url: false,
            player: None,
            x11_parent,
            embed: None,
            embed_failed: false,
            video_rect: None,
            player_pinned: false,
            prev_tab: Tab::Search,
            mpv_counter: 0,
            pending_seek: 0.0,
            workers,
            sidebar_collapsed: false,
            searched: false,
            watch: None,
            watch_queue: Vec::new(),
            thumbnails: std::collections::HashMap::new(),
            thumb_loading: std::collections::HashSet::new(),
            thumb_failed: std::collections::HashSet::new(),
            thumb_sender: thumb_tx,
            thumb_receiver: thumb_rx,
            pip: false,
            player_fullscreen: false,
            dearrow_sender: dearrow_tx,
            dearrow_receiver: dearrow_rx,
            dearrow_state: None,
            comments_sender: comments_tx,
            comments_receiver: comments_rx,
            comments: Vec::new(),
            comments_loading: false,
            comments_for: None,
            new_playlist_name: String::new(),
            renaming_playlist: None,
            rename_text: String::new(),
            delete_confirm: None,
            invidious_instance_edit,
            music_feed: CategoryFeed::default(),
            gaming_feed: CategoryFeed::default(),
            movies_feed: CategoryFeed::default(),
            history_confirm_clear: false,
            quality_open: false,
            perf_open: false,
            screenshot_open: false,
            screenshot_receiver: None,
            egui_ctx: cc.egui_ctx.clone(),
        }
    }

    fn refresh_library_files(&mut self) {
        let directory = PathBuf::from(self.settings.download_directory.trim());
        self.library_files = match std::fs::read_dir(&directory) {
            Ok(entries) => {
                let mut files: Vec<PathBuf> = entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.is_file()
                            && path.extension().is_some_and(|extension| {
                                matches!(
                                    extension.to_string_lossy().to_ascii_lowercase().as_str(),
                                    "mkv" | "mp4" | "webm" | "m4a" | "mp3" | "opus" | "wav"
                                )
                            })
                    })
                    .collect();
                files.sort();
                files
            }
            Err(_) => Vec::new(),
        };
    }

    /// Record a play in local history (newest first, capped). Best-effort:
    /// a failed write keeps the in-memory entry and the next record retries
    /// persistence; it must never block playback.
    fn record_history(&mut self, video: &Video) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        self.library.history.retain(|h| h.video_id != video.id);
        self.library.history.insert(
            0,
            HistoryEntry {
                video_id: video.id.clone(),
                title: video.title.clone(),
                author: video.uploader.clone(),
                author_id: video.channel_id.clone().unwrap_or_default(),
                time_watched: now,
                duration: video.duration,
                view_count: video.view_count,
                watch_progress: None,
            },
        );
        self.library.history.truncate(500);
        if let Err(error) = storage::save_library(&self.library) {
            eprintln!("rustube: could not persist history: {error}");
        }
    }

    fn start_search(&mut self) {
        let query = self.query.trim().to_owned();
        if query.is_empty() {
            self.error_message = Some("Enter a search term first".to_owned());
            return;
        }
        // Bring the user to the results (spinner, then rows) wherever
        // they submitted from — otherwise a search started from Watch/
        // Settings/etc. runs invisibly, and clicking Home afterwards
        // resets `searched`, making the results unreachable: Enter
        // appeared to do nothing.
        self.current_tab = Tab::Search;

        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        let address = normalize_address_input(&query);
        let is_url = address.is_some();
        self.search_text = query.clone();
        self.search_was_url = is_url;
        let (sender, receiver) = mpsc::channel();
        let ytdlp = self.ytdlp.clone();
        let invidious = self
            .settings
            .invidious_enabled
            .then(|| self.settings.invidious_instance.clone());
        // Kill any superseded search's yt-dlp child instead of letting it
        // burn a full extraction in the background.
        if let Some(previous) = &self.search_cancel {
            previous.store(true, Ordering::Relaxed);
        }
        let search_cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Some(search_cancel.clone());
        self.workers.spawn(move || {
            // Addresses (bare or scheme-ful) resolve through video_info
            // instead of being treated as search text.
            let result = if let Some(url) = &address {
                ytdlp
                    .video_info_with_cancel(url, &search_cancel)
                    .map(|video| vec![video])
            } else if let Some(instance) = &invidious {
                crate::invidious::search(instance, &query, 20)
            } else {
                ytdlp.search_with_cancel(&query, 20, &search_cancel)
            }
            .map_err(|error| error.to_string());
            let _ = sender.send((generation, result));
        });
        self.search_receiver = Some(receiver);
        self.busy = true;
        self.error_message = None;
        self.status_message = if is_url {
            "Resolving video URL…".to_owned()
        } else {
            // `self.query` may have been edited while the search runs; the
            // query the worker is using was moved into the closure.
            format!("Searching for “{}”…", self.query.trim())
        };
    }

    /// Import legacy Electron/NeDB data (read-only) on a worker thread.
    fn start_import(&mut self) {
        if self.import_receiver.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.workers.spawn(move || {
            let _ = sender.send(importer::import().map_err(|e| e.to_string()));
        });
        self.import_receiver = Some(receiver);
        self.status_message = format!(
            "Importing legacy data from {} (read-only)…",
            importer::legacy_user_data_dir().display()
        );
        self.error_message = None;
    }

    fn save_library_best_effort(&mut self) {
        if let Err(error) = storage::save_library(&self.library) {
            eprintln!("rustube: could not persist library: {error}");
        }
    }

    /// Channel IDs visible under the active profile (all subscriptions
    /// when the profile has none recorded, e.g. pre-import state).
    fn active_channel_ids(&self) -> Vec<String> {
        match self.library.active_profile(&self.settings.active_profile) {
            Some(profile) if !profile.channel_ids.is_empty() => profile
                .channel_ids
                .iter()
                .filter(|id| self.library.subscriptions.iter().any(|c| &c.id == *id))
                .cloned()
                .collect(),
            _ => self
                .library
                .subscriptions
                .iter()
                .map(|c| c.id.clone())
                .collect(),
        }
    }

    fn subscribe(&mut self, channel_id: String, name: String) {
        let channel = crate::model::Channel {
            id: channel_id.clone(),
            name,
            thumbnail: None,
        };
        if self.library.subscribe(channel) {
            if let Some(profile) = self
                .library
                .profiles
                .iter_mut()
                .find(|p| p.id == self.settings.active_profile)
            {
                if !profile.channel_ids.contains(&channel_id) {
                    profile.channel_ids.push(channel_id);
                }
            }
            self.save_library_best_effort();
            self.status_message = "Subscribed".to_owned();
        }
    }

    fn add_to_favorites(&mut self, video: &Video) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let target = if self.library.playlists.iter().any(|p| p.id == "favorites") {
            Some("favorites".to_owned())
        } else {
            self.library.playlists.first().map(|p| p.id.clone())
        };
        match target {
            Some(playlist_id) => {
                let added = self.library.add_to_playlist(
                    &playlist_id,
                    crate::model::PlaylistVideo {
                        video_id: video.id.clone(),
                        title: video.title.clone(),
                        author: video.uploader.clone(),
                        author_id: video.channel_id.clone().unwrap_or_default(),
                        duration: video.duration,
                        time_added: now_ms,
                    },
                );
                if added {
                    self.save_library_best_effort();
                    self.status_message = "Added to playlist".to_owned();
                } else {
                    self.status_message = "Already in playlist".to_owned();
                }
            }
            None => {
                self.error_message = Some(
                    "No playlist exists yet — import legacy playlists or add one later".to_owned(),
                );
            }
        }
    }

    /// Refresh subscription feeds: one sequential yt-dlp invocation per
    /// subscribed channel on a worker thread, results merged into the
    /// persistent feed cache as they arrive. Cancellable between channels.
    fn start_feed_refresh(&mut self) {
        if self.feed_receiver.is_some() {
            return;
        }
        let channel_ids = self.active_channel_ids();
        if channel_ids.is_empty() {
            self.error_message =
                Some("Subscribe to channels first (or import legacy data)".to_owned());
            return;
        }
        self.feed_generation = self.feed_generation.wrapping_add(1);
        let generation = self.feed_generation;
        self.feed_total = channel_ids.len();
        self.feed_done = 0;
        self.feed_added = 0;
        self.feed_failed = 0;
        self.feed_status = format!("Refreshing {} channels…", channel_ids.len());
        let cancel = Arc::new(AtomicBool::new(false));
        self.feed_cancel = Some(cancel.clone());
        let (sender, receiver) = mpsc::channel();
        let ytdlp = self.ytdlp.clone();
        let invidious = self
            .settings
            .invidious_enabled
            .then(|| self.settings.invidious_instance.clone());
        self.workers.spawn(move || {
            // Bounded parallelism (4 workers pulling from a shared index):
            // 58 sequential yt-dlp calls take ~2 minutes; 4-way concurrent
            // takes ~30s without hammering YouTube like unbounded fan-out.
            let next = std::sync::atomic::AtomicUsize::new(0);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    let sender = &sender;
                    let next = &next;
                    let cancel = &cancel;
                    let ytdlp = &ytdlp;
                    let invidious = &invidious;
                    let channel_ids = &channel_ids;
                    scope.spawn(move || loop {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(channel_id) = channel_ids.get(index) else {
                            break;
                        };
                        let result = match invidious {
                            Some(instance) => {
                                crate::invidious::channel_videos(instance, channel_id, 5)
                            }
                            None => ytdlp.channel_videos(channel_id, 5),
                        }
                        .map_err(|e| e.to_string());
                        let _ = sender.send((generation, channel_id.clone(), result));
                    });
                }
            });
        });
        self.feed_receiver = Some(receiver);
        self.error_message = None;
    }

    fn receive_background_events(&mut self, ctx: &egui::Context) {
        self.workers.reap();
        self.receive_thumbnails(ctx);
        // `.as_ref().map(...)` materialises the result as an owned value
        // first, so the arms below may assign `self.*_receiver = None`.
        if let Some(version_result) = self.version_receiver.as_ref().map(Receiver::try_recv) {
            match version_result {
                Ok(Ok(version)) => {
                    self.yt_dlp_version = Some(version);
                    self.version_checked = true;
                    self.version_receiver = None;
                    if self
                        .error_message
                        .as_deref()
                        .is_some_and(|message| message.starts_with("yt-dlp not found:"))
                    {
                        self.error_message = None;
                    }
                }
                Ok(Err(error)) => {
                    self.yt_dlp_version = Some("not installed".to_owned());
                    self.version_checked = true;
                    self.version_receiver = None;
                    self.error_message = Some(format!("yt-dlp not found: {error}"));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.version_checked = true;
                    self.version_receiver = None;
                    if self.yt_dlp_version.is_none() {
                        self.yt_dlp_version = Some("not detected".to_owned());
                        self.error_message =
                            Some("Could not check the yt-dlp installation".to_owned());
                    }
                }
            }
        }

        if let Some(search_result) = self.search_receiver.as_ref().map(Receiver::try_recv) {
            match search_result {
                Ok((generation, Ok(videos))) => {
                    self.search_receiver = None;
                    // Stale reply (newer search started, or user cancelled):
                    // discard silently instead of clobbering current state.
                    if generation == self.search_generation {
                        self.videos = videos;
                        self.searched = true;
                        self.busy = false;
                        self.status_message = format!("{} results", self.videos.len());
                        self.error_message = None;
                        if self.search_was_url {
                            if let Some(video) = self.videos.first().cloned() {
                                let queue = self.videos.clone();
                                self.open_watch(video, queue);
                            }
                        } else {
                            let now_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as i64)
                                .unwrap_or(0);
                            let query = self.search_text.clone();
                            self.library.record_search(&query, now_ms);
                            self.save_library_best_effort();
                        }
                    }
                }
                Ok((generation, Err(error))) => {
                    self.search_receiver = None;
                    if generation == self.search_generation {
                        self.busy = false;
                        self.status_message = "Search failed".to_owned();
                        self.error_message = Some(error);
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.busy = false;
                    self.error_message = Some("The search worker stopped unexpectedly".to_owned());
                    self.search_receiver = None;
                }
            }
        }

        if let Some(import_result) = self.import_receiver.as_ref().map(Receiver::try_recv) {
            match import_result {
                Ok(Ok(mut data)) => {
                    self.import_receiver = None;
                    let report = std::mem::take(&mut data.report);
                    // Portable settings subset applies before the library merge.
                    if let Some(height) = data.settings_hint.max_height {
                        self.settings.max_height = height;
                    }
                    if let Some(profile) = data.settings_hint.active_profile.clone() {
                        self.settings.active_profile = profile;
                    }
                    match storage::save_settings(&self.settings) {
                        Ok(()) => {}
                        Err(error) => {
                            eprintln!("rustube: could not save imported settings: {error}")
                        }
                    }
                    let stats = self.library.merge_import(data);
                    match storage::save_library(&self.library) {
                        Ok(()) => {
                            self.status_message = format!(
                                "Imported {} subscriptions, {} history, {} profiles, {} playlists ({} videos), \
                                 {} search entries, {} feed videos (legacy found: {} subs / {} history / {} playlists; \
                                 {} malformed lines skipped, {} operator-update lines skipped{})",
                                stats.channels,
                                stats.history,
                                stats.profiles,
                                stats.playlists,
                                report.playlist_video_count,
                                stats.search_history,
                                stats.feed_videos,
                                report.subscription_count,
                                report.history_count,
                                report.playlist_count,
                                report.malformed_lines,
                                report.skipped_operator_lines,
                                if report.missing_files.is_empty() {
                                    String::new()
                                } else {
                                    format!("; missing: {}", report.missing_files.join(", "))
                                },
                            );
                            self.error_message = None;
                        }
                        Err(error) => {
                            self.error_message =
                                Some(format!("Imported data could not be saved: {error}"));
                        }
                    }
                }
                Ok(Err(error)) => {
                    self.import_receiver = None;
                    self.error_message = Some(format!("Legacy import failed: {error}"));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.import_receiver = None;
                    self.error_message = Some("The import worker stopped unexpectedly".to_owned());
                }
            }
        }

        if let Some(r) = self.screenshot_receiver.as_ref().map(Receiver::try_recv) {
            match r {
                Ok(Ok(path)) => {
                    self.screenshot_receiver = None;
                    self.status_message = format!("Screenshot saved: {}", path.display());
                }
                Ok(Err(e)) => {
                    self.screenshot_receiver = None;
                    self.error_message = Some(format!("Screenshot failed: {e}"));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.screenshot_receiver = None;
                }
            }
        }

        while let Ok((video_id, Some(branding))) = self.dearrow_receiver.try_recv() {
            let is_current = self.watch.as_ref().is_some_and(|w| w.id == video_id);
            if is_current {
                self.dearrow_state = Some((video_id, branding));
            }
        }

        while let Ok((video_id, result)) = self.comments_receiver.try_recv() {
            if self.comments_for.as_deref() != Some(video_id.as_str()) {
                continue;
            }
            self.comments_loading = false;
            match result {
                Ok(comments) => {
                    self.status_message = format!("Loaded {} comments", comments.len());
                    self.comments = comments;
                }
                Err(error) => self.error_message = Some(error),
            }
        }

        for kind in [
            CategoryKind::Music,
            CategoryKind::Gaming,
            CategoryKind::Movies,
        ] {
            let polled = {
                let feed = self.feed_mut(kind);
                feed.receiver.as_ref().map(Receiver::try_recv)
            };
            if let Some(result) = polled {
                match result {
                    Ok(Ok(videos)) => {
                        let count = videos.len();
                        {
                            let feed = self.feed_mut(kind);
                            feed.receiver = None;
                            feed.loading = false;
                            feed.videos = videos;
                        }
                        self.status_message = format!("Loaded {} {} videos", count, kind.label());
                    }
                    Ok(Err(error)) => {
                        {
                            let feed = self.feed_mut(kind);
                            feed.receiver = None;
                            feed.loading = false;
                            feed.error = Some(error.clone());
                        }
                        self.error_message = Some(error);
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => {
                        let feed = self.feed_mut(kind);
                        feed.receiver = None;
                        feed.loading = false;
                    }
                }
            }
        }

        // Integrated mpv player events.
        if self.player.is_some() {
            let mut drained: Vec<PlayerEvent> = Vec::new();
            let mut disconnected = false;
            if let Some(session) = &self.player {
                loop {
                    match session.events.try_recv() {
                        Ok(event) => drained.push(event),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
            }
            let mut ended = false;
            for event in drained {
                match event {
                    PlayerEvent::Property { name, value } => {
                        if let Some(session) = &mut self.player {
                            match name.as_str() {
                                "time-pos" => {
                                    if let Some(v) = value.as_f64() {
                                        session.position = v;
                                    }
                                }
                                "duration" => {
                                    if let Some(v) = value.as_f64() {
                                        session.duration = v;
                                        if session.seek_on_load > 0.0 && v > 0.0 {
                                            let target = session.seek_on_load.min(v);
                                            session.handle.seek_absolute(target);
                                            session.seek_on_load = 0.0;
                                        }
                                    }
                                }
                                "fullscreen" => {
                                    if let Some(v) = value.as_bool() {
                                        session.fullscreen = v;
                                    }
                                }
                                "video-params" => {
                                    if let Some(w) =
                                        value.get("w").and_then(serde_json::Value::as_u64)
                                    {
                                        session.video_w = w as u32;
                                    }
                                    if let Some(h) =
                                        value.get("h").and_then(serde_json::Value::as_u64)
                                    {
                                        session.video_h = h as u32;
                                    }
                                }
                                "pause" => {
                                    if let Some(v) = value.as_bool() {
                                        session.paused = v;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    PlayerEvent::Ended => ended = true,
                    PlayerEvent::Disconnected => disconnected = true,
                }
            }
            if ended {
                if let Some(session) = &mut self.player {
                    session.ended = true;
                    if session.duration > 0.0 {
                        session.position = session.duration;
                    }
                }
                self.save_player_progress();
            } else if self.player.is_some() {
                // Persist progress at most every ~15s of playback.
                let due = self
                    .player
                    .as_ref()
                    .is_some_and(|s| s.position - s.last_saved_progress >= 15.0);
                if due {
                    self.save_player_progress();
                }
            }
            if disconnected {
                self.save_player_progress();
                if let Some(session) = self.player.take() {
                    let PlayerSession {
                        handle, mut child, ..
                    } = session;
                    handle.join_threads(std::time::Duration::from_secs(2));
                    if matches!(child.try_wait(), Ok(None)) {
                        let _ = child.kill();
                    }
                    self.workers.spawn(move || {
                        let _ = child.wait();
                    });
                }
                self.clear_embed();
                self.status_message = "Playback ended".to_owned();
            }
        }

        if self.feed_receiver.is_some() {
            let mut drain = Vec::new();
            let mut disconnected = false;
            if let Some(receiver) = &self.feed_receiver {
                loop {
                    match receiver.try_recv() {
                        Ok(item) => drain.push(item),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
            }
            let mut added_total = 0usize;
            for (generation, channel_id, result) in drain {
                if generation != self.feed_generation {
                    continue;
                }
                self.feed_done += 1;
                match result {
                    Ok(videos) => {
                        // Flat yt-dlp channel entries have no timestamp:
                        // stamp them with fetch time (they are the channel's
                        // newest videos, returned newest-first) so they sort
                        // to the top of the feed instead of the bottom.
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0);
                        let mut feed_videos: Vec<crate::model::FeedVideo> =
                            videos.iter().map(crate::model::FeedVideo::from).collect();
                        for video in &mut feed_videos {
                            if video.published.is_none() {
                                video.published = Some(now_ms);
                            }
                            if video.author.is_empty() {
                                if let Some(channel) = self
                                    .library
                                    .subscriptions
                                    .iter()
                                    .find(|c| c.id == channel_id)
                                {
                                    video.author = channel.name.clone();
                                }
                            }
                            if video.author_id.is_empty() {
                                video.author_id = channel_id.clone();
                            }
                        }
                        added_total += self.library.merge_feed(&channel_id, feed_videos);
                    }
                    Err(error) => {
                        self.feed_failed += 1;
                        eprintln!("rustube: feed fetch for {channel_id} failed: {error}");
                    }
                }
            }
            if added_total > 0 {
                self.feed_added += added_total;
                self.save_library_best_effort();
            }
            if self.feed_receiver.is_some() {
                self.feed_status = format!(
                    "Refreshing feeds: {}/{} channels ({} new videos, {} failed)",
                    self.feed_done, self.feed_total, self.feed_added, self.feed_failed
                );
            }
            if disconnected {
                self.feed_receiver = None;
                self.feed_cancel = None;
                self.save_library_best_effort();
                self.feed_status = format!(
                    "Feed refresh finished: {}/{} channels processed",
                    self.feed_done, self.feed_total
                );
                self.status_message = self.feed_status.clone();
            }
        }

        let mut any_download_finished = false;
        while let Ok(event) = self.download_receiver.try_recv() {
            if let Some(task) = self
                .downloads
                .iter_mut()
                .find(|task| task.id == event.task_id)
            {
                if let Some(progress) = event.progress {
                    task.progress = progress;
                }
                task.status = event.message;
                if event.finished && !task.finished {
                    any_download_finished = true;
                }
                task.finished = event.finished;
                task.failed = event.failed;
            }
        }
        if any_download_finished {
            self.refresh_library_files();
        }
    }

    /// Queue thumbnail fetches for videos not yet loaded/loading/failed.
    /// Bytes arrive on `thumb_receiver` and are decoded in
    /// `receive_thumbnails`. Fetching uses `curl` (system tool, argv-only)
    /// against allowlisted image hosts — no HTTP stack of our own.
    fn request_thumbnails(&mut self, ctx: &egui::Context, items: &[(String, String)]) {
        const MAX_INFLIGHT: usize = 24;
        for (video_id, url) in items {
            if self.thumb_loading.len() >= MAX_INFLIGHT {
                break;
            }
            if url.is_empty()
                || self.thumbnails.contains_key(video_id)
                || self.thumb_loading.contains(video_id)
                || self.thumb_failed.contains(video_id)
            {
                continue;
            }
            if !valid_thumbnail_url(url) {
                self.thumb_failed.insert(video_id.clone());
                continue;
            }
            self.thumb_loading.insert(video_id.clone());
            let sender = self.thumb_sender.clone();
            // Wake egui when the fetch lands: without this the app sleeps
            // between events and completed downloads are never drained.
            let repaint_ctx = ctx.clone();
            let video_id = video_id.clone();
            let url = url.clone();
            self.workers.spawn(move || {
                // Decode on this worker thread, not the UI thread: a grid of
                // 20 JPEG decodes on the UI thread causes visible jank.
                let result = std::process::Command::new("curl")
                    .args([
                        "-fsSL",
                        "--proto",
                        "=https",
                        "--proto-redir",
                        "=https",
                        "--max-time",
                        "15",
                        "--max-filesize",
                        "2097152",
                        &url,
                    ])
                    .stdin(std::process::Stdio::null())
                    .output()
                    .map_err(|e| e.to_string())
                    .and_then(|out| {
                        if out.status.success() && !out.stdout.is_empty() {
                            decode_thumbnail(&out.stdout)
                                .ok_or_else(|| "thumbnail decode failed".to_string())
                        } else {
                            Err(format!("curl exited with {}", out.status))
                        }
                    });
                let _ = sender.send((video_id, result));
                repaint_ctx.request_repaint();
            });
        }
    }

    fn receive_thumbnails(&mut self, ctx: &egui::Context) {
        let mut arrived = false;
        while let Ok((video_id, result)) = self.thumb_receiver.try_recv() {
            self.thumb_loading.remove(&video_id);
            arrived = true;
            match result {
                Ok(image) => {
                    let size = egui::Vec2::new(image.size[0] as f32, image.size[1] as f32);
                    let texture = ctx.load_texture(
                        format!("thumb-{video_id}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.thumbnails.insert(video_id, (texture, size));
                }
                Err(error) => {
                    eprintln!("rustube: thumbnail fetch failed for {video_id}: {error}");
                    self.thumb_failed.insert(video_id);
                }
            }
        }
        if arrived {
            ctx.request_repaint();
        }
    }

    fn open_watch(&mut self, video: Video, queue: Vec<Video>) {
        self.watch = Some(video.clone());
        self.watch_queue = queue;
        self.current_tab = Tab::Watch;
        self.dearrow_state = None;
        self.comments.clear();
        self.comments_for = None;
        self.comments_loading = false;
        if self.settings.dearrow {
            let sender = self.dearrow_sender.clone();
            let video_id = video.id.clone();
            self.workers.spawn(move || {
                let branding = crate::dearrow::fetch(&video_id).ok();
                let _ = sender.send((video_id, branding));
            });
        }
        self.play_video(&video);
    }

    /// Latest cached feed videos as owned `Video`s (newest first).
    fn feed_snapshot(&self, limit: usize) -> Vec<Video> {
        let channel_ids = self.active_channel_ids();
        let mut refs: Vec<&crate::model::FeedVideo> = Vec::new();
        for id in &channel_ids {
            if let Some(videos) = self.library.feed_cache.get(id) {
                refs.extend(videos.iter());
            }
        }
        refs.sort_by_key(|v| std::cmp::Reverse(v.published.unwrap_or(0)));
        refs.truncate(limit);
        refs.iter().map(|v| Video::from(*v)).collect()
    }
}

impl eframe::App for RustubeApp {
    /// Central worker shutdown: signal cancellation to downloads and the
    /// feed refresh, quit+join the mpv IPC threads via `stop_player`, then
    /// join every registered worker (search, version, import, thumbnails,
    /// reapers) with a bounded deadline. Anything still running past the
    /// deadline is detached — process exit reaps it — rather than hanging
    /// shutdown (a single yt-dlp call can legitimately take up to its 60s
    /// internal timeout).
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        for task in &self.downloads {
            if !task.finished {
                task.cancel.store(true, Ordering::Relaxed);
            }
        }
        if let Some(cancel) = &self.feed_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        self.stop_player();
        self.workers.shutdown(std::time::Duration::from_secs(5));
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive_background_events(ctx);
        // Embedded fullscreen: the app window itself goes fullscreen and
        // only the video surface is drawn (mpv's own fullscreen property
        // is a no-op for a --wid child). Esc (or playback stopping) exits.
        let esc_exit = self
            .embed
            .as_ref()
            .is_some_and(|e| e.take_fullscreen_exit());
        if self.player_fullscreen
            && (self.player.is_none()
                || esc_exit
                || ctx.input(|i| i.key_pressed(egui::Key::Escape)))
        {
            self.player_fullscreen = false;
            if let Some(embed) = &self.embed {
                embed.set_fullscreen_active(false);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        // Q closes PiP (re-embeds + shows Watch). Checked via egui input
        // and via the listener thread's keymap poll (works even when the
        // mpv child holds keyboard focus); both are suppressed while a
        // text field (search box) has focus so typing "q" is safe.
        let text_focused = ctx.memory(|m| m.focused().is_some());
        if let Some(embed) = &self.embed {
            embed.set_q_poll_enabled(!text_focused);
        }
        let pip_close = self.embed.as_ref().is_some_and(|e| e.take_pip_close());
        if self.pip && (pip_close || (!text_focused && ctx.input(|i| i.key_pressed(egui::Key::Q))))
        {
            self.close_pip();
        }
        if self.player_fullscreen {
            let mut captured: Option<(i32, i32, u32, u32)> = None;
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::default()
                        .fill(Color32::BLACK)
                        .inner_margin(egui::Margin::ZERO),
                )
                .show(ctx, |ui| {
                    let rect = ui.available_rect_before_wrap();
                    let ppi = ui.ctx().pixels_per_point();
                    let x = (rect.left() * ppi).round() as i32;
                    let y = (rect.top() * ppi).round() as i32;
                    let right = (rect.right() * ppi).round() as i32;
                    let bottom = (rect.bottom() * ppi).round() as i32;
                    let w = (right - x).max(0) as u32;
                    let h = (bottom - y).max(0) as u32;
                    captured = Some((x, y, w, h));
                    ui.painter()
                        .rect_filled(rect, egui::CornerRadius::ZERO, Color32::BLACK);
                });
            self.video_rect = captured;
            if let Some(embed) = &mut self.embed {
                embed.sync(captured);
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
            return;
        }
        // Pre-draw embed sync with last frame's player rect: during scroll
        // or resize the X11 child tracks the egui layout with no lag, so
        // it never sits over the title/text below the player area. The
        // post-draw sync below then applies this frame's exact rect.
        if self.embed.is_some()
            && !self.pip
            && self.current_tab == Tab::Watch
            && self.player.is_some()
        {
            if let Some(rect) = self.video_rect {
                if let Some(embed) = &mut self.embed {
                    embed.sync(Some(rect));
                }
            }
        }
        // Esc cancels an in-flight search. The worker thread keeps running
        // yt-dlp to completion (60s cap) but its reply is discarded via the
        // generation counter — the UI is responsive immediately.
        if self.busy && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.search_generation = self.search_generation.wrapping_add(1);
            if let Some(cancel) = &self.search_cancel {
                cancel.store(true, Ordering::Relaxed);
            }
            self.search_receiver = None;
            self.busy = false;
            self.status_message = "Search cancelled".to_owned();
        }
        self.draw_header(ctx);
        self.draw_navigation(ctx);

        self.draw_player_panel(ctx);

        // Status bar only surfaces errors now (the green playing dot moved
        // into the sidebar under Settings; routine status text is gone).
        if self.error_message.is_some() {
            egui::TopBottomPanel::bottom("status")
                .frame(
                    egui::Frame::default()
                        .fill(Color32::from_rgb(18, 20, 23))
                        .inner_margin(egui::Margin::symmetric(14, 5)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("●").color(Color32::from_rgb(235, 95, 95)));
                        if let Some(error) = &self.error_message {
                            ui.label(
                                RichText::new(error.clone())
                                    .size(9.0)
                                    .color(Color32::from_rgb(240, 120, 110)),
                            );
                        }
                    });
                });
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::default().inner_margin(egui::Margin::symmetric(16, 12)))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| match self.current_tab {
                        Tab::Search => self.draw_search(ui),
                        Tab::Music => self.draw_category(ui, CategoryKind::Music),
                        Tab::Gaming => self.draw_category(ui, CategoryKind::Gaming),
                        Tab::Movies => self.draw_category(ui, CategoryKind::Movies),
                        Tab::Feed => self.draw_feed(ui),
                        Tab::Playlists => self.draw_playlists(ui),
                        Tab::History => self.draw_history(ui),
                        Tab::Watch => self.draw_watch(ui),
                        Tab::Downloads => self.draw_downloads(ui),
                        Tab::Library => self.draw_library(ui),
                        Tab::Settings => self.draw_settings(ui),
                    });
            });

        // Auto-PiP: leaving the Watch page while embedded playback is
        // running floats the video (instead of unmapping it to audio-only);
        // returning to Watch re-embeds it.
        if self.prev_tab != self.current_tab {
            let playing = self.player.is_some();
            if self.prev_tab == Tab::Watch && self.current_tab != Tab::Watch {
                if playing && self.embed.is_some() && !self.pip {
                    if let Some(embed) = &mut self.embed {
                        embed.set_pip(true);
                    }
                    self.pip = true;
                    self.status_message = "Picture-in-picture — open Watch to re-embed".to_owned();
                }
            } else if self.current_tab == Tab::Watch && self.pip {
                if let Some(embed) = &mut self.embed {
                    embed.set_pip(false);
                }
                self.pip = false;
            }
            self.prev_tab = self.current_tab;
        }

        // Sync the embedded mpv surface to the Watch-page player rect
        // (skipped in PiP, where the window floats independently).
        if self.embed.is_some() && !self.pip {
            let target = if self.current_tab == Tab::Watch && self.player.is_some() {
                self.video_rect
            } else {
                None
            };
            if let Some(embed) = &mut self.embed {
                embed.sync(target);
            }
        }

        if !self.version_checked
            || self.busy
            || self.music_feed.loading
            || self.gaming_feed.loading
            || self.movies_feed.loading
            || self.player.is_some()
            || self.import_receiver.is_some()
            || self.screenshot_receiver.is_some()
            || self.feed_receiver.is_some()
            || self.downloads.iter().any(|task| !task.finished)
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{age_label, fmt_compact, normalize_address_input, valid_thumbnail_url};

    #[test]
    fn address_inputs_normalize() {
        let n = normalize_address_input;
        let watch = Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_owned());
        assert_eq!(n("dQw4w9WgXcQ"), watch);
        assert_eq!(n("youtu.be/dQw4w9WgXcQ"), watch);
        assert_eq!(n("  youtu.be/dQw4w9WgXcQ?si=xyz  "), watch);
        assert_eq!(n("www.youtube.com/watch?v=dQw4w9WgXcQ&t=10s"), watch);
        assert_eq!(n("https://youtube.com/shorts/dQw4w9WgXcQ"), watch);
        assert_eq!(n("m.youtube.com/watch?v=dQw4w9WgXcQ"), watch);
        assert_eq!(
            n("https://example.com/page").as_deref(),
            Some("https://example.com/page")
        );
        assert_eq!(n("rust programming"), None);
        assert_eq!(n("hello"), None);
        assert_eq!(n(""), None);
    }

    #[test]
    fn compact_counts_like_youtube() {
        assert_eq!(fmt_compact(999), "999");
        assert_eq!(fmt_compact(1_234), "1.2K");
        assert_eq!(fmt_compact(12_345), "12K");
        assert_eq!(fmt_compact(3_400_000), "3.4M");
        assert_eq!(fmt_compact(1_100_000_000), "1.1B");
    }

    #[test]
    fn relative_age_buckets() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert_eq!(age_label(now - 30), "1 minute ago");
        assert_eq!(age_label(now - 5 * 3600), "5 hours ago");
        assert_eq!(age_label(now - 3 * 86_400), "3 days ago");
        assert_eq!(age_label(now - 90 * 86_400), "3 months ago");
        assert_eq!(age_label(now + 3600), "1 minute ago"); // future clamps
    }

    #[test]
    fn thumbnail_decode_roundtrip() {
        use super::decode_thumbnail;
        let mut png = Vec::new();
        let img = image::RgbaImage::new(2, 2);
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let decoded = decode_thumbnail(&png).expect("png should decode");
        assert_eq!(decoded.size, [2, 2]);
        assert!(decode_thumbnail(b"not an image").is_none());
    }

    #[test]
    fn cover_uv_crops_4_3_into_16_9() {
        use super::cover_uv;
        use eframe::egui;
        // 480x360 (4:3) into 16:9: keep full width, crop height to 9/16 of aspect.
        let uv = cover_uv(
            egui::Vec2::new(480.0, 360.0),
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::Vec2::new(160.0, 90.0)),
        );
        assert!((uv.width() - 1.0).abs() < 1e-4);
        assert!((uv.height() - 0.75).abs() < 1e-4);
        assert!((uv.top() - 0.125).abs() < 1e-4);
        // Already 16:9: no crop.
        let uv2 = cover_uv(
            egui::Vec2::new(1280.0, 720.0),
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::Vec2::new(160.0, 90.0)),
        );
        assert!((uv2.width() - 1.0).abs() < 1e-4 && (uv2.height() - 1.0).abs() < 1e-4);
    }

    #[test]
    fn thumbnail_hosts_are_allowlisted() {
        assert!(valid_thumbnail_url(
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"
        ));
        assert!(valid_thumbnail_url("https://yt3.ggpht.com/abc"));
        assert!(!valid_thumbnail_url("http://i.ytimg.com/vi/x.jpg"));
        assert!(!valid_thumbnail_url("https://evil.example.com/x.jpg"));
        assert!(!valid_thumbnail_url("https://i.ytimg.com:8443/x.jpg"));
        assert!(!valid_thumbnail_url("not a url"));
    }
}
