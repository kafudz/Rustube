use crate::{
    model::{DownloadEvent, Video},
    storage::{self, Settings},
    ytdlp::YtDlp,
};
use eframe::egui::{self, Align, Color32, Layout, RichText, Stroke, Vec2};
use std::{
    path::PathBuf,
    process::Command,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Search,
    Downloads,
    Library,
    Settings,
}

#[derive(Debug, Clone)]
struct DownloadTask {
    id: u64,
    title: String,
    progress: f32,
    status: String,
    finished: bool,
    failed: bool,
}

pub struct FreeTubeApp {
    ytdlp: YtDlp,
    yt_dlp_version: Option<String>,
    query: String,
    videos: Vec<Video>,
    search_receiver: Option<Receiver<Result<Vec<Video>, String>>>,
    download_sender: Sender<DownloadEvent>,
    download_receiver: Receiver<DownloadEvent>,
    version_receiver: Receiver<Result<String, String>>,
    version_checked: bool,
    downloads: Vec<DownloadTask>,
    next_task_id: u64,
    settings: Settings,
    download_directory_edit: String,
    current_tab: Tab,
    busy: bool,
    status_message: String,
    error_message: Option<String>,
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
            style.visuals.window_stroke = Stroke::new(1.0, Color32::from_rgb(54, 58, 66));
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

