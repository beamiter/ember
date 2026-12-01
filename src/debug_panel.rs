use egui::{Color32, RichText};
use jterm_engine::retained_bytes::RetainedBytesUsage;
use std::collections::VecDeque;
use std::time::Instant;

const FRAME_HISTORY_SIZE: usize = 120;

fn retained_charge_text(usage: RetainedBytesUsage) -> String {
    format!(
        "{} / {} B (peak {} B)",
        usage.retained_bytes, usage.capacity_bytes, usage.peak_retained_bytes
    )
}

pub struct DebugPanel {
    pub is_open: bool,
    frame_times: VecDeque<f64>,
    last_frame_instant: Instant,
    memory_cache_kb: Option<u64>,
    frames_since_memory_read: u32,
}

impl DebugPanel {
    pub fn new() -> Self {
        Self {
            is_open: false,
            frame_times: VecDeque::with_capacity(FRAME_HISTORY_SIZE),
            last_frame_instant: Instant::now(),
            memory_cache_kb: None,
            frames_since_memory_read: 0,
        }
    }

    pub fn toggle(&mut self) {
        self.is_open = !self.is_open;
    }

    pub fn record_frame(&mut self) {
        let now = Instant::now();
        let delta_ms = now.duration_since(self.last_frame_instant).as_secs_f64() * 1000.0;
        self.last_frame_instant = now;

        if self.frame_times.len() >= FRAME_HISTORY_SIZE {
            self.frame_times.pop_front();
        }
        self.frame_times.push_back(delta_ms);

        self.frames_since_memory_read += 1;
        if self.frames_since_memory_read >= 30 {
            self.memory_cache_kb = Self::read_memory_rss_kb();
            self.frames_since_memory_read = 0;
        }
    }

    fn avg_frame_time_ms(&self) -> f64 {
        if self.frame_times.is_empty() {
            return 0.0;
        }
        let sum: f64 = self.frame_times.iter().sum();
        sum / self.frame_times.len() as f64
    }

    fn fps(&self) -> f64 {
        let avg = self.avg_frame_time_ms();
        if avg > 0.0 {
            1000.0 / avg
        } else {
            0.0
        }
    }

