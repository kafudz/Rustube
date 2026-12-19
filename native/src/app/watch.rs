//! Watch page: layout (including the pinned-player capture), chapters/
//! captions card, and comment loading.

use super::*;

impl VeytuneApp {
    pub(super) fn load_comments(&mut self, video: &Video) {
        if self.comments_loading {
            return;
        }
        self.comments_loading = true;
        self.comments_for = Some(video.id.clone());
        self.comments.clear();
        let sender = self.comments_sender.clone();
        let video_id = video.id.clone();
        let url = video.display_url();
        if self.settings.ytjs_enabled {
            let _ = self.ytjs_sender.send(crate::ytjs::YtJsJob::Comments {
                video_id,
                url,
                ytdlp: self.ytdlp.clone(),
                reply: sender,
            });
        } else {
            let ytdlp = self.ytdlp.clone();
            self.workers.spawn(move || {
                let result = ytdlp.comments(&url, 20).map_err(|e| e.to_string());
                let _ = sender.send((video_id, result));
            });
        }
        self.status_message = "Loading comments (yt-dlp extraction can take a while)…".to_owned();
    }

    pub(super) fn draw_watch(&mut self, ui: &mut egui::Ui) {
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
                    // Hysteresis: pin as soon as the placeholder crosses
                    // the viewport top; unpin only 8px back past it.
                    // Without a dead band, scroll jitter at the boundary
                    // flips pinned<->unpinned per frame (strip inset and
                    // the in-flow bar toggle with it) — screen shaking.
                    let pinned_now = if self.player_pinned {
                        rect.top() < clip.top() + 8.0
                    } else {
                        rect.top() < clip.top() - 0.5
                    };
                    let pinned = pinned_now && playing_this && self.embed.is_some() && !self.pip;
                    self.player_pinned = pinned;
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
                    // No nested scroll area: comments flow in the
                    // page scroll, under the pinned player. A nested
                    // box sized from available space fed its height
                    // back into the outer scroll offset (outer page
                    // unscrollable in wide windows; shaking while
                    // scrolling to the comments in compact mode).
                    for comment in &self.comments {
                        ui.horizontal(|ui| {
                            draw_avatar(ui, &comment.author, 28.0);
                            ui.vertical(|ui| {
                                ui.set_width(ui.available_width());
                                let mut head = comment.author.clone();
                                if let Some(likes) = comment.likes {
                                    head.push_str(&format!(" · {} likes", fmt_compact(likes)));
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
                }
            });
        };
        let mut draw_right = |ui: &mut egui::Ui| {
            ui.vertical(|ui| {
                // Up-next rail.
                ui.label(RichText::new("Up next").size(11.5).strong());
                ui.add_space(8.0);
                // No nested scroll area (same feedback problem as
                // the comments box): the rail flows in the page scroll.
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
                        RichText::new("Nothing queued — play a video from Home or Subscriptions.")
                            .size(10.0)
                            .color(Color32::from_gray(160)),
                    );
                }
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
                            // Opaque (not alpha-blended): translucent
                            // text ghosting through while it scrolls
                            // beneath read as flicker/shaking.
                            .fill(Color32::from_rgb(20, 20, 23))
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
}
