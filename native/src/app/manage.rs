//! Manage pages: playlist editor, Library, and Settings.

use super::*;

impl VeytuneApp {
    pub(super) fn draw_playlists(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Playlists")
                .size(15.0)
                .strong()
                .color(Color32::from_rgb(241, 241, 241)),
        );
        ui.add_space(6.0);
        self.draw_playlist_editor(ui);
    }

    pub(super) fn draw_playlist_editor(&mut self, ui: &mut egui::Ui) {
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

    pub(super) fn draw_library(&mut self, ui: &mut egui::Ui) {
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

    pub(super) fn draw_settings(&mut self, ui: &mut egui::Ui) {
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
        ui.checkbox(
            &mut self.settings.ytjs_enabled,
            "Experimental: embedded youtubei.js (Deno) for search/comments/URLs instead of yt-dlp (falls back on failure)",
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
