//! Playback: mpv spawn/control, player bars (in-flow and pinned),
//! quality/perf application, screenshots, PiP exit.

use super::*;

impl VeytuneApp {
    /// Persist the current player's position for its video (if any).
    pub(super) fn save_player_progress(&mut self) {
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

    pub(super) fn clear_embed(&mut self) {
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
    pub(super) fn stop_player(&mut self) {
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
    pub(super) fn restart_current_playback(&mut self) {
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

    pub(super) fn apply_quality(&mut self, quality: String) {
        self.settings.quality_override = quality;
        if let Err(error) = storage::save_settings(&self.settings) {
            eprintln!("veytune: could not save quality preference: {error}");
        }
        self.restart_current_playback();
    }

    pub(super) fn apply_perf(&mut self, preset: String) {
        self.settings.performance = preset;
        if let Err(error) = storage::save_settings(&self.settings) {
            eprintln!("veytune: could not save performance preset: {error}");
        }
        self.restart_current_playback();
    }

    pub(super) fn play_video(&mut self, video: &Video) {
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
            .arg("--title=Veytune");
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
                    eprintln!("veytune: X11 embed unavailable ({error}); using mpv window");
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
            let path = storage::private_runtime_dir().map(|base| {
                let path = base.join(format!(
                    "veytune-mpv-{}-{}.sock",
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
                                "veytune: mpv IPC unavailable ({error}); external playback only"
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_player_controls(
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
    pub(super) fn draw_pinned_controls(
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
    pub(super) fn close_pip(&mut self) {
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
    pub(super) fn take_screenshot(&mut self, target_w: u32) {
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
        let tmp = storage::private_runtime_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("veytune-shot-{}-{stamp}.png", std::process::id()));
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
                    format!("veytune-{secs}{suffix}-{target_w}w.png")
                } else {
                    format!("veytune-{secs}{suffix}.png")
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

    pub(super) fn apply_player_actions(&mut self, ctx: &egui::Context, actions: PlayerActions) {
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
    pub(super) fn player_bar_frame() -> egui::Frame {
        egui::Frame::default()
            .fill(Color32::from_rgb(24, 25, 30))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(42, 44, 52)))
            .inner_margin(egui::Margin::symmetric(12, 4))
    }

    pub(super) fn draw_player_panel(&mut self, ctx: &egui::Context) {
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
}
