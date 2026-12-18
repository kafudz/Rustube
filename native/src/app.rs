use crate::{
    importer,
    model::{DownloadEvent, HistoryEntry, Video},
    player::{PlayerEvent, PlayerHandle},
    storage::{self, LibraryState, Settings},
    ytdlp::YtDlp,
};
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
fn fmt_compact(count: u64) -> String {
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
fn age_label(timestamp_secs: i64) -> String {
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
fn draw_avatar(ui: &mut egui::Ui, name: &str, size: f32) {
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
fn cover_uv(src_size: egui::Vec2, dst: egui::Rect) -> egui::Rect {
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
fn draw_thumbnail(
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
fn draw_video_card(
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

    fn start_download(&mut self, video: Video) {
        // Two yt-dlp processes writing the same output file concurrently
        // (--continue/--no-overwrites only checks existence at startup)
        // corrupt the download. Refuse a duplicate while one is running.
        if self
            .downloads
            .iter()
            .any(|t| !t.finished && t.video_id == video.id)
        {
            self.error_message = Some("This video is already downloading".to_owned());
            self.current_tab = Tab::Downloads;
            return;
        }
        let destination = PathBuf::from(self.settings.download_directory.trim());
        if destination.as_os_str().is_empty() || !destination.is_absolute() {
            self.error_message =
                Some("Choose an absolute download directory in Settings".to_owned());
            return;
        }

        let task_id = self.next_task_id;
        self.next_task_id = self.next_task_id.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.downloads.push(DownloadTask {
            id: task_id,
            video_id: video.id.clone(),
            title: video.title.clone(),
            progress: 0.0,
            status: "Starting yt-dlp…".to_owned(),
            finished: false,
            failed: false,
            cancel: cancel.clone(),
        });
        self.current_tab = Tab::Downloads;
        self.status_message = format!("Downloading {}", video.title);
        let ytdlp = self.ytdlp.clone();
        let events = self.download_sender.clone();
        let max_height = self.settings.max_height;
        let sponsorblock = self.settings.sponsorblock;
        let url = video.display_url();
        self.workers.spawn(move || {
            if let Err(error) = ytdlp.download(
                &url,
                &destination,
                &crate::ytdlp::DownloadOptions {
                    max_height,
                    sponsorblock,
                },
                task_id,
                &events,
                &cancel,
            ) {
                let _ = events.send(DownloadEvent {
                    task_id,
                    progress: None,
                    message: error.to_string(),
                    finished: true,
                    failed: true,
                });
            }
        });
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

    /// Persist the current player's position for its video (if any).
    fn save_player_progress(&mut self) {
        if let Some(session) = &self.player {
            if session.position > 0.0 {
                let (video_id, position) = (session.video_id.clone(), session.position);
                if self.library.update_watch_progress(&video_id, position) {
                    self.save_library_best_effort();
                }
            }
        }
        if let Some(session) = &mut self.player {
            session.last_saved_progress = session.position;
        }
    }

    fn clear_embed(&mut self) {
        if let Some(embed) = self.embed.take() {
            embed.destroy();
        }
        self.pip = false;
        self.video_rect = None;
    }

    /// Stop the integrated mpv session: save progress, quit mpv, join its
    /// IPC threads (bounded), reap the process via the worker registry,
    /// and only then destroy the embed child window. Destroying the X11
    /// surface first leaves mpv stuck in X teardown and orphaned.
    fn stop_player(&mut self) {
        self.save_player_progress();
        if let Some(session) = self.player.take() {
            let PlayerSession {
                handle, mut child, ..
            } = session;
            handle.quit();
            handle.join_threads(std::time::Duration::from_secs(2));
            // mpv can wedge in X teardown if its window dies mid-quit;
            // escalate to SIGKILL so shutdown never orpans it.
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
            self.workers.spawn(move || {
                let _ = child.wait();
            });
        }
        self.clear_embed();
    }

    /// Change the playback quality preference and restart the current
    /// video at the chosen format (position preserved via `pending_seek`).
    /// Restart the current video (position preserved) so spawn-time mpv
    /// options — quality format, performance preset — take effect.
    fn restart_current_playback(&mut self) {
        let Some(session) = &self.player else {
            return;
        };
        let position = session.position;
        let Some(current) = self.watch.clone().filter(|w| w.id == session.video_id) else {
            return;
        };
        self.pending_seek = position;
        self.stop_player();
        self.play_video(&current);
        self.status_message = format!("Restarted at {}", crate::player::format_time(position));
    }

    fn apply_quality(&mut self, quality: String) {
        self.settings.quality_override = quality;
        if let Err(error) = storage::save_settings(&self.settings) {
            eprintln!("rustube: could not save quality preference: {error}");
        }
        self.restart_current_playback();
    }

    fn apply_perf(&mut self, preset: String) {
        self.settings.performance = preset;
        if let Err(error) = storage::save_settings(&self.settings) {
            eprintln!("rustube: could not save performance preset: {error}");
        }
        self.restart_current_playback();
    }

    fn play_video(&mut self, video: &Video) {
        let url = video.display_url();
        if let Err(error) = crate::ytdlp::validate_youtube_url(&url) {
            self.error_message = Some(error.to_string());
            return;
        }

        // Reuse the running integrated mpv: load the new file into it.
        if self.player.is_some() {
            // Re-opening the video that is already playing (e.g. returning
            // to the Watch page after browsing elsewhere) must not restart
            // it — just resume.
            if self.player.as_ref().is_some_and(|s| s.video_id == video.id) {
                if let Some(session) = &mut self.player {
                    session.handle.set_pause(false);
                }
                self.status_message = format!("Playing {}", video.title);
                self.error_message = None;
                return;
            }
            self.save_player_progress();
            if let Some(session) = &mut self.player {
                session.handle.loadfile(&url);
                session.handle.set_pause(false);
                session.video_id = video.id.clone();
                session.title = video.title.clone();
                session.position = 0.0;
                session.duration = 0.0;
                session.ended = false;
                session.video_w = 0;
                session.video_h = 0;
                session.seek_on_load = 0.0;
                session.handle.set_speed(1.0);
                session.speed = 1.0;
                session.last_saved_progress = 0.0;
            }
            self.status_message = format!("Playing {}", video.title);
            self.error_message = None;
            self.record_history(video);
            return;
        }

        let mut command = Command::new("mpv");
        command
            .arg("--no-config")
            .arg("--ytdl=yes")
            // Hardware decode where available (VA-API/QSV on Intel Linux).
            // `auto-safe` refuses hwdec paths mpv deems broken instead of
            // failing playback outright.
            .arg(format!(
                "--ytdl-format={}",
                crate::ytdlp::player_format(
                    &self.settings.quality_override,
                    self.settings.max_height
                )
            ))
            .arg("--title=Rustube");
        if self.settings.sponsorblock {
            command.arg("--sponsorblock-mark=all");
        }
        for arg in crate::player::caption_args(&self.settings.caption_lang) {
            command.arg(arg);
        }
        // Embedded video surface (X11): create/reuse the child window and
        // hand it to mpv via --wid so playback renders inside our window.
        // Any failure falls back to mpv's own window (previous behaviour).
        let wid = match self.x11_parent {
            Some(_) if self.embed.is_some() => self.embed.as_ref().map(|e| e.child_id()),
            Some(parent) if !self.embed_failed => match crate::player::X11Embed::new(parent) {
                Ok(embed) => {
                    embed.set_context(self.egui_ctx.clone());
                    let id = embed.child_id();
                    self.embed = Some(embed);
                    Some(id)
                }
                Err(error) => {
                    self.embed_failed = true;
                    eprintln!("rustube: X11 embed unavailable ({error}); using mpv window");
                    None
                }
            },
            _ => None,
        };
        match wid {
            Some(id) => {
                command.arg(format!("--wid={id}"));
                // Keep keyboard focus with the app window (egui Esc
                // exits embedded fullscreen; mpv would otherwise grab
                // keys on its VO window).
                command.arg("--input-vo-keyboard=no");
            }
            None => {
                command.arg("--force-window=yes");
            }
        }
        command.arg("--screenshot-format=png");
        // Performance preset (includes OpenGL VO args when embedded:
        // mpv's default Vulkan VO cannot create a swapchain on the
        // GL-visual child window — see player::performance_args).
        for arg in crate::player::performance_args(&self.settings.performance, wid.is_some()) {
            command.arg(arg);
        }
        // IPC socket for integrated control (Unix; see player module).
        #[cfg(unix)]
        let ipc_path = {
            self.mpv_counter = self.mpv_counter.wrapping_add(1);
            // Private per-user runtime dir (0700 subdir): a predictable
            // /tmp socket name could be pre-bound by another local
            // user to take over playback control. With no runtime dir
            // we refuse the socket entirely — playback falls back to
            // the external-window launch below without IPC control.
            let path = private_runtime_dir().map(|base| {
                let path = base.join(format!(
                    "rustube-mpv-{}-{}.sock",
                    std::process::id(),
                    self.mpv_counter
                ));
                let _ = std::fs::remove_file(&path);
                path
            });
            if let Some(path) = &path {
                command
                    .arg(format!("--input-ipc-server={}", path.display()))
                    .arg("--keep-open=yes");
            }
            path
        };
        #[cfg(not(unix))]
        let ipc_path: Option<PathBuf> = None;
        // Only pass an explicit yt-dlp path for a non-PATH executable.
        // mpv parses this option value itself and embedded `=`/`,`/spaces
        // in a path corrupt it; a bare `yt-dlp` is found via PATH anyway.
        if !self.ytdlp.is_bare_name() {
            command.arg(format!(
                "--script-opts=ytdl_hook-ytdl_path={}",
                self.ytdlp.executable().to_string_lossy()
            ));
        }
        // SIGKILL (not TERM) for mpv: an embedded mpv whose X window dies
        // with us can wedge in teardown ignoring SIGTERM; SIGKILL cannot
        // be blocked. Graceful quit still runs first on the normal path.
        crate::ytdlp::set_pdeathsig_with_signal(&mut command, libc::SIGKILL);
        match command.arg(&url).spawn() {
            Ok(mut child) => {
                // Try to establish the IPC session; on failure fall back
                // to the old fire-and-forget external launch (reaped).
                let session =
                    ipc_path
                        .as_deref()
                        .and_then(|path| match crate::player::connect(path, &url) {
                            Ok((handle, events)) => Some((handle, events)),
                            Err(error) => {
                                eprintln!(
                                "rustube: mpv IPC unavailable ({error}); external playback only"
                            );
                                None
                            }
                        });
                match session {
                    Some((handle, events)) => {
                        self.player = Some(PlayerSession {
                            handle,
                            events,
                            child,
                            video_id: video.id.clone(),
                            title: video.title.clone(),
                            position: 0.0,
                            duration: 0.0,
                            paused: false,
                            ended: false,
                            speed: 1.0,
                            loop_on: false,
                            fullscreen: false,
                            video_w: 0,
                            video_h: 0,
                            seek_on_load: self.pending_seek,
                            last_saved_progress: 0.0,
                        });
                        self.pending_seek = 0.0;
                        self.status_message = format!("Playing {} (mpv)", video.title);
                    }
                    None => {
                        // Reap mpv: dropping a `Child` without waiting leaves
                        // a zombie until this process exits, one per play.
                        self.workers.spawn(move || {
                            let _ = child.wait();
                        });
                        self.status_message = format!("Opened {} in mpv", video.title);
                    }
                }
                self.error_message = None;
                self.record_history(video);
            }
            Err(error) => {
                self.error_message = Some(format!(
                    "Could not launch mpv: {error}. Install mpv to play videos."
                ));
            }
        }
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

    fn load_comments(&mut self, video: &Video) {
        if self.comments_loading {
            return;
        }
        self.comments_loading = true;
        self.comments_for = Some(video.id.clone());
        self.comments.clear();
        let sender = self.comments_sender.clone();
        let video_id = video.id.clone();
        let url = video.display_url();
        let ytdlp = self.ytdlp.clone();
        self.workers.spawn(move || {
            let result = ytdlp.comments(&url, 20).map_err(|e| e.to_string());
            let _ = sender.send((video_id, result));
        });
        self.status_message = "Loading comments (yt-dlp extraction can take a while)…".to_owned();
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

    #[allow(clippy::too_many_arguments)]
    fn draw_player_controls(
        session: Option<&mut PlayerSession>,
        embed_present: bool,
        pip_active: bool,
        pip_width: u32,
        perf_open: bool,
        quality_open: bool,
        screenshot_open: bool,
        ui: &mut egui::Ui,
    ) -> PlayerActions {
        if session.is_none() {
            // Normal (stopped) mode: keep the toolbar present but disabled,
            // so the layout doesn't jump when playback starts/stops.
            ui.spacing_mut().item_spacing = egui::Vec2::new(6.0, 4.0);
            ui.horizontal(|ui| {
                ui.add_enabled_ui(false, |ui| {
                    ui.add_sized([34.0, 28.0], egui::Button::new("▶"));
                    ui.add_sized([34.0, 28.0], egui::Button::new("⏹"));
                    ui.add_sized([34.0, 24.0], egui::Button::new("‹10").small());
                    ui.add_sized([34.0, 24.0], egui::Button::new("10›").small());
                    ui.add_sized([34.0, 24.0], egui::Button::new("1x").small());
                    ui.add_sized(
                        [34.0, 24.0],
                        egui::Button::new(RichText::new("↻").size(11.0)).small(),
                    );
                    ui.add_sized([34.0, 24.0], egui::Button::new("⛶").small());
                    ui.add_sized([34.0, 24.0], egui::Button::new("📷").small());
                    ui.add_sized([34.0, 24.0], egui::Button::new("⚡").small());
                    ui.add_sized(
                        [34.0, 24.0],
                        egui::Button::new(RichText::new("HD").size(9.0).strong()).small(),
                    );
                });
                ui.label(
                    RichText::new("No video playing — select a video")
                        .size(9.0)
                        .color(Color32::from_gray(140)),
                );
            });
            return PlayerActions::default();
        }
        let session = session.expect("checked is_some above");
        let mut stop_clicked = false;
        let mut pip_toggle = false;
        let mut perf_toggle = false;
        let mut quality_toggle = false;
        let mut fullscreen_toggle = false;
        let mut quality_pick: Option<String> = None;
        let mut perf_pick: Option<String> = None;
        let mut pip_size_pick: Option<u32> = None;
        let mut screenshot_toggle = false;
        let mut screenshot_pick: Option<u32> = None;
        ui.spacing_mut().item_spacing = egui::Vec2::new(6.0, 4.0);
        ui.horizontal(|ui| {
            if ui
                .add_sized(
                    [34.0, 28.0],
                    egui::Button::new(if session.paused { "▶" } else { "⏸" }),
                )
                .clicked()
            {
                session.handle.set_pause(!session.paused);
            }
            if ui.add_sized([34.0, 28.0], egui::Button::new("⏹")).clicked() {
                stop_clicked = true;
            }
            if embed_present
                && ui
                    .add_sized(
                        [34.0, 28.0],
                        egui::Button::new(RichText::new("▣").size(11.0)).fill(if pip_active {
                            Color32::from_rgb(172, 44, 54)
                        } else {
                            Color32::TRANSPARENT
                        }),
                    )
                    .clicked()
            {
                pip_toggle = true;
            }
            // (single toolbar row: transport + skip/speed/loop/fullscreen/perf/quality)
            if ui
                .add_sized([34.0, 24.0], egui::Button::new("‹10").small())
                .clicked()
            {
                session.handle.seek_relative(-10.0);
            }
            if ui
                .add_sized([34.0, 24.0], egui::Button::new("10›").small())
                .clicked()
            {
                session.handle.seek_relative(10.0);
            }
            if ui
                .add_sized(
                    [34.0, 24.0],
                    egui::Button::new(format!("{}x", session.speed)).small(),
                )
                .clicked()
            {
                const PRESETS: [f64; 6] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
                let next = PRESETS
                    .iter()
                    .find(|p| **p > session.speed + 0.01)
                    .copied()
                    .unwrap_or(PRESETS[0]);
                session.speed = next;
                session.handle.set_speed(next);
            }
            let loop_btn = egui::Button::new(RichText::new("↻").size(11.0))
                .fill(if session.loop_on {
                    Color32::from_rgb(172, 44, 54)
                } else {
                    Color32::from_rgb(39, 39, 39)
                })
                .small();
            if ui.add_sized([34.0, 24.0], loop_btn).clicked() {
                session.loop_on = !session.loop_on;
                session.handle.set_loop(session.loop_on);
            }
            if ui
                .add_sized([34.0, 24.0], egui::Button::new("⛶").small())
                .clicked()
            {
                fullscreen_toggle = true;
            }
            if ui
                .add_sized(
                    [34.0, 24.0],
                    egui::Button::new("📷").small().fill(if screenshot_open {
                        Color32::from_rgb(172, 44, 54)
                    } else {
                        Color32::TRANSPARENT
                    }),
                )
                .clicked()
            {
                screenshot_toggle = true;
            }
            if ui
                .add_sized(
                    [34.0, 24.0],
                    egui::Button::new(RichText::new("⚡").size(11.0)).fill(if perf_open {
                        Color32::from_rgb(172, 44, 54)
                    } else {
                        Color32::TRANSPARENT
                    }),
                )
                .clicked()
            {
                perf_toggle = true;
            }
            if ui
                .add_sized(
                    [34.0, 24.0],
                    egui::Button::new(RichText::new("HD").size(9.0).strong())
                        .fill(Color32::from_rgb(172, 44, 54)),
                )
                .clicked()
            {
                quality_toggle = true;
            }
            // No title text in the toolbar (it squeezed the row at
            // narrow widths); the title is directly below the video.
        });
        // Inline expanding selector rows (popups would be hidden under the
        // embedded mpv X window, which composites above egui popups).
        if perf_open {
            ui.horizontal(|ui| {
                for (value, label) in [
                    ("balanced", "Balanced"),
                    ("lowcpu", "Low CPU"),
                    ("quality", "Quality"),
                ] {
                    if ui.small_button(label).clicked() {
                        perf_pick = Some(value.to_owned());
                    }
                }
            });
        }
        if quality_open {
            ui.horizontal_wrapped(|ui| {
                for (value, label) in [
                    ("auto", "Auto"),
                    ("2160", "2160p"),
                    ("1440", "1440p"),
                    ("1080", "1080p"),
                    ("720", "720p"),
                    ("480", "480p"),
                    ("360", "360p"),
                    ("240", "240p"),
                    ("audio", "Audio"),
                ] {
                    if ui.small_button(label).clicked() {
                        quality_pick = Some(value.to_owned());
                    }
                }
            });
        }
        if screenshot_open {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Screenshot:")
                        .size(9.0)
                        .color(Color32::from_gray(170)),
                );
                for (w, label) in [
                    (0u32, "Original"),
                    (1920, "1920"),
                    (1280, "1280"),
                    (854, "854"),
                    (640, "640"),
                    (480, "480"),
                ] {
                    if ui.small_button(label).clicked() {
                        screenshot_pick = Some(w);
                    }
                }
                ui.label(
                    RichText::new("px wide → ~/Pictures")
                        .size(9.0)
                        .color(Color32::from_gray(140)),
                );
            });
        }
        if pip_active {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("PiP size:")
                        .size(9.0)
                        .color(Color32::from_gray(170)),
                );
                for w in [240u32, 320, 480, 640] {
                    let btn = egui::Button::new(format!("{w}"))
                        .small()
                        .fill(if w == pip_width {
                            Color32::from_rgb(172, 44, 54)
                        } else {
                            Color32::TRANSPARENT
                        });
                    if ui.add_sized([44.0, 24.0], btn).clicked() {
                        pip_size_pick = Some(w);
                    }
                }
                ui.label(
                    RichText::new("(or drag the PiP window / its bottom-right corner)")
                        .size(9.0)
                        .color(Color32::from_gray(140)),
                );
            });
        }
        PlayerActions {
            pip_toggle,
            perf_toggle,
            quality_toggle,
            stop: stop_clicked,
            fullscreen_toggle,
            quality_pick,
            perf_pick,
            pip_size: pip_size_pick,
            screenshot_toggle,
            screenshot_pick,
        }
    }

    /// Compact single-row controls for the pinned player (shown while
    /// the Watch page is scrolled and the video is pinned under the
    /// header): transport, skip, seek slider, time, speed cycle,
    /// fullscreen, PiP. Perf/quality/screenshot/loop stay on the
    /// in-flow bar, reachable again when scrolled back to the top.
    fn draw_pinned_controls(
        session: &mut PlayerSession,
        pip_active: bool,
        ui: &mut egui::Ui,
    ) -> PlayerActions {
        let mut stop_clicked = false;
        let mut pip_toggle = false;
        let mut fullscreen_toggle = false;
        ui.spacing_mut().item_spacing = egui::Vec2::new(5.0, 4.0);
        ui.horizontal(|ui| {
            if ui
                .add_sized(
                    [28.0, 22.0],
                    egui::Button::new(if session.paused { "▶" } else { "⏸" }),
                )
                .clicked()
            {
                session.handle.set_pause(!session.paused);
            }
            if ui.add_sized([28.0, 22.0], egui::Button::new("⏹")).clicked() {
                stop_clicked = true;
            }
            if ui
                .add_sized(
                    [28.0, 22.0],
                    egui::Button::new(RichText::new("▣").size(11.0)).fill(if pip_active {
                        Color32::from_rgb(172, 44, 54)
                    } else {
                        Color32::TRANSPARENT
                    }),
                )
                .clicked()
            {
                pip_toggle = true;
            }
            if ui
                .add_sized([28.0, 22.0], egui::Button::new("‹10").small())
                .clicked()
            {
                session.handle.seek_relative(-10.0);
            }
            if ui
                .add_sized([28.0, 22.0], egui::Button::new("10›").small())
                .clicked()
            {
                session.handle.seek_relative(10.0);
            }
            // Seek slider takes the remaining width (time label, speed
            // and fullscreen are reserved after it).
            let mut pos = session.position;
            let slider_w = (ui.available_width() - 150.0).max(60.0);
            let resp = ui.add_sized(
                [slider_w, 22.0],
                egui::Slider::new(&mut pos, 0.0..=session.duration.max(0.01)).show_value(false),
            );
            if resp.drag_stopped() {
                session.handle.seek_absolute(pos);
            }
            ui.label(
                RichText::new(format!(
                    "{} / {}",
                    crate::player::format_time(session.position),
                    crate::player::format_time(session.duration)
                ))
                .size(9.0)
                .color(Color32::from_gray(200)),
            );
            if ui
                .add_sized(
                    [36.0, 22.0],
                    egui::Button::new(format!("{}x", session.speed)).small(),
                )
                .clicked()
            {
                const PRESETS: [f64; 6] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
                let next = PRESETS
                    .iter()
                    .find(|p| **p > session.speed + 0.01)
                    .copied()
                    .unwrap_or(PRESETS[0]);
                session.speed = next;
                session.handle.set_speed(next);
            }
            if ui
                .add_sized([28.0, 22.0], egui::Button::new("⛶").small())
                .clicked()
            {
                fullscreen_toggle = true;
            }
        });
        PlayerActions {
            pip_toggle,
            stop: stop_clicked,
            fullscreen_toggle,
            ..PlayerActions::default()
        }
    }

    /// Exit PiP mode: re-embed the video and show the Watch page.
    /// Used by the Home sidebar item and the Q keybind.
    fn close_pip(&mut self) {
        if !self.pip {
            return;
        }
        if let Some(embed) = &mut self.embed {
            embed.set_pip(false);
        }
        self.pip = false;
        self.current_tab = Tab::Watch;
        self.prev_tab = Tab::Watch;
    }

    /// Capture a screenshot via mpv and (optionally) downscale it to
    /// `target_w` px wide on a worker thread; result lands in
    /// `screenshot_receiver` and is reported in receive_background_events.
    fn take_screenshot(&mut self, target_w: u32) {
        let Some(session) = &self.player else {
            return;
        };
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        // Private runtime dir when available (0700: no other local
        // user can guess/squat the path); public temp dir only as a
        // last resort on platforms without a runtime dir.
        let tmp = private_runtime_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("rustube-shot-{}-{stamp}.png", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        session.handle.screenshot_to_file(&tmp.to_string_lossy());
        let (tx, rx) = mpsc::channel();
        self.screenshot_receiver = Some(rx);
        self.workers.spawn(move || {
            let send = |r: Result<PathBuf, String>| {
                let _ = tx.send(r);
            };
            // mpv writes asynchronously; wait for the file, then a beat
            // for the PNG write to finish before decoding it.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !tmp.exists() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(25));
            }
            thread::sleep(std::time::Duration::from_millis(150));
            let mut decoded = None;
            for _ in 0..5 {
                match image::open(&tmp) {
                    Ok(i) => {
                        decoded = Some(i);
                        break;
                    }
                    Err(_) => thread::sleep(std::time::Duration::from_millis(100)),
                }
            }
            let Some(img) = decoded else {
                send(Err("mpv wrote no screenshot".to_owned()));
                return;
            };
            let dir = dirs::picture_dir().unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("Pictures")
            });
            if let Err(e) = std::fs::create_dir_all(&dir) {
                send(Err(e.to_string()));
                return;
            }
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let resized = target_w > 0 && img.width() > target_w;
            let make_name = |n: u32| {
                let suffix = if n > 1 {
                    format!("-{n}")
                } else {
                    String::new()
                };
                if resized {
                    format!("rustube-{secs}{suffix}-{target_w}w.png")
                } else {
                    format!("rustube-{secs}{suffix}.png")
                }
            };
            let mut final_path = dir.join(make_name(1));
            let mut n = 1;
            while final_path.exists() {
                n += 1;
                final_path = dir.join(make_name(n));
            }
            let result = if resized {
                let h =
                    ((img.height() as u64 * target_w as u64) / img.width() as u64).max(1) as u32;
                match img
                    .resize(target_w, h, image::imageops::FilterType::Lanczos3)
                    .save(&final_path)
                {
                    Ok(()) => {
                        let _ = std::fs::remove_file(&tmp);
                        Ok(final_path)
                    }
                    Err(e) => Err(e.to_string()),
                }
            } else {
                let moved = std::fs::rename(&tmp, &final_path).or_else(|_| {
                    std::fs::copy(&tmp, &final_path).map(|_| {
                        let _ = std::fs::remove_file(&tmp);
                    })
                });
                match moved {
                    Ok(()) => Ok(final_path),
                    Err(e) => Err(e.to_string()),
                }
            };
            send(result);
        });
        self.status_message = "Screenshot requested".to_owned();
    }

    fn apply_player_actions(&mut self, ctx: &egui::Context, actions: PlayerActions) {
        if actions.perf_toggle {
            self.perf_open = !self.perf_open;
            if self.perf_open {
                self.quality_open = false;
                self.screenshot_open = false;
            }
        }
        if actions.quality_toggle {
            self.quality_open = !self.quality_open;
            if self.quality_open {
                self.perf_open = false;
                self.screenshot_open = false;
            }
        }
        if actions.screenshot_toggle {
            self.screenshot_open = !self.screenshot_open;
            if self.screenshot_open {
                self.perf_open = false;
                self.quality_open = false;
            }
        }
        if let Some(w) = actions.screenshot_pick {
            self.screenshot_open = false;
            self.take_screenshot(w);
        }
        if actions.pip_toggle {
            let new_pip = !self.pip;
            if let Some(embed) = &mut self.embed {
                embed.set_pip(new_pip);
            }
            self.pip = new_pip;
        }
        if let Some(w) = actions.pip_size {
            if let Some(embed) = &self.embed {
                embed.set_pip_size(w);
            }
        }
        if actions.fullscreen_toggle {
            if self.embed.is_some() {
                // Embedded mpv ignores its own fullscreen property (no
                // top-level window of its own), so fullscreen the app
                // window and draw only the video surface (see update()).
                let next = !self.player_fullscreen;
                if next && self.pip {
                    if let Some(embed) = &mut self.embed {
                        embed.set_pip(false);
                    }
                    self.pip = false;
                }
                self.player_fullscreen = next;
                if let Some(embed) = &self.embed {
                    embed.set_fullscreen_active(next);
                    if next {
                        embed.focus_parent();
                    }
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(next));
            } else if let Some(session) = &mut self.player {
                // Non-embedded: mpv has its own window, its property works.
                let next = !session.fullscreen;
                session.fullscreen = next;
                session.handle.set_fullscreen(next);
            }
        }
        if let Some(quality) = actions.quality_pick {
            self.quality_open = false;
            if quality != self.settings.quality_override {
                self.apply_quality(quality);
            }
        }
        if let Some(preset) = actions.perf_pick {
            self.perf_open = false;
            if preset != self.settings.performance {
                self.apply_perf(preset);
            }
        }
        if actions.stop {
            self.stop_player();
            self.status_message = "Playback stopped".to_owned();
        }
    }

    /// Shared player-toolbar frame: the in-page top bar and the bottom
    /// PiP-browsing bar are the same simple flat bar.
    fn player_bar_frame() -> egui::Frame {
        egui::Frame::default()
            .fill(Color32::from_rgb(24, 25, 30))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(42, 44, 52)))
            .inner_margin(egui::Margin::symmetric(12, 4))
    }

    fn draw_player_panel(&mut self, ctx: &egui::Context) {
        // On the Watch page the toolbar lives in-page; the bottom bar
        // only shows while browsing other tabs with PiP playback running.
        if self.current_tab == Tab::Watch || self.player.is_none() {
            return;
        }
        let mut actions = PlayerActions::default();
        egui::TopBottomPanel::bottom("player")
            .frame(Self::player_bar_frame())
            .show(ctx, |ui| {
                let embed_present = self.embed.is_some();
                let pip_active = self.pip;
                let pip_width = self.embed.as_ref().map(|e| e.pip_width()).unwrap_or(320);
                let perf_open = self.perf_open;
                let quality_open = self.quality_open;
                let screenshot_open = self.screenshot_open;
                actions = Self::draw_player_controls(
                    self.player.as_mut(),
                    embed_present,
                    pip_active,
                    pip_width,
                    perf_open,
                    quality_open,
                    screenshot_open,
                    ui,
                );
            });
        self.apply_player_actions(ctx, actions);
    }

    fn draw_header(&mut self, ctx: &egui::Context) {
        let mut submit = false;
        let mut go_feed = false;
        let mut go_library = false;
        let mut toggle_sidebar = false;
        egui::TopBottomPanel::top("header")
            .frame(
                egui::Frame::default()
                    .fill(Color32::from_rgb(15, 15, 15))
                    .inner_margin(egui::Margin::symmetric(12, 6)),
            )
            .show(ctx, |ui| {
                // Absolute slots (left group / centred pill / right group):
                // the pill is centred on the panel rect itself, so it stays
                // dead-centre at every window width. Flow-layout slots
                // drifted it left (measured ~240px off-centre).
                let avail = ui.available_rect_before_wrap();
                let row_h = 28.0;
                let (row, _) = ui.allocate_exact_size(
                    egui::Vec2::new(avail.width(), row_h),
                    egui::Sense::hover(),
                );
                let side_w = 260.0;
                {
                    let mut left = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(egui::Rect::from_min_size(
                                row.min,
                                egui::Vec2::new(side_w, row_h),
                            ))
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    if left
                        .add(
                            egui::Button::new(RichText::new("☰").size(13.0))
                                .fill(Color32::TRANSPARENT),
                        )
                        .clicked()
                    {
                        toggle_sidebar = true;
                    }
                    left.add_space(4.0);
                    // Logo: red play badge + wordmark.
                    egui::Frame::default()
                        .fill(Color32::from_rgb(255, 0, 51))
                        .inner_margin(egui::Margin::symmetric(6, 3))
                        .show(&mut left, |ui| {
                            ui.label(RichText::new("▶").color(Color32::WHITE).size(9.0).strong());
                        });
                    left.label(
                        RichText::new("Rustube")
                            .size(14.0)
                            .strong()
                            .color(Color32::from_rgb(241, 241, 241)),
                    );
                }
                {
                    // Keep the pill clear of the left logo group (~185px)
                    // and the right icon group at narrow widths: centred
                    // pill edges must stay >=185px from the left edge and
                    // symmetrically from the right edge.
                    let pill_w = (row.width() - 370.0).clamp(60.0, 440.0);
                    let pill_rect =
                        egui::Rect::from_center_size(row.center(), egui::Vec2::new(pill_w, row_h));
                    let mut pill = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(pill_rect)
                            .layout(Layout::centered_and_justified(egui::Direction::LeftToRight)),
                    );
                    egui::Frame::default()
                        .fill(Color32::from_rgb(18, 18, 18))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(48, 48, 48)))
                        .corner_radius(egui::CornerRadius::same(3))
                        .inner_margin(egui::Margin::symmetric(10, 3))
                        .show(&mut pill, |ui| {
                            ui.horizontal(|ui| {
                                let response = ui.add(
                                    egui::TextEdit::singleline(&mut self.query)
                                        .frame(false)
                                        .hint_text("Search")
                                        .desired_width((pill_w - 68.0).max(60.0)),
                                );
                                if response.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    submit = true;
                                }
                                if ui
                                    .add(
                                        egui::Button::new("🔍")
                                            .small()
                                            .fill(Color32::from_rgb(34, 34, 34)),
                                    )
                                    .clicked()
                                {
                                    submit = true;
                                }
                            });
                        });
                }
                {
                    let mut right = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(egui::Rect::from_min_size(
                                egui::pos2(row.right() - side_w, row.top()),
                                egui::Vec2::new(side_w, row_h),
                            ))
                            .layout(Layout::right_to_left(Align::Center)),
                    );
                    // Avatar button -> Library.
                    if right
                        .add(
                            egui::Button::new(RichText::new("F").strong())
                                .fill(Color32::from_rgb(39, 39, 39)),
                        )
                        .clicked()
                    {
                        go_library = true;
                    }
                    if right
                        .add(egui::Button::new("🔔").fill(Color32::TRANSPARENT))
                        .clicked()
                    {
                        go_feed = true;
                    }
                }
            });
        if toggle_sidebar {
            self.sidebar_collapsed = !self.sidebar_collapsed;
        }
        if go_feed {
            self.current_tab = Tab::Feed;
        }
        if go_library {
            self.current_tab = Tab::Library;
            self.refresh_library_files();
        }
        if submit {
            // start_search supersedes any in-flight search (cancels its
            // yt-dlp child; the generation guard discards its reply), so
            // Enter/🔍 stay responsive while a search is running instead
            // of being silently swallowed.
            self.start_search();
        }
    }

    fn draw_navigation(&mut self, ctx: &egui::Context) {
        // Auto-collapse on narrow windows (the manual toggle is honoured
        // again as soon as the window is wide enough).
        let auto_collapsed = ctx.available_rect().width() < 720.0;
        let collapsed = self.sidebar_collapsed || auto_collapsed;
        let width = if collapsed { 56.0 } else { 168.0 };
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(width)
            .frame(
                egui::Frame::default()
                    .fill(Color32::from_rgb(15, 15, 15))
                    .inner_margin(egui::Margin::symmetric(8, 10)),
            )
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    self.sidebar_item(ui, collapsed, Tab::Search, "⌂", "Home");
                    self.sidebar_item(ui, collapsed, Tab::Music, "♫", "Music");
                    self.sidebar_item(ui, collapsed, Tab::Gaming, "🎮", "Gaming");
                    self.sidebar_item(ui, collapsed, Tab::Movies, "🎬", "Movies");
                    self.sidebar_item(ui, collapsed, Tab::Feed, "▦", "Subscriptions");
                    self.sidebar_item(ui, collapsed, Tab::Playlists, "≣", "Playlists");
                    self.sidebar_item(ui, collapsed, Tab::History, "◷", "History");
                    self.sidebar_item(ui, collapsed, Tab::Downloads, "↓", "Downloads");
                    self.sidebar_item(ui, collapsed, Tab::Library, "▤", "Library");
                    ui.separator();
                    self.sidebar_item(ui, collapsed, Tab::Settings, "⚙", "Settings");
                    if self.player.is_some() {
                        ui.add_space(4.0);
                        let (rect, _) = ui.allocate_exact_size(
                            egui::Vec2::new(ui.available_width(), 12.0),
                            egui::Sense::hover(),
                        );
                        let cx = if collapsed {
                            rect.center().x
                        } else {
                            rect.left() + 18.0
                        };
                        ui.painter().circle_filled(
                            egui::pos2(cx, rect.center().y),
                            4.5,
                            Color32::from_rgb(80, 200, 120),
                        );
                    }
                    if !collapsed {
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(format!(
                                "{} subscriptions · {} playlists",
                                self.library.subscriptions.len(),
                                self.library.playlists.len()
                            ))
                            .size(9.0)
                            .color(Color32::from_gray(120)),
                        );
                    }
                });
            });
    }

    fn sidebar_item(
        &mut self,
        ui: &mut egui::Ui,
        collapsed: bool,
        tab: Tab,
        icon: &str,
        label: &str,
    ) {
        let selected =
            self.current_tab == tab || (tab == Tab::Search && self.current_tab == Tab::Watch);
        let fill = if selected {
            Color32::from_rgb(39, 39, 39)
        } else {
            Color32::TRANSPARENT
        };
        let clicked = if collapsed {
            let mut clicked = false;
            ui.vertical_centered(|ui| {
                if ui
                    .add_sized(
                        [40.0, 28.0],
                        egui::Button::new(RichText::new(icon).size(13.0)).fill(fill),
                    )
                    .clicked()
                {
                    clicked = true;
                }
                // Icon-only in compact mode (no text label under the icon).
            });
            clicked
        } else {
            // Left-aligned row (Button centres its text): custom paint.
            let (rect, response) = ui.allocate_exact_size(
                egui::Vec2::new(ui.available_width(), 36.0),
                egui::Sense::click(),
            );
            let painter = ui.painter().clone();
            if selected || response.hovered() {
                painter.rect_filled(rect, egui::CornerRadius::same(3), fill);
            }
            let font = egui::FontId::proportional(11.0);
            let text_color = Color32::from_rgb(241, 241, 241);
            let icon_galley = painter.layout_no_wrap(icon.to_owned(), font.clone(), text_color);
            painter.galley(
                egui::pos2(
                    rect.left() + 12.0,
                    rect.center().y - icon_galley.size().y / 2.0,
                ),
                icon_galley,
                text_color,
            );
            let label_galley = painter.layout_no_wrap(label.to_owned(), font, text_color);
            painter.galley(
                egui::pos2(
                    rect.left() + 40.0,
                    rect.center().y - label_galley.size().y / 2.0,
                ),
                label_galley,
                text_color,
            );
            response.clicked()
        };
        if clicked {
            // Clicking Home while a video is playing in PiP goes back
            // to the playing player (Watch tab; the tab-transition logic
            // in update() re-embeds the floating window) instead of the
            // Home feed.
            if tab == Tab::Search && self.pip && self.player.is_some() {
                self.close_pip();
                return;
            }
            self.current_tab = tab;
            if tab == Tab::Search {
                self.searched = false;
            }
            // The one place a directory scan is warranted: entering the tab.
            if tab == Tab::Library {
                self.refresh_library_files();
            }
        }
    }

    /// YouTube-style responsive card grid. Returns the clicked video.
    fn draw_video_grid(&self, ui: &mut egui::Ui, videos: &[Video]) -> Option<Video> {
        let avail = ui.available_width();
        let cols = ((avail / 240.0) as usize).clamp(1, 6);
        let gap = 14.0;
        let card_w = ((avail - gap * (cols - 1) as f32) / cols as f32).max(150.0);
        let mut clicked = None;
        for chunk in videos.chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for video in chunk {
                    let texture = self.thumbnails.get(&video.id).map(|(h, s)| (h, *s));
                    if draw_video_card(ui, video, texture, card_w) {
                        clicked = Some(video.clone());
                    }
                }
            });
            ui.add_space(18.0);
        }
        clicked
    }

    fn queue_thumbnails(&mut self, ctx: &egui::Context, videos: &[Video]) {
        let items: Vec<(String, String)> = videos
            .iter()
            .map(|v| (v.id.clone(), v.thumbnail.clone().unwrap_or_default()))
            .collect();
        self.request_thumbnails(ctx, &items);
    }

    #[allow(clippy::too_many_arguments)]
    fn search_row_texts(
        &mut self,
        ui: &mut egui::Ui,
        video: &Video,
        index: usize,
        open_index: &mut Option<usize>,
        download_index: &mut Option<usize>,
        list_index: &mut Option<usize>,
        subscribe_index: &mut Option<usize>,
    ) {
        let title_resp = ui.add(
            egui::Label::new(RichText::new(video.title.as_str()).size(13.0).strong())
                .sense(egui::Sense::click()),
        );
        if title_resp.clicked() {
            *open_index = Some(index);
        }
        let views = video
            .view_count
            .map(|n| format!("{} views", fmt_compact(n)))
            .unwrap_or_else(|| "views unavailable".to_owned());
        let age = video.timestamp.map(age_label).unwrap_or_default();
        let meta = if age.is_empty() {
            views
        } else {
            format!("{views} · {age}")
        };
        ui.label(
            RichText::new(meta)
                .size(10.0)
                .color(Color32::from_rgb(170, 170, 170)),
        );
        ui.add_space(4.0);
        let channel = if video.uploader.is_empty() {
            "Unknown channel"
        } else {
            video.uploader.as_str()
        };
        ui.horizontal(|ui| {
            draw_avatar(ui, channel, 22.0);
            ui.label(
                RichText::new(channel)
                    .size(10.0)
                    .color(Color32::from_rgb(170, 170, 170)),
            );
        });
        if !video.chapters.is_empty() || !video.caption_languages.is_empty() {
            let mut extra = Vec::new();
            if !video.chapters.is_empty() {
                extra.push(format!("{} chapters", video.chapters.len()));
            }
            if !video.caption_languages.is_empty() {
                extra.push(format!(
                    "Captions: {}",
                    video
                        .caption_languages
                        .iter()
                        .take(4)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            ui.label(
                RichText::new(extra.join(" · "))
                    .size(10.0)
                    .color(Color32::from_rgb(170, 170, 170)),
            );
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.small_button("▶ Watch").clicked() {
                *open_index = Some(index);
            }
            if ui.small_button("Download").clicked() {
                *download_index = Some(index);
            }
            if ui.small_button("+ List").clicked() {
                *list_index = Some(index);
            }
            let already = video
                .channel_id
                .as_ref()
                .is_some_and(|cid| self.library.subscriptions.iter().any(|c| &c.id == cid));
            if video.channel_id.is_some() && !already && ui.small_button("Subscribe").clicked() {
                *subscribe_index = Some(index);
            }
        });
    }

    fn feed_mut(&mut self, kind: CategoryKind) -> &mut CategoryFeed {
        match kind {
            CategoryKind::Music => &mut self.music_feed,
            CategoryKind::Gaming => &mut self.gaming_feed,
            CategoryKind::Movies => &mut self.movies_feed,
        }
    }

    fn start_category(&mut self, kind: CategoryKind) {
        if self.feed_mut(kind).loading {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let ytdlp = self.ytdlp.clone();
        let invidious = self
            .settings
            .invidious_enabled
            .then(|| self.settings.invidious_instance.clone());
        self.feed_mut(kind).error = None;
        self.workers.spawn(move || {
            let result = match &invidious {
                Some(instance) => match kind {
                    CategoryKind::Music => crate::invidious::music(instance, 24),
                    CategoryKind::Gaming => crate::invidious::gaming(instance, 24),
                    CategoryKind::Movies => crate::invidious::movies(instance, 24),
                },
                None => match kind {
                    CategoryKind::Music => ytdlp.music(24),
                    CategoryKind::Gaming => ytdlp.gaming(24),
                    CategoryKind::Movies => ytdlp.movies(24),
                },
            }
            .map_err(|e| e.to_string());
            let _ = sender.send(result);
        });
        let feed = self.feed_mut(kind);
        feed.receiver = Some(receiver);
        feed.loading = true;
        feed.tried = true;
        self.status_message = format!("Loading {}…", kind.label());
    }

    fn draw_category(&mut self, ui: &mut egui::Ui, kind: CategoryKind) {
        let (tried, loading) = {
            let feed = self.feed_mut(kind);
            (feed.tried, feed.loading)
        };
        if !tried && !loading {
            self.start_category(kind);
        }
        ui.label(
            RichText::new(kind.title())
                .size(15.0)
                .strong()
                .color(Color32::from_rgb(241, 241, 241)),
        );
        ui.horizontal(|ui| {
            let loading_now = self.feed_mut(kind).loading;
            if ui
                .add_enabled(!loading_now, egui::Button::new("↻ Refresh"))
                .clicked()
            {
                self.start_category(kind);
            }
            if loading_now {
                ui.spinner();
            }
        });
        ui.add_space(10.0);
        let (empty, loading_now, error) = {
            let feed = self.feed_mut(kind);
            (feed.videos.is_empty(), feed.loading, feed.error.clone())
        };
        if empty && !loading_now {
            if let Some(error) = error {
                ui.label(
                    RichText::new(format!("Could not load {}: {error}", kind.label()))
                        .color(Color32::from_rgb(240, 120, 110)),
                );
                ui.label(
                    RichText::new(format!(
                        "{} loads from YouTube search (US) by default, or via a configured Invidious instance (Settings → type={}, region US). Retry if the network hiccups.",
                        kind.title(), kind.label()
                    ))
                    .color(Color32::from_gray(160)),
                );
            } else {
                ui.label(
                    RichText::new("Nothing loaded yet — press Refresh.")
                        .color(Color32::from_gray(160)),
                );
            }
            return;
        }
        let snapshot = self.feed_mut(kind).videos.clone();
        self.queue_thumbnails(ui.ctx(), &snapshot);
        if let Some(video) = self.draw_video_grid(ui, &snapshot) {
            self.open_watch(video, snapshot);
        }
    }

    fn draw_history(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new(format!("Watch history ({})", self.library.history.len()))
                .size(15.0)
                .strong()
                .color(Color32::from_rgb(241, 241, 241)),
        );
        ui.horizontal(|ui| {
            if self.history_confirm_clear {
                if ui
                    .add(egui::Button::new(
                        RichText::new("Confirm clear all").color(Color32::from_rgb(255, 120, 110)),
                    ))
                    .clicked()
                {
                    self.library.clear_history();
                    self.save_library_best_effort();
                    self.history_confirm_clear = false;
                    self.status_message = "History cleared".to_owned();
                }
                if ui.button("Cancel").clicked() {
                    self.history_confirm_clear = false;
                }
            } else if !self.library.history.is_empty() && ui.button("Clear all").clicked() {
                self.history_confirm_clear = true;
            }
        });
        ui.add_space(10.0);
        if self.library.history.is_empty() {
            ui.label(
                RichText::new("Nothing here yet — videos you play are recorded automatically. Imported legacy history appears here too.")
                    .color(Color32::from_gray(160)),
            );
            return;
        }
        let entries = self.library.history.clone();
        let snapshot: Vec<Video> = entries
            .iter()
            .map(|h| Video {
                id: h.video_id.clone(),
                title: h.title.clone(),
                url: format!("https://www.youtube.com/watch?v={}", h.video_id),
                uploader: h.author.clone(),
                duration: h.duration,
                thumbnail: Some(crate::model::canonical_thumbnail_url(&h.video_id)),
                channel_id: Some(h.author_id.clone()),
                view_count: h.view_count,
                timestamp: if h.time_watched > 0 {
                    Some(h.time_watched)
                } else {
                    None
                },
                ..Video::default()
            })
            .collect();
        self.queue_thumbnails(ui.ctx(), &snapshot);

        let mut open_index: Option<usize> = None;
        let mut remove_index: Option<usize> = None;
        for (index, (entry, video)) in entries.iter().zip(snapshot.iter()).enumerate() {
            ui.horizontal(|ui| {
                let clicked = draw_thumbnail(
                    ui,
                    video,
                    self.thumbnails.get(&video.id).map(|(h, s)| (h, *s)),
                    200.0,
                );
                if clicked {
                    open_index = Some(index);
                }
                ui.add_space(10.0);
                ui.vertical(|ui| {
                    ui.set_width((ui.available_width() - 60.0).max(120.0));
                    let resp = ui.add(
                        egui::Label::new(RichText::new(video.title.as_str()).size(11.5).strong())
                            .sense(egui::Sense::click()),
                    );
                    if resp.clicked() {
                        open_index = Some(index);
                    }
                    let author = if entry.author.is_empty() {
                        "Unknown channel"
                    } else {
                        &entry.author
                    };
                    let when = if entry.time_watched > 0 {
                        format!(" · {}", age_label(entry.time_watched))
                    } else {
                        String::new()
                    };
                    ui.label(
                        RichText::new(format!("{author}{when}"))
                            .size(10.0)
                            .color(Color32::from_rgb(170, 170, 170)),
                    );
                    if let (Some(progress), Some(duration)) = (entry.watch_progress, entry.duration)
                    {
                        if duration > 0.0 {
                            let frac = (progress / duration).clamp(0.0, 1.0) as f32;
                            ui.add(egui::ProgressBar::new(frac).desired_height(5.0));
                            ui.label(
                                RichText::new(format!(
                                    "{} watched",
                                    crate::player::format_time(progress)
                                ))
                                .size(9.5)
                                .color(Color32::from_gray(150)),
                            );
                        }
                    }
                });
                if ui.small_button("✕").clicked() {
                    remove_index = Some(index);
                }
            });
            ui.add_space(10.0);
        }
        if let Some(index) = remove_index {
            if let Some(entry) = entries.get(index) {
                if self.library.remove_history(&entry.video_id.clone()) {
                    self.save_library_best_effort();
                    self.status_message = "Removed from history".to_owned();
                }
            }
        }
        if let Some(index) = open_index {
            if let Some(video) = snapshot.get(index).cloned() {
                self.open_watch(video, snapshot.clone());
            }
        }
    }

    fn draw_playlists(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Playlists")
                .size(15.0)
                .strong()
                .color(Color32::from_rgb(241, 241, 241)),
        );
        ui.add_space(6.0);
        self.draw_playlist_editor(ui);
    }

    fn draw_search(&mut self, ui: &mut egui::Ui) {
        if self.busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Searching YouTube via yt-dlp…");
            });
            ui.add_space(10.0);
        }
        if !self.searched {
            // Home: topic chips + recommended grid (latest subscription
            // videos when available — the cache we already maintain).
            let mut go_feed = false;
            let mut go_downloads = false;
            ui.horizontal(|ui| {
                let chip = |ui: &mut egui::Ui, label: &str, selected: bool| -> bool {
                    ui.add(
                        egui::Button::new(RichText::new(label).size(10.0))
                            .fill(if selected {
                                Color32::from_rgb(241, 241, 241)
                            } else {
                                Color32::from_rgb(39, 39, 39)
                            })
                            .corner_radius(egui::CornerRadius::same(3)),
                    )
                    .clicked()
                };
                chip(ui, "All", true);
                if chip(ui, "Subscriptions", false) {
                    go_feed = true;
                }
                if chip(ui, "Downloads", false) {
                    go_downloads = true;
                }
                ui.label(
                    RichText::new("Latest from your subscriptions")
                        .size(9.0)
                        .color(Color32::from_gray(140)),
                );
            });
            if go_feed {
                self.current_tab = Tab::Feed;
                return;
            }
            if go_downloads {
                self.current_tab = Tab::Downloads;
                return;
            }
            ui.add_space(12.0);
            let snapshot = self.feed_snapshot(24);
            self.queue_thumbnails(ui.ctx(), &snapshot);
            if snapshot.is_empty() {
                ui.label(
                    RichText::new("Search for videos above, or import your legacy FreeTube data (Settings) to fill Home with your subscriptions.")
                        .color(Color32::from_gray(160))
                        .size(11.0),
                );
            } else if let Some(video) = self.draw_video_grid(ui, &snapshot) {
                self.open_watch(video, snapshot);
            }
            return;
        }

        // Search results: YouTube-style wide rows.
        let snapshot = self.videos.clone();
        self.queue_thumbnails(ui.ctx(), &snapshot);
        let mut open_index: Option<usize> = None;
        let mut download_index: Option<usize> = None;
        let mut list_index: Option<usize> = None;
        let mut subscribe_index: Option<usize> = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (index, video) in snapshot.iter().enumerate() {
                    let row_w = ui.available_width();
                    if row_w < 680.0 {
                        // Narrow window: stack thumbnail over text (YouTube mobile style).
                        ui.vertical(|ui| {
                            let clicked = draw_thumbnail(
                                ui,
                                video,
                                self.thumbnails.get(&video.id).map(|(h, s)| (h, *s)),
                                row_w,
                            );
                            if clicked {
                                open_index = Some(index);
                            }
                            ui.add_space(8.0);
                            self.search_row_texts(
                                ui,
                                video,
                                index,
                                &mut open_index,
                                &mut download_index,
                                &mut list_index,
                                &mut subscribe_index,
                            );
                        });
                    } else {
                        ui.horizontal(|ui| {
                            let thumb_w = (ui.available_width() * 0.36).clamp(200.0, 300.0);
                            let clicked = draw_thumbnail(
                                ui,
                                video,
                                self.thumbnails.get(&video.id).map(|(h, s)| (h, *s)),
                                thumb_w,
                            );
                            if clicked {
                                open_index = Some(index);
                            }
                            ui.add_space(12.0);
                            ui.vertical(|ui| {
                                ui.set_width(ui.available_width());
                                self.search_row_texts(
                                    ui,
                                    video,
                                    index,
                                    &mut open_index,
                                    &mut download_index,
                                    &mut list_index,
                                    &mut subscribe_index,
                                );
                            });
                        });
                    }
                    ui.add_space(14.0);
                }
                if snapshot.is_empty() && !self.busy {
                    ui.label(
                        RichText::new("No results. Try different terms.")
                            .color(Color32::from_gray(160)),
                    );
                }
            });
        if let Some(index) = open_index {
            if let Some(video) = snapshot.get(index) {
                let video = video.clone();
                self.open_watch(video, snapshot.clone());
            }
        }
        if let Some(index) = download_index {
            if let Some(video) = snapshot.get(index).cloned() {
                self.start_download(video);
            }
        }
        if let Some(index) = list_index {
            if let Some(video) = snapshot.get(index).cloned() {
                self.add_to_favorites(&video);
            }
        }
        if let Some(index) = subscribe_index {
            if let Some(video) = snapshot.get(index).cloned() {
                if let Some(channel_id) = video.channel_id.clone() {
                    let name = if video.uploader.is_empty() {
                        channel_id.clone()
                    } else {
                        video.uploader.clone()
                    };
                    self.subscribe(channel_id, name);
                }
            }
        }
    }

    fn draw_feed(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Subscriptions")
                .size(15.0)
                .strong()
                .color(Color32::from_rgb(241, 241, 241)),
        );
        let profile_name = self
            .library
            .active_profile(&self.settings.active_profile)
            .map(|p| p.name.as_str())
            .unwrap_or("All Channels");
        ui.label(
            RichText::new(format!(
                "Latest videos from {} subscribed channels (profile: {}). Cached locally; refresh runs one yt-dlp call per channel.",
                self.active_channel_ids().len(),
                profile_name
            ))
            .size(10.0)
            .color(Color32::from_gray(160)),
        );
        ui.add_space(8.0);
        let refreshing = self.feed_receiver.is_some();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!refreshing, egui::Button::new("↻ Refresh feeds"))
                .clicked()
            {
                self.start_feed_refresh();
            }
            if refreshing && ui.button("Cancel").clicked() {
                if let Some(cancel) = &self.feed_cancel {
                    cancel.store(true, Ordering::Relaxed);
                }
                self.feed_status = "Cancelling after current channel…".to_owned();
            }
            if !self.feed_status.is_empty() {
                ui.label(
                    RichText::new(&self.feed_status)
                        .size(9.0)
                        .color(Color32::from_gray(160)),
                );
            }
            if refreshing {
                ui.spinner();
            }
        });
        ui.add_space(12.0);

        let snapshot = self.feed_snapshot(60);
        self.queue_thumbnails(ui.ctx(), &snapshot);
        if snapshot.is_empty() {
            ui.label(
                RichText::new("No cached feed videos yet. Import legacy FreeTube data (Settings) or press “Refresh feeds”.")
                    .color(Color32::from_gray(160)),
            );
        } else if let Some(video) = self.draw_video_grid(ui, &snapshot) {
            self.open_watch(video, snapshot);
        }
    }

    fn draw_watch(&mut self, ui: &mut egui::Ui) {
        let Some(current) = self.watch.clone() else {
            ui.label("Select a video from Home, Search, or Subscriptions.");
            if ui.button("← Back to Home").clicked() {
                self.current_tab = Tab::Search;
                self.searched = false;
            }
            return;
        };
        self.queue_thumbnails(ui.ctx(), std::slice::from_ref(&current));
        let dearrow_branding = self
            .dearrow_state
            .as_ref()
            .filter(|(id, _)| id == &current.id)
            .map(|(_, branding)| branding.clone());
        if let Some(thumb_url) = dearrow_branding
            .as_ref()
            .and_then(|b| b.thumbnail_url.clone())
        {
            let key = format!("{}#dearrow", current.id);
            self.request_thumbnails(ui.ctx(), &[(key, thumb_url)]);
        }
        let display_title = dearrow_branding
            .as_ref()
            .and_then(|b| b.title.clone())
            .unwrap_or_else(|| current.title.clone());
        let using_dearrow_title = display_title != current.title;
        let queue: Vec<Video> = self
            .watch_queue
            .iter()
            .filter(|v| v.id != current.id)
            .cloned()
            .collect();
        self.queue_thumbnails(ui.ctx(), &queue);

        let playing_this = self
            .player
            .as_ref()
            .is_some_and(|s| s.video_id == current.id);
        let subscribed = current
            .channel_id
            .as_ref()
            .is_some_and(|cid| self.library.subscriptions.iter().any(|c| &c.id == cid));

        let mut play = false;
        let mut download = false;
        let mut list = false;
        let mut share = false;
        let mut toggle_subscribe = false;
        let mut open_id: Option<String> = None;
        let mut caption_pick: Option<String> = None;
        let mut load_comments_clicked = false;
        let mut player_actions: Option<PlayerActions> = None;

        let avail = ui.available_width();
        let stacked = avail < 900.0;
        let left_w = if stacked { avail } else { avail * 0.67 };
        let mut captured_rect: Option<(i32, i32, u32, u32)> = None;
        // Logical rect of the pinned-player control strip (screen coords),
        // set during capture when the player is pinned under the header;
        // drawn afterwards as a Foreground area (see below).
        let mut pinned_strip: Option<egui::Rect> = None;
        const PINNED_CONTROLS_H: f32 = 30.0;
        let mut draw_left = |ui: &mut egui::Ui| {
            ui.vertical(|ui| {
                // Main column: player area, title, channel/action row, description.
                ui.set_width(left_w);
                let thumb_h = left_w * 9.0 / 16.0;
                let (rect, _) =
                    ui.allocate_exact_size(egui::Vec2::new(left_w, thumb_h), egui::Sense::hover());
                {
                    // Physical-pixel rect for the X11 embed child.
                    // Convert with pixels_per_point(): that is the scale
                    // egui's painter rasterizes the placeholder at, so
                    // floor/ceil edges match the painted pixels exactly.
                    // (The X-geometry ratio differs by a fraction of a
                    // percent and put the embed 1px outside the painted
                    // rect on the left/right/bottom.)
                    // Floor/ceil edges (not round): the child covers
                    // exactly the painted pixels — no gap, no spill.
                    let ppi = ui.ctx().pixels_per_point();
                    // Rounded edges: nearest device pixel per edge.
                    // Painted coverage spans floor..ceil of the same
                    // products, so rounding can never place the embed
                    // outside the painted rect at any size/position
                    // (max error 0.5px, within the painter AA fringe).
                    //
                    // Sticky pin: clamp the target to the scroll
                    // viewport (just below the header panel). Without
                    // this, scrolling the page up (e.g. down to the
                    // comments) moves the placeholder above the header
                    // and sync's window-bounds clamp parked the embed
                    // at y=0, painting the video over the search pill.
                    // Clamping the top to the viewport top instead pins
                    // the player under the header while the rest of the
                    // page (title, comments) scrolls beneath it, and it
                    // stays put when async comment loading changes the
                    // content height below it. The bottom clamp keeps a
                    // taller-than-viewport player off the status bar.
                    let clip = ui.clip_rect();
                    // Pinned = placeholder scrolled above the viewport
                    // top. Only the playing video gets the strip: the
                    // mpv child composites above every egui layer, so
                    // controls overlaid on the video would be hidden
                    // underneath it — reserving a strip below the
                    // (shrunken) pinned video keeps them visible and
                    // clickable. In-flow controls are skipped while
                    // pinned (they'd scroll away under the video).
                    let pinned = rect.top() < clip.top() - 0.5
                        && playing_this
                        && self.embed.is_some()
                        && !self.pip;
                    let inset = if pinned { PINNED_CONTROLS_H } else { 0.0 };
                    let eff_top = rect.top().max(clip.top());
                    let eff_bottom = (eff_top + rect.height() - inset).min(clip.bottom() - inset);
                    let left = (rect.left() * ppi).round() as i32;
                    let top = (eff_top * ppi).round() as i32;
                    let right = (rect.right() * ppi).round() as i32;
                    let bottom = (eff_bottom * ppi).round() as i32;
                    let w = (right - left).max(0) as u32;
                    let h = (bottom - top).max(0) as u32;
                    captured_rect = if w > 0 && h > 0 {
                        Some((left, top, w, h))
                    } else {
                        None
                    };
                    pinned_strip = if pinned && w > 0 && h > 40 {
                        Some(egui::Rect::from_min_max(
                            egui::pos2(rect.left(), eff_bottom),
                            egui::pos2(rect.right(), eff_bottom + PINNED_CONTROLS_H),
                        ))
                    } else {
                        None
                    };
                    if let Some(embed) = &self.embed {
                        let logical_w = ui.ctx().screen_rect().width();
                        let collapsed_eff = self.sidebar_collapsed || logical_w < 720.0;
                        let sidebar_w = if collapsed_eff { 56.0 } else { 168.0 };
                        embed.set_basis(crate::player::EmbedBasis {
                            dx: rect.left() - sidebar_w,
                            top: eff_top,
                            controls_inset: inset,
                            manual_collapsed: self.sidebar_collapsed,
                            ppp: ppi,
                            avail,
                            sidebar_w,
                            logical_w,
                        });
                    }
                }
                let painter = ui.painter().clone();
                painter.rect_filled(
                    rect,
                    egui::CornerRadius::same(3),
                    Color32::from_rgb(31, 31, 31),
                );
                let player_texture = self
                    .thumbnails
                    .get(&format!("{}#dearrow", current.id))
                    .or_else(|| self.thumbnails.get(&current.id));
                match player_texture {
                    Some((texture, size)) => {
                        painter.image(texture.id(), rect, cover_uv(*size, rect), Color32::WHITE);
                    }
                    None => {
                        let galley = painter.layout_no_wrap(
                            "▶".to_owned(),
                            egui::FontId::proportional(48.0),
                            Color32::from_gray(130),
                        );
                        painter.galley(
                            rect.center() - galley.size() / 2.0,
                            galley,
                            Color32::from_gray(130),
                        );
                    }
                }
                // NOTE: no ui.put() here — put() allocates a new Ui at the rect
                // and drags the layout cursor to it, which laid the title out
                // from inside the player rect (hidden under the embed). Painter
                // + interact overlays do not move the cursor.
                if playing_this {
                    let label_rect =
                        egui::Rect::from_center_size(rect.center(), egui::Vec2::new(360.0, 36.0));
                    painter.rect_filled(
                        label_rect,
                        egui::CornerRadius::same(3),
                        Color32::from_black_alpha(180),
                    );
                    let galley = painter.layout_no_wrap(
                        "▶ Now playing in mpv — controls in the bar below".to_owned(),
                        egui::FontId::proportional(11.0),
                        Color32::WHITE,
                    );
                    painter.galley(
                        label_rect.center() - galley.size() / 2.0,
                        galley,
                        Color32::WHITE,
                    );
                } else {
                    let btn_rect =
                        egui::Rect::from_center_size(rect.center(), egui::Vec2::new(110.0, 38.0));
                    let response = ui.interact(
                        btn_rect,
                        ui.id().with("watch-play-overlay"),
                        egui::Sense::click(),
                    );
                    let fill = if response.hovered() {
                        Color32::from_rgb(62, 62, 62)
                    } else {
                        Color32::from_rgb(39, 39, 39)
                    };
                    painter.rect_filled(btn_rect, egui::CornerRadius::same(3), fill);
                    let galley = painter.layout_no_wrap(
                        "▶ Play".to_owned(),
                        egui::FontId::proportional(13.0),
                        Color32::WHITE,
                    );
                    painter.galley(
                        btn_rect.center() - galley.size() / 2.0,
                        galley,
                        Color32::WHITE,
                    );
                    if response.clicked() {
                        play = true;
                    }
                }

                // Pinned: controls live in the strip under the shrunken
                // video (drawn after this column as a Foreground area);
                // the in-flow bar would scroll away beneath the embed.
                if pinned_strip.is_none() {
                    let embed_present = self.embed.is_some();
                    let pip_active = self.pip;
                    let pip_width = self.embed.as_ref().map(|e| e.pip_width()).unwrap_or(320);
                    let perf_open = self.perf_open;
                    let quality_open = self.quality_open;
                    let screenshot_open = self.screenshot_open;
                    let acts = Self::draw_player_controls(
                        self.player.as_mut(),
                        embed_present,
                        pip_active,
                        pip_width,
                        perf_open,
                        quality_open,
                        screenshot_open,
                        ui,
                    );
                    player_actions = Some(acts);
                }
                ui.add_space(18.0);
                ui.label(
                    RichText::new(display_title.as_str())
                        .size(14.0)
                        .strong()
                        .color(Color32::from_rgb(241, 241, 241)),
                );
                if using_dearrow_title {
                    ui.label(
                        RichText::new(format!("DeArrow title · original: {}", current.title))
                            .size(9.0)
                            .color(Color32::from_gray(140)),
                    );
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let channel = if current.uploader.is_empty() {
                        "Unknown channel"
                    } else {
                        current.uploader.as_str()
                    };
                    draw_avatar(ui, channel, 36.0);
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new(channel).size(11.5).strong());
                        let sub_meta = match (current.view_count, current.timestamp) {
                            (Some(v), Some(ts)) => {
                                format!("{} views · {}", fmt_compact(v), age_label(ts))
                            }
                            (Some(v), None) => format!("{} views", fmt_compact(v)),
                            _ => current.duration_label(),
                        };
                        ui.label(
                            RichText::new(sub_meta)
                                .size(9.0)
                                .color(Color32::from_rgb(170, 170, 170)),
                        );
                    });
                    ui.add_space(16.0);
                    if current.channel_id.is_some() {
                        let (label, bg, fg) = if subscribed {
                            (
                                "Subscribed ✓",
                                Color32::from_rgb(39, 39, 39),
                                Color32::from_rgb(241, 241, 241),
                            )
                        } else {
                            (
                                "Subscribe",
                                Color32::from_rgb(241, 241, 241),
                                Color32::BLACK,
                            )
                        };
                        if ui
                            .add(
                                egui::Button::new(RichText::new(label).color(fg).strong()).fill(bg),
                            )
                            .clicked()
                        {
                            toggle_subscribe = true;
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let pill = |ui: &mut egui::Ui, label: &str| -> bool {
                            ui.add(
                                egui::Button::new(RichText::new(label).size(10.0))
                                    .fill(Color32::from_rgb(39, 39, 39))
                                    .corner_radius(egui::CornerRadius::same(3)),
                            )
                            .clicked()
                        };
                        if pill(ui, "Share") {
                            share = true;
                        }
                        if pill(ui, "+ List") {
                            list = true;
                        }
                        if pill(ui, "⬇ Download") {
                            download = true;
                        }
                    });
                });
                ui.add_space(12.0);
                // Chapters/captions card (views + URL text removed by request).
                if !current.chapters.is_empty() || !current.caption_languages.is_empty() {
                    egui::Frame::default()
                        .fill(Color32::from_rgb(39, 39, 39))
                        .corner_radius(egui::CornerRadius::same(3))
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_width(left_w - 24.0);
                            if !current.chapters.is_empty() {
                                ui.add_space(6.0);
                                ui.label(RichText::new("Chapters").strong().size(10.5));
                                for ch in &current.chapters {
                                    ui.label(
                                        RichText::new(format!(
                                            "{}  {}",
                                            crate::player::format_time(ch.start),
                                            ch.title
                                        ))
                                        .size(10.0)
                                        .color(Color32::from_rgb(220, 220, 220)),
                                    );
                                }
                            }
                            if !current.caption_languages.is_empty() {
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Captions:")
                                            .size(10.0)
                                            .color(Color32::from_rgb(220, 220, 220)),
                                    );
                                    for lang in &current.caption_languages {
                                        let selected = self.settings.caption_lang == *lang;
                                        let btn = egui::Button::new(
                                            RichText::new(lang.as_str()).size(9.0),
                                        )
                                        .fill(if selected {
                                            Color32::from_rgb(241, 241, 241)
                                        } else {
                                            Color32::from_rgb(56, 56, 56)
                                        })
                                        .corner_radius(egui::CornerRadius::same(3));
                                        if ui.add(btn).clicked() {
                                            caption_pick = Some(lang.clone());
                                        }
                                    }
                                    if !self.settings.caption_lang.is_empty()
                                        && ui.small_button("Auto").clicked()
                                    {
                                        caption_pick = Some(String::new());
                                    }
                                });
                                ui.label(
                                    RichText::new("Applies on next Play (mpv --sub-lang).")
                                        .size(9.0)
                                        .color(Color32::from_rgb(160, 160, 160)),
                                );
                            }
                        });
                }
                ui.add_space(14.0);
                ui.separator();
                ui.add_space(6.0);
                // Comments (loaded on demand via yt-dlp extraction).
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Comments").size(11.5).strong());
                    if self.comments_loading {
                        ui.spinner();
                        ui.label("Loading comments…");
                    } else if self.comments_for.as_deref() == Some(current.id.as_str())
                        && !self.comments.is_empty()
                    {
                        ui.label(
                            RichText::new(format!("({})", self.comments.len()))
                                .size(9.0)
                                .color(Color32::from_gray(160)),
                        );
                        if ui.small_button("↻ Reload").clicked() {
                            load_comments_clicked = true;
                        }
                    } else if ui.small_button("Load comments").clicked() {
                        load_comments_clicked = true;
                    }
                });
                if self.comments_for.as_deref() == Some(current.id.as_str())
                    && !self.comments.is_empty()
                {
                    // Height follows the player area size (thumb_h is the
                    // 16:9 player height at the current window width):
                    // comments grow/shrink with the mpv surface.
                    egui::ScrollArea::vertical()
                        .id_salt("watch-comments")
                        .max_height((thumb_h * 0.75).clamp(180.0, 520.0))
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for comment in &self.comments {
                                ui.horizontal(|ui| {
                                    draw_avatar(ui, &comment.author, 28.0);
                                    ui.vertical(|ui| {
                                        ui.set_width(ui.available_width());
                                        let mut head = comment.author.clone();
                                        if let Some(likes) = comment.likes {
                                            head.push_str(&format!(
                                                " · {} likes",
                                                fmt_compact(likes)
                                            ));
                                        }
                                        if let Some(ts) = comment.time {
                                            head.push_str(&format!(" · {}", age_label(ts)));
                                        }
                                        ui.label(RichText::new(head).size(9.0).strong());
                                        ui.label(RichText::new(comment.text.as_str()).size(10.0));
                                    });
                                });
                                ui.add_space(8.0);
                            }
                        });
                }
            });
        };
        let mut draw_right = |ui: &mut egui::Ui| {
            ui.vertical(|ui| {
                // Up-next rail.
                ui.label(RichText::new("Up next").size(11.5).strong());
                ui.add_space(8.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for video in &queue {
                            ui.horizontal(|ui| {
                                let clicked = draw_thumbnail(
                                    ui,
                                    video,
                                    self.thumbnails.get(&video.id).map(|(h, s)| (h, *s)),
                                    140.0,
                                );
                                if clicked {
                                    open_id = Some(video.id.clone());
                                }
                                ui.add_space(8.0);
                                ui.vertical(|ui| {
                                    ui.set_width(ui.available_width());
                                    let resp = ui.add(
                                        egui::Label::new(
                                            RichText::new(video.title.as_str()).size(11.0).strong(),
                                        )
                                        .sense(egui::Sense::click()),
                                    );
                                    if resp.clicked() {
                                        open_id = Some(video.id.clone());
                                    }
                                    let channel = if video.uploader.is_empty() {
                                        "Unknown"
                                    } else {
                                        video.uploader.as_str()
                                    };
                                    ui.label(
                                        RichText::new(channel)
                                            .size(9.0)
                                            .color(Color32::from_rgb(170, 170, 170)),
                                    );
                                    let meta = match (video.view_count, video.timestamp) {
                                        (Some(v), Some(ts)) => {
                                            format!("{} · {}", fmt_compact(v), age_label(ts))
                                        }
                                        _ => video.duration_label(),
                                    };
                                    ui.label(
                                        RichText::new(meta)
                                            .size(9.0)
                                            .color(Color32::from_rgb(170, 170, 170)),
                                    );
                                });
                            });
                            ui.add_space(10.0);
                        }
                        if queue.is_empty() {
                            ui.label(
                                RichText::new(
                                    "Nothing queued — play a video from Home or Subscriptions.",
                                )
                                .size(10.0)
                                .color(Color32::from_gray(160)),
                            );
                        }
                    });
            });
        };
        if stacked {
            ui.vertical(|ui| {
                draw_left(ui);
                ui.add_space(16.0);
                draw_right(ui);
            });
        } else {
            ui.horizontal(|ui| {
                draw_left(ui);
                ui.add_space(16.0);
                draw_right(ui);
            });
        }

        // Pinned-player compact controls: Foreground area over the
        // scrolling content, in the strip reserved below the shrunken
        // pinned video (the mpv child composites above every egui
        // layer, so the strip must sit outside the video rect to stay
        // visible and clickable).
        if let Some(strip) = pinned_strip {
            if playing_this && self.player.is_some() {
                let pip_active = self.pip;
                let mut pinned_actions = PlayerActions::default();
                egui::Area::new(egui::Id::new("pinned-player-controls"))
                    .fixed_pos(strip.min)
                    .order(egui::Order::Foreground)
                    .show(ui.ctx(), |ui| {
                        egui::Frame::default()
                            .fill(Color32::from_black_alpha(215))
                            .inner_margin(egui::Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                ui.set_width((strip.width() - 16.0).max(0.0));
                                pinned_actions = Self::draw_pinned_controls(
                                    self.player.as_mut().expect("checked is_some above"),
                                    pip_active,
                                    ui,
                                );
                            });
                    });
                player_actions = Some(pinned_actions);
            }
        }

        self.video_rect = captured_rect;
        if let Some(actions) = player_actions.take() {
            self.apply_player_actions(ui.ctx(), actions);
        }
        if load_comments_clicked {
            self.load_comments(&current);
        }
        if let Some(lang) = caption_pick {
            self.settings.caption_lang = lang;
            match storage::save_settings(&self.settings) {
                Ok(()) => {
                    self.status_message = if self.settings.caption_lang.is_empty() {
                        "Caption preference cleared".to_owned()
                    } else {
                        format!("Caption language: {}", self.settings.caption_lang)
                    };
                }
                Err(error) => self.error_message = Some(error.to_string()),
            }
        }
        if play {
            self.play_video(&current);
        }
        if download {
            self.start_download(current.clone());
        }
        if list {
            self.add_to_favorites(&current);
        }
        if share {
            ui.ctx().copy_text(current.display_url());
            self.status_message = "Link copied to clipboard".to_owned();
        }
        if toggle_subscribe {
            if let Some(cid) = current.channel_id.clone() {
                if subscribed {
                    if self.library.unsubscribe(&cid) {
                        self.save_library_best_effort();
                        self.status_message = "Unsubscribed".to_owned();
                    }
                } else {
                    let name = if current.uploader.is_empty() {
                        cid.clone()
                    } else {
                        current.uploader.clone()
                    };
                    self.subscribe(cid, name);
                }
            }
        }
        if let Some(id) = open_id {
            if let Some(next) = queue.iter().find(|v| v.id == id).cloned() {
                let q = self.watch_queue.clone();
                self.open_watch(next, q);
            }
        }
    }

    fn draw_downloads(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Downloads").size(15.0).strong());
        ui.label(
            RichText::new(self.settings.download_directory.clone())
                .size(9.0)
                .color(Color32::from_gray(145)),
        );
        ui.add_space(14.0);
        let mut cancel_id: Option<u64> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for task in &self.downloads {
                egui::Frame::group(ui.style())
                    .fill(Color32::from_rgb(25, 26, 31))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(task.title.clone()).strong());
                            if !task.finished && ui.button("Cancel").clicked() {
                                cancel_id = Some(task.id);
                            }
                        });
                        ui.add(egui::ProgressBar::new(task.progress / 100.0).show_percentage());
                        let color = if task.failed {
                            Color32::from_rgb(235, 90, 90)
                        } else if task.finished {
                            Color32::from_rgb(100, 190, 135)
                        } else {
                            Color32::from_gray(155)
                        };
                        ui.label(RichText::new(task.status.clone()).size(9.0).color(color));
                    });
                ui.add_space(6.0);
            }
            if self.downloads.is_empty() {
                ui.label(
                    RichText::new("No downloads yet. Start one from Search.")
                        .color(Color32::from_gray(135)),
                );
            }
        });
        if let Some(id) = cancel_id {
            if let Some(task) = self.downloads.iter_mut().find(|t| t.id == id) {
                task.cancel.store(true, Ordering::Relaxed);
                task.status = "Cancelling…".to_owned();
            }
        }
    }

    fn draw_playlist_editor(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new(format!("Playlists ({})", self.library.playlists.len())).strong());
        // Create-playlist row.
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.new_playlist_name)
                    .hint_text("New playlist name…")
                    .desired_width(220.0),
            );
            if ui.button("Create").clicked() {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let id = format!("pl-{now_ms}");
                if self
                    .library
                    .create_playlist(&id, &self.new_playlist_name.clone())
                {
                    self.new_playlist_name.clear();
                    self.save_library_best_effort();
                    self.status_message = "Playlist created".to_owned();
                } else {
                    self.error_message =
                        Some("Playlist name must be non-empty and unique".to_owned());
                }
            }
        });
        let mut remove_target: Option<(String, String)> = None;
        let mut start_rename: Option<String> = None;
        let mut save_rename: Option<String> = None;
        let mut cancel_rename = false;
        let mut delete_target: Option<String> = None;
        if self.library.playlists.is_empty() {
            ui.label(
                RichText::new("None yet — create one above, import legacy playlists, or use “+ List” on a video after importing.")
                    .color(Color32::from_gray(135)),
            );
        } else {
            egui::ScrollArea::vertical()
                .id_salt("library-playlists")
                .max_height(260.0)
                .show(ui, |ui| {
                    for playlist in &self.library.playlists {
                        let pid = playlist.id.clone();
                        if self.renaming_playlist.as_deref() == Some(pid.as_str()) {
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.rename_text)
                                        .desired_width(200.0),
                                );
                                if ui.small_button("Save").clicked() {
                                    save_rename = Some(pid.clone());
                                }
                                if ui.small_button("Cancel").clicked() {
                                    cancel_rename = true;
                                }
                            });
                        } else {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{} ({}){}",
                                        playlist.name,
                                        playlist.videos.len(),
                                        if playlist.protected {
                                            " · protected"
                                        } else {
                                            ""
                                        }
                                    ))
                                    .strong(),
                                );
                                if ui.small_button("Rename").clicked() {
                                    start_rename = Some(pid.clone());
                                }
                                if !playlist.protected {
                                    if self.delete_confirm.as_deref() == Some(pid.as_str()) {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("Confirm delete")
                                                        .color(Color32::from_rgb(255, 120, 110)),
                                                )
                                                .small(),
                                            )
                                            .clicked()
                                        {
                                            delete_target = Some(pid.clone());
                                        }
                                    } else if ui.small_button("Delete").clicked() {
                                        delete_target = Some(format!("confirm:{pid}"));
                                    }
                                }
                            });
                        }
                        for video in playlist.videos.iter().take(20) {
                            ui.horizontal(|ui| {
                                ui.label(format!("    {} — {}", video.title, video.author));
                                if ui.small_button("✕").clicked() {
                                    remove_target = Some((pid.clone(), video.video_id.clone()));
                                }
                            });
                        }
                        if playlist.videos.len() > 20 {
                            ui.label(format!("    … +{} more", playlist.videos.len() - 20));
                        }
                        ui.add_space(4.0);
                    }
                });
        }
        if let Some(pid) = start_rename {
            self.rename_text = self
                .library
                .playlists
                .iter()
                .find(|p| p.id == pid)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            self.renaming_playlist = Some(pid);
        }
        if cancel_rename {
            self.renaming_playlist = None;
        }
        if let Some(pid) = save_rename {
            if self
                .library
                .rename_playlist(&pid, &self.rename_text.clone())
            {
                self.save_library_best_effort();
                self.status_message = "Playlist renamed".to_owned();
            }
            self.renaming_playlist = None;
        }
        if let Some(target) = delete_target {
            if let Some(pid) = target.strip_prefix("confirm:") {
                self.delete_confirm = Some(pid.to_owned());
            } else if self.library.delete_playlist(&target) {
                self.delete_confirm = None;
                if self.renaming_playlist.as_deref() == Some(target.as_str()) {
                    self.renaming_playlist = None;
                }
                self.save_library_best_effort();
                self.status_message = "Playlist deleted".to_owned();
            } else {
                self.error_message = Some("Cannot delete a protected playlist".to_owned());
            }
        }
        if let Some((pid, video_id)) = remove_target {
            if self.library.remove_from_playlist(&pid, &video_id) {
                self.save_library_best_effort();
                self.status_message = "Removed from playlist".to_owned();
            }
        }
    }

    fn draw_library(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Local library").size(15.0).strong());
        ui.label(
            RichText::new("Downloaded files, imported subscriptions and locally recorded history.")
                .size(10.0)
                .color(Color32::from_gray(145)),
        );
        ui.add_space(10.0);
        if ui.button("Refresh file list").clicked() {
            self.refresh_library_files();
        }
        ui.add_space(14.0);

        // `library_files` is a cache refreshed on tab entry / download
        // completion — never scan the filesystem during repaint.
        let directory = PathBuf::from(self.settings.download_directory.trim());
        ui.label(RichText::new("Downloaded files").strong());
        if !directory.is_dir() {
            ui.label(
                RichText::new("The download directory does not exist yet.")
                    .color(Color32::from_gray(135)),
            );
        } else if self.library_files.is_empty() {
            ui.label(
                RichText::new("No media files found in the download directory.")
                    .color(Color32::from_gray(135)),
            );
        } else {
            egui::ScrollArea::vertical()
                .id_salt("library-files")
                .max_height(180.0)
                .show(ui, |ui| {
                    for path in &self.library_files {
                        let name = path
                            .file_name()
                            .unwrap_or_else(|| std::ffi::OsStr::new(""))
                            .to_string_lossy()
                            .into_owned();
                        ui.horizontal(|ui| {
                            ui.label("♪");
                            ui.label(name);
                        });
                    }
                });
        }

        ui.add_space(16.0);
        ui.label(
            RichText::new(format!(
                "Subscriptions ({})",
                self.library.subscriptions.len()
            ))
            .strong(),
        );
        let mut unsubscribe_id: Option<String> = None;
        if self.library.subscriptions.is_empty() {
            ui.label(RichText::new("None yet. Import legacy FreeTube data from Settings, or subscribe in the legacy app first.").color(Color32::from_gray(135)));
        } else {
            egui::ScrollArea::vertical()
                .id_salt("library-subs")
                .max_height(180.0)
                .show(ui, |ui| {
                    for channel in &self.library.subscriptions {
                        ui.horizontal(|ui| {
                            ui.label(format!("●  {}", channel.name));
                            if ui.small_button("Unsubscribe").clicked() {
                                unsubscribe_id = Some(channel.id.clone());
                            }
                        });
                    }
                });
        }
        if let Some(channel_id) = unsubscribe_id {
            if self.library.unsubscribe(&channel_id) {
                self.save_library_best_effort();
                self.status_message = "Unsubscribed".to_owned();
            }
        }

        ui.add_space(16.0);
        ui.label(RichText::new(format!("History ({})", self.library.history.len())).strong());
        if self.library.history.is_empty() {
            ui.label(RichText::new("Nothing played or imported yet. Videos you open here are recorded automatically.").color(Color32::from_gray(135)));
        } else {
            egui::ScrollArea::vertical()
                .id_salt("library-history")
                .max_height(220.0)
                .show(ui, |ui| {
                    for entry in &self.library.history {
                        let author = if entry.author.is_empty() {
                            "Unknown channel"
                        } else {
                            &entry.author
                        };
                        ui.label(format!("{} — {}", entry.title, author));
                    }
                });
        }

        ui.add_space(16.0);
        ui.label(RichText::new(format!("Profiles ({})", self.library.profiles.len())).strong());
        if self.library.profiles.is_empty() {
            ui.label(RichText::new("None imported yet.").color(Color32::from_gray(135)));
        } else {
            let mut activate_id: Option<String> = None;
            egui::ScrollArea::vertical()
                .id_salt("library-profiles")
                .max_height(130.0)
                .show(ui, |ui| {
                    for profile in &self.library.profiles {
                        ui.horizontal(|ui| {
                            let marker = if profile.id == self.settings.active_profile {
                                "▶"
                            } else {
                                "●"
                            };
                            ui.label(format!(
                                "{marker} {} ({} channels)",
                                profile.name,
                                profile.channel_ids.len()
                            ));
                            if profile.id != self.settings.active_profile
                                && ui.small_button("Use").clicked()
                            {
                                activate_id = Some(profile.id.clone());
                            }
                        });
                    }
                });
            if let Some(id) = activate_id {
                self.settings.active_profile = id;
                if let Err(error) = storage::save_settings(&self.settings) {
                    self.error_message = Some(error.to_string());
                } else {
                    self.status_message = "Active profile changed".to_owned();
                }
            }
        }

        ui.add_space(16.0);
        ui.label(RichText::new(format!("Playlists ({})", self.library.playlists.len())).strong());
        if ui.button("Open Playlists page").clicked() {
            self.current_tab = Tab::Playlists;
        }

        ui.add_space(16.0);
        ui.label(
            RichText::new(format!(
                "Search history ({})",
                self.library.search_history.len()
            ))
            .strong(),
        );
        if self.library.search_history.is_empty() {
            ui.label(
                RichText::new("No searches recorded or imported yet.")
                    .color(Color32::from_gray(135)),
            );
        } else {
            egui::ScrollArea::vertical()
                .id_salt("library-search-history")
                .max_height(140.0)
                .show(ui, |ui| {
                    for entry in &self.library.search_history {
                        ui.label(format!("• {}", entry.query));
                    }
                });
            if ui.button("Clear search history").clicked() {
                self.library.search_history.clear();
                self.save_library_best_effort();
                self.status_message = "Search history cleared".to_owned();
            }
        }
    }

    fn draw_settings(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Settings").size(15.0).strong());
        ui.add_space(12.0);
        ui.label(RichText::new("Download directory").strong());
        ui.text_edit_singleline(&mut self.download_directory_edit);
        ui.label(
            RichText::new("Use an absolute path. yt-dlp writes files directly to this directory.")
                .size(9.0)
                .color(Color32::from_gray(140)),
        );
        ui.add_space(10.0);
        if ui.button("Save settings").clicked() {
            let path = PathBuf::from(self.download_directory_edit.trim());
            if !path.is_absolute() {
                self.error_message =
                    Some("The download directory must be an absolute path".to_owned());
            } else {
                self.settings.download_directory = path.to_string_lossy().into_owned();
                self.settings.invidious_instance = self
                    .invidious_instance_edit
                    .trim()
                    .trim_end_matches('/')
                    .to_owned();
                match storage::save_settings(&self.settings) {
                    Ok(()) => {
                        self.status_message = "Settings saved".to_owned();
                        self.error_message = None;
                    }
                    Err(error) => self.error_message = Some(error.to_string()),
                }
            }
        }
        ui.add_space(18.0);
        ui.label(RichText::new("Playback quality").strong());
        ui.horizontal(|ui| {
            ui.label("Maximum height (0 = unlimited):");
            ui.add(
                egui::DragValue::new(&mut self.settings.max_height)
                    .range(0..=8640)
                    .speed(10),
            );
        });
        ui.label(
            RichText::new("H.264 is preferred at or below the cap so Intel iGPUs without AV1/VP9 hardware decode do not fall back to software decoding. Applies to the next Play/Download; press Save settings to persist.")
                .size(9.0)
                .color(Color32::from_gray(140)),
        );
        ui.add_space(8.0);
        ui.checkbox(
            &mut self.settings.sponsorblock,
            "SponsorBlock segment marking (via yt-dlp; contacts sponsor.ajay.app)",
        );
        ui.label(
            RichText::new("Marks sponsor/intro/outro segments as chapters in downloads and mpv playback. Press Save settings to persist.")
                .size(9.0)
                .color(Color32::from_gray(140)),
        );
        ui.add_space(8.0);
        ui.checkbox(
            &mut self.settings.dearrow,
            "DeArrow titles/thumbnails (contacts sponsor.ajay.app + dearrow-thumb.ajay.app)",
        );
        ui.checkbox(
            &mut self.settings.invidious_enabled,
            "Use Invidious instance for search/feed instead of yt-dlp",
        );
        ui.horizontal(|ui| {
            ui.label("Instance:");
            ui.text_edit_singleline(&mut self.invidious_instance_edit);
        });
        ui.label(
            RichText::new("Host only, e.g. inv.nadeko.net (https assumed). Press Save settings to persist all of the above.")
                .size(9.0)
                .color(Color32::from_gray(140)),
        );

        ui.add_space(18.0);
        ui.label(RichText::new("Legacy FreeTube data").strong());
        ui.label(
            RichText::new(format!(
                "Subscriptions: {}, profiles: {}, playlists: {}, history entries: {}. Import reads {} read-only — the legacy NeDB files are never modified.",
                self.library.subscriptions.len(),
                self.library.profiles.len(),
                self.library.playlists.len(),
                self.library.history.len(),
                importer::legacy_user_data_dir().display()
            ))
            .size(9.0)
            .color(Color32::from_gray(140)),
        );
        let importing = self.import_receiver.is_some();
        if ui
            .add_enabled(
                !importing,
                egui::Button::new(if importing {
                    "Importing…"
                } else {
                    "Import legacy subscriptions & history"
                }),
            )
            .clicked()
        {
            self.start_import();
        }

        ui.add_space(18.0);
        ui.label(RichText::new("External tools").strong());
        ui.label(format!(
            "yt-dlp: {}",
            self.yt_dlp_version.as_deref().unwrap_or("not detected")
        ));
        ui.label("Playback: mpv (install separately)");
        ui.label("Media merging: ffmpeg (recommended)");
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
