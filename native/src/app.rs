use crate::{
    importer,
    model::{DownloadEvent, HistoryEntry, Video},
    storage::{self, LibraryState, Settings},
    ytdlp::{format_selector, YtDlp},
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
    Feed,
    Downloads,
    Library,
    Settings,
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

pub struct FreeTubeApp {
    ytdlp: YtDlp,
    yt_dlp_version: Option<String>,
    query: String,
    videos: Vec<Video>,
    /// `(generation, result)` — a reply whose generation is no longer
    /// current (superseded by a newer search or cancelled) is discarded,
    /// so a slow stale query cannot overwrite fresh results.
    search_receiver: Option<Receiver<SearchReply>>,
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
}

impl FreeTubeApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.window_fill = Color32::from_rgb(25, 27, 32);
        visuals.panel_fill = Color32::from_rgb(20, 22, 26);
        visuals.extreme_bg_color = Color32::from_rgb(14, 16, 19);
        visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(30, 33, 39);
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(39, 43, 50);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(53, 59, 69);
        visuals.widgets.active.bg_fill = Color32::from_rgb(65, 72, 84);
        visuals.selection.bg_fill = Color32::from_rgb(174, 42, 56);
        visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);
        visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(8);
        visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(8);
        visuals.widgets.active.corner_radius = egui::CornerRadius::same(8);
        cc.egui_ctx.set_visuals(visuals);
        cc.egui_ctx.style_mut(|style| {
            style.spacing.item_spacing = Vec2::new(10.0, 9.0);
            style.spacing.button_padding = Vec2::new(12.0, 7.0);
            style.visuals.window_stroke = Stroke::new(1.0_f32, Color32::from_rgb(54, 58, 66));
        });

        let settings = storage::load_settings();
        let download_directory_edit = settings.download_directory.clone();
        let (download_sender, download_receiver) = mpsc::channel();
        let ytdlp = YtDlp::new();
        let version_probe = ytdlp.clone();
        let (version_tx, version_rx) = mpsc::channel();
        thread::spawn(move || {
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
            },
        );
        self.library.history.truncate(500);
        if let Err(error) = storage::save_library(&self.library) {
            eprintln!("freetube-native: could not persist history: {error}");
        }
    }

    fn start_search(&mut self) {
        let query = self.query.trim().to_owned();
        if query.is_empty() {
            self.error_message = Some("Enter a search term first".to_owned());
            return;
        }

        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        let is_url = query.starts_with("https://") || query.starts_with("http://");
        self.search_text = query.clone();
        self.search_was_url = is_url;
        let (sender, receiver) = mpsc::channel();
        let ytdlp = self.ytdlp.clone();
        thread::spawn(move || {
            // http:// goes through video_info too, which rejects it with a
            // clear message instead of treating the URL as search text.
            let result = if query.starts_with("https://") || query.starts_with("http://") {
                ytdlp.video_info(&query).map(|video| vec![video])
            } else {
                ytdlp.search(&query, 20)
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
        thread::spawn(move || {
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
        thread::spawn(move || {
            let _ = sender.send(importer::import().map_err(|e| e.to_string()));
        });
        self.import_receiver = Some(receiver);
        self.status_message = format!(
            "Importing legacy data from {} (read-only)…",
            importer::legacy_user_data_dir().display()
        );
        self.error_message = None;
    }

    fn play_video(&mut self, video: &Video) {
        let url = video.display_url();
        if let Err(error) = crate::ytdlp::validate_youtube_url(&url) {
            self.error_message = Some(error.to_string());
            return;
        }
        let mut command = Command::new("mpv");
        command
            .arg("--no-config")
            .arg("--force-window=yes")
            .arg("--ytdl=yes")
            // Hardware decode where available (VA-API/QSV on Intel Linux).
            // `auto-safe` refuses hwdec paths mpv deems broken instead of
            // failing playback outright.
            .arg("--hwdec=auto-safe")
            .arg(format!(
                "--ytdl-format={}",
                format_selector(self.settings.max_height)
            ))
            .arg("--title=FreeTube Native");
        if self.settings.sponsorblock {
            command.arg("--sponsorblock-mark=all");
        }
        // Only pass an explicit yt-dlp path for a non-PATH executable.
        // mpv parses this option value itself and embedded `=`/`,`/spaces
        // in a path corrupt it; a bare `yt-dlp` is found via PATH anyway.
        if !self.ytdlp.is_bare_name() {
            command.arg(format!(
                "--script-opts=ytdl_hook-ytdl_path={}",
                self.ytdlp.executable().to_string_lossy()
            ));
        }
        match command.arg(url).spawn() {
            Ok(mut child) => {
                // Reap mpv: dropping a `Child` without waiting leaves a
                // zombie until this process exits, one per play.
                thread::spawn(move || {
                    let _ = child.wait();
                });
                self.status_message = format!("Opened {} in mpv", video.title);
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
            eprintln!("freetube-native: could not persist library: {error}");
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
        thread::spawn(move || {
            for channel_id in channel_ids {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let result = ytdlp
                    .channel_videos(&channel_id, 5)
                    .map_err(|e| e.to_string());
                let _ = sender.send((generation, channel_id, result));
            }
        });
        self.feed_receiver = Some(receiver);
        self.error_message = None;
    }

    fn receive_background_events(&mut self) {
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
                        self.busy = false;
                        self.status_message = format!("{} results", self.videos.len());
                        self.error_message = None;
                        if !self.search_was_url {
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
                            eprintln!("freetube-native: could not save imported settings: {error}")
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
                        added_total += self.library.merge_feed(
                            &channel_id,
                            videos.iter().map(crate::model::FeedVideo::from).collect(),
                        );
                    }
                    Err(error) => {
                        self.feed_failed += 1;
                        eprintln!("freetube-native: feed fetch for {channel_id} failed: {error}");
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

    fn draw_header(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header")
            .frame(
                egui::Frame::default()
                    .fill(Color32::from_rgb(25, 27, 32))
                    .inner_margin(egui::Margin::symmetric(22, 14)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("▶")
                            .size(24.0)
                            .color(Color32::from_rgb(220, 60, 75)),
                    );
                    ui.vertical(|ui| {
                        ui.label(RichText::new("FreeTube").size(21.0).strong());
                        ui.label(
                            RichText::new("NATIVE · RUST + yt-dlp")
                                .size(9.0)
                                .color(Color32::from_gray(145)),
                        );
                    });
                    ui.add_space(28.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let version = self.yt_dlp_version.as_deref().unwrap_or("checking yt-dlp…");
                        ui.label(
                            RichText::new(version)
                                .size(11.0)
                                .color(Color32::from_gray(145)),
                        );
                        ui.label(
                            RichText::new("yt-dlp")
                                .size(11.0)
                                .color(Color32::from_gray(190)),
                        );
                    });
                });
            });
    }

    fn draw_navigation(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("navigation")
            .frame(
                egui::Frame::default()
                    .fill(Color32::from_rgb(20, 22, 26))
                    .inner_margin(egui::Margin::symmetric(18, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    self.nav_button(ui, Tab::Search, "Search");
                    self.nav_button(ui, Tab::Feed, "Subscriptions");
                    self.nav_button(ui, Tab::Downloads, "Downloads");
                    self.nav_button(ui, Tab::Library, "Library");
                    self.nav_button(ui, Tab::Settings, "Settings");
                });
            });
    }

    fn nav_button(&mut self, ui: &mut egui::Ui, tab: Tab, label: &str) {
        let selected = self.current_tab == tab;
        let text = if selected {
            RichText::new(label).strong().color(Color32::WHITE)
        } else {
            RichText::new(label).color(Color32::from_gray(165))
        };
        let response = ui.add(egui::Button::new(text).fill(if selected {
            Color32::from_rgb(145, 37, 50)
        } else {
            Color32::TRANSPARENT
        }));
        if response.clicked() {
            self.current_tab = tab;
            // The one place a directory scan is warranted: entering the tab.
            if tab == Tab::Library {
                self.refresh_library_files();
            }
        }
    }

    fn draw_search(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.label(RichText::new("Discover videos").size(22.0).strong());
        ui.label(
            RichText::new(
                "Search YouTube or paste a video URL. Results are resolved through yt-dlp.",
            )
            .size(12.0)
            .color(Color32::from_gray(155)),
        );
        ui.add_space(16.0);

        let mut submit = false;
        ui.horizontal(|ui| {
            let response = ui.add_sized(
                [ui.available_width() - 112.0, 42.0],
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("Search videos or paste a YouTube URL…"),
            );
            if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                submit = true;
            }
            if ui
                .add_sized(
                    [100.0, 42.0],
                    egui::Button::new(if self.busy { "Searching…" } else { "Search" }),
                )
                .clicked()
            {
                submit = true;
            }
        });
        if submit && !self.busy {
            self.start_search();
        }

        ui.add_space(16.0);
        if self.busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Fetching search results with yt-dlp…");
            });
        }

        // Borrow by index and act after the loop: cloning the whole result
        // list every frame (egui redraws continuously) is pure allocation
        // churn for a list that only changes once per search.
        let mut play_index: Option<usize> = None;
        let mut download_index: Option<usize> = None;
        let mut list_index: Option<usize> = None;
        let mut subscribe_index: Option<usize> = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for index in 0..self.videos.len() {
                    let video = &self.videos[index];
                    egui::Frame::group(ui.style())
                        .fill(Color32::from_rgb(27, 30, 36))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(45, 49, 57)))
                        .inner_margin(egui::Margin::symmetric(14, 12))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    Vec2::new(ui.available_width() - 330.0, 72.0),
                                    Layout::top_down(Align::Min),
                                    |ui| {
                                        ui.label(
                                            RichText::new(video.title.as_str()).size(14.0).strong(),
                                        );
                                        ui.add_space(3.0);
                                        let uploader = if video.uploader.is_empty() {
                                            "Unknown channel"
                                        } else {
                                            video.uploader.as_str()
                                        };
                                        ui.label(
                                            RichText::new(uploader)
                                                .size(11.0)
                                                .color(Color32::from_gray(155)),
                                        );
                                        ui.label(
                                            RichText::new(video.duration_label())
                                                .size(10.0)
                                                .color(Color32::from_gray(130)),
                                        );
                                        if !video.chapters.is_empty() {
                                            let first = &video.chapters[0];
                                            ui.label(
                                                RichText::new(format!(
                                                    "Chapters: {} ({} …)",
                                                    video.chapters.len(),
                                                    first.title
                                                ))
                                                .size(10.0)
                                                .color(Color32::from_gray(130)),
                                            );
                                        }
                                        if !video.caption_languages.is_empty() {
                                            let langs: Vec<&str> = video
                                                .caption_languages
                                                .iter()
                                                .take(4)
                                                .map(String::as_str)
                                                .collect();
                                            ui.label(
                                                RichText::new(format!(
                                                    "Captions: {}",
                                                    langs.join(", ")
                                                ))
                                                .size(10.0)
                                                .color(Color32::from_gray(130)),
                                            );
                                        }
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.button("Download").clicked() {
                                        download_index = Some(index);
                                    }
                                    if ui.button("Play").clicked() {
                                        play_index = Some(index);
                                    }
                                    if ui.button("+ List").clicked() {
                                        list_index = Some(index);
                                    }
                                    let already_subscribed =
                                        video.channel_id.as_ref().is_some_and(|cid| {
                                            self.library.subscriptions.iter().any(|c| &c.id == cid)
                                        });
                                    if video.channel_id.is_some()
                                        && !already_subscribed
                                        && ui.button("Subscribe").clicked()
                                    {
                                        subscribe_index = Some(index);
                                    }
                                });
                            });
                        });
                    if index + 1 < self.videos.len() {
                        ui.add_space(6.0);
                    }
                }
                if self.videos.is_empty() && !self.busy {
                    ui.add_space(14.0);
                    ui.label(
                        RichText::new("Search results will appear here.")
                            .color(Color32::from_gray(130)),
                    );
                }
            });
        if let Some(index) = download_index {
            if let Some(video) = self.videos.get(index).cloned() {
                self.start_download(video);
            }
        }
        if let Some(index) = play_index {
            // Clone only the single clicked video (for record_history)
            // instead of the whole result list every frame.
            if let Some(video) = self.videos.get(index).cloned() {
                self.play_video(&video);
            }
        }
        if let Some(index) = list_index {
            if let Some(video) = self.videos.get(index).cloned() {
                self.add_to_favorites(&video);
            }
        }
        if let Some(index) = subscribe_index {
            if let Some(video) = self.videos.get(index).cloned() {
                if let Some(channel_id) = video.channel_id {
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
        ui.label(RichText::new("Subscription feed").size(22.0).strong());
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
            .size(12.0)
            .color(Color32::from_gray(155)),
        );
        ui.add_space(10.0);
        let refreshing = self.feed_receiver.is_some();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!refreshing, egui::Button::new("Refresh feeds"))
                .clicked()
            {
                self.start_feed_refresh();
            }
            if refreshing && ui.button("Cancel refresh").clicked() {
                if let Some(cancel) = &self.feed_cancel {
                    cancel.store(true, Ordering::Relaxed);
                }
                self.feed_status = "Cancelling after current channel…".to_owned();
            }
            if !self.feed_status.is_empty() {
                ui.label(
                    RichText::new(&self.feed_status)
                        .size(11.0)
                        .color(Color32::from_gray(155)),
                );
            }
            if refreshing {
                ui.spinner();
            }
        });
        ui.add_space(14.0);

        // Aggregate references (no per-frame string clones), newest first.
        let channel_ids = self.active_channel_ids();
        let mut feed: Vec<&crate::model::FeedVideo> = Vec::new();
        for id in &channel_ids {
            if let Some(videos) = self.library.feed_cache.get(id) {
                feed.extend(videos.iter());
            }
        }
        feed.sort_by_key(|v| std::cmp::Reverse(v.published.unwrap_or(0)));
        feed.truncate(150);

        let mut play_index: Option<usize> = None;
        let mut download_index: Option<usize> = None;
        let mut list_index: Option<usize> = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (index, item) in feed.iter().enumerate() {
                    egui::Frame::group(ui.style())
                        .fill(Color32::from_rgb(27, 30, 36))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(45, 49, 57)))
                        .inner_margin(egui::Margin::symmetric(14, 12))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    Vec2::new(ui.available_width() - 260.0, 58.0),
                                    Layout::top_down(Align::Min),
                                    |ui| {
                                        ui.label(RichText::new(item.title.as_str()).size(14.0).strong());
                                        ui.add_space(3.0);
                                        let author = if item.author.is_empty() {
                                            "Unknown channel"
                                        } else {
                                            item.author.as_str()
                                        };
                                        let views = item
                                            .view_count
                                            .map(|n| format!(" · {n} views"))
                                            .unwrap_or_default();
                                        ui.label(
                                            RichText::new(format!("{author}{views}"))
                                                .size(11.0)
                                                .color(Color32::from_gray(155)),
                                        );
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.button("Download").clicked() {
                                        download_index = Some(index);
                                    }
                                    if ui.button("Play").clicked() {
                                        play_index = Some(index);
                                    }
                                    if ui.button("+ List").clicked() {
                                        list_index = Some(index);
                                    }
                                });
                            });
                        });
                    if index + 1 < feed.len() {
                        ui.add_space(6.0);
                    }
                }
                if feed.is_empty() {
                    ui.label(
                        RichText::new(
                            "No cached feed videos yet. Import legacy FreeTube data (Settings) or press “Refresh feeds”.",
                        )
                        .color(Color32::from_gray(130)),
                    );
                }
            });

        // Resolve the clicked row to an owned Video first: `feed` borrows
        // `self.library`, so no &mut self call may happen while it is live.
        enum FeedAction {
            Play(Video),
            Download(Video),
            List(Video),
        }
        let action = if let Some(index) = play_index {
            feed.get(index)
                .map(|item| FeedAction::Play(Video::from(*item)))
        } else if let Some(index) = download_index {
            feed.get(index)
                .map(|item| FeedAction::Download(Video::from(*item)))
        } else if let Some(index) = list_index {
            feed.get(index)
                .map(|item| FeedAction::List(Video::from(*item)))
        } else {
            None
        };
        drop(feed);
        match action {
            Some(FeedAction::Play(video)) => self.play_video(&video),
            Some(FeedAction::Download(video)) => self.start_download(video),
            Some(FeedAction::List(video)) => self.add_to_favorites(&video),
            None => {}
        }
    }

    fn draw_downloads(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Downloads").size(22.0).strong());
        ui.label(
            RichText::new(self.settings.download_directory.clone())
                .size(11.0)
                .color(Color32::from_gray(145)),
        );
        ui.add_space(14.0);
        let mut cancel_id: Option<u64> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for task in &self.downloads {
                egui::Frame::group(ui.style())
                    .fill(Color32::from_rgb(27, 30, 36))
                    .inner_margin(egui::Margin::symmetric(14, 12))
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
                        ui.label(RichText::new(task.status.clone()).size(11.0).color(color));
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

    fn draw_library(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Local library").size(22.0).strong());
        ui.label(
            RichText::new("Downloaded files, imported subscriptions and locally recorded history.")
                .size(12.0)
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
        if self.library.playlists.is_empty() {
            ui.label(
                RichText::new(
                    "None imported yet. Use “+ List” on a video after importing or creating one.",
                )
                .color(Color32::from_gray(135)),
            );
        } else {
            egui::ScrollArea::vertical()
                .id_salt("library-playlists")
                .max_height(220.0)
                .show(ui, |ui| {
                    for playlist in &self.library.playlists {
                        ui.label(
                            RichText::new(format!("{} ({})", playlist.name, playlist.videos.len()))
                                .strong(),
                        );
                        for video in playlist.videos.iter().take(20) {
                            ui.label(format!("    {} — {}", video.title, video.author));
                        }
                        if playlist.videos.len() > 20 {
                            ui.label(format!("    … +{} more", playlist.videos.len() - 20));
                        }
                    }
                });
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
        ui.label(RichText::new("Settings").size(22.0).strong());
        ui.add_space(12.0);
        ui.label(RichText::new("Download directory").strong());
        ui.text_edit_singleline(&mut self.download_directory_edit);
        ui.label(
            RichText::new("Use an absolute path. yt-dlp writes files directly to this directory.")
                .size(11.0)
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
                .size(11.0)
                .color(Color32::from_gray(140)),
        );
        ui.add_space(8.0);
        ui.checkbox(
            &mut self.settings.sponsorblock,
            "SponsorBlock segment marking (via yt-dlp; contacts sponsor.ajay.app)",
        );
        ui.label(
            RichText::new("Marks sponsor/intro/outro segments as chapters in downloads and mpv playback. Press Save settings to persist.")
                .size(11.0)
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
            .size(11.0)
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

impl eframe::App for FreeTubeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive_background_events();
        // Esc cancels an in-flight search. The worker thread keeps running
        // yt-dlp to completion (60s cap) but its reply is discarded via the
        // generation counter — the UI is responsive immediately.
        if self.busy && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.search_generation = self.search_generation.wrapping_add(1);
            self.search_receiver = None;
            self.busy = false;
            self.status_message = "Search cancelled".to_owned();
        }
        self.draw_header(ctx);
        self.draw_navigation(ctx);

        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::default()
                    .fill(Color32::from_rgb(18, 20, 23))
                    .inner_margin(egui::Margin::symmetric(18, 7)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("●").color(if self.error_message.is_some() {
                        Color32::from_rgb(235, 95, 95)
                    } else {
                        Color32::from_rgb(100, 190, 135)
                    }));
                    ui.label(
                        RichText::new(self.status_message.clone())
                            .size(11.0)
                            .color(Color32::from_gray(155)),
                    );
                    if let Some(error) = &self.error_message {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(error.clone())
                                    .size(11.0)
                                    .color(Color32::from_rgb(240, 120, 110)),
                            );
                        });
                    }
                });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::default().inner_margin(egui::Margin::symmetric(22, 18)))
            .show(ctx, |ui| match self.current_tab {
                Tab::Search => self.draw_search(ui),
                Tab::Feed => self.draw_feed(ui),
                Tab::Downloads => self.draw_downloads(ui),
                Tab::Library => self.draw_library(ui),
                Tab::Settings => self.draw_settings(ui),
            });

        if !self.version_checked
            || self.busy
            || self.import_receiver.is_some()
            || self.feed_receiver.is_some()
            || self.downloads.iter().any(|task| !task.finished)
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }
    }
}
