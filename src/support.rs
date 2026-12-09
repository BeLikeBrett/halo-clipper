use super::*;
impl ClipperApp {
    pub(super) fn show_support(&mut self, ctx: &egui::Context) {
        self.updater.poll();
        if matches!(self.updater.state, crate::updater::State::Working(_)) {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let mut open = self.support_open;
        egui::Window::new("Updates & support")
            .open(&mut open)
            .default_width(460.0)
            .anchor(Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(true)
            .show(ctx, |ui| {
                // ── Header: name, version, and a one-word status ──
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Halo Clipper")
                            .font(theme::semibold(18.0))
                            .color(theme::TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .font(theme::mono(13.0))
                            .color(theme::TEXT_MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let status = match &self.updater.state {
                            crate::updater::State::Available(..) => {
                                Some(("Update available", theme::ACCENT))
                            }
                            crate::updater::State::Staged(_) => {
                                Some(("Ready to install", theme::ACCENT))
                            }
                            crate::updater::State::Current => {
                                Some(("Up to date", theme::TEXT_MUTED))
                            }
                            _ => None,
                        };
                        if let Some((text, color)) = status {
                            ui.label(RichText::new(text).size(12.0).color(color));
                        }
                    });
                });
                ui.add_space(2.0);
                ui.hyperlink_to(
                    RichText::new("Project & releases on GitHub").size(12.5),
                    crate::updater::REPO,
                );
                ui.add_space(12.0);

                if ui
                    .checkbox(
                        &mut self.settings.check_updates_on_startup,
                        "Check for updates when Halo Clipper starts",
                    )
                    .changed()
                {
                    if let Err(e) = self.settings.save() {
                        self.status = format!("Could not save update preference: {e:#}");
                    }
                }
                ui.add_space(8.0);

                // ── Update status card ──
                let mut check = false;
                let mut download = None;
                let mut install = None;
                egui::Frame::none()
                    .fill(theme::BG_BUTTON)
                    .rounding(egui::Rounding::same(8.0))
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                    .inner_margin(egui::Margin::symmetric(14.0, 12.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        match &self.updater.state {
                            crate::updater::State::Idle => {
                                ui.label(
                                    RichText::new("Check whether a newer release is available.")
                                        .color(theme::TEXT_SECONDARY),
                                );
                                ui.add_space(8.0);
                                check = ui.button("Check for updates").clicked();
                            }
                            crate::updater::State::Working(message) => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(RichText::new(message).color(theme::TEXT_SECONDARY));
                                });
                            }
                            crate::updater::State::Current => {
                                ui.label(
                                    RichText::new("You’re on the latest stable release.")
                                        .color(theme::TEXT_SECONDARY),
                                );
                                ui.add_space(8.0);
                                check = ui.button("Check again").clicked();
                            }
                            crate::updater::State::Available(m, notes) => {
                                ui.label(
                                    RichText::new(format!("Version {} is available", m.version))
                                        .font(theme::medium(14.5))
                                        .color(theme::TEXT_PRIMARY),
                                );
                                ui.add_space(8.0);
                                match notes.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                    Some(text) => {
                                        ui.label(
                                            RichText::new("What’s new")
                                                .size(11.5)
                                                .color(theme::TEXT_MUTED),
                                        );
                                        ui.add_space(3.0);
                                        egui::ScrollArea::vertical()
                                            .id_salt("update_notes")
                                            .max_height(150.0)
                                            .auto_shrink([false, true])
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new(text)
                                                        .size(12.5)
                                                        .color(theme::TEXT_SECONDARY),
                                                );
                                            });
                                    }
                                    None => {
                                        ui.hyperlink_to(
                                            "Read the release notes on GitHub",
                                            format!(
                                                "{}/releases/tag/v{}",
                                                crate::updater::REPO,
                                                m.version
                                            ),
                                        );
                                    }
                                }
                                ui.add_space(12.0);
                                ui.horizontal(|ui| {
                                    if ui.button("Download & verify update").clicked() {
                                        download = Some(m.clone());
                                    }
                                    ui.hyperlink_to(
                                        RichText::new("Release page").size(12.5),
                                        format!(
                                            "{}/releases/tag/v{}",
                                            crate::updater::REPO,
                                            m.version
                                        ),
                                    );
                                });
                            }
                            crate::updater::State::Staged(path) => {
                                ui.label(
                                    RichText::new(
                                        "Update downloaded — signature and checksum verified.",
                                    )
                                    .color(theme::TEXT_SECONDARY),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(
                                        "Installing closes and restarts Halo Clipper. Export your \
                                         work first — the timeline isn’t saved.",
                                    )
                                    .size(12.0)
                                    .color(theme::TEXT_MUTED),
                                );
                                ui.add_space(10.0);
                                let busy = self.export.is_some();
                                if ui
                                    .add_enabled(
                                        !busy,
                                        egui::Button::new("Install update & restart"),
                                    )
                                    .clicked()
                                {
                                    install = Some(path.clone());
                                }
                                if busy {
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new("Close the export dialog before installing.")
                                            .size(12.0)
                                            .color(theme::ACCENT_ERR),
                                    );
                                }
                            }
                            crate::updater::State::Error(e) => {
                                ui.colored_label(theme::ACCENT_ERR, e);
                                ui.add_space(8.0);
                                check = ui.button("Try again").clicked();
                            }
                        }
                    });

                if check {
                    self.updater.check();
                }
                if let Some(m) = download {
                    self.updater.download(m);
                }
                if let Some(path) = install {
                    match crate::updater::install(&path) {
                        Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                        Err(e) => {
                            self.updater.state = crate::updater::State::Error(format!("{e:#}"))
                        }
                    }
                }

                ui.add_space(16.0);
                ui.separator();
                ui.add_space(10.0);

                // ── Report a problem ──
                ui.label(
                    RichText::new("Send logs")
                        .font(theme::medium(14.5))
                        .color(theme::TEXT_PRIMARY),
                );
                ui.add_space(3.0);
                ui.label(
                    RichText::new(
                        "Freezing, export errors, anything odd? Say what happened, then \
                         Send logs. A detailed report (your PC, graphics driver, encoders, \
                         every freeze this session and the logs) is saved to your Desktop. \
                         Send that file to the developer. Video names and your user folder \
                         are blanked out, and nothing leaves your PC unless you send it.",
                    )
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
                );
                ui.add_space(8.0);
                ui.add(
                    egui::TextEdit::multiline(&mut self.report_note)
                        .hint_text(
                            "What happened? e.g. \"froze for 3 seconds when I pressed play\"",
                        )
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(8.0);
                let running = self
                    .report_job
                    .as_ref()
                    .is_some_and(|job| job.lock().unwrap().is_none());
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(!running, egui::Button::new("Send logs"))
                        .clicked()
                    {
                        self.start_report(ctx);
                    }
                    if running {
                        ui.spinner();
                        ui.label(
                            RichText::new("Collecting…")
                                .size(12.0)
                                .color(theme::TEXT_MUTED),
                        );
                    }
                    ui.hyperlink_to(
                        "Open bug report",
                        format!(
                            "{}/issues/new?template=bug_report.yml",
                            crate::updater::REPO
                        ),
                    );
                    if ui.button("Open log folder").clicked() {
                        let _ = crate::platform::command(if cfg!(windows) {
                            "explorer.exe"
                        } else {
                            "xdg-open"
                        })
                        .arg(crate::diagnostics::log_dir())
                        .spawn();
                    }
                });
                let finished = self
                    .report_job
                    .as_ref()
                    .and_then(|job| job.lock().unwrap().clone());
                if let Some(result) = finished {
                    ui.add_space(6.0);
                    match result {
                        Ok(path) => {
                            let name = path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            ui.label(
                                RichText::new(format!(
                                    "Saved {name} to your {}. Send that file to the developer \
                                     (Discord, or attach it to a bug report).",
                                    path.parent()
                                        .and_then(|p| p.file_name())
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| "home folder".into())
                                ))
                                .size(12.0)
                                .color(theme::ACCENT),
                            );
                            if ui.button("Show file").clicked() {
                                crate::platform::reveal_in_file_manager(&path);
                            }
                        }
                        Err(e) => {
                            ui.colored_label(
                                theme::ACCENT_ERR,
                                format!("Could not save the report: {e}"),
                            );
                        }
                    }
                }
            });
        self.support_open = open;
    }
}