    fn read_memory_rss_kb() -> Option<u64> {
        let content = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in content.lines() {
            if line.starts_with("VmRSS:") {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    return parts[1].parse::<u64>().ok();
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &self,
        ctx: &egui::Context,
        grid_cols: usize,
        grid_rows: usize,
        session_count: usize,
        scrollback_used: usize,
        scrollback_max: usize,
        kitty_images_count: usize,
        kitty_memory_bytes: u64,
        pending_output_bytes: usize,
        texture_cache_size: usize,
        texture_cache_bytes: usize,
        frame_budget_kb: usize,
    ) {
        if !self.is_open {
            return;
        }

        let text_color = crate::glass_shell::rgba(crate::glass_shell::token::TEXT);
        let dim_color = crate::glass_shell::rgba(crate::glass_shell::token::MUTED_TEXT);
        let accent = crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT);

        egui::Window::new("debug_overlay")
            .title_bar(false)
            .resizable(false)
            .movable(false)
            .anchor(egui::Align2::RIGHT_TOP, [-10.0, 44.0])
            .frame(crate::theme::workspace_frame(10))
            .show(ctx, |ui| {
                ui.set_min_width(240.0);
                let fps = self.fps();
                let frame_ms = self.avg_frame_time_ms();

                let mem_str = match self.memory_cache_kb {
                    Some(kb) => format!("{:.1} MB", kb as f64 / 1024.0),
                    None => "N/A".to_string(),
                };

                let scale = ctx.pixels_per_point();
                let zoom = ctx.zoom_factor();

                let lines: Vec<(&str, String)> = vec![
                    ("FPS", format!("{:.1}", fps)),
                    ("Frame", format!("{:.2} ms", frame_ms)),
                    ("Budget", format!("{} KB", frame_budget_kb)),
                    ("Memory", mem_str),
                    ("Scale", format!("{:.2}x (zoom {:.2})", scale, zoom)),
                    ("Grid", format!("{}x{}", grid_cols, grid_rows)),
                    ("Sessions", format!("{}", session_count)),
                    (
                        "Scrollback",
                        format!("{} / {}", scrollback_used, scrollback_max),
                    ),
                    ("Pending", format!("{} B", pending_output_bytes)),
                    (
                        "Renderer cache entries",
                        format!("{} imgs", texture_cache_size),
                    ),
                    ("Renderer cache RGBA", format!("{} B", texture_cache_bytes)),
                    (
                        "Fontdue shaped-run charge",
                        retained_charge_text(
                            crate::gpu::fontdue_backend::SHAPED_RUN_CACHE_BUDGET.usage(),
                        ),
                    ),
                    #[cfg(all(target_os = "linux", feature = "native-rich-pango"))]
                    (
                        "Pango glyph texture charge",
                        retained_charge_text(
                            crate::native_grapheme_paint::CLUSTER_TEXTURE_CACHE_BUDGET.usage(),
                        ),
                    ),
                    ("Active Kitty images", format!("{}", kitty_images_count)),
                    ("Active image backing", format!("{} B", kitty_memory_bytes)),
                ];

                let copy_id = egui::Id::new("debug_overlay_copied_until");
                let now = Instant::now();
                let copied = ctx.data(|d| {
                    d.get_temp::<Instant>(copy_id)
                        .is_some_and(|until| until > now)
                });
                if copied {
                    ctx.request_repaint_after(std::time::Duration::from_millis(200));
                }

                ui.horizontal(|ui| {
                    ui.label(RichText::new("●").size(9.0).color(accent));
                    ui.label(
                        RichText::new("Diagnostics")
                            .size(11.0)
                            .strong()
                            .color(text_color),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let copy_btn = if copied {
                            egui::Button::new(
                                RichText::new("Copied ✓")
                                    .size(10.0)
                                    .color(Color32::from_rgb(132, 232, 168)),
                            )
                            .fill(Color32::from_rgba_unmultiplied(46, 160, 96, 42))
                            .stroke(egui::Stroke::new(
                                1.0,
                                Color32::from_rgba_unmultiplied(88, 210, 134, 120),
                            ))
                        } else {
                            egui::Button::new(RichText::new("Copy").size(10.0).color(text_color))
                        };
                        if ui
                            .add(copy_btn)
                            .on_hover_text("Copy diagnostics snapshot as plain text")
                            .clicked()
                        {
                            let summary = lines
                                .iter()
                                .map(|(k, v)| format!("{k}: {v}"))
                                .collect::<Vec<_>>()
                                .join("\n");
                            ctx.copy_text(summary);
                            let expires = now + std::time::Duration::from_millis(1600);
                            ctx.data_mut(|d| d.insert_temp(copy_id, expires));
                            ctx.request_repaint_after(std::time::Duration::from_millis(200));
                        }
                    });
                });
                ui.separator();

                let fps_color = if fps >= 55.0 {
                    Color32::from_rgb(132, 232, 168)
                } else if fps >= 30.0 {
                    Color32::from_rgb(245, 198, 108)
                } else if fps > 0.0 {
                    Color32::from_rgb(252, 148, 148)
                } else {
                    text_color
                };

                for (label, value) in &lines {
                    let val_color = if *label == "FPS" {
                        fps_color
                    } else {
                        text_color
                    };
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(*label).size(10.5).color(dim_color));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new(value).size(10.5).monospace().color(val_color));
                        });
                    });
                }

                ui.separator();
                ui.label(
                    RichText::new("F12 toggle · Copy snapshot")
                        .size(9.5)
                        .color(dim_color),
                );
            });
    }
}
