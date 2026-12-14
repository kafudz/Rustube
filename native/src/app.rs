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
        let url = video.display_url();
        thread::spawn(move || {
            if let Err(error) =
                ytdlp.download(&url, &destination, max_height, task_id, &events, &cancel)
            {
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
                Ok(Ok(data)) => {
                    self.import_receiver = None;
                    let (added_subs, added_history) =
                        self.library.merge(data.channels, data.history);
                    match storage::save_library(&self.library) {
                        Ok(()) => {
                            let report = &data.report;
                            self.status_message = format!(
                                "Imported {added_subs} subscriptions and {added_history} history entries \
                                 ({} legacy subscriptions / {} history records found; {} malformed lines skipped, \
                                 {} operator-update lines skipped{})",
                                report.subscription_count,
                                report.history_count,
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
                                    Vec2::new(ui.available_width() - 190.0, 72.0),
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
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.button("Download").clicked() {
                                        download_index = Some(index);
                                    }
                                    if ui.button("Play").clicked() {
                                        play_index = Some(index);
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
        if self.library.subscriptions.is_empty() {
            ui.label(RichText::new("None yet. Import legacy FreeTube data from Settings, or subscribe in the legacy app first.").color(Color32::from_gray(135)));
        } else {
            egui::ScrollArea::vertical()
                .id_salt("library-subs")
                .max_height(180.0)
                .show(ui, |ui| {
                    for channel in &self.library.subscriptions {
                        ui.label(format!("●  {}", channel.name));
                    }
                });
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

        ui.add_space(18.0);
        ui.label(RichText::new("Legacy FreeTube data").strong());
        ui.label(
            RichText::new(format!(
                "Subscriptions: {}, history entries: {}. Import reads {} read-only — the legacy NeDB files are never modified.",
                self.library.subscriptions.len(),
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
                Tab::Downloads => self.draw_downloads(ui),
                Tab::Library => self.draw_library(ui),
                Tab::Settings => self.draw_settings(ui),
            });

        if !self.version_checked
            || self.busy
            || self.import_receiver.is_some()
            || self.downloads.iter().any(|task| !task.finished)
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }
    }
}
