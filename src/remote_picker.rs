//! The remote host picker: a floating modal over the terminal that
//! turns a `[[remote_hosts]]` entry into a new session.
//!
//! The entries themselves are the family-shared
//! [`jterm_core::jsh_remote::RemoteHostConfig`] — grammar, validation and the
//! argv a tab runs all live in the shared crate, so this file is only the
//! choosing. A host that fails the application gate is shown greyed out with its
//! reason rather than hidden: a typo in the config should be readable in the
//! picker, not silently absent from it.

use std::sync::atomic::{AtomicU64, Ordering};

use egui::{Color32, CornerRadius, RichText, Stroke, StrokeKind, Window};
use jterm_core::jsh_remote::RemoteHostConfig;

use crate::theme::Theme;

static NEXT_REMOTE_PICKER_OPENING: AtomicU64 = AtomicU64::new(1);

fn next_remote_picker_opening() -> u64 {
    NEXT_REMOTE_PICKER_OPENING.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, Default)]
pub struct RemotePicker {
    pub is_open: bool,
    pub query: String,
    pub selected_index: usize,
    pub needs_focus: bool,
    scroll_to_selected: bool,
    confirm_requested: bool,
    opening_id: u64,
}

impl RemotePicker {
    pub fn open(&mut self) {
        self.opening_id = next_remote_picker_opening();
        self.is_open = true;
        self.query.clear();
        self.selected_index = 0;
        self.needs_focus = true;
        self.scroll_to_selected = true;
        self.confirm_requested = false;
    }

    pub fn close(&mut self) {
        self.is_open = false;
        self.confirm_requested = false;
    }

    pub fn toggle(&mut self) {
        if self.is_open {
            self.close();
        } else {
            self.open();
        }
    }

    pub fn request_confirm(&mut self) {
        if self.is_open {
            self.confirm_requested = true;
        }
    }

    fn take_confirm_request(&mut self) -> bool {
        std::mem::take(&mut self.confirm_requested) && self.is_open
    }

    /// Bounded visible host indices matching the current filter query.
    pub fn filtered_indices(&self, hosts: &[RemoteHostConfig]) -> Vec<usize> {
        let needle = self.query.trim().to_ascii_lowercase();
        hosts
            .iter()
            .take(crate::config::MAX_REMOTE_HOST_UI_ROWS)
            .enumerate()
            .filter_map(|(index, host)| {
                if needle.is_empty() {
                    return Some(index);
                }
                let display_name = crate::config::remote_host_display_name(host, index);
                let transport = if host.docker { "docker" } else { "ssh" };
                let deploy = if host.deploy.is_empty() {
                    "off"
                } else {
                    host.deploy.as_str()
                };
                let matches = display_name.to_ascii_lowercase().contains(&needle)
                    || host.host.to_ascii_lowercase().contains(&needle)
                    || host
                        .user
                        .as_deref()
                        .is_some_and(|u| u.to_ascii_lowercase().contains(&needle))
                    || transport.contains(&needle)
                    || deploy.to_ascii_lowercase().contains(&needle);
                matches.then_some(index)
            })
            .collect()
    }

    fn valid_filtered_positions(
        &self,
        hosts: &[RemoteHostConfig],
        visible: &[usize],
    ) -> Vec<usize> {
        visible
            .iter()
            .enumerate()
            .filter_map(|(pos, &config_idx)| {
                crate::config::validate_remote_host_at(hosts, config_idx)
                    .is_ok()
                    .then_some(pos)
            })
            .collect()
    }

    pub fn select_next(&mut self, hosts: &[RemoteHostConfig]) {
        let visible = self.filtered_indices(hosts);
        let valid = self.valid_filtered_positions(hosts, &visible);
        if valid.is_empty() {
            return;
        }
        let next = valid
            .iter()
            .copied()
            .find(|&pos| pos > self.selected_index)
            .unwrap_or(valid[0]);
        self.selected_index = next;
        self.scroll_to_selected = true;
    }

    pub fn select_prev(&mut self, hosts: &[RemoteHostConfig]) {
        let visible = self.filtered_indices(hosts);
        let valid = self.valid_filtered_positions(hosts, &visible);
        if valid.is_empty() {
            return;
        }
        let prev = valid
            .iter()
            .rev()
            .copied()
            .find(|&pos| pos < self.selected_index)
            .unwrap_or(*valid.last().unwrap());
        self.selected_index = prev;
        self.scroll_to_selected = true;
    }