impl ClipperApp {
    /// Snapshot app state on the UI thread, then write the report (which
    /// runs system tools) on a worker so the window never stalls.
    fn start_report(&mut self, ctx: &egui::Context) {
        let mut context = String::new();
        let screen = ctx.screen_rect();
        context.push_str(&format!(
            "Window: {:.0}x{:.0} points, scale {:.2}\n",
            screen.width(),
            screen.height(),
            ctx.pixels_per_point()
        ));
        context.push_str(&format!(
            "Detected GPU: {:?}\nWorking encoders: {:?}\n",
            self.detected_gpu,
            self.available_codecs
                .iter()
                .map(|c| c.ffmpeg_name())
                .collect::<Vec<_>>()
        ));
        context.push_str(&format!(
            "Settings: {}\n",
            serde_json::to_string(&self.settings).unwrap_or_default()
        ));
        context.push_str(&format!(
            "Export running: {}   Preview proxy running: {}\n",
            self.export.is_some(),
            self.proxy_handle.is_some()
        ));
        match &self.project {
            Some(p) => {
                context.push_str(&format!(
                    "Mode: {}\nTracks: {}  Clips: {}  Texts: {}  Playhead: {} ms\n\
                     Canvas: {:?}\nMedia:\n",
                    if p.mode == EditMode::MultiTrack {
                        "Advanced"
                    } else {
                        "Simple Clip"
                    },
                    p.tracks.len(),
                    p.clips.len(),
                    p.texts.len(),
                    p.playhead_ms,
                    p.canvas,
                ));
                for a in &p.assets {
                    let m = &a.source.media;
                    let kind = if m.still {
                        "picture".to_string()
                    } else {
                        format!("{} ms", m.duration_ms)
                    };
                    context.push_str(&format!(
                        "  #{} {} {}x{} {:.2} fps, video {}, audio {:?} x{} streams, {}\n",
                        a.import_number,
                        a.source
                            .path
                            .extension()
                            .map(|e| e.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        m.width,
                        m.height,
                        m.fps,
                        m.video_codec,
                        m.audio_codec,
                        m.audio_stream_count,
                        kind
                    ));
                }
            }
            None => context.push_str("No project open\n"),
        }
        let note = self.report_note.clone();
        let job = Arc::new(Mutex::new(None));
        self.report_job = Some(job.clone());
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let path = crate::diagnostics::report_path();
            let result = crate::diagnostics::export(&path, &note, &context)
                .map(|()| path)
                .map_err(|e| format!("{e:#}"));
            if let Ok(path) = &result {
                log::info!("problem report saved");
                crate::platform::reveal_in_file_manager(path);
            }
            *job.lock().unwrap() = Some(result);
            repaint.request_repaint();
        });
    }
}