        Self {
            ytdlp,
            yt_dlp_version: None,
            query: String::new(),
            videos: Vec::new(),
            search_receiver: None,
            download_sender,
            download_receiver,
            version_receiver: version_rx,
            version_checked: false,
            downloads: Vec::new(),
            next_task_id: 1,
            settings,
            download_directory_edit,
            current_tab: Tab::Search,
            busy: false,
            status_message: "Ready".to_owned(),
            error_message: None,
        }
    }

    fn start_search(&mut self) {
        let query = self.query.trim().to_owned();
        if query.is_empty() {
            self.error_message = Some("Enter a search term first".to_owned());
            return;
        }

        let (sender, receiver) = mpsc::channel();
        let ytdlp = self.ytdlp.clone();
        thread::spawn(move || {
            let result = if query.starts_with("https://") || query.starts_with("http://") {
                ytdlp.video_info(&query).map(|video| vec![video])
            } else {
                ytdlp.search(&query, 20)
            }
            .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        self.search_receiver = Some(receiver);
        self.busy = true;
        self.error_message = None;
        self.status_message = if query.starts_with("https://") || query.starts_with("http://") {
            "Resolving video URL…".to_owned()
        } else {
            format!("Searching for “{query}”…")
        };
    }

    fn start_download(&mut self, video: Video) {
        let task_id = self.next_task_id;
        self.next_task_id = self.next_task_id.saturating_add(1);
        let destination = PathBuf::from(self.settings.download_directory.trim());
        if destination.as_os_str().is_empty() || !destination.is_absolute() {
            self.error_message = Some("Choose an absolute download directory in Settings".to_owned());
            return;
        }

        self.downloads.push(DownloadTask {
            id: task_id,
            title: video.title.clone(),
            progress: 0.0,
            status: "Starting yt-dlp…".to_owned(),
            finished: false,
            failed: false,
        });
        self.current_tab = Tab::Downloads;
        self.status_message = format!("Downloading {}", video.title);
        let ytdlp = self.ytdlp.clone();
        let events = self.download_sender.clone();
        let url = video.display_url();
        thread::spawn(move || {
            if let Err(error) = ytdlp.download(&url, &destination, task_id, &events) {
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

    fn play_video(&mut self, video: &Video) {
        let url = video.display_url();
        if let Err(error) = crate::ytdlp::validate_youtube_url(&url) {
            self.error_message = Some(error.to_string());
            return;
        }
        let ytdl_hook_path = format!(
            "--script-opts=ytdl_hook-ytdl_path={}",
            self.ytdlp.executable().to_string_lossy()
        );
        match Command::new("mpv")
            .arg("--no-config")
            .arg("--force-window=yes")
            .arg("--ytdl=yes")
            .arg(ytdl_hook_path)
            .arg("--ytdl-format=bv*+ba/b")
            .arg("--title=FreeTube Native")
            .arg(url)
            .spawn()
        {
            Ok(_) => {
                self.status_message = format!("Opened {} in mpv", video.title);
                self.error_message = None;
            }
            Err(error) => {
                self.error_message = Some(format!("Could not launch mpv: {error}. Install mpv to play videos."));
            }
        }
    }

    fn receive_background_events(&mut self) {
        match self.version_receiver.try_recv() {
            Ok(Ok(version)) => {
                self.yt_dlp_version = Some(version);
                self.version_checked = true;
                if self.error_message.as_deref().is_some_and(|message| message.starts_with("yt-dlp not found:")) {
                    self.error_message = None;
                }
            }
            Ok(Err(error)) => {
                self.yt_dlp_version = Some("not installed".to_owned());
                self.version_checked = true;
                self.error_message = Some(format!("yt-dlp not found: {error}"));
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.version_checked = true;
                if self.yt_dlp_version.is_none() {
                    self.yt_dlp_version = Some("not detected".to_owned());
                    self.error_message = Some("Could not check the yt-dlp installation".to_owned());
                }
            }
        }

        let search_result = self.search_receiver.as_ref().map(Receiver::try_recv);
        match search_result {
            Some(Ok(Ok(videos))) => {
                self.videos = videos;
                self.busy = false;
                self.status_message = format!("{} results", self.videos.len());
                self.error_message = None;
                self.search_receiver = None;
            }
            Some(Ok(Err(error))) => {
                self.busy = false;
                self.status_message = "Search failed".to_owned();
                self.error_message = Some(error);
                self.search_receiver = None;
            }
            Some(Err(TryRecvError::Empty)) | None => {}
            Some(Err(TryRecvError::Disconnected)) => {
                self.busy = false;
                self.error_message = Some("The search worker stopped unexpectedly".to_owned());
                self.search_receiver = None;
            }
        }

        while let Ok(event) = self.download_receiver.try_recv() {
            if let Some(task) = self.downloads.iter_mut().find(|task| task.id == event.task_id) {
                if let Some(progress) = event.progress {
                    task.progress = progress;
                }
                task.status = event.message;
                task.finished = event.finished;
                task.failed = event.failed;
            }
        }
    }

    fn draw_header(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header")
            .frame(egui::Frame::default().fill(Color32::from_rgb(25, 27, 32)).inner_margin(egui::Margin::symmetric(22, 14)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("▶").size(24.0).color(Color32::from_rgb(220, 60, 75)));
                    ui.vertical(|ui| {
                        ui.label(RichText::new("FreeTube").size(21.0).strong());
                        ui.label(RichText::new("NATIVE · RUST + yt-dlp").size(9.0).color(Color32::from_gray(145)));
                    });
                    ui.add_space(28.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let version = self.yt_dlp_version.as_deref().unwrap_or("checking yt-dlp…");
                        ui.label(RichText::new(version).size(11.0).color(Color32::from_gray(145)));
                        ui.label(RichText::new("yt-dlp").size(11.0).color(Color32::from_gray(190)));
                    });
                });
            });
    }

    fn draw_navigation(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("navigation")
            .frame(egui::Frame::default().fill(Color32::from_rgb(20, 22, 26)).inner_margin(egui::Margin::symmetric(18, 8)))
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
        let response = ui.add(egui::Button::new(text).fill(if selected { Color32::from_rgb(145, 37, 50) } else { Color32::TRANSPARENT }));
        if response.clicked() {
            self.current_tab = tab;
        }
    }

    fn draw_search(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.label(RichText::new("Discover videos").size(22.0).strong());
        ui.label(RichText::new("Search YouTube or paste a video URL. Results are resolved through yt-dlp.").size(12.0).color(Color32::from_gray(155)));
        ui.add_space(16.0);

        let mut submit = false;
        ui.horizontal(|ui| {
            let response = ui.add_sized(
                [ui.available_width() - 112.0, 42.0],
                egui::TextEdit::singleline(&mut self.query).hint_text("Search videos or paste a YouTube URL…"),
            );
            if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                submit = true;
            }
            if ui.add_sized([100.0, 42.0], egui::Button::new(if self.busy { "Searching…" } else { "Search" })).clicked() {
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

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let videos = self.videos.clone();
            for (index, video) in videos.into_iter().enumerate() {
                egui::Frame::group(ui.style())
                    .fill(Color32::from_rgb(27, 30, 36))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(45, 49, 57)))
                    .inner_margin(egui::Margin::symmetric(14, 12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.allocate_ui_with_layout(
                                Vec2::new(ui.available_width() - 190.0, 72.0),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.label(RichText::new(video.title.clone()).size(14.0).strong());
                                    ui.add_space(3.0);
                                    let uploader = if video.uploader.is_empty() { "Unknown channel" } else { video.uploader.as_str() };
                                    ui.label(RichText::new(uploader).size(11.0).color(Color32::from_gray(155)));
                                    ui.label(RichText::new(video.duration_label()).size(10.0).color(Color32::from_gray(130)));
                                },
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button("Download").clicked() {
                                    self.start_download(video.clone());
                                }
                                if ui.button("Play").clicked() {
                                    self.play_video(&video);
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
                ui.label(RichText::new("Search results will appear here.").color(Color32::from_gray(130)));
            }
        });
    }

    fn draw_downloads(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Downloads").size(22.0).strong());
        ui.label(RichText::new(self.settings.download_directory.clone()).size(11.0).color(Color32::from_gray(145)));
        ui.add_space(14.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            for task in &self.downloads {
                egui::Frame::group(ui.style())
                    .fill(Color32::from_rgb(27, 30, 36))
                    .inner_margin(egui::Margin::symmetric(14, 12))
                    .show(ui, |ui| {
                        ui.label(RichText::new(task.title.clone()).strong());
                        ui.add(egui::ProgressBar::new(task.progress / 100.0).show_percentage());
                        let color = if task.failed { Color32::from_rgb(235, 90, 90) } else if task.finished { Color32::from_rgb(100, 190, 135) } else { Color32::from_gray(155) };
                        ui.label(RichText::new(task.status.clone()).size(11.0).color(color));
                    });
                ui.add_space(6.0);
            }
            if self.downloads.is_empty() {
                ui.label(RichText::new("No downloads yet. Start one from Search.").color(Color32::from_gray(135)));
            }
        });
    }

    fn draw_library(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Local library").size(22.0).strong());
        ui.label(RichText::new("Files downloaded by yt-dlp in your configured download directory.").size(12.0).color(Color32::from_gray(145)));
        ui.add_space(14.0);
        let directory = PathBuf::from(self.settings.download_directory.trim());
        if !directory.is_dir() {
            ui.label(RichText::new("The download directory does not exist yet.").color(Color32::from_gray(135)));
            return;
        }
        match std::fs::read_dir(&directory) {
            Ok(entries) => {
                let mut files = entries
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
                    .collect::<Vec<_>>();
                files.sort();
                for path in files {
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
            }
            Err(error) => {
                ui.label(RichText::new(format!("Library unavailable: {error}")).color(Color32::from_rgb(235, 120, 100)));
            }
        }
    }

    fn draw_settings(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Settings").size(22.0).strong());
        ui.add_space(12.0);
        ui.label(RichText::new("Download directory").strong());
        ui.text_edit_singleline(&mut self.download_directory_edit);
        ui.label(RichText::new("Use an absolute path. yt-dlp writes files directly to this directory.").size(11.0).color(Color32::from_gray(140)));
        ui.add_space(10.0);
        if ui.button("Save settings").clicked() {
            let path = PathBuf::from(self.download_directory_edit.trim());
            if !path.is_absolute() {
                self.error_message = Some("The download directory must be an absolute path".to_owned());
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
        ui.label(RichText::new("External tools").strong());
        ui.label(format!("yt-dlp: {}", self.yt_dlp_version.as_deref().unwrap_or("not detected")));
        ui.label("Playback: mpv (install separately)");
        ui.label("Media merging: ffmpeg (recommended)");
    }
}

impl eframe::App for FreeTubeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive_background_events();
        self.draw_header(ctx);
        self.draw_navigation(ctx);

        egui::TopBottomPanel::bottom("status")
            .frame(egui::Frame::default().fill(Color32::from_rgb(18, 20, 23)).inner_margin(egui::Margin::symmetric(18, 7)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("●").color(if self.error_message.is_some() { Color32::from_rgb(235, 95, 95) } else { Color32::from_rgb(100, 190, 135) }));
                    ui.label(RichText::new(self.status_message.clone()).size(11.0).color(Color32::from_gray(155)));
                    if let Some(error) = &self.error_message {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new(error.clone()).size(11.0).color(Color32::from_rgb(240, 120, 110)));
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

        if !self.version_checked || self.busy || self.downloads.iter().any(|task| !task.finished) {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }
    }
}