    pub fn select_page(&mut self, hosts: &[RemoteHostConfig], delta: isize) {
        let visible = self.filtered_indices(hosts);
        let valid = self.valid_filtered_positions(hosts, &visible);
        if valid.is_empty() {
            return;
        }
        let current_valid_pos = valid
            .iter()
            .position(|&pos| pos == self.selected_index)
            .unwrap_or(0);
        let target_valid_pos = if delta >= 0 {
            current_valid_pos
                .saturating_add(delta as usize)
                .min(valid.len() - 1)
        } else {
            current_valid_pos.saturating_sub(delta.unsigned_abs())
        };
        self.selected_index = valid[target_valid_pos];
        self.scroll_to_selected = true;
    }

    pub fn select_first(&mut self, hosts: &[RemoteHostConfig]) {
        let visible = self.filtered_indices(hosts);
        let valid = self.valid_filtered_positions(hosts, &visible);
        if let Some(&first) = valid.first() {
            self.selected_index = first;
            self.scroll_to_selected = true;
        }
    }

    pub fn select_last(&mut self, hosts: &[RemoteHostConfig]) {
        let visible = self.filtered_indices(hosts);
        let valid = self.valid_filtered_positions(hosts, &visible);
        if let Some(&last) = valid.last() {
            self.selected_index = last;
            self.scroll_to_selected = true;
        }
    }

