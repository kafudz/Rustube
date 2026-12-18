//! Downloads: starting yt-dlp downloads and the Downloads page.

use super::*;

impl RustubeApp {
    pub(super) fn start_download(&mut self, video: Video) {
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

    pub(super) fn draw_downloads(&mut self, ui: &mut egui::Ui) {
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
}