    /// Draw the picker and return the index of the host the user chose, if any.
    /// Returning the stable config index lets the connection path re-run the
    /// same application gate immediately before it builds argv.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        hosts: &[RemoteHostConfig],
        _theme: &Theme,
    ) -> Option<usize> {
        if !self.is_open {
            return None;
        }
        let mut chosen = None;
        let mut close_requested = false;
        let pointer_moved = ctx.input(|input| input.pointer.delta() != egui::Vec2::ZERO);

        let text_color = crate::glass_shell::rgba(crate::glass_shell::token::TEXT);
        let dim_color = crate::glass_shell::rgba(crate::glass_shell::token::MUTED_TEXT);
        let accent = crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT);
        let border_color = crate::glass_shell::rgba(crate::glass_shell::token::BORDER);

        let screen = ctx.content_rect();
        let width = (screen.width() - 40.0).clamp(1.0, 560.0);
        let top = (screen.height() * 0.10).clamp(8.0, 48.0);
        let height = (screen.height() - top - 30.0).clamp(1.0, 440.0);

        let window_id = egui::Id::new(("remote_picker", self.opening_id));

        // Subtle backdrop scrim that dismisses on click outside.
        let scrim = egui::Area::new(window_id.with("scrim"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .movable(false)
            .show(ctx, |ui| {
                ui.set_min_size(screen.size());
                ui.set_max_size(screen.size());
                ui.painter().rect_filled(
                    screen,
                    0.0,
                    Color32::from_rgba_unmultiplied(4, 9, 18, 108),
                );
                ui.allocate_rect(screen, egui::Sense::click())
            });
        if scrim.inner.clicked() {
            close_requested = true;
        }

        let bounded_total = hosts.len().min(crate::config::MAX_REMOTE_HOST_UI_ROWS);
        let mut hovered_pos = None;
        let mut query_changed = false;

        Window::new("Remote hosts")
            .id(window_id)
            .order(egui::Order::Foreground)
            .title_bar(false)
            .resizable(false)
            .movable(false)
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, top))
            .fixed_size([width, height])
            .frame(crate::theme::workspace_frame(10))
            .show(ctx, |ui| {
                let font_size = crate::theme::workspace_font_size(ui);
                let compact = width < 16.0 * font_size;
                let short = !hosts.is_empty() && height < 8.0 * font_size;
                let show_metadata = !compact || !short;
                let stacked_metadata = compact && show_metadata;
                if !short {
                    ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(RichText::new("Remote hosts").strong().color(text_color))
                            .truncate(),
                    );
                    if !compact {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let noun = if bounded_total == 1 { "host" } else { "hosts" };
                            ui.label(
                                RichText::new(format!("{bounded_total} {noun}")).color(dim_color),
                            );
                        });
                    }
                    });
                }

                if !hosts.is_empty() {
                    ui.add_space(4.0);
                    let search = ui.add_sized(
                        [ui.available_width(), ui.spacing().interact_size.y],
                        egui::TextEdit::singleline(&mut self.query)
                            .hint_text(if short { "Filter remote hosts…" } else { "Filter hosts…" })
                            .return_key(None),
                    );
                    if search.changed() {
                        query_changed = true;
                    }
                    if self.needs_focus {
                        search.request_focus();
                        self.needs_focus = false;
                    }
                }

                let visible = self.filtered_indices(hosts);
                let valid_positions = self.valid_filtered_positions(hosts, &visible);
                if query_changed || !valid_positions.contains(&self.selected_index) {
                    if let Some(&first_valid) = valid_positions.first() {
                        self.selected_index = first_valid;
                        self.scroll_to_selected = true;
                    } else {
                        self.selected_index = 0;
                    }
                }
                let scroll_to_selected = std::mem::take(&mut self.scroll_to_selected);

                ui.add_space(4.0);
                ui.separator();

                let footer_font = (font_size * 0.78).max(9.0);
                let footer_height = footer_font + ui.spacing().item_spacing.y * 3.0 + 4.0;
                let list_height = (ui.available_height() - footer_height).max(1.0);
                let list_size = egui::vec2(width, list_height);
                let list_resized = ctx.data_mut(|data| {
                    let id = window_id.with("list-size");
                    let resized = data
                        .get_temp::<egui::Vec2>(id)
                        .is_some_and(|old| old != list_size);
                    data.insert_temp(id, list_size);
                    resized
                });
                egui::ScrollArea::vertical()
                    .id_salt(("remote-picker-scroll", self.opening_id))
                    .min_scrolled_height(1.0)
                    .max_height(list_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        for (pos, &index) in visible.iter().enumerate() {
                            let host = &hosts[index];
                            // Run the complete app gate before deriving any UI text.
                            // In particular, do not clone a hostile oversized deploy
                            // draft once per egui frame before discovering it is
                            // invalid.
                            let validation = crate::config::validate_remote_host_at(hosts, index);
                            let display_name =
                                crate::config::remote_host_display_name(host, index);
                            match validation {
                                Ok(_) => {
                                    let is_selected = pos == self.selected_index;
                                    let transport = if host.docker { "Docker" } else { "SSH" };
                                    let deploy = jterm_core::review_input::safe_inline_display(
                                        if host.deploy.is_empty() {
                                            "off"
                                        } else {
                                            host.deploy.as_str()
                                        },
                                        64,
                                    );
                                    let metadata = format!("{transport} · deploy {deploy}");
                                    let primary_height = ui.text_style_height(&egui::TextStyle::Body);
                                    let metadata_size = (font_size * 0.78).max(9.0);
                                    let secondary_height = if stacked_metadata { metadata_size + 6.0 } else { 0.0 };
                                    let row_height = (primary_height + secondary_height + 12.0).max(32.0);
                                    let (row_rect, response) = ui.allocate_exact_size(
                                        egui::vec2(ui.available_width(), row_height),
                                        egui::Sense::click(),
                                    );
                                    let response = response
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(format!("{display_name}\n{metadata}"));
                                    response.widget_info(|| {
                                        egui::WidgetInfo::selected(
                                            egui::WidgetType::Button,
                                            true,
                                            is_selected,
                                            &display_name,
                                        )
                                    });
                                    if is_selected {
                                        ui.painter().rect_filled(
                                            row_rect,
                                            CornerRadius::same(6),
                                            ui.visuals().selection.bg_fill,
                                        );
                                        let bar = egui::Rect::from_min_max(
                                            row_rect.min + egui::vec2(1.0, 4.0),
                                            egui::pos2(row_rect.left() + 4.0, row_rect.bottom() - 4.0),
                                        );
                                        ui.painter().rect_filled(bar, CornerRadius::same(2), accent);
                                    } else if response.hovered() {
                                        ui.painter().rect_filled(
                                            row_rect,
                                            CornerRadius::same(6),
                                            ui.visuals().widgets.hovered.weak_bg_fill,
                                        );
                                    }
                                    if response.has_focus() {
                                        ui.painter().rect_stroke(
                                            row_rect,
                                            CornerRadius::same(6),
                                            ui.visuals().selection.stroke,
                                            StrokeKind::Inside,
                                        );
                                    }

                                    let inner = row_rect.shrink2(egui::vec2(10.0, 4.0));
                                    let painter = ui.painter().with_clip_rect(inner);
                                    let metadata_width = if compact { inner.width() } else { inner.width() * 0.43 };
                                    let metadata = egui::WidgetText::from(
                                        RichText::new(metadata).size(metadata_size).color(dim_color),
                                    ).into_galley(
                                        ui,
                                        Some(egui::TextWrapMode::Truncate),
                                        metadata_width,
                                        egui::TextStyle::Body,
                                    );
                                    let name_width = if compact {
                                        inner.width()
                                    } else {
                                        (inner.width() - metadata.size().x - 10.0).max(1.0)
                                    };
                                    let name = egui::WidgetText::from(
                                        RichText::new(&display_name).strong().color(text_color),
                                    ).into_galley(
                                        ui,
                                        Some(egui::TextWrapMode::Truncate),
                                        name_width,
                                        egui::TextStyle::Body,
                                    );
                                    let name_y = if stacked_metadata {
                                        inner.top()
                                    } else {
                                        inner.center().y - name.size().y * 0.5
                                    };
                                    let metadata_pos = if compact {
                                        egui::pos2(inner.left(), name_y + name.size().y + 2.0)
                                    } else {
                                        egui::pos2(
                                            inner.right() - metadata.size().x,
                                            inner.center().y - metadata.size().y * 0.5,
                                        )
                                    };
                                    painter.galley(egui::pos2(inner.left(), name_y), name, text_color);
                                    if show_metadata {
                                        painter.galley(metadata_pos, metadata, dim_color);
                                    }

                                    if is_selected && (scroll_to_selected || list_resized) {
                                        response.scroll_to_me(None);
                                    }
                                    if response.hovered() && pointer_moved {
                                        hovered_pos = Some(pos);
                                    }
                                    if response.clicked() {
                                        chosen = Some(index);
                                    }
                                }
                                Err(problem) => {
                                    // Readable, not clickable: the picker is where
                                    // a config typo gets discovered.
                                    egui::Frame::NONE
                                        .fill(Color32::from_rgba_unmultiplied(220, 92, 92, 22))
                                        .stroke(Stroke::new(
                                            1.0,
                                            Color32::from_rgba_unmultiplied(220, 108, 108, 72),
                                        ))
                                        .corner_radius(CornerRadius::same(6))
                                        .inner_margin(egui::Margin::symmetric(10, 6))
                                        .show(ui, |ui| {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.label(
                                                    RichText::new(&display_name)
                                                        .color(dim_color)
                                                        .strikethrough(),
                                                );
                                                ui.label(
                                                    RichText::new("Invalid")
                                                        .small()
                                                        .strong()
                                                        .color(Color32::from_rgb(245, 138, 138)),
                                                );
                                                ui.label(
                                                    RichText::new(format!("— {problem}"))
                                                        .small()
                                                        .color(dim_color),
                                                );
                                            });
                                        });
                                }
                            }
                        }

                        if visible.is_empty() && !hosts.is_empty() {
                            ui.add_space(28.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new("No remote hosts match your filter")
                                        .color(dim_color),
                                );
                            });
                        }

                        if hosts.len() > crate::config::MAX_REMOTE_HOST_UI_ROWS {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(format!(
                                    "{} additional drafts are retained in config.toml but omitted from this bounded view.",
                                    hosts.len() - crate::config::MAX_REMOTE_HOST_UI_ROWS
                                ))
                                .color(dim_color)
                                .small(),
                            );
                        }
                        if hosts.is_empty() {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(
                                    "No [[remote_hosts]] configured. Add one in Settings → Remote, or in config.toml:",
                                )
                                .color(dim_color),
                            );
                            ui.add_space(6.0);
                            egui::Frame::NONE
                                .fill(Color32::from_rgb(10, 15, 26))
                                .stroke(Stroke::new(1.0, border_color))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(8.0)
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(
                                            "[[remote_hosts]]\n\
                                             host = \"dev.example.com\"\n\
                                             user = \"yj\"\n\
                                             deploy = \"persist\"\n\
                                             ssh_args = [\"-p\", \"22\"]\n\n\
                                             [[remote_hosts]]\n\
                                             host = \"myubuntu\"  # running container\n\
                                             docker = true\n\
                                             deploy = \"persist\"",
                                        )
                                        .color(text_color)
                                        .monospace()
                                        .size(crate::theme::workspace_font_size(ui) - 0.5),
                                    );
                                });
                        }
                    });

                ui.separator();
                let help = if hosts.is_empty() {
                    "Esc close"
                } else if compact {
                    "↑↓ · Enter · Esc"
                } else {
                    "↑↓ · Enter connect · Esc close"
                };
                ui.add(egui::Label::new(RichText::new(help).size(footer_font).color(dim_color)).truncate())
                    .on_hover_text("↑↓ navigate · Page Up/Down jump · Ctrl+Home/End first/last · Enter connect · Esc close");
            });

        if let Some(pos) = hovered_pos {
            self.selected_index = pos;
        }
        if chosen.is_none() && self.take_confirm_request() {
            let visible = self.filtered_indices(hosts);
            if let Some(&config_idx) = visible.get(self.selected_index) {
                if crate::config::validate_remote_host_at(hosts, config_idx).is_ok() {
                    chosen = Some(config_idx);
                }
            }
        }
        if chosen.is_some() || close_requested {
            self.close();
        }
        chosen
    }
}
