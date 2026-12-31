// Rendering coordination module

use super::state::TerminalApp;
use crate::theme::ThemeExt as _;
use crate::{command_palette, config, config_panel, layout, search_replace_panel, theme};
use eframe::egui;
use jterm_core::terminal_find::{parse_match_number, FindCopy, MATCH_NUMBER_DIGITS};

/// Reuse formatted chords across frames and openings, including after a
/// binding is removed or remapped without changing the size of the map.
#[derive(Default)]
pub(crate) struct PaletteShortcuts {
    bindings: std::collections::HashMap<String, String>,
    labels: std::collections::HashMap<String, String>,
}

impl PaletteShortcuts {
    fn labels(
        &mut self,
        keys: &crate::keybindings::KeyBindings,
    ) -> &std::collections::HashMap<String, String> {
        if self.bindings != keys.bindings {
            self.bindings.clone_from(&keys.bindings);
            self.labels = keys.pretty_binding_labels();
        }
        &self.labels
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BlockSearchHistoryAction {
    Earlier,
    Stop,
    Latest,
}

/// Draw every control and the status from one immutable operation state.
/// Applying any transition in the middle of this row can expose, for one
/// frame, the previous action next to the new status and move the Stop target.
fn block_search_history_controls(
    ui: &mut egui::Ui,
    state: &crate::block_search::BlockSearchState,
) -> (Option<BlockSearchHistoryAction>, bool) {
    let mut action = None;
    let mut focused = false;
    ui.horizontal_wrapped(|ui| {
        let earlier = ui.add_enabled(
            state.can_search_earlier(),
            egui::Button::new(state.earlier_label()),
        );
        focused |= earlier.has_focus();
        if earlier.clicked() {
            action = Some(BlockSearchHistoryAction::Earlier);
        }
        if state.raw.operation.as_ref().is_some_and(|op| op.active) {
            let stop = ui.button("Stop search");
            focused |= stop.has_focus();
            if stop.clicked() {
                action = Some(BlockSearchHistoryAction::Stop);
            }
        }
        let latest = ui.add_enabled(
            state.history_before.is_some() || state.raw.displayed || state.raw.pending.is_some(),
            egui::Button::new("Latest"),
        );
        focused |= latest.has_focus();
        // Stop takes precedence if two sources activate controls in one frame.
        if latest.clicked() && action.is_none() {
            action = Some(BlockSearchHistoryAction::Latest);
        }
    });
    block_search_history_status(ui, &state.history_label());
    (action, focused)
}

/// Progress metadata must not move the result the user is about to activate.
/// Paint one dedicated line; preserve the complete status for hover and AT.
fn block_search_history_status(ui: &mut egui::Ui, status: &str) -> egui::Response {
    let response = ui.add_sized(
        [
            ui.available_width(),
            ui.text_style_height(&egui::TextStyle::Small),
        ],
        egui::Label::new(egui::RichText::new(status).small())
            .truncate()
            .show_tooltip_when_elided(false)
            .halign(egui::Align::Min),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Label, ui.is_enabled(), status)
    });
    // Selectable labels export their painted (elided) galley as TextRuns.
    // Keep visual ellipsis separate from the complete read-only status text.
    let full = ui.painter().layout_no_wrap(
        status.to_owned(),
        egui::TextStyle::Small.resolve(ui.style()),
        ui.visuals().text_color(),
    );
    let global_from_layer = ui
        .ctx()
        .layer_transform_to_global(ui.layer_id())
        .unwrap_or_default();
    let global_from_galley =
        global_from_layer * egui::emath::TSTransform::from_translation(response.rect.min.to_vec2());
    egui::text_selection::accesskit_text::update_accesskit_for_text_widget(
        ui.ctx(),
        response.id,
        None,
        egui::accesskit::Role::Label,
        global_from_galley,
        &full,
    );
    response.on_hover_text(status)
}

fn quick_select_row(
    ui: &mut egui::Ui,
    item: &crate::quick_select::Item,
    position: usize,
    selected: bool,
    compact: bool,
) -> egui::Response {
    let fill = if selected {
        ui.visuals().selection.bg_fill
    } else {
        egui::Color32::TRANSPARENT
    };
    egui::Frame::NONE
        .fill(fill)
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            let width = ui.available_width();
            ui.set_min_width(width);
            let label = egui::Label::new(egui::RichText::new(item.value.as_ref()).monospace())
                .wrap()
                .selectable(false);
            let hint = egui::Label::new(egui::RichText::new(item.hint(position)).weak().small())
                .selectable(false);
            if compact {
                ui.add(label);
                ui.add(hint);
            } else {
                ui.horizontal_top(|ui| {
                    let label_width = width * 0.72;
                    ui.allocate_ui_with_layout(
                        egui::vec2(label_width, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_min_width(label_width);
                            ui.add(label);
                        },
                    );
                    ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                        ui.add(hint);
                    });
                });
            }
        })
        .response
}

/// The same copy choices appear in a single menu in small windows.
fn quick_copy_buttons(
    ui: &mut egui::Ui,
    picker: &crate::quick_select::QuickSelect,
    marked_only: bool,
    copy_key: bool,
) -> Option<String> {
    let (enabled, lines, lines_hint, json, json_hint) = if marked_only {
        (
            picker.visible_marked_count() > 0,
            "Copy marked",
            if copy_key {
                "Copy visible marked values, one per line (Alt+Enter)"
            } else {
                "Copy visible marked values, one per line"
            },
            "Marked JSON",
            "Copy visible marked values as a JSON array",
        )
    } else {
        (
            picker.len() > 0,
            "Copy matches",
            "Copy all filtered results, one per line (Ctrl+Enter)",
            "Copy JSON",
            "Copy all filtered values as a JSON array (Shift+Enter)",
        )
    };
    let text_clicked = ui
        .add_enabled(enabled, egui::Button::new(lines))
        .on_hover_text(lines_hint)
        .clicked();
    let json_clicked = ui
        .add_enabled(enabled, egui::Button::new(json))
        .on_hover_text(json_hint)
        .clicked();
    match (text_clicked, json_clicked, marked_only) {
        (true, false, true) => picker.copy_marked(),
        (false, true, true) => picker.copy_marked_json(),
        (true, false, false) => picker.copy_all(),
        (false, true, false) => picker.copy_json(),
        _ => None,
    }
}

fn quick_file_buttons(
    ui: &mut egui::Ui,
    picker: &crate::quick_select::QuickSelect,
    shortcuts: super::input::PaletteKeys,
) -> Option<String> {
    let paths = ui
        .add_enabled(picker.has_paths(), egui::Button::new("Copy paths"))
        .on_hover_text(if shortcuts.copy_paths {
            "Copy unique filtered paths without line or column numbers (Ctrl+Shift+Enter)"
        } else {
            "Copy unique filtered paths without line or column numbers"
        })
        .clicked();
    let names = ui
        .add_enabled(
            picker.has_file_names(),
            egui::Button::new("Copy file names"),
        )
        .on_hover_text(if shortcuts.copy_file_names {
            "Copy unique file names from filtered paths (Alt+N)"
        } else {
            "Copy unique file names from filtered paths"
        })
        .clicked();
    let directories = ui
        .add_enabled(
            picker.has_directories(),
            egui::Button::new("Copy directories"),
        )
        .on_hover_text(if shortcuts.copy_directories {
            "Copy distinct explicit parent directories from filtered paths (Alt+D)"
        } else {
            "Copy distinct explicit parent directories from filtered paths"
        })
        .clicked();
    let args = ui
        .add_enabled(picker.has_paths(), egui::Button::new("Args"))
        .on_hover_text(if shortcuts.copy_args {
            "Copy unique filtered paths as POSIX shell arguments (Alt+A). Marks do not change this scope. No -- is added."
        } else {
            "Copy unique filtered paths as POSIX shell arguments. Marks do not change this scope. No -- is added."
        })
        .clicked();
    match (paths, names, directories, args) {
        (true, false, false, false) => picker.copy_paths(),
        (false, true, false, false) => picker.copy_file_names(),
        (false, false, true, false) => picker.copy_directories(),
        (false, false, false, true) => picker.copy_args(),
        _ => None,
    }
}

fn tab_switch_results(
    ui: &mut egui::Ui,
    palette: &mut crate::command_palette::CommandPalette,
    pointer_moved: bool,
) -> (
    Option<usize>,
    Option<(crate::tab_picker::TabTarget, String)>,
) {
    let window = palette.window_id();
    let selected = palette.selected_index;
    let scroll = palette.take_scroll_to_selected();
    let mut page = std::mem::take(&mut palette.viewport);
    let query = palette.search_query.clone();
    let Some(picker) = palette.tab_picker.as_ref() else {
        return (None, None);
    };
    let count = picker.len();
    let line = ui.text_style_height(&egui::TextStyle::Body);
    let height = (ui.available_height() - line - 2. * ui.spacing().item_spacing.y - 2.).max(1.);
    page.reset(height);
    let mut hovered = None;
    let mut accepted = None;
    egui::ScrollArea::vertical()
        .id_salt(window.with("tab-list"))
        .min_scrolled_height(1.)
        .max_height(height)
        .show(ui, |ui| {
            for (position, row) in picker.rows().enumerate() {
                let response = egui::Frame::NONE
                    .fill(if position == selected {
                        ui.visuals().selection.bg_fill
                    } else {
                        egui::Color32::TRANSPARENT
                    })
                    .corner_radius(6.)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.add(
                            egui::Label::new(egui::RichText::new(&row.title).strong())
                                .truncate()
                                .selectable(false),
                        );
                        let mut flags = format!(
                            "Tab {} · {} pane{}",
                            row.index + 1,
                            row.target.members.len(),
                            if row.target.members.len() == 1 {
                                ""
                            } else {
                                "s"
                            }
                        );
                        if row.active {
                            flags.push_str(" · Current");
                        }
                        if row.pinned {
                            flags.push_str(" · Pinned");
                        }
                        if row.marked {
                            flags.push_str(" · Marked");
                        }
                        if row.target.private {
                            flags.push_str(" · Private");
                        }
                        ui.add(
                            egui::Label::new(egui::RichText::new(flags).small().weak())
                                .truncate()
                                .selectable(false),
                        );
                    })
                    .response;
                page.record(response.rect.top(), response.rect.bottom());
                if position == selected && scroll {
                    response.scroll_to_me(Some(egui::Align::Center));
                }
                let click = ui
                    .interact(
                        response.rect,
                        window.with(("tab-choice", &row.target)),
                        egui::Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(&row.title);
                click.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        ui.is_enabled(),
                        format!("Switch to tab {} {}", row.index + 1, row.title),
                    )
                });
                if click.has_focus() || (pointer_moved && click.hovered()) {
                    hovered = Some(position);
                }
                if palette.control_activated(&click) {
                    accepted = Some((row.target.clone(), query.clone()));
                }
            }
            if count == 0 {
                ui.add_space(16.);
                ui.label(picker.error.unwrap_or("No matching tabs"));
                ui.weak("Try is:pinned, is:private or panes:2+ before the title.");
            }
        });
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.weak(if count > 0 {
            format!("{} / {count} tabs", selected + 1)
        } else {
            "0 tabs".into()
        });
        ui.weak("↑↓ Navigate · PgUp/PgDn Page · Enter Switch · Esc Cancel");
    });
    palette.viewport = page;
    (hovered, accepted)
}

/// A popup has its own UI and does not inherit the editor's disabled state.
/// Retire the whole popup on blur or preedit, including pending releases.
fn quick_menu(
    ui: &mut egui::Ui,
    label: &str,
    id: egui::Id,
    gesture: egui::Id,
    contents: impl FnOnce(&mut egui::Ui),
) {
    let button = ui.button(label);
    if !button.enabled() {
        egui::Popup::close_id(ui.ctx(), id);
        return;
    }
    egui::Popup::menu(&button).id(id).show(|ui| {
        ui.push_id(gesture, contents);
    });
}

/// Operations that leave hidden marks alone, in the toolbar or its menu.
fn quick_visible_mark_buttons(
    ui: &mut egui::Ui,
    picker: &mut crate::quick_select::QuickSelect,
) -> bool {
    if ui
        .add_enabled(picker.len() > 0, egui::Button::new("Invert"))
        .on_hover_text("Reverse the checkboxes in these results. Keep hidden marks.")
        .clicked()
    {
        picker.invert_visible();
        return true;
    }
    if ui
        .add_enabled(
            picker.visible_marked_count() > 0,
            egui::Button::new("Clear visible"),
        )
        .on_hover_text("Unmark these results and keep hidden marks")
        .clicked()
    {
        picker.clear_visible_marks();
        return true;
    }
    false
}

/// Only a Shift-click on the checkbox extends a range. Keyboard and
/// accessibility activation still toggle one item, even with Shift held.
fn quick_range_click(mark: &egui::Response) -> bool {
    mark.clicked_by(egui::PointerButton::Primary)
        && mark.ctx.input(|input| {
            input
                .events
                .iter()
                .rev()
                .find_map(|event| match event {
                    egui::Event::PointerButton {
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers,
                        ..
                    } => Some(modifiers.shift),
                    _ => None,
                })
                .unwrap_or(false)
        })
}

fn quick_clipped_warning(ui: &mut egui::Ui, label: &str, status: &str) {
    let text = egui::RichText::new(label).color(ui.visuals().warn_fg_color);
    let response = ui.add(egui::Label::new(text).truncate());
    let hint =
        format!("{status}\nQuick Select skipped clipped lines. Redraw the output and press F5.");
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_description(hint.clone()));
    response.on_hover_text(hint);
}

/// Keep row actions tied to an item in this snapshot. Range and bulk gestures
/// also belong to the filter, marks and starting point seen on pointer-down.
fn quick_select_results(
    ui: &mut egui::Ui,
    palette: &mut command_palette::CommandPalette,
    keys: &crate::keybindings::KeyBindings,
    compact: bool,
    pointer_moved: bool,
) -> (Option<usize>, Option<String>) {
    let scroll = palette.take_scroll_to_selected();
    let window = palette.quick_results_id();
    let filter = window.with(&palette.search_query);
    let selected = palette.selected_index;
    let Some((_, picker)) = &mut palette.quick_select else {
        return (None, None);
    };
    let mut hovered = None;
    let mut copy = None;
    let mut refocus = false;
    let total = picker.marked_count();
    let marked = picker.visible_marked_count();
    let clipped = picker.has_clipped_rows() && picker.len() > 0;
    let shortcuts = super::input::PaletteKeys::quick(keys, false);
    let mark_key = shortcuts.toggle_mark;
    let copy_key = shortcuts.copy_marked;
    let font_size = crate::theme::workspace_font_size(ui);
    // Keep Files alongside the other copy actions. If the footer wraps
    // below its reserved line, the last menu drops out of short windows.
    let collapsed =
        ui.available_width() < 33.0 * font_size || ui.available_height() < 12.0 * font_size;
    let wide = ui.available_width() >= 41.0 * font_size;
    let short = ui.available_height() < 10.0 * font_size;
    let anchor = picker.mark_anchor();
    let gesture = filter.with(("marks", picker.mark_key(), anchor));
    ui.push_id(gesture, |ui| {
        ui.horizontal(|ui| {
            if !wide && !collapsed {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.spacing_mut().button_padding.x = 3.0;
            }
            let mut marks = |ui: &mut egui::Ui| {
                if ui
                    .add_enabled(marked < picker.len(), egui::Button::new("Mark all"))
                    .on_hover_text("Mark all filtered results and keep hidden marks")
                    .clicked()
                {
                    picker.mark_visible();
                    refocus = true;
                }
                if wide || collapsed {
                    refocus |= quick_visible_mark_buttons(ui, picker);
                } else {
                    quick_menu(ui, "More", window.with("more-marks"), gesture, |ui| {
                        if quick_visible_mark_buttons(ui, picker) {
                            refocus = true;
                            ui.close();
                        }
                    });
                }
                if ui
                    .add_enabled(total > 0, egui::Button::new("Clear all"))
                    .on_hover_text("Clear all marks, including hidden ones")
                    .clicked()
                {
                    picker.clear_marks();
                    refocus = true;
                }
                if collapsed && refocus {
                    ui.close();
                }
            };
            if collapsed {
                quick_menu(ui, "Marks", window.with("marks-menu"), gesture, marks);
                quick_menu(ui, "Copy", window.with("copy-menu"), gesture, |ui| {
                    let subset = quick_copy_buttons(ui, picker, true, copy_key);
                    ui.separator();
                    let matches = quick_copy_buttons(ui, picker, false, copy_key);
                    copy = subset
                        .or(matches)
                        .or(quick_file_buttons(ui, picker, shortcuts));
                    if copy.is_some() {
                        ui.close();
                    }
                });
                if short && palette.quick_copy_failed {
                    let failure = if ui.available_width() < 6.0 * font_size {
                        "Failed"
                    } else {
                        "Copy failed"
                    };
                    ui.colored_label(ui.visuals().error_fg_color, failure)
                        .on_hover_text("Marks kept. Check the clipboard and try copying again.");
                    return;
                }
            } else {
                marks(ui);
                copy = quick_copy_buttons(ui, picker, true, copy_key);
            }
            let totals = if total > marked {
                format!("{marked} marked here · {} hidden", total - marked)
            } else {
                format!("{marked} marked")
            };
            let fits = |text: &str| {
                ui.painter()
                    .layout_no_wrap(
                        text.to_owned(),
                        egui::TextStyle::Body.resolve(ui.style()),
                        ui.visuals().weak_text_color(),
                    )
                    .size()
                    .x
                    <= ui.available_width()
            };
            // Without a footer, share the marks line instead of hiding a result.
            if short && clipped {
                let mut label = format!("{totals} · Skipped clipped lines");
                if !fits(&label) {
                    label = if marked < total {
                        format!("{marked}/{total} · Clipped")
                    } else {
                        format!("{marked} · Clipped")
                    };
                }
                quick_clipped_warning(ui, &label, &format!("{totals} · {}", picker.status()));
                return;
            }
            let summary = if fits(&totals) {
                totals.clone()
            } else if marked < total {
                let compact = format!("{marked}/{total} marked");
                if fits(&compact) {
                    compact
                } else {
                    format!("{marked}/{total}")
                }
            } else {
                marked.to_string()
            };
            let counts = ui.add(egui::Label::new(egui::RichText::new(summary).weak()).truncate());
            // AT-SPI exposes a label's rendered text as its name. Keep the
            // full meaning of a compact ratio in the description as well.
            if marked < total {
                ui.ctx().accesskit_node_builder(counts.id, |node| {
                    node.set_description(totals.clone());
                });
            }
            counts.on_hover_text(format!("{totals} · {}", picker.status()));
        });
    });
    ui.separator();
    let gap = ui.spacing().item_spacing.y;
    let line = ui.spacing().interact_size.y;
    let details_height = if compact || collapsed {
        0.0
    } else {
        ui.text_style_height(&egui::TextStyle::Small) + gap
    };
    let footer = if short {
        0.0
    } else {
        line + 3.0 * gap + 6.0 + details_height
    };
    let list_height = (ui.available_height() - footer).max(1.0);
    let size = egui::vec2(ui.available_width(), list_height);
    let scroll = scroll
        || ui.ctx().data_mut(|data| {
            let id = window.with("quick-select-size");
            let changed = data.get_temp::<egui::Vec2>(id) != Some(size);
            data.insert_temp(id, size);
            changed
        });
    let mut toggle = None;
    let page = &mut palette.viewport;
    page.reset(list_height);
    egui::ScrollArea::vertical()
        .id_salt(window)
        .min_scrolled_height(1.0)
        .max_height(list_height)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            if picker.len() == 0 {
                ui.add_space((list_height * 0.2).min(24.0));
                ui.vertical_centered(|ui| {
                    if short && picker.keycap_in_progress() {
                        ui.strong(picker.status());
                    }
                    ui.weak(
                        picker
                            .filter_hint()
                            .unwrap_or("No matching paths, URLs, addresses, hashes or UUIDs"),
                    );
                });
            }
            for (pos, (id, item)) in picker.results().enumerate() {
                let active = pos == selected;
                ui.horizontal(|ui| {
                    let mut checked = picker.is_marked(id);
                    let mark = ui
                        .scope_builder(
                            egui::UiBuilder::new().id(gesture.with(("mark", id))),
                            |ui| ui.checkbox(&mut checked, ""),
                        )
                        .inner;
                    let start = anchor == Some(id);
                    let range_hint = if anchor.is_some_and(|start| picker.is_marked(start)) {
                        "Shift-click to mark from the starting row"
                    } else if anchor.is_some() {
                        "Shift-click to unmark from the starting row"
                    } else {
                        "Shift-click another checkbox to extend the range"
                    };
                    ui.ctx().accesskit_node_builder(mark.id, |node| {
                        node.set_label(format!("Mark {}", item.value));
                        node.set_description(if start { "Range start" } else { range_hint });
                    });
                    if mark.changed() {
                        toggle = Some((id, quick_range_click(&mark)));
                        hovered = Some(pos);
                    }
                    if start {
                        let accent =
                            crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT);
                        ui.painter().rect_stroke(
                            mark.rect.expand(2.0),
                            4.0,
                            egui::Stroke::new(1.5, accent),
                            egui::StrokeKind::Inside,
                        );
                    }
                    let mark_focused = mark.gained_focus();
                    mark.on_hover_ui(|ui| {
                        if start {
                            ui.strong("Range start");
                        }
                        ui.label(if mark_key {
                            "Toggle mark (Alt+M)"
                        } else {
                            "Toggle mark"
                        });
                        ui.label(range_hint);
                        if shortcuts.mark_range {
                            ui.label("Alt+Shift+M extends to the highlighted row");
                        }
                    });
                    let row = ui
                        .vertical(|ui| quick_select_row(ui, item, pos, active, compact))
                        .inner;
                    page.record(row.rect.top(), row.rect.bottom());
                    let response = ui
                        .interact(row.rect, window.with(("quick", id)), egui::Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    response.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::WidgetType::Button,
                            ui.is_enabled(),
                            format!("Copy {}", item.value),
                        )
                    });
                    if response.has_focus() {
                        ui.painter().rect_stroke(
                            row.rect,
                            6.0,
                            ui.visuals().selection.stroke,
                            egui::StrokeKind::Inside,
                        );
                    }
                    let gained_focus = mark_focused || response.gained_focus();
                    if gained_focus || (active && scroll) {
                        row.scroll_to_me(Some(if row.rect.height() > list_height {
                            egui::Align::Min
                        } else {
                            egui::Align::Center
                        }));
                    }
                    if gained_focus || (response.hovered() && pointer_moved) {
                        hovered = Some(pos);
                    }
                    if response.clicked() {
                        copy = picker.copy_row(id);
                    }
                });
            }
        });
    if let Some((id, range)) = toggle {
        refocus |= if range {
            picker.mark_range(id)
        } else {
            picker.toggle_mark(id)
        };
    }
    if !short {
        ui.separator();
        ui.push_id(filter, |ui| {
            ui.horizontal_wrapped(|ui| {
                if !ui.is_enabled() && !picker.keycap_in_progress() {
                    ui.weak("Finish or edit the search");
                } else if palette.quick_copy_failed && picker.filter_error().is_none() {
                    ui.colored_label(ui.visuals().error_fg_color, "Copy failed · Retry")
                        .on_hover_text("Marks kept. Check the clipboard and try copying again.");
                } else if clipped {
                    quick_clipped_warning(ui, "Skipped clipped lines", &picker.status());
                } else {
                    ui.weak(picker.status());
                }
                if !collapsed {
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
                        |ui| {
                            if !wide {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                ui.spacing_mut().button_padding.x = 3.0;
                            }
                            if let Some(value) = quick_copy_buttons(ui, picker, false, copy_key) {
                                copy = Some(value);
                            }
                            quick_menu(ui, "Files", window.with("files-menu"), filter, |ui| {
                                if let Some(value) = quick_file_buttons(ui, picker, shortcuts) {
                                    copy = Some(value);
                                    ui.close();
                                }
                            });
                        },
                    );
                }
            });
        });
        if !compact && !collapsed {
            let mark = if mark_key { "Alt+M Mark · " } else { "" };
            let range = if shortcuts.mark_range {
                "Alt+Shift+M Range · "
            } else {
                ""
            };
            let marked_copy = if copy_key { "Alt+Enter Marked · " } else { "" };
            let hints = if ui.available_width() >= 44.0 * font_size {
                format!("{mark}{range}{marked_copy}Enter Copy · F5 Refresh · Esc")
            } else {
                format!("{mark}{range}{marked_copy}Enter Copy")
            };
            ui.add(egui::Label::new(egui::RichText::new(hints).small()).truncate());
        }
    }
    if refocus {
        palette.cancel_quick_confirmation();
        copy = None;
        if let Some(id) = palette.query_widget_id {
            ui.memory_mut(|memory| memory.request_focus(id));
        }
        ui.ctx().request_repaint();
    }
    (hovered, copy)
}

const FIND_TOP: f32 = 48.0;
const FIND_BOTTOM: f32 = 12.0;

// Called only for the focused pane with a current search source. Match
// placement follows the same projection, canvas translation and pane
// header as the painted highlight. Never scroll or resize a PTY for Find.
fn position_find_panel(
    search: &mut crate::search::SearchState,
    renderer: &crate::ui::TerminalRenderer,
    terminal: &crate::terminal::TerminalState,
    viewport: &crate::terminal::ProjectedViewport,
    area: egui::Rect,
    window: egui::Rect,
) {
    let Some((row, _, _)) = search
        .current_match()
        .and_then(|hit| hit.projected_span(terminal, viewport))
    else {
        return;
    };
    let center = renderer.projected_row_top(area, row) + renderer.line_height * 0.5;
    search.panel_below = jterm_core::pane_layout::find_panel_below(
        search.panel_below,
        center - window.top() - FIND_TOP,
        window.height() - FIND_TOP - FIND_BOTTOM,
    );
}

// Find owns Enter/Shift+Enter for match navigation, not text submission.
fn find_query_edit(ui: &mut egui::Ui, query: &mut String, refocus: bool) -> egui::Response {
    let id = ui.make_persistent_id("terminal-find-query");
    let selection_id = id.with("find_selection");
    ui.ctx().data_mut(|data| {
        if data
            .get_temp::<(String, egui::text::CCursorRange)>(selection_id)
            .is_some_and(|(saved_query, _)| saved_query != *query)
        {
            data.remove::<(String, egui::text::CCursorRange)>(selection_id);
        }
    });
    if refocus && egui::TextEdit::load_state(ui.ctx(), id).is_some() {
        // Tab activation and subsequent typing can reach the same UI frame.
        refocus_find_query(ui.ctx(), id);
    }
    let edit = egui::TextEdit::singleline(query)
        .id(id)
        .hint_text("Find in terminal")
        .desired_width(ui.available_width().min(220.0))
        .return_key(None);
    let output =
        crate::edit_guard::with_focused_events(ui, |ui| crate::edit_guard::show_query(ui, edit));
    if output.response.has_focus() {
        // egui collapses a stored selection once the input loses IME ownership.
        // Keep its last focused range for explicit Find-control activation only.
        if let Some(range) = output.state.cursor.char_range() {
            ui.ctx()
                .data_mut(|data| data.insert_temp(selection_id, (query.clone(), range)));
        }
    }
    if refocus {
        // A newly opened window registers its focusable widget during show.
        refocus_find_query(ui.ctx(), id);
    }
    output.response.response
}

fn refocus_find_query(ctx: &egui::Context, id: egui::Id) {
    if let Some((_, range)) = ctx
        .data(|data| data.get_temp::<(String, egui::text::CCursorRange)>(id.with("find_selection")))
    {
        if let Some(mut state) = egui::TextEdit::load_state(ctx, id) {
            state.cursor.set_char_range(Some(range));
            state.store(ctx, id);
        }
    }
    ctx.memory_mut(|memory| memory.request_focus(id));
}

/// Keep mode changes in the query editor's focus and selection scope.
fn find_mode_controls(
    ui: &mut egui::Ui,
    query: &egui::Response,
    state: &mut crate::search::SearchState,
) -> [egui::Response; 3] {
    [
        (&mut state.case_sensitive, "Aa", "Match case"),
        (&mut state.use_regex, ".*", "Regular expression"),
        (
            &mut state.whole_word,
            "Word",
            "Match whole words, including terms like C++ and --help",
        ),
    ]
    .map(|(enabled, label, tooltip)| {
        let response = ui.selectable_label(*enabled, label).on_hover_text(tooltip);
        if response.clicked() {
            *enabled = !*enabled;
            refocus_find_query(&query.ctx, query.id);
        }
        response
    })
}

fn open_find_number(
    ctx: &egui::Context,
    query_id: egui::Id,
    state: &mut crate::search::SearchState,
) {
    if state.matches.len() < 2 {
        return;
    }
    let id = query_id.with("match-number");
    state.number_draft = Some(String::new());
    state.search_focused = false;
    crate::edit_guard::clear(ctx, id);
    egui::text_edit::TextEditState::default().store(ctx, id);
    ctx.memory_mut(|memory| memory.request_focus(id));
    ctx.request_repaint();
}

fn find_number_controls(
    ui: &mut egui::Ui,
    query_id: egui::Id,
    draft: &mut String,
    count: usize,
) -> (Option<crate::search::FindStep>, bool) {
    let id = query_id.with("match-number");
    let label = ui.label("Match");
    let (field, composing) = crate::edit_guard::field(ui, |ui| {
        ui.add(
            egui::TextEdit::singleline(draft)
                .id(id)
                .desired_width(72.0)
                .char_limit(MATCH_NUMBER_DIGITS + 1)
                .hint_text(format!("1–{count}"))
                .return_key(None),
        )
    });
    let field = field.labelled_by(label.id);
    ui.label(format!("of {count}"));
    let number = parse_match_number(draft, count);
    let enabled = number.is_some() && !composing && crate::edit_guard::window_focused(ui.ctx());
    let enter = field.has_focus()
        && ui.input(|input| {
            input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::Enter,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                        ..
                    }
                )
            }) && !input.events.iter().any(|e| {
                // A new X11 input context can open on the same frame as
                // Return. Only an actual IME edit owns that confirmation.
                matches!(e, egui::Event::Ime(_)) && !crate::command_palette::ime_lifecycle(e)
            })
        });
    let go = ui.add_enabled(enabled, egui::Button::new("Go")).clicked();
    let cancel = ui
        .button("Cancel")
        .on_hover_text("Return to Find (Esc)")
        .clicked();
    if !draft.is_empty() && number.is_none() && !composing {
        ui.colored_label(ui.visuals().warn_fg_color, format!("Enter 1–{count}"));
    }
    let step = number
        .filter(|_| enabled && (go || enter) && !cancel)
        .map(crate::search::FindStep::Number);
    (step, cancel)
}

fn find_jump_controls(
    ui: &mut egui::Ui,
    query_id: egui::Id,
    state: &mut crate::search::SearchState,
    shortcuts: super::input::FindShortcuts,
) -> Option<crate::search::FindStep> {
    if state.matches.len() < 2 {
        return None;
    }
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        if let Some(draft) = &mut state.number_draft {
            let (step, cancel) = find_number_controls(ui, query_id, draft, state.matches.len());
            if cancel {
                state.number_draft = None;
                refocus_find_query(ui.ctx(), query_id);
            }
            action = step;
            return;
        }
        let labels = [
            ("First", "First collected match"),
            ("Prev row", "Last match on the previous matching row"),
            ("Next row", "First match on the next matching row"),
            ("Last", "Last collected match"),
        ];
        for (((_, chord, step), enabled), (label, hint)) in super::input::FIND_JUMPS
            .into_iter()
            .zip(shortcuts.jumps)
            .zip(labels)
        {
            let response = ui.button(label).on_hover_ui(|ui| {
                ui.label(hint);
                if enabled {
                    ui.monospace(crate::keybindings::KeyBindings::prettify_binding(chord));
                }
            });
            if response.clicked() {
                action = Some(step);
            }
        }
        if ui
            .button("Go to…")
            .on_hover_text(if shortcuts.number {
                "Go to a match by number (Alt+G)"
            } else {
                "Go to a match by number"
            })
            .clicked()
        {
            open_find_number(ui.ctx(), query_id, state);
        }
        if let Some((index, total)) = state.match_in_row().filter(|&(_, total)| total > 1) {
            ui.weak(format!("{index}/{total} on this row"));
        }
    });
    action
}

fn find_copy_controls(
    ui: &mut egui::Ui,
    state: &crate::search::SearchState,
    shortcuts: super::input::FindShortcuts,
    ready: bool,
) -> Option<FindCopy> {
    if state.matches.is_empty() || state.number_draft.is_some() {
        return None;
    }
    let mut action = None;
    let labels = [
        ("Copy hit", "Copy the original matched text"),
        ("Copy row", "Copy this physical terminal row"),
        (
            "Copy all rows",
            "Copy each matching row once, in terminal order",
        ),
        (
            "Copy all hits",
            "Copy every match in order, including repeats",
        ),
    ];
    ui.push_id(state.copy_control_identity(), |ui| {
        ui.horizontal_wrapped(|ui| {
            for (((chord, part), bound), (label, hint)) in super::input::FIND_COPIES
                .into_iter()
                .zip(shortcuts.copies)
                .zip(labels)
            {
                let reason = state.copy_edit_error().or_else(|| {
                    if !ready {
                        Some("Choose a current match to copy")
                    } else if part.batch() {
                        state.batch_copy_error()
                    } else {
                        None
                    }
                });
                let button = ui.add_enabled(reason.is_none(), egui::Button::new(label));
                if button.clicked() {
                    action = Some(part);
                }
                if let Some(reason) = reason {
                    button.on_disabled_hover_text(reason);
                } else {
                    button.on_hover_ui(|ui| {
                        ui.label(hint);
                        if bound {
                            ui.monospace(crate::keybindings::KeyBindings::prettify_binding(chord));
                            if part == FindCopy::Match {
                                ui.weak("Redo takes precedence after Undo");
                            }
                        }
                    });
                }
            }
            if let Some((note, started)) = state.copy_feedback {
                let left = std::time::Duration::from_secs(3).saturating_sub(started.elapsed());
                if !left.is_zero() {
                    ui.weak(note);
                    ui.ctx().request_repaint_after(left);
                }
            }
        });
    });
    action
}

fn history_picker_rect(screen: egui::Rect) -> egui::Rect {
    let available = screen.shrink(16.0);
    let size = egui::vec2(
        available.width().clamp(1.0, 720.0),
        available.height().clamp(1.0, 520.0),
    );
    let top = (screen.top() + (screen.height() * 0.12).max(16.0))
        .min(available.bottom() - size.y)
        .max(available.top());
    egui::Rect::from_min_size(egui::pos2(screen.center().x - size.x / 2.0, top), size)
}

// egui defaults to a 64px minimum scroll viewport even when max_height is
// smaller. Search reserves its measured footer first, so honor that remainder.
fn block_search_result_scroll_area(max_height: f32) -> egui::ScrollArea {
    egui::ScrollArea::vertical()
        .min_scrolled_height(1.0)
        .max_height(max_height)
}

// Compact labels and wrapped rows must not change keyboard control identity.
fn block_search_control(
    ui: &mut egui::Ui,
    id: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    selected: Option<bool>,
) -> egui::Response {
    let id = ui.make_persistent_id(("block-search-control", id));
    ui.scope_builder(egui::UiBuilder::new().id(id), |ui| match selected {
        Some(selected) => ui.selectable_label(selected, label),
        None => ui.button(label),
    })
    .inner
}

/// Fixed-height, clipped rows keep long commands and cwd text in separate
/// lanes. The semantic button owns pointer, keyboard and AccessKit actions.
fn history_picker_row(
    ui: &mut egui::Ui,
    id: egui::Id,
    record: &jterm_core::command_history::CommandHistoryRecord,
    metadata: Option<String>,
    selected: bool,
    _current_theme: &theme::Theme,
    outcomes: Option<(usize, usize)>,
) -> egui::Response {
    let line_height = ui.text_style_height(&egui::TextStyle::Body);
    let (_, rect) = ui.allocate_space(egui::vec2(ui.available_width(), line_height * 2.0 + 10.0));
    let response = ui.interact(rect, id, egui::Sense::click());
    if selected || response.hovered() {
        ui.painter().rect_filled(
            rect,
            ui.visuals().menu_corner_radius,
            if selected {
                ui.visuals().selection.bg_fill
            } else {
                ui.visuals().widgets.hovered.weak_bg_fill
            },
        );
    }
    if selected {
        let bar = egui::Rect::from_min_max(
            rect.min + egui::vec2(1.0, 4.0),
            egui::pos2(rect.left() + 4.0, rect.bottom() - 4.0),
        );
        ui.painter().rect_filled(
            bar,
            2.0,
            crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT),
        );
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            3.0,
            ui.visuals().selection.stroke,
            egui::StrokeKind::Inside,
        );
    }
    let command = crate::history_picker::display_command(&record.command);
    let cwd = record
        .cwd
        .as_deref()
        .map(|cwd| {
            crate::review_text::visible_bounded(&crate::pane_header::abbreviate_home(cwd), 512)
        })
        .unwrap_or_else(|| "Directory not recorded".into());
    let status = if record.exit_code == 0 {
        "Succeeded".to_owned()
    } else {
        format!("Exit {}", record.exit_code)
    };
    let summary = outcomes.filter(|(ok, failed)| ok + failed > 1);
    let metadata = match (metadata, summary) {
        // Keep the two counts together even when the age or path is elided.
        (Some(detail), Some((ok, failed)))
            if rect.width() < 22.0 * crate::theme::workspace_font_size(ui) =>
        {
            Some(format!("{ok} OK · {failed} failed · {detail}"))
        }
        (Some(detail), Some((ok, failed))) => Some(format!("{detail} · {ok} OK · {failed} failed")),
        (detail, _) => detail,
    };
    let detail = metadata.as_deref().unwrap_or(&status);
    let inner = rect.shrink2(egui::vec2(10.0, 4.0));
    let badge_text = if record.exit_code == 0 {
        "OK".to_owned()
    } else {
        format!("Exit {}", record.exit_code)
    };
    let badge_font =
        egui::FontId::monospace((crate::theme::workspace_font_size(ui) - 1.0).max(9.0));
    let (badge_bg, badge_fg) = if record.exit_code == 0 {
        (
            egui::Color32::from_rgba_unmultiplied(46, 160, 96, 36),
            egui::Color32::from_rgb(132, 232, 168),
        )
    } else {
        (
            egui::Color32::from_rgba_unmultiplied(220, 82, 82, 42),
            egui::Color32::from_rgb(252, 148, 148),
        )
    };
    let badge_galley = ui
        .painter()
        .layout_no_wrap(badge_text, badge_font, badge_fg);
    let badge_w = (badge_galley.size().x + 10.0).min(inner.width() * 0.5);
    let command_rect = egui::Rect::from_min_size(
        inner.min,
        egui::vec2((inner.width() - badge_w - 6.0).max(1.0), line_height),
    );
    let mut detail_rect = egui::Rect::from_min_size(
        inner.min + egui::vec2(0.0, line_height + 2.0),
        egui::vec2(inner.width(), line_height),
    );
    // The badge describes the latest matching run. A separate bar shows
    // the whole group, with exact counts in the text and accessible label.
    if let Some((ok, failed)) = summary {
        let em = crate::theme::workspace_font_size(ui);
        if detail_rect.width() >= 30.0 * em {
            let width = 5.0 * em;
            let bar = egui::Rect::from_center_size(
                detail_rect.right_center() - egui::vec2(width / 2.0, 0.0),
                egui::vec2(width, (em * 0.32).max(3.0)),
            );
            detail_rect.max.x = bar.left() - em;
            let share = width * ok as f32 / (ok + failed) as f32;
            let split = bar.left()
                + if ok > 0 && failed > 0 {
                    share.clamp(2.0, width - 2.0)
                } else {
                    share
                };
            let mut success = bar;
            success.max.x = split;
            let mut failure = bar;
            failure.min.x = split;
            if ok != 0 {
                ui.painter()
                    .rect_filled(success, 1.0, egui::Color32::from_rgb(105, 200, 150));
            }
            if failed != 0 {
                ui.painter()
                    .rect_filled(failure, 1.0, egui::Color32::from_rgb(235, 127, 128));
            }
        }
    }
    // Ui::place centers short labels even when the text itself is left
    // aligned. Keep commands and their counts on the same left edge.
    let line = |ui: &mut egui::Ui, rect, text: egui::RichText| {
        ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        )
        .add(egui::Label::new(text).selectable(false).truncate());
    };
    line(ui, command_rect, egui::RichText::new(&command).monospace());
    if badge_w >= 18.0 {
        let badge_rect = egui::Rect::from_min_size(
            egui::pos2(
                inner.right() - badge_w,
                command_rect.center().y - (badge_galley.size().y + 2.0) * 0.5,
            ),
            egui::vec2(badge_w, badge_galley.size().y + 2.0),
        );
        ui.painter().rect_filled(badge_rect, 4.0, badge_bg);
        ui.painter()
            .with_clip_rect(badge_rect.intersect(ui.clip_rect()))
            .galley(
                egui::pos2(
                    badge_rect.center().x - badge_galley.size().x * 0.5,
                    badge_rect.center().y - badge_galley.size().y * 0.5,
                ),
                badge_galley,
                badge_fg,
            );
    }
    line(
        ui,
        detail_rect,
        egui::RichText::new(format!("{detail} · {cwd}"))
            .size(crate::theme::workspace_font_size(ui))
            .color(ui.visuals().weak_text_color()),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Button,
            ui.is_enabled(),
            selected,
            if let Some(metadata) = &metadata {
                format!("Recall {command}; {status}; {metadata}; {cwd}; fills prompt only")
            } else {
                format!("Recall {command}; {status}; {cwd}; fills prompt only")
            },
        )
    });
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if let Some((ok, failed)) = summary {
        response.on_hover_ui(|ui| {
            ui.label(format!("{ok} succeeded · {failed} failed"));
            ui.label(format!("Latest matching run · {status}"));
            ui.monospace(cwd);
        })
    } else {
        response
    }
}

#[derive(Debug, PartialEq, Eq)]
enum HistoryPickerAction {
    Close,
    Copy(String),
    CopyDirectory(String),
    Fill(String),
    Refresh,
}

fn draw_history_picker(
    ctx: &egui::Context,
    state: &mut crate::history_picker::HistoryPickerState,
    current_theme: &theme::Theme,
) -> Option<HistoryPickerAction> {
    let copying = state.copy_requested();
    let directory_copy = state.directory_copy_requested();
    let mut composing = false;
    let mut accepted_history_command = None;
    let mut hovered_history_index = None;
    let mut focused_history_index = None;
    let mut refresh_requested = state.take_refresh_request();
    let mut copy_directory = false;
    let pointer_moved = ctx.input(|input| input.pointer.delta() != egui::Vec2::ZERO);
    {
        let picker_rect = history_picker_rect(ctx.content_rect());
        let compact = picker_rect.height() < 210.0;
        let window_id = super::input::history_picker_window_id(state.opening_id());
        egui::Window::new("Command History")
            .id(window_id)
            .title_bar(false)
            .resizable(false)
            .movable(false)
            .fixed_rect(picker_rect)
            .frame(crate::theme::workspace_frame(if compact { 4 } else { 8 }))
            .show(ctx, |ui| {
                // Leave space for a readable row when controls wrap onto
                // several lines. Keep the user's font size and trim padding.
                if compact {
                    let line = ui.text_style_height(&egui::TextStyle::Body);
                    let spacing = ui.spacing_mut();
                    spacing.interact_size.y = spacing.interact_size.y.min(line + 2.0);
                    spacing.item_spacing.y = spacing.item_spacing.y.min(1.0);
                }
                // 搜索输入框：编辑即重置高亮（与 frost 的 on_input 一致）。
                let query = ui
                    .horizontal(|ui| {
                        let font = egui::TextStyle::Button.resolve(ui.style());
                        let icon = ui.fonts_mut(|fonts| fonts.has_glyph(&font, '↻'));
                        let refresh = ui.add_enabled(
                            !state.is_loading() && state.source_path().is_some(),
                            egui::Button::new(if icon { "↻ F5" } else { "Refresh F5" }),
                        );
                        const REFRESH: &str = "Refresh command history (F5)";
                        ui.ctx().accesskit_node_builder(refresh.id, |node| node.set_label(REFRESH));
                        refresh_requested |= refresh.on_hover_text(REFRESH).clicked();
                        let (search_response, draft) = crate::edit_guard::field(ui, |ui| ui.add_sized(
                            [ui.available_width(), ui.spacing().interact_size.y],
                            crate::edit_guard::query_widget(
                                egui::TextEdit::singleline(state.query_buffer_mut())
                                    .id(window_id.with("query"))
                                    .return_key(None)
                                    .hint_text("Search history or try exit:1 git"),
                            ),
                        ));
                        composing = draft;
                        if search_response.changed() {
                            state.sync_query();
                        }
                        search_response
                    })
                    .inner
                    .on_hover_text(
                        "Try cmd:git cwd:\"/work/My App\" -cmd:fetch\nInclude subfolders with under:/work -under:/work/tmp\nCombine with exit:1,126-130, within:24h or older:7d\nFilter by count with runs:3+, runs:2-5 or 次数：3+\nTry outcome:mixed, outcome:recovered or outcome:regressed",
                    );

                ui.horizontal_wrapped(|ui| {
                    // Keep both filters and paging stable while the query
                    // contains an uncommitted draft or the window is inactive.
                    if composing || !crate::edit_guard::window_focused(ctx) {
                        ui.disable();
                    }
                    let narrow = ui.available_width() < 320.0;
                    if narrow {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.spacing_mut().icon_spacing = 2.0;
                    }
                    // A fourth toolbar line would clip the first history result
                    // with large text. Keep the full name for assistive tools.
                    let short = compact && narrow;
                    let copy = ui.add_enabled(
                        state.selected_directory().is_some(),
                        egui::Button::new(if short { "Copy dir" } else { "Copy directory" }),
                    );
                    if short {
                        ui.ctx().accesskit_node_builder(copy.id, |node| node.set_label("Copy directory"));
                    }
                    copy_directory |= copy
                        .on_hover_text("Copy the selected command's recorded working directory (Alt+D)")
                        .clicked();
                    let mut failed = state.failed_only();
                    if ui
                        .checkbox(&mut failed, "Failed")
                        .on_hover_text("Only commands with a nonzero exit code (F2)")
                        .changed()
                    {
                        state.toggle_failed();
                    }
                    let mut unique = state.unique_only();
                    if ui
                        .checkbox(&mut unique, "Unique")
                        .on_hover_text("Show the latest matching run and count per command and directory (F3)")
                        .changed()
                    {
                        state.toggle_unique();
                    }
                    let mut folder = state.directory_only();
                    if ui
                        .add_enabled(
                            state.current_directory().is_some(),
                            egui::Checkbox::new(&mut folder, "Folder"),
                        )
                        .on_hover_ui(|ui| {
                            ui.label("Only commands from the current working directory (F4)");
                            if let Some(path) = state.current_directory() {
                                ui.monospace(crate::review_text::visible_bounded_chars(path, 1024, 200));
                            }
                        })
                        .on_disabled_hover_text(if composing {
                            "Finish or edit the search"
                        } else {
                            "The shell has not reported a usable directory"
                        })
                        .changed()
                    {
                        state.toggle_directory();
                    }
                    let mut frequent = state.frequent();
                    if ui
                        .checkbox(&mut frequent, "Frequent")
                        .on_hover_text("Sort by matching runs per directory (F6). Enables Unique.")
                        .changed()
                    {
                        state.toggle_frequent();
                    }
                    let mut mixed = state.mixed_only();
                    if ui
                        .checkbox(&mut mixed, "Mixed")
                        .on_disabled_hover_text("Finish or edit the search")
                        .on_hover_text("Only commands with both successful and failed runs in the same directory (F7). Enables Unique.")
                        .changed()
                    {
                        state.toggle_mixed();
                    }
                    if !state.is_loading() {
                        let count = state.match_count();
                        if count > crate::history_picker::MAX_RESULTS {
                            // Keep the navigation buttons together when the
                            // filters wrap on a narrow window.
                            let remaining = ui.available_size_before_wrap().x;
                            if remaining < 130.0 {
                                ui.end_row();
                            }
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let range = state.visible_range();
                            let prev = ui
                                .add_enabled(range.start > 0, egui::Button::new("Prev"))
                                .on_hover_text("Previous results (Alt+PgUp)")
                                .clicked();
                            let next = ui
                                .add_enabled(range.end < count, egui::Button::new("Next"))
                                .on_hover_text("Next results (Alt+PgDn)")
                                .clicked();
                            if prev || next {
                                state.change_page(next);
                            }
                            let range = state.visible_range();
                            let full = format!("{}–{} / {count}", range.start + 1, range.end);
                            let label = if (130.0..190.0).contains(&remaining) {
                                let page_size = crate::history_picker::MAX_RESULTS;
                                format!("{}/{}", range.start / page_size + 1, count.div_ceil(page_size))
                            } else {
                                full.clone()
                            };
                            ui.add(egui::Label::new(label).truncate())
                                .on_hover_text(format!("{full} matches\nFirst or last match (Alt+Home / Alt+End)"));
                        } else {
                            if ui.available_size_before_wrap().x < 72.0 {
                                ui.end_row();
                            }
                            ui.label(if count == 1 {
                                "1 match".to_owned()
                            } else {
                                format!("{count} matches")
                            });
                        }
                    }
                });
                if state.needs_focus {
                    // The picker has already handled vertical navigation.
                    // Don't reset an active editor's IME or event filter.
                    ctx.memory_mut(|memory| {
                        memory.move_focus(egui::FocusDirection::None);
                        if !memory.has_focus(query.id) {
                            memory.request_focus(query.id);
                        }
                    });
                    state.needs_focus = false;
                }
                ui.separator();
                if state.is_loading() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Loading command history…");
                    });
                } else if let Some(error) = state.load_error() {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(
                            ui.visuals().error_fg_color,
                            format!(
                                "History could not load: {}",
                                crate::review_text::visible_bounded(error, 256)
                            ),
                        );
                        if ui.button("Retry").clicked() {
                            refresh_requested = true;
                        }
                    });
                }
                if state.tail_truncated() && !state.is_loading() {
                    ui.label("Older history outside the recent read window is not shown.");
                }

                // Borrow cached visible rows. Only an accepted command needs a
                // copy; repainting long history must not clone every payload.
                let scroll_to_selected = state.take_scroll_to_selected();
                let mut page = std::mem::take(&mut state.viewport);
                let results = state.filtered();
                let selected_index = state.selected;

                let line = ui.text_style_height(&egui::TextStyle::Body);
                let footer = if compact {
                    line + 2.0 * ui.spacing().item_spacing.y + 1.0
                } else {
                    ui.spacing().interact_size.y + 3.0 * ui.spacing().item_spacing.y + 8.0
                };
                // At large font sizes prioritize a full result over the shortcut hint.
                let show_hint = ui.available_height() >= footer + 2.0 * line;
                let footer = if show_hint { footer } else { 0.0 };
                let page_height = (ui.available_height() - footer).max(1.0);
                page.reset(page_height);
                egui::ScrollArea::vertical()
                    .min_scrolled_height(1.0)
                    .max_height((ui.available_height() - footer).max(1.0))
                    .show(ui, |ui| {
                        ui.add_enabled_ui(!state.is_loading(), |ui| {
                            for (idx, record) in results.iter().enumerate() {
                                let is_selected = idx == selected_index;

                                let click_response = history_picker_row(
                                    ui,
                                    ui.make_persistent_id((
                                        "history-row",
                                        state.library_revision(),
                                        state.query(),
                                        state.failed_only(),
                                        state.unique_only(),
                                        state.directory_only(),
                                        state.frequent(),
                                        state.mixed_only(),
                                        state.visible_range().start + idx,
                                    )),
                                    record,
                                    state.row_detail(idx),
                                    is_selected,
                                    current_theme,
                                    state.run_outcomes(idx),
                                );
                                page.record(click_response.rect.top(), click_response.rect.bottom());
                                if (is_selected && scroll_to_selected)
                                    || click_response.gained_focus()
                                {
                                    click_response.scroll_to_me(Some(egui::Align::Center));
                                }
                                if click_response.has_focus() {
                                    focused_history_index = Some(idx);
                                }
                                if click_response.hovered() && pointer_moved {
                                    hovered_history_index = Some(idx);
                                }
                                if block_search_result_render_activation(&click_response) {
                                    accepted_history_command = Some(record.command.clone());
                                }

                                ui.separator();
                            }
                        });
                        if results.is_empty() && !state.is_loading() && state.load_error().is_none()
                        {
                            let hint = if let Some(error) = state.filter_error() {
                                error
                            } else if state.mixed_only() && state.failed_only() {
                                "Mixed needs successful runs too. Turn off Failed (F2)."
                            } else if state.mixed_only() {
                                "No commands have both successes and failures in this selection."
                            } else if state.directory_only() && state.failed_only() {
                                "No failed commands match in this folder"
                            } else if state.directory_only() {
                                "No commands match in this folder"
                            } else if state.failed_only() {
                                "No failed commands match"
                            } else if state.query().is_empty() {
                                "No persisted commands yet (recorded via OSC 133 shell integration)"
                            } else {
                                "No commands match"
                            };
                            ui.add_space((ui.clip_rect().height() - 42.0).clamp(0.0, 20.0));
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new(hint).color(ui.visuals().weak_text_color()),
                                );
                            });
                        }
                    });

                drop(results);
                state.viewport = page;

                // 底部提示：Enter 只回填，不执行
                if !show_hint {
                    return;
                }
                ui.separator();
                let font_size = crate::theme::workspace_font_size(ui);
                let hint = if composing {
                    "Finish or edit the search"
                } else if state.filter_error().is_some() {
                    "Edit the filter · Esc Cancel"
                } else {
                    let full = if state.match_count() > crate::history_picker::MAX_RESULTS {
                        "Enter Fill · Ctrl+Enter Copy · F6 Frequent · F7 Mixed · Alt+PgUp/PgDn Page · Esc"
                    } else {
                        "Enter Fill · Ctrl+Enter Copy · F2 Failed · F3 Unique · F4 Folder · F6 Frequent · F7 Mixed · Esc"
                    };
                    // Choose a complete hint even when glyph widths vary by font.
                    [
                        full,
                        "Enter Fill · Ctrl+Enter Copy · F6 Sort · F7 Mixed",
                        "Enter Fill · Ctrl+Enter Copy · F7 Mixed",
                        "Enter Fill · Ctrl+Enter Copy",
                    ]
                    .into_iter()
                    .find(|text| {
                        ui.painter().layout_no_wrap(
                            (*text).to_owned(),
                            egui::FontId::proportional(font_size),
                            ui.visuals().weak_text_color(),
                        ).size().x <= ui.available_width()
                    })
                    .unwrap_or("Enter Fill")
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(hint)
                            .size(font_size)
                            .color(ui.visuals().weak_text_color()),
                    )
                    .truncate(),
                );
            });
    }

    if !crate::edit_guard::window_focused(ctx) {
        state.take_confirm_request();
        state.take_copy_request();
        state.take_directory_copy_request();
        return None;
    }
    if refresh_requested {
        return Some(HistoryPickerAction::Refresh);
    }
    // The focused button owns keyboard activation across repaints, even if
    // a pointer moves over a different row or focus arrives with Enter.
    if let Some(index) = focused_history_index {
        state.select_hovered(index);
    }
    // Text edits above may change the matches. Hovering a different row in
    // this same frame must not retarget the keyboard's confirmation.
    if directory_copy || copy_directory {
        let requested = state.take_directory_copy_action(copy_directory);
        if requested && !composing {
            return state
                .selected_directory()
                .map(|cwd| HistoryPickerAction::CopyDirectory(cwd.into()));
        }
        return None;
    }
    if copying {
        if state.take_copy_request() && !composing {
            return state.selected_command().map(HistoryPickerAction::Copy);
        }
        return None;
    }
    if state.take_confirm_request() && !composing {
        return Some(
            state
                .selected_command()
                .map_or(HistoryPickerAction::Close, HistoryPickerAction::Fill),
        );
    }
    if composing {
        return None;
    }
    if let Some(index) = hovered_history_index.filter(|_| focused_history_index.is_none()) {
        state.select_hovered(index);
    }
    accepted_history_command.map(HistoryPickerAction::Fill)
}

fn workflow_frame(_current_theme: &theme::Theme) -> egui::Frame {
    crate::theme::workspace_frame(8)
}

#[derive(Debug)]
enum WorkflowPickerAction {
    Close,
    Accept(crate::workflows::Workflow),
    Copy(crate::workflows::Workflow),
    Refresh,
}

fn draw_workflow_picker(
    ctx: &egui::Context,
    state: &mut crate::workflow_picker::WorkflowPickerState,
    current_theme: &theme::Theme,
) -> Option<WorkflowPickerAction> {
    let mut accepted = None;
    let mut hovered = None;
    let mut focused = None;
    let mut refresh_requested = false;
    let mut page_requested = None;
    let copy = state.take_copy_request();
    let mut composing = false;
    let confirm = state.take_confirm_request();
    // Tab can move focus during this pass. Shift+Tab can defer it to the
    // next pass. Only confirm a Tab destination that actually gained focus.
    let tab = confirm && ctx.input(|input| input.key_pressed(egui::Key::Tab));
    let pointer_moved = ctx.input(|input| input.pointer.delta() != egui::Vec2::ZERO);
    let rect = history_picker_rect(ctx.content_rect());
    let window_id = egui::Id::new(("Workflows", state.opening_id()));
    ctx.memory_mut(|memory| {
        memory.set_modal_layer(egui::LayerId::new(egui::Order::Foreground, window_id))
    });
    egui::Window::new("Workflows")
        .id(window_id)
        .order(egui::Order::Foreground)
        .title_bar(false)
        .resizable(false)
        .movable(false)
        .fixed_rect(rect)
        .frame(workflow_frame(current_theme))
        .show(ctx, |ui| {
            let (response, draft) = crate::edit_guard::field(ui, |ui| ui
                .add_sized(
                    [ui.available_width(), ui.spacing().interact_size.y],
                    crate::edit_guard::query_widget(
                        egui::TextEdit::singleline(state.query_buffer_mut())
                            .return_key(None)
                            .hint_text("Search workflows or try tag:git"),
                    ),
                )
                .on_hover_text(
                    "Try tag:git arg:target -tag:demo or shell:bash\nUse args:required, args:optional or args:no",
                ));
            composing = draft;
            if response.changed() {
                state.sync_query();
            }
            if state.needs_focus {
                ctx.memory_mut(|memory| {
                    memory.move_focus(egui::FocusDirection::None);
                    if !memory.has_focus(response.id) {
                        memory.request_focus(response.id);
                    }
                });
                state.needs_focus = false;
            }
            ui.separator();
            let reveal = state.take_scroll_to_selected();
            let results = state.filtered();
            let loading = state.is_loading();
            if loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading workflows…");
                });
            } else if let Some(error) = state.load_error() {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        display_workflow_load_error(error),
                    );
                    let retry = ui.button("Retry");
                    if block_search_result_render_activation(&retry)
                        || (confirm && retry.has_focus() && (!tab || retry.gained_focus()))
                    {
                        refresh_requested = true;
                    }
                });
                if !results.is_empty() {
                    ui.label("Showing previously loaded workflows.");
                }
            }
            let result_count = state.match_count();
            let page = state.visible_range();
            let multiple_pages = !loading && result_count > crate::workflow_picker::MAX_RESULTS;
            if multiple_pages {
                let controls = (
                    "workflow-pages",
                    state.library_revision(),
                    state.query(),
                    page.start,
                );
                ui.push_id(controls, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        for (forward, enabled, label, hint) in [
                            (
                                false,
                                page.start > 0,
                                "Prev",
                                "Previous workflows (Alt+PgUp)",
                            ),
                            (
                                true,
                                page.end < result_count,
                                "Next",
                                "Next workflows (Alt+PgDn)",
                            ),
                        ] {
                            let button = ui
                                .add_enabled(enabled, egui::Button::new(label))
                                .on_hover_text(hint);
                            if enabled
                                && (block_search_result_render_activation(&button)
                                    || (confirm
                                        && button.has_focus()
                                        && (!tab || button.gained_focus())))
                            {
                                page_requested = Some(forward);
                            }
                        }
                        ui.add(
                            egui::Label::new(format!(
                                "{}–{} / {result_count}",
                                page.start + 1,
                                page.end
                            ))
                            .truncate(),
                        )
                        .on_hover_text("First or last match (Alt+Home / Alt+End)");
                    });
                });
            }
            let footer = ui.spacing().interact_size.y + 3.0 * ui.spacing().item_spacing.y + 8.0;
            egui::ScrollArea::vertical()
                .id_salt("workflow-results")
                .min_scrolled_height(1.0)
                .max_height((ui.available_height() - footer).max(1.0))
                .show(ui, |ui| {
                    ui.add_enabled_ui(!loading, |ui| {
                        for (index, workflow) in results.iter().enumerate() {
                            let selected_row = state.selected() == index;
                            let response = workflow_picker_row(
                                ui,
                                ui.make_persistent_id((
                                    "workflow-row",
                                    state.library_revision(),
                                    state.query(),
                                    page.start + index,
                                )),
                                workflow,
                                selected_row,
                                current_theme,
                            );
                            if (selected_row && reveal) || response.gained_focus() {
                                response.scroll_to_me(Some(egui::Align::Center));
                            }
                            if response.has_focus() {
                                focused = Some((index, response.gained_focus()));
                            }
                            if response.hovered() && pointer_moved {
                                hovered = Some(index);
                            }
                            if block_search_result_render_activation(&response) {
                                accepted = Some((*workflow).clone());
                            }
                            ui.separator();
                        }
                    });
                    if results.is_empty() && !loading && state.load_error().is_none() {
                        let hint = if let Some(error) = state.filter_error() {
                            error.to_owned()
                        } else if state.query().is_empty() {
                            let directory = crate::workflows::user_workflow_dir()
                                .map(|path| path.display().to_string())
                                .unwrap_or_else(|| "~/.config/ember/workflows/".into());
                            format!("No workflows yet. Add templates in {directory}")
                        } else {
                            "No workflows match".into()
                        };
                        ui.add_space((ui.clip_rect().height() - 42.0).clamp(0.0, 20.0));
                        ui.vertical_centered(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(hint).color(ui.visuals().weak_text_color()),
                                )
                                .wrap(),
                            );
                        });
                    }
                });
            ui.separator();
            let wide = ui.available_width() >= 480.0;
            let hint = if composing {
                "Finish or edit the search".into()
            } else if state.filter_error().is_some() {
                "Edit the filter · Esc Cancel".into()
            } else if !loading && result_count > 0 {
                let nav = if wide && multiple_pages {
                    " · Alt+PgUp/PgDn Page"
                } else {
                    ""
                };
                let action = if state
                    .selected_workflow()
                    .is_some_and(|wf| wf.args.is_empty())
                {
                    "Ctrl+Enter Copy"
                } else {
                    "Ctrl+Enter Review"
                };
                if wide {
                    format!("{result_count} · Enter Select · {action} · Esc Cancel{nav}")
                } else {
                    format!("Enter Select · {action}")
                }
            } else {
                "Esc Cancel".into()
            };
            ui.add(
                egui::Label::new(
                    egui::RichText::new(hint)
                        .size(crate::theme::workspace_font_size(ui))
                        .color(ui.visuals().weak_text_color()),
                )
                .truncate(),
            );
        });
    if !crate::edit_guard::window_focused(ctx) {
        return None;
    }
    if refresh_requested {
        return Some(WorkflowPickerAction::Refresh);
    }
    if let Some(forward) = page_requested {
        state.change_page(forward);
        ctx.request_repaint();
        return None;
    }
    if composing {
        return None;
    }
    // A focused row owns Enter. Incidental pointer motion cannot retarget it.
    if let Some((index, _)) = focused {
        state.select(index);
    } else if let Some(index) = hovered.filter(|_| !confirm && !copy) {
        state.select(index);
    }
    if copy {
        return state
            .selected_workflow()
            .cloned()
            .map(WorkflowPickerAction::Copy);
    }
    if confirm && state.filter_error().is_none() && (!tab || matches!(focused, Some((_, true)))) {
        return Some(
            state
                .selected_workflow()
                .cloned()
                .map_or(WorkflowPickerAction::Close, WorkflowPickerAction::Accept),
        );
    }
    accepted.map(WorkflowPickerAction::Accept)
}

fn display_workflow_load_error(error: &str) -> String {
    format!(
        "Workflow refresh failed: {}",
        crate::workflow_picker::display_label(error)
    )
}

fn workflow_row_label(ui: &mut egui::Ui, rect: egui::Rect, label: egui::Label, align: egui::Align) {
    let mut lane = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(align)),
    );
    lane.set_clip_rect(ui.clip_rect().intersect(rect));
    lane.add(label);
}

fn workflow_picker_row(
    ui: &mut egui::Ui,
    id: egui::Id,
    workflow: &crate::workflows::Workflow,
    selected: bool,
    _current_theme: &theme::Theme,
) -> egui::Response {
    let line_height = ui.text_style_height(&egui::TextStyle::Body);
    let (_, rect) = ui.allocate_space(egui::vec2(ui.available_width(), line_height * 2.0 + 10.0));
    let response = ui.interact(rect, id, egui::Sense::click());
    let accent = crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT);
    if selected || response.hovered() {
        ui.painter().rect_filled(
            rect,
            ui.visuals().menu_corner_radius,
            if selected {
                ui.visuals().selection.bg_fill
            } else {
                ui.visuals().widgets.hovered.weak_bg_fill
            },
        );
    }
    if selected {
        let bar = egui::Rect::from_min_max(
            rect.min + egui::vec2(1.0, 4.0),
            egui::pos2(rect.left() + 4.0, rect.bottom() - 4.0),
        );
        ui.painter().rect_filled(bar, 2.0, accent);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            3.0,
            ui.visuals().selection.stroke,
            egui::StrokeKind::Inside,
        );
    }
    let name = crate::workflow_picker::display_label(&workflow.name);
    let detail = if workflow.description.is_empty() {
        crate::workflow_picker::display_command_preview(&workflow.command)
    } else {
        crate::workflow_picker::display_label(&workflow.description)
    };
    let tags = crate::workflow_picker::display_label(&workflow.tags.join(", "));
    let required = workflow
        .args
        .iter()
        .filter(|arg| arg.default.is_none())
        .count();
    let arg_badge = if workflow.args.is_empty() {
        None
    } else if required == 0 {
        Some(format!("{} optional", workflow.args.len()))
    } else {
        Some(format!("{required} required"))
    };
    let inner = rect.shrink2(egui::vec2(10.0, 4.0));
    let meta_text = match (arg_badge.as_deref(), tags.is_empty()) {
        (Some(args), false) => format!("{args} · {tags}"),
        (Some(args), true) => args.to_owned(),
        (None, false) => tags.clone(),
        (None, true) => String::new(),
    };
    let tag_width = if meta_text.is_empty() {
        0.0
    } else {
        (inner.width() * 0.36).min(176.0)
    };
    workflow_row_label(
        ui,
        egui::Rect::from_min_size(
            inner.min,
            egui::vec2((inner.width() - tag_width).max(1.0), line_height),
        ),
        egui::Label::new(egui::RichText::new(&name).strong())
            .selectable(false)
            .truncate()
            .halign(egui::Align::Min),
        egui::Align::Min,
    );
    if tag_width > 0.0 {
        let meta_rect = egui::Rect::from_min_size(
            egui::pos2(inner.right() - tag_width, inner.top()),
            egui::vec2(tag_width, line_height),
        );
        workflow_row_label(
            ui,
            meta_rect,
            egui::Label::new(
                egui::RichText::new(&meta_text)
                    .size((crate::theme::workspace_font_size(ui) - 0.5).max(9.0))
                    .color(if arg_badge.is_some() {
                        egui::Color32::from_rgb(168, 198, 255)
                    } else {
                        ui.visuals().weak_text_color()
                    }),
            )
            .selectable(false)
            .truncate()
            .halign(egui::Align::Max),
            egui::Align::Max,
        );
    }
    workflow_row_label(
        ui,
        egui::Rect::from_min_size(
            inner.min + egui::vec2(0.0, line_height + 2.0),
            egui::vec2(inner.width(), line_height),
        ),
        egui::Label::new(
            egui::RichText::new(&detail)
                .size(crate::theme::workspace_font_size(ui))
                .color(ui.visuals().weak_text_color()),
        )
        .selectable(false)
        .truncate()
        .halign(egui::Align::Min),
        egui::Align::Min,
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Button,
            ui.is_enabled(),
            selected,
            format!(
                "Workflow {name}; {detail}; {meta_text}; opens parameters or fills prompt only"
            ),
        )
    });
    // Use the space above lower rows to keep the shortcut footer visible.
    let above = rect.top() - ui.ctx().content_rect().top();
    let below = ui.clip_rect().bottom() - rect.bottom();
    let mut tip = egui::Tooltip::for_enabled(&response);
    if above > below {
        tip.popup = tip.popup.align(egui::RectAlign::TOP_START);
    }
    let compact = above.max(below) < line_height * 6.0 + 20.0;
    tip.show(|ui| {
        let shell = workflow
            .shell
            .as_deref()
            .map(crate::workflow_picker::display_label);
        if compact {
            let fields = [
                shell.as_deref(),
                (!tags.is_empty()).then_some(tags.as_str()),
            ];
            let summary = fields.into_iter().flatten().collect::<Vec<_>>().join(" · ");
            if !summary.is_empty() {
                ui.add(egui::Label::new(summary).truncate());
            }
        } else {
            if let Some(shell) = shell {
                ui.add(egui::Label::new(format!("Shell · {shell}")).truncate());
            }
            if !tags.is_empty() {
                ui.add(egui::Label::new(format!("Tags · {tags}")).truncate());
            }
        }
        if !workflow.args.is_empty() {
            let args = workflow
                .args
                .iter()
                .map(|arg| {
                    let marker = if arg.default.is_none() { "*" } else { "" };
                    format!("{}{marker}", arg.name)
                })
                .collect::<Vec<_>>()
                .join(", ");
            ui.add(
                egui::Label::new(format!(
                    "Parameters · {}",
                    crate::workflow_picker::display_label(&args)
                ))
                .truncate(),
            );
            if required > 0 && !compact {
                ui.weak("* required");
            }
        }
        if !compact || workflow.args.is_empty() {
            ui.weak(if workflow.args.is_empty() {
                "Ctrl+Enter copies the command"
            } else {
                "Enter opens the parameter form"
            });
        }
    });
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

#[derive(Debug, PartialEq, Eq)]
enum WorkflowArgsAction {
    Cancel,
    Copy,
    Submit,
}

fn draw_workflow_args(
    ctx: &egui::Context,
    state: &mut crate::workflow_picker::WorkflowArgsState,
    current_theme: &theme::Theme,
) -> Option<WorkflowArgsAction> {
    let copy = state.take_copy_request();
    let mut composing = false;
    let confirm = state.take_confirm_request();
    // egui schedules backward Tab focus for its next pass. Keep the request
    // until that focus is visible, so Shift+Tab+Enter cannot submit a form
    // while the user's destination is Cancel.
    let defer_focus = confirm
        && ctx.input(|input| {
            input.events.iter().any(|event|
        matches!(event, egui::Event::Key { key: egui::Key::Tab, pressed: true, modifiers, .. }
            if modifiers.shift_only()))
        });
    let confirm = confirm && !defer_focus;
    let mut action = None;
    let mut reset_index = None;
    let available = history_picker_rect(ctx.content_rect());
    let rect = egui::Rect::from_center_size(
        available.center(),
        egui::vec2(available.width().min(560.0), available.height()),
    );
    // Actions stay outside the scrolling reading area, even for all 64 legal arguments.
    let window_id = egui::Id::new(("Workflow Parameters", state.opening_id()));
    ctx.memory_mut(|memory| {
        memory.set_modal_layer(egui::LayerId::new(egui::Order::Foreground, window_id))
    });
    let border_color = crate::glass_shell::rgba(crate::glass_shell::token::BORDER);
    let accent = crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT);
    egui::Window::new("Workflow Parameters")
        .id(window_id)
        .order(egui::Order::Foreground)
        .title_bar(false)
        .resizable(false)
        .movable(false)
        .fixed_rect(rect)
        .frame(workflow_frame(current_theme))
        .show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("workflow-arguments")
                .min_scrolled_height(1.0)
                .max_height((rect.height() - 92.0).max(1.0))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "Workflow: {}",
                                crate::workflow_picker::display_label(&state.workflow().name)
                            ))
                            .strong(),
                        )
                        .wrap(),
                    );
                    if !state.workflow().description.is_empty() {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(crate::workflow_picker::display_label(
                                    &state.workflow().description,
                                ))
                                .size(crate::theme::workspace_font_size(ui))
                                .color(ui.visuals().weak_text_color()),
                            )
                            .wrap(),
                        );
                    }
                    ui.add_space(4.0);
                    let live_preview = state.preview_text();
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(10, 15, 26))
                        .stroke(egui::Stroke::new(1.0, border_color))
                        .corner_radius(egui::CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(live_preview)
                                        .monospace()
                                        .size(crate::theme::workspace_font_size(ui))
                                        .color(egui::Color32::from_rgb(220, 232, 255)),
                                )
                                .wrap(),
                            );
                        });
                    if let Some(summary) = state.missing_summary() {
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("Still needs a value: {summary}"))
                                    .size((crate::theme::workspace_font_size(ui) - 0.5).max(9.0))
                                    .color(egui::Color32::from_rgb(245, 188, 108)),
                            )
                            .wrap(),
                        );
                    }
                    ui.separator();
                    let mut focus_first = std::mem::take(&mut state.needs_focus);
                    for index in 0..state.arg_count() {
                        let required = state.is_missing(index);
                        let narrow = ui.available_width() < 380.0;
                        let row = |ui: &mut egui::Ui| {
                            let Some((arg, value)) = state.row_mut(index) else {
                                return;
                            };
                            let labels = |ui: &mut egui::Ui| {
                                let name = crate::workflow_picker::display_label(&arg.name);
                                ui.add(
                                    egui::Label::new(if required {
                                        egui::RichText::new(format!("{name} *"))
                                            .strong()
                                            .color(egui::Color32::from_rgb(245, 188, 108))
                                            .size(crate::theme::workspace_font_size(ui))
                                    } else {
                                        egui::RichText::new(name)
                                            .size(crate::theme::workspace_font_size(ui))
                                    })
                                    .wrap(),
                                );
                                if !arg.description.is_empty() {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(
                                                crate::workflow_picker::display_label(
                                                    &arg.description,
                                                ),
                                            )
                                            .size(crate::theme::workspace_font_size(ui))
                                            .color(ui.visuals().weak_text_color()),
                                        )
                                        .wrap(),
                                    );
                                }
                            };
                            if narrow {
                                labels(ui);
                            } else {
                                ui.vertical(|ui| {
                                    ui.set_width(140.0);
                                    labels(ui);
                                });
                            }
                            let reset_w = 50.0;
                            let input_w = (ui.available_width() - reset_w - 6.0).max(80.0);
                            let (response, draft) = crate::edit_guard::field(ui, |ui| {
                                ui.add_sized(
                                    [input_w, ui.spacing().interact_size.y],
                                    egui::TextEdit::singleline(value)
                                        // The app owns confirmation; a refused Enter must
                                        // leave this field ready for keyboard correction.
                                        .return_key(None)
                                        .id_salt(("workflow-argument", index)),
                                )
                            });
                            composing |= draft;
                            if focus_first {
                                response.request_focus();
                                focus_first = false;
                            }
                            if response.gained_focus() {
                                response.scroll_to_me(Some(egui::Align::Center));
                            } else if response.changed() {
                                response.scroll_to_me(None);
                            }
                            let reset = ui
                                .add_sized(
                                    [reset_w, ui.spacing().interact_size.y],
                                    egui::Button::new(egui::RichText::new("Reset").size(
                                        (crate::theme::workspace_font_size(ui) - 0.5).max(9.0),
                                    )),
                                )
                                .on_hover_text("Reset argument to default");
                            if block_search_result_render_activation(&reset)
                                || (confirm && reset.has_focus())
                            {
                                reset_index = Some((index, response.id));
                            }
                        };
                        if narrow {
                            ui.vertical(row);
                        } else {
                            ui.horizontal(row);
                        }
                        ui.add_space(2.0);
                    }
                    state.sync();
                });
            ui.separator();
            ui.horizontal(|ui| {
                if ui.available_width() < 260.0 {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.spacing_mut().button_padding.x = 3.0;
                }
                let copy_button = ui
                    .button("Copy")
                    .on_hover_text("Copy the command without filling the prompt (Ctrl+Enter)");
                if block_search_result_render_activation(&copy_button)
                    || (confirm && copy_button.has_focus())
                {
                    action = Some(WorkflowArgsAction::Copy);
                }
                let insert = ui.add(
                    egui::Button::new(
                        egui::RichText::new("Insert command")
                            .strong()
                            .color(egui::Color32::WHITE),
                    )
                    .fill(accent)
                    .stroke(egui::Stroke::new(1.0, accent)),
                );
                if block_search_result_render_activation(&insert) {
                    action = Some(WorkflowArgsAction::Submit);
                }
                let cancel = ui.button("Cancel");
                // Enter belongs to the focused action after this frame's focus navigation.
                // A picker-opening Enter has no argument-stage request and cannot activate it.
                if block_search_result_render_activation(&cancel) || (confirm && cancel.has_focus())
                {
                    action = Some(WorkflowArgsAction::Cancel);
                }
            });
            if composing {
                ui.label("Finish, edit or reset the composing field");
            } else if let Some(error) = state.error.as_deref() {
                let error = crate::workflow_picker::display_label(error);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&error).color(egui::Color32::from_rgb(255, 100, 100)),
                    )
                    .truncate(),
                )
                .on_hover_text(error);
            } else {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "Enter Insert · Ctrl+Enter Copy · Esc Cancel · * required",
                        )
                        .size(crate::theme::workspace_font_size(ui))
                        .color(ui.visuals().weak_text_color()),
                    )
                    .wrap(),
                );
            }
        });
    // A deferred Shift+Tab confirmation can outlive the window focus.
    if !crate::edit_guard::window_focused(ctx) {
        return None;
    }
    // Reset owns this activation. Never also submit the restored command.
    if let Some((index, field)) = reset_index {
        crate::edit_guard::clear(ctx, field);
        state.reset_arg(index);
        ctx.request_repaint();
        return None;
    }
    if action == Some(WorkflowArgsAction::Cancel) {
        return action;
    }
    if composing {
        return None;
    }
    if copy {
        return Some(WorkflowArgsAction::Copy);
    }
    if defer_focus && action.is_none() {
        state.request_confirm();
        ctx.request_repaint();
    }
    action.or(if confirm {
        Some(WorkflowArgsAction::Submit)
    } else {
        None
    })
}

const MIN_FRAME_BUDGET: usize = 16 * 1024;
const MAX_FRAME_BUDGET: usize = 256 * 1024;
const TARGET_PARSE_TIME: std::time::Duration = std::time::Duration::from_millis(4);
const MIN_ADAPTIVE_SAMPLE_BYTES: usize = 4 * 1024;

// Keep this height independent of selection, status and command length. A
// toolbar state change must never reflow the PTY or move a pointer hit target.
const BLOCK_WORKSPACE_HEIGHT: f32 = 36.0;
const BLOCK_WORKSPACE_ROW_HEIGHT: f32 = 24.0;

/// Only known immersive executables, not arbitrary running shell commands,
/// can hide the navigator when alternate-screen detection is unavailable.
use crate::immersive_command::immersive_block_command;

fn block_workspace_should_show(
    block_mode: bool,
    user_hidden: bool,
    alternate_screen: bool,
    native_vim9_editor: bool,
    running_command: Option<&str>,
) -> bool {
    block_mode
        && !user_hidden
        && !alternate_screen
        && !native_vim9_editor
        && !running_command.is_some_and(immersive_block_command)
}

fn block_workspace_height(ui: &egui::Ui) -> f32 {
    // One compact row, with enough room for the actual font at larger zoom.
    // Selection and window width never add a second row or resize the PTY.
    ((ui.text_style_height(&egui::TextStyle::Button) + 4.0)
        .ceil()
        .max(BLOCK_WORKSPACE_ROW_HEIGHT)
        + 12.0)
        .max(BLOCK_WORKSPACE_HEIGHT)
}

#[derive(Clone, Default)]
struct BlockWorkspaceFocus {
    controls: Vec<egui::Id>,
    control_rects: Vec<egui::Rect>,
    popups: Vec<egui::Id>,
}

fn block_workspace_focus_id() -> egui::Id {
    egui::Id::new("block-workspace-focus")
}

/// Keyboard ownership is intentionally separate from terminal pointer
/// interaction. Clicking the terminal must still be able to leave the toolbar.
pub(crate) fn block_workspace_has_focus(ctx: &egui::Context) -> bool {
    let Some(state) =
        ctx.data(|data| data.get_temp::<BlockWorkspaceFocus>(block_workspace_focus_id()))
    else {
        return false;
    };
    let focused = ctx.memory(|memory| memory.focused());
    state.controls.iter().any(|id| {
        focused == Some(*id)
            || ctx.input(|input| {
                input.has_accesskit_action_request(*id, egui::accesskit::Action::Focus)
                    || input.has_accesskit_action_request(*id, egui::accesskit::Action::Click)
            })
    }) || state
        .popups
        .iter()
        .any(|id| egui::Popup::is_id_open(ctx, *id))
        || ctx.input(|input| {
            input.pointer.button_pressed(egui::PointerButton::Primary)
                && input
                    .pointer
                    .interact_pos()
                    .is_some_and(|pos| state.control_rects.iter().any(|rect| rect.contains(pos)))
        })
}

fn block_workspace_has_room(available: egui::Vec2, line_height: f32, height: f32) -> bool {
    available.x >= 180.0 && available.y >= height + line_height.max(1.0) * 4.0
}

#[derive(Clone, Debug, Default)]
struct BlockWorkspaceSnapshot {
    session_id: String,
    completed_count: usize,
    selected_count: usize,
    selected_collapsed_count: usize,
    active_record_id: Option<String>,
    command_preview: String,
    status: String,
    failed: bool,
    bookmarked: bool,
    collapsed: bool,
    collapse_available: bool,
    in_history: bool,
    pinned_command: Option<(String, u64, String)>,
    unseen_completed: usize,
    prompt_ready: bool,
    has_prompt_marks: bool,
    read_only: bool,
    alternate_screen: bool,
    search_shortcut: String,
    unified_mode: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum BlockWorkspaceAction {
    Command(crate::keybindings::Command),
    Target(crate::block_mode::BlockMenuAction),
    Deselect,
    Live,
    Review,
    JumpToPinned,
}

/// Resolve the top painted output through its stable raw row. A stale frame,
/// trimmed command or gap between commands must never point at a nearby block.
fn pinned_output_command(
    terminal: &crate::terminal::TerminalState,
    viewport: &crate::terminal::ProjectedViewport,
) -> Option<(String, u64, String)> {
    let row = viewport.top_padding();
    let raw = viewport.first_raw_anchor_in_row(row)?;
    let top = terminal.raw_cell_anchor_to_buffer_anchor(raw)?;
    let record = terminal
        .command_records()
        .iter()
        .rev()
        .find(|record| record.prompt_start <= top)?;
    if record.prompt_start.line_id >= top.line_id
        || top < record.output_start?
        || record.output_end.is_some_and(|end| top >= end)
        || terminal
            .buffer_anchor_to_absolute(record.prompt_start)
            .is_none()
    {
        return None;
    }
    let label = crate::review_text::visible_bounded(record.command.as_deref()?.trim(), 160)
        .replace(['\n', '\r', '\t'], " ");
    (!label.is_empty()).then(|| (record.id.clone(), record.sequence, label))
}

/// Scope selection to the focused session; a selection left in another pane
/// is never described as the current toolbar's batch.
fn block_workspace_selection<'a>(
    selection: Option<&'a crate::block_mode::BlockSelection>,
    session_id: &str,
) -> Option<&'a crate::block_mode::BlockSelection> {
    selection.filter(|selection| selection.session_id == session_id)
}

fn block_workspace_in_history(
    view: &crate::terminal::ProjectionViewState,
    raw_offset: usize,
) -> bool {
    if view.is_transformed() {
        // A live animation can paint older rows, and a selection can pause at zero.
        !view.follows_bottom()
    } else {
        raw_offset > 0
    }
}

pub(crate) fn block_workspace_status(
    record: &crate::terminal::CommandRecord,
    newest: bool,
) -> (String, bool) {
    use crate::block_mode::BlockOutcome;
    let outcome = crate::block_mode::classify_outcome(
        record.command.as_deref(),
        record.command_truncated,
        record.exit_code,
        record.state,
        record.complete,
        newest,
    );
    let label = match outcome {
        BlockOutcome::Prompt => "Prompt ready".to_owned(),
        BlockOutcome::Running => "Running".to_owned(),
        BlockOutcome::Background => "Background output".to_owned(),
        BlockOutcome::Success => "Succeeded".to_owned(),
        BlockOutcome::Failed(code) => format!("Failed · exit {code}"),
        BlockOutcome::Unknown => "Exit status unknown".to_owned(),
    };
    let duration = if outcome == BlockOutcome::Running {
        record
            .started_at
            .and_then(|start| start.elapsed().ok())
            .map(|elapsed| elapsed.as_millis().min(u64::MAX as u128) as u64)
    } else {
        record.duration_ms
    };
    let label = if let Some(duration) = duration {
        format!(
            "{label} · {}",
            crate::block_mode::format_block_duration(duration)
        )
    } else {
        label
    };
    (label, matches!(outcome, BlockOutcome::Failed(_)))
}

fn block_workspace_control(
    ui: &mut egui::Ui,
    focus: &mut BlockWorkspaceFocus,
    label: &str,
    enabled: bool,
    tooltip: &str,
) -> egui::Response {
    let effectively_enabled = enabled && ui.is_enabled();
    let label_text = if effectively_enabled {
        egui::RichText::new(label)
    } else {
        egui::RichText::new(label).color(crate::glass_shell::rgba(
            crate::glass_shell::token::DISABLED_TEXT,
        ))
    };
    let response = ui
        .push_id(label, |ui| {
            ui.add_enabled(
                enabled,
                egui::Button::new(label_text)
                    .truncate()
                    .min_size(egui::vec2(0.0, BLOCK_WORKSPACE_ROW_HEIGHT)),
            )
        })
        .inner;
    focus.controls.push(response.id);
    if response.enabled() {
        focus.control_rects.push(response.rect);
    }
    response
        .on_hover_text(tooltip)
        .on_disabled_hover_text(tooltip)
}

/// Only advertise a binding when the keyboard action has the same semantics.
/// Review and live navigation deliberately have no guessed aliases.
fn block_workspace_shortcut(
    action: &BlockWorkspaceAction,
    keybindings: &crate::keybindings::KeyBindings,
) -> Option<String> {
    use crate::block_mode::BlockMenuAction as Target;
    let command = match action {
        BlockWorkspaceAction::Command(command) => command.to_string(),
        BlockWorkspaceAction::Target(target) => match target {
            Target::CopyCommands => "block:copy_command",
            Target::CopyOutputs => "block:copy_output",
            Target::CopyBlocks => "block:copy_block",
            Target::CopyMarkdown => "block:copy_markdown",
            Target::ToggleBookmark => "block:toggle_bookmark",
            Target::Search => "block:search",
            _ => return None,
        }
        .to_owned(),
        _ => return None,
    };
    let labels = keybindings.pretty_bindings_for(&command);
    (!labels.is_empty()).then(|| crate::review_text::visible_bounded(&labels.join(" / "), 96))
}

#[allow(clippy::too_many_arguments)]
fn block_workspace_menu_item(
    ui: &mut egui::Ui,
    focus: &mut BlockWorkspaceFocus,
    keybindings: &crate::keybindings::KeyBindings,
    action: &mut Option<BlockWorkspaceAction>,
    label: &str,
    enabled: bool,
    tooltip: &str,
    choice: BlockWorkspaceAction,
) {
    let shortcut = block_workspace_shortcut(&choice, keybindings);
    let response = ui
        .push_id(label, |ui| {
            ui.add_enabled(
                enabled,
                egui::Button::new(label)
                    .shortcut_text(shortcut.unwrap_or_default())
                    .min_size(egui::vec2(0.0, 24.0)),
            )
        })
        .inner;
    focus.controls.push(response.id);
    if response.enabled() {
        focus.control_rects.push(response.rect);
    }
    if response
        .on_hover_text(tooltip)
        .on_disabled_hover_text(tooltip)
        .clicked()
    {
        *action = Some(choice);
        ui.close();
    }
}

fn review_commands_menu_label(selected_count: usize) -> &'static str {
    if selected_count > 1 {
        "Review commands…"
    } else {
        "Review command…"
    }
}

fn block_workspace_selection_menu(
    ui: &mut egui::Ui,
    focus: &mut BlockWorkspaceFocus,
    keybindings: &crate::keybindings::KeyBindings,
    snapshot: &BlockWorkspaceSnapshot,
    action: &mut Option<BlockWorkspaceAction>,
) {
    use crate::block_mode::BlockMenuAction as Target;
    let valid = snapshot.active_record_id.is_some();
    block_workspace_menu_item(
        ui,
        focus,
        keybindings,
        action,
        "Review selected blocks",
        valid,
        "Inspect full commands, captured output and provenance in terminal order",
        BlockWorkspaceAction::Review,
    );
    ui.set_min_width(220.0);
    ui.label(egui::RichText::new(format!("{} selected", snapshot.selected_count)).strong());
    if snapshot.unseen_completed > 0 {
        ui.strong(format!(
            "{} new completions while reading",
            snapshot.unseen_completed
        ));
    }
    if !snapshot.command_preview.is_empty() {
        ui.add(egui::Label::new(&snapshot.command_preview).wrap());
    }
    if !snapshot.status.is_empty() {
        ui.weak(&snapshot.status);
    }
    ui.separator();
    for (label, choice, tooltip) in [
        (
            "Copy commands",
            Target::CopyCommands,
            "Copy selected commands in terminal order",
        ),
        (
            "Copy output",
            Target::CopyOutputs,
            "Copy output from the selected blocks",
        ),
        (
            "Copy blocks",
            Target::CopyBlocks,
            "Copy selected commands and output as plain text",
        ),
        (
            "Copy as Markdown",
            Target::CopyMarkdown,
            "Copy the selection as a Markdown document",
        ),
    ] {
        block_workspace_menu_item(
            ui,
            focus,
            keybindings,
            action,
            label,
            valid,
            tooltip,
            BlockWorkspaceAction::Target(choice),
        );
    }
    for (label, command, enabled, tooltip) in [
        (
            "Compare selected outputs",
            crate::keybindings::Command::BlockCompareSelected,
            valid && snapshot.selected_count == 2,
            "Compare two completed command snapshots in terminal order",
        ),
        (
            "Export selected as Markdown",
            crate::keybindings::Command::BlockExportSelectedMarkdown,
            valid,
            "Export only this selection with captured output and provenance",
        ),
        (
            "Export selected as JSON",
            crate::keybindings::Command::BlockExportSelectedJson,
            valid,
            "Export only this selection in a structured document",
        ),
    ] {
        block_workspace_menu_item(
            ui,
            focus,
            keybindings,
            action,
            label,
            enabled,
            tooltip,
            BlockWorkspaceAction::Command(command),
        );
    }
    ui.separator();
    block_workspace_menu_item(ui, focus, keybindings, action, review_commands_menu_label(snapshot.selected_count), valid && !snapshot.read_only,
        "Review selected commands before inserting. Opening review does not fill the prompt or run anything; insertion requires a separate explicit action.",
        BlockWorkspaceAction::Review);
    block_workspace_menu_item(
        ui,
        focus,
        keybindings,
        action,
        if snapshot.bookmarked {
            "Remove bookmark"
        } else {
            "Bookmark active block"
        },
        valid,
        "Toggle the bookmark on the active block in this selection",
        BlockWorkspaceAction::Target(Target::ToggleBookmark),
    );
    block_workspace_menu_item(ui, focus, keybindings, action,
        if snapshot.collapsed { "Expand active output" } else { "Collapse active output" },
        valid && (snapshot.collapsed || snapshot.collapse_available),
        "Collapse or expand exact retained output for the active block; terminal output is preserved",
        BlockWorkspaceAction::Target(if snapshot.collapsed { Target::ExpandOutput } else { Target::CollapseOutput }));
    if snapshot.selected_count > 1 {
        for (label, command, available, tooltip) in [
            ("Collapse selected output", crate::keybindings::Command::BlockCollapseSelected,
             snapshot.selected_collapsed_count < snapshot.selected_count,
             "Collapse exact retained output for all selected blocks; unavailable output is skipped"),
            ("Expand selected output", crate::keybindings::Command::BlockExpandSelected,
             snapshot.selected_collapsed_count > 0,
             "Expand all collapsed outputs in the selection; other blocks keep their state"),
        ] {
            block_workspace_menu_item(ui, focus, keybindings, action, label,
                valid && available && !snapshot.alternate_screen, tooltip,
                BlockWorkspaceAction::Command(command));
        }
        ui.weak(format!(
            "{} of {} selected outputs collapsed",
            snapshot.selected_collapsed_count, snapshot.selected_count
        ));
    }
    for (label, choice) in [
        ("Go to block start", Target::ScrollTop),
        ("Go to block end", Target::ScrollBottom),
    ] {
        block_workspace_menu_item(
            ui,
            focus,
            keybindings,
            action,
            label,
            valid,
            "Reveal the active block's edge in the terminal",
            BlockWorkspaceAction::Target(choice),
        );
    }
    ui.separator();
    block_workspace_menu_item(
        ui,
        focus,
        keybindings,
        action,
        "Deselect blocks",
        true,
        "Clear the selection and return keyboard control to the terminal",
        BlockWorkspaceAction::Deselect,
    );
    block_workspace_menu_item(
        ui,
        focus,
        keybindings,
        action,
        "Return to live terminal",
        true,
        "Clear selection and follow the newest output",
        BlockWorkspaceAction::Live,
    );
}

fn block_workspace_overflow(
    ui: &mut egui::Ui,
    focus: &mut BlockWorkspaceFocus,
    keybindings: &crate::keybindings::KeyBindings,
    snapshot: &BlockWorkspaceSnapshot,
    action: &mut Option<BlockWorkspaceAction>,
) {
    use crate::keybindings::Command;
    ui.set_min_width(220.0);
    ui.weak("Focused pane");
    if snapshot.unseen_completed > 0 {
        ui.strong(format!(
            "{} new completions while reading",
            snapshot.unseen_completed
        ));
    }
    for (label, command, needs_blocks, tooltip) in [
        (
            "Search blocks",
            Command::BlockSearchToggle,
            false,
            "Find commands and captured output in this session",
        ),
        (
            "Previous block",
            Command::BlockSelectPrev,
            true,
            "Select and reveal an older completed block",
        ),
        (
            "Next block",
            Command::BlockSelectNext,
            true,
            "Select and reveal a newer completed block",
        ),
        (
            "First failed command",
            Command::BlockJumpFirstFailed,
            true,
            "Jump to the oldest retained failed command",
        ),
        (
            "Previous bookmark",
            Command::BlockJumpPrevBookmark,
            true,
            "Navigate to an older bookmarked command",
        ),
        (
            "Next bookmark",
            Command::BlockJumpNextBookmark,
            true,
            "Navigate to a newer bookmarked command",
        ),
        (
            "Select all blocks",
            Command::BlockSelectAll,
            true,
            "Select completed blocks in this pane; live input stays separate",
        ),
    ] {
        block_workspace_menu_item(
            ui,
            focus,
            keybindings,
            action,
            label,
            !needs_blocks || snapshot.completed_count > 0,
            tooltip,
            BlockWorkspaceAction::Command(command),
        );
    }
    block_workspace_menu_item(
        ui,
        focus,
        keybindings,
        action,
        "Return to live terminal",
        true,
        "Clear block selection and follow the newest terminal output",
        BlockWorkspaceAction::Live,
    );
    ui.separator();
    for (label, command) in [
        (
            "Export session as Markdown",
            Command::BlockExportSessionMarkdown,
        ),
        ("Export session as JSON", Command::BlockExportSessionJson),
    ] {
        block_workspace_menu_item(
            ui,
            focus,
            keybindings,
            action,
            label,
            snapshot.completed_count > 0,
            "Export retained completed blocks to a private file",
            BlockWorkspaceAction::Command(command),
        );
    }
    ui.separator();
    block_workspace_menu_item(ui, focus, keybindings, action, "Clear completed blocks", snapshot.completed_count > 0,
        "Clear completed block cards in this pane. Terminal text remains, and Undo clear restores the cards.",
        BlockWorkspaceAction::Command(Command::BlockClear));
    block_workspace_menu_item(
        ui,
        focus,
        keybindings,
        action,
        "Undo clear",
        true,
        "Restore the most recently cleared blocks in this pane",
        BlockWorkspaceAction::Command(Command::BlockUndoClear),
    );
    ui.separator();
    block_workspace_menu_item(
        ui,
        focus,
        keybindings,
        action,
        "Block appearance settings",
        true,
        if snapshot.unified_mode {
            "Open Settings to change presentation mode and terminal appearance"
        } else {
            "Open Settings to change presentation mode and compact spacing"
        },
        BlockWorkspaceAction::Command(Command::ConfigOpen),
    );
}

/// Measure conservatively before adding optional controls. The final menu is
/// reserved separately, so long labels and large fonts cannot push it offscreen.
fn block_workspace_control_width(ui: &egui::Ui, label: &str) -> f32 {
    ui.painter()
        .layout_no_wrap(
            label.to_owned(),
            egui::TextStyle::Button.resolve(ui.style()),
            ui.visuals().text_color(),
        )
        .size()
        .x
        .ceil()
        + 16.0
}

/// Ensure the toolbar accent maintains legible contrast over the dark glass
/// `token::TOP` bar even when a light terminal theme supplies a dark accent.
fn block_workspace_readable_accent(accent: egui::Color32) -> egui::Color32 {
    let luminance = 0.2126 * f32::from(accent.r())
        + 0.7152 * f32::from(accent.g())
        + 0.0722 * f32::from(accent.b());
    if luminance < 115.0 {
        crate::glass_shell::rgba(crate::glass_shell::token::ACCENT_TOP)
    } else {
        accent
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockWorkspaceStatusTone {
    LiveOk,
    Failed,
    ReadingSelected,
    PausedWaiting,
}

fn block_workspace_status_tone(snapshot: &BlockWorkspaceSnapshot) -> BlockWorkspaceStatusTone {
    let selected = snapshot.selected_count > 0 && !snapshot.alternate_screen;
    if snapshot.alternate_screen {
        BlockWorkspaceStatusTone::PausedWaiting
    } else if snapshot.failed {
        BlockWorkspaceStatusTone::Failed
    } else if selected {
        if snapshot.active_record_id.is_none() {
            BlockWorkspaceStatusTone::PausedWaiting
        } else {
            BlockWorkspaceStatusTone::ReadingSelected
        }
    } else if snapshot.in_history || snapshot.unseen_completed > 0 {
        BlockWorkspaceStatusTone::ReadingSelected
    } else if snapshot.read_only || !snapshot.has_prompt_marks {
        BlockWorkspaceStatusTone::PausedWaiting
    } else {
        BlockWorkspaceStatusTone::LiveOk
    }
}

fn block_workspace_status_dot_color(
    tone: BlockWorkspaceStatusTone,
    accent: egui::Color32,
) -> egui::Color32 {
    match tone {
        BlockWorkspaceStatusTone::LiveOk => egui::Color32::from_rgb(88, 214, 152),
        BlockWorkspaceStatusTone::Failed => egui::Color32::from_rgb(245, 118, 128),
        BlockWorkspaceStatusTone::ReadingSelected => accent,
        BlockWorkspaceStatusTone::PausedWaiting => egui::Color32::from_rgb(245, 194, 108),
    }
}

/// Paint a single stable row. Context actions replace optional navigation;
/// full selection and session actions always remain available in the menu.
fn draw_block_workspace(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    snapshot: &BlockWorkspaceSnapshot,
    focus: &mut BlockWorkspaceFocus,
    keybindings: &crate::keybindings::KeyBindings,
    accent: egui::Color32,
    font_size: f32,
) -> Option<BlockWorkspaceAction> {
    use crate::block_mode::BlockMenuAction as Target;
    use crate::keybindings::Command;
    let accent = block_workspace_readable_accent(accent);
    let mut action = None;
    let inner = rect.shrink2(egui::vec2(8.0, 6.0));
    let selected = snapshot.selected_count > 0 && !snapshot.alternate_screen;
    let menu_label = if selected { "Actions" } else { "More" };
    let menu_width = block_workspace_control_width(ui, menu_label).min(inner.width());
    let content_rect = egui::Rect::from_min_max(
        inner.min,
        egui::pos2(
            (inner.right() - menu_width - 6.0).max(inner.left()),
            inner.bottom(),
        ),
    );
    let mut row_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("block-workspace-row")
            .max_rect(content_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    row_ui.set_clip_rect(content_rect.intersect(ui.clip_rect()));
    row_ui.spacing_mut().item_spacing.x = 6.0;
    row_ui.spacing_mut().interact_size.y = inner.height();
    let row = &mut row_ui;
    let search_width = block_workspace_control_width(row, "Search");
    let guidance = if snapshot.unified_mode {
        format!(
            "{} retained blocks in Unified mode. Click the left rail to select a command, hover a completed row for Copy / ⋮ actions, right-click for menu, or use Previous/Next, Search, Ctrl+↑ and Shift+F10.",
            snapshot.completed_count
        )
    } else {
        format!(
            "{} retained blocks. Click a command header or its left stripe to select it; Shift-click extends a range. Right-click opens block actions. Search, navigation and appearance are available in the menu.",
            snapshot.completed_count
        )
    };
    if row.available_width() >= search_width + block_workspace_control_width(row, "Blocks") + 24.0 {
        row.label(egui::RichText::new("Blocks").strong().color(accent))
            .on_hover_text(&guidance);
    }
    if row.available_width() >= search_width {
        let search_tip = if snapshot.search_shortcut.is_empty() {
            "Search command text and captured output".to_owned()
        } else {
            format!(
                "Search command text and captured output · {}",
                snapshot.search_shortcut
            )
        };
        if block_workspace_control(row, focus, "Search", true, &search_tip).clicked() {
            action = Some(BlockWorkspaceAction::Command(Command::BlockSearchToggle));
        }
    }
    let fits = |ui: &egui::Ui, label: &str| {
        ui.available_width() >= block_workspace_control_width(ui, label) + 6.0
    };
    if selected {
        let valid = snapshot.active_record_id.is_some();
        if fits(row, "Review")
            && block_workspace_control(
                row,
                focus,
                "Review",
                valid,
                "Inspect selected command blocks without running anything",
            )
            .clicked()
        {
            action = Some(BlockWorkspaceAction::Review);
        }
        if inner.width() >= 480.0
            && fits(row, "Copy")
            && block_workspace_control(
                row,
                focus,
                "Copy",
                valid,
                "Copy selected commands and output as plain text",
            )
            .clicked()
        {
            action = Some(BlockWorkspaceAction::Target(Target::CopyBlocks));
        }
        let bookmark_label = if inner.width() >= 540.0 {
            if snapshot.bookmarked {
                "★ Saved"
            } else {
                "☆ Save"
            }
        } else if snapshot.bookmarked {
            "★"
        } else {
            "☆"
        };
        let bookmark_tip = if snapshot.bookmarked {
            "Remove bookmark from active block (Ctrl+Shift+B)"
        } else {
            "Bookmark active block (Ctrl+Shift+B)"
        };
        if fits(row, bookmark_label) {
            let bookmark_response = if snapshot.bookmarked && valid {
                let amber = egui::Color32::from_rgb(245, 194, 108);
                let btn =
                    egui::Button::new(egui::RichText::new(bookmark_label).strong().color(amber))
                        .truncate()
                        .fill(amber.gamma_multiply(0.16))
                        .stroke(egui::Stroke::new(1.0, amber.gamma_multiply(0.55)))
                        .min_size(egui::vec2(0.0, BLOCK_WORKSPACE_ROW_HEIGHT));
                let response = row
                    .push_id("block-workspace-bookmark", |ui| ui.add_enabled(true, btn))
                    .inner;
                row.ctx().accesskit_node_builder(response.id, |node| {
                    node.set_label("Remove bookmark");
                });
                focus.controls.push(response.id);
                if response.enabled() {
                    focus.control_rects.push(response.rect);
                }
                response.on_hover_text(bookmark_tip)
            } else {
                let response = row
                    .push_id("block-workspace-bookmark", |ui| {
                        let btn = egui::Button::new(bookmark_label)
                            .truncate()
                            .min_size(egui::vec2(0.0, BLOCK_WORKSPACE_ROW_HEIGHT));
                        ui.add_enabled(valid, btn)
                    })
                    .inner;
                row.ctx().accesskit_node_builder(response.id, |node| {
                    node.set_label(if snapshot.bookmarked {
                        "Remove bookmark"
                    } else {
                        "Bookmark block"
                    });
                });
                focus.controls.push(response.id);
                if response.enabled() {
                    focus.control_rects.push(response.rect);
                }
                response.on_hover_text(bookmark_tip)
            };
            if bookmark_response.clicked() {
                action = Some(BlockWorkspaceAction::Target(Target::ToggleBookmark));
            }
        }
        if inner.width() >= 650.0
            && fits(row, "Deselect")
            && block_workspace_control(
                row,
                focus,
                "Deselect",
                true,
                "Clear block selection and return keyboard control to the terminal (Esc)",
            )
            .clicked()
        {
            action = Some(BlockWorkspaceAction::Deselect);
        }
    } else if inner.width() >= 650.0 && snapshot.completed_count > 0 {
        for (label, command, tip) in [
            (
                "Previous",
                Command::BlockSelectPrev,
                "Select an older completed block",
            ),
            (
                "Next",
                Command::BlockSelectNext,
                "Select a newer completed block",
            ),
        ] {
            if fits(row, label) && block_workspace_control(row, focus, label, true, tip).clicked() {
                action = Some(BlockWorkspaceAction::Command(command));
            }
        }
    }
    if snapshot.in_history || selected {
        let live_label = if inner.width() >= 480.0 {
            if snapshot.unseen_completed > 0 {
                format!("↓ Go live · {} new", snapshot.unseen_completed)
            } else {
                "↓ Go live".to_owned()
            }
        } else if snapshot.unseen_completed > 0 {
            format!("↓ {} new", snapshot.unseen_completed)
        } else {
            "↓ Live".to_owned()
        };
        let live_tip = if snapshot.unseen_completed > 0 {
            format!(
                "Jump to the newest output ({} new completions) and clear block selection. No command is run.",
                snapshot.unseen_completed
            )
        } else {
            "Return to the newest output and clear block selection (Esc). No command is run."
                .to_owned()
        };
        if fits(row, &live_label) {
            let live_response = if snapshot.unseen_completed > 0 {
                let btn = egui::Button::new(
                    egui::RichText::new(&live_label)
                        .strong()
                        .color(crate::glass_shell::rgba(crate::glass_shell::token::TEXT)),
                )
                .truncate()
                .fill(crate::glass_shell::rgba(crate::glass_shell::MODE_SELECTED))
                .stroke(egui::Stroke::new(
                    1.0,
                    crate::glass_shell::rgba(crate::glass_shell::token::ACCENT_TOP),
                ))
                .min_size(egui::vec2(0.0, BLOCK_WORKSPACE_ROW_HEIGHT));
                let response = row.push_id("Go live", |ui| ui.add_enabled(true, btn)).inner;
                // Keep the action discoverable by its stable name while the
                // visible badge and its spoken description track new output.
                row.ctx().accesskit_node_builder(response.id, |node| {
                    node.set_label("Go live");
                    node.set_description(format!("{} new", snapshot.unseen_completed));
                });
                focus.controls.push(response.id);
                if response.enabled() {
                    focus.control_rects.push(response.rect);
                }
                response.on_hover_text(&live_tip)
            } else {
                let btn = egui::Button::new(egui::RichText::new(&live_label).color(accent))
                    .truncate()
                    .fill(accent.gamma_multiply(0.12))
                    .stroke(egui::Stroke::new(1.0, accent.gamma_multiply(0.45)))
                    .min_size(egui::vec2(0.0, BLOCK_WORKSPACE_ROW_HEIGHT));
                let response = row.push_id("Go live", |ui| ui.add_enabled(true, btn)).inner;
                row.ctx().accesskit_node_builder(response.id, |node| {
                    node.set_label("Go live");
                });
                focus.controls.push(response.id);
                if response.enabled() {
                    focus.control_rects.push(response.rect);
                }
                response.on_hover_text(&live_tip)
            };
            if live_response.clicked() {
                action = Some(BlockWorkspaceAction::Live);
            }
        }
    }
    let status = if snapshot.alternate_screen {
        "Full-screen app · Block tools paused".to_owned()
    } else if selected {
        if snapshot.active_record_id.is_none() {
            format!("{} selected · No longer retained", snapshot.selected_count)
        } else {
            format!("{} selected · {}", snapshot.selected_count, snapshot.status)
        }
    } else if snapshot.unseen_completed > 0 {
        format!(
            "{} new completions · Browsing history",
            snapshot.unseen_completed
        )
    } else if snapshot.in_history {
        "Browsing history".to_owned()
    } else if snapshot.read_only {
        "Retained session".to_owned()
    } else if !snapshot.has_prompt_marks {
        "Waiting for shell integration".to_owned()
    } else if !snapshot.status.is_empty() {
        snapshot.status.clone()
    } else if snapshot.completed_count == 0 {
        "Live · 0 commands".to_owned()
    } else if snapshot.prompt_ready {
        "Prompt ready".to_owned()
    } else {
        "Live terminal".to_owned()
    };
    if let Some((_, sequence, command)) = snapshot
        .pinned_command
        .as_ref()
        .filter(|_| !selected && !snapshot.alternate_screen && row.available_width() >= 88.0)
    {
        let tip = format!("Jump to command start\n{command}\n{status}");
        let label = if snapshot.unseen_completed > 0 {
            format!("{} new · ↑ {command}", snapshot.unseen_completed)
        } else {
            format!("↑ {command}")
        };
        if row
            .push_id(("pinned-command", sequence), |row| {
                block_workspace_control(row, focus, &label, true, &tip).clicked()
            })
            .inner
        {
            action = Some(BlockWorkspaceAction::JumpToPinned);
        }
    } else if row.available_width() > 24.0 {
        let tone = block_workspace_status_tone(snapshot);
        let dot_color = block_workspace_status_dot_color(tone, accent);
        let color = if snapshot.failed && !snapshot.alternate_screen {
            row.visuals().error_fg_color
        } else if selected {
            accent
        } else {
            row.visuals().weak_text_color()
        };
        let detail = if selected {
            format!(
                "{status} · {} collapsed\n{}",
                snapshot.selected_collapsed_count, snapshot.command_preview
            )
        } else {
            format!("{status}\n{guidance}")
        };
        if row.available_width() > 38.0 {
            let (dot_rect, dot_resp) =
                row.allocate_exact_size(egui::vec2(8.0, inner.height()), egui::Sense::hover());
            let center = dot_rect.center();
            let halo = egui::Color32::from_rgba_unmultiplied(
                dot_color.r(),
                dot_color.g(),
                dot_color.b(),
                48,
            );
            row.painter().circle_filled(center, 4.5, halo);
            row.painter().circle_filled(center, 3.0, dot_color);
            dot_resp.on_hover_text(&detail);
        }
        row.add(egui::Label::new(egui::RichText::new(&status).color(color)).truncate())
            .on_hover_text(detail);
    }
    let menu_rect = egui::Rect::from_min_max(
        egui::pos2(inner.right() - menu_width, inner.top()),
        inner.max,
    );
    let mut menu_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("block-workspace-menu")
            .max_rect(menu_rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    menu_ui.set_clip_rect(rect.intersect(ui.clip_rect()));
    menu_ui.spacing_mut().interact_size.y = inner.height();
    let response = block_workspace_control(
        &mut menu_ui,
        focus,
        menu_label,
        true,
        if selected {
            "Selected block actions, navigation and session tools"
        } else {
            "Block navigation, bookmarks, session export and appearance"
        },
    );
    focus
        .popups
        .push(egui::Popup::default_response_id(&response));
    egui::Popup::menu(&response)
        .style(crate::theme::configure_popup_style)
        .show(|ui| {
            crate::theme::configure_popup_text(ui, font_size);
            if selected {
                block_workspace_selection_menu(ui, focus, keybindings, snapshot, &mut action);
                ui.separator();
                ui.menu_button("Session tools", |ui| {
                    block_workspace_overflow(ui, focus, keybindings, snapshot, &mut action);
                });
            } else {
                block_workspace_overflow(ui, focus, keybindings, snapshot, &mut action);
            }
        });
    action
}

#[allow(clippy::too_many_arguments)]
fn prepare_terminal_projection(
    renderer: &mut crate::ui::TerminalRenderer,
    session: &mut crate::session::Session,
    terminal: &mut crate::terminal::TerminalState,
    ctx: &egui::Context,
    content_rect: egui::Rect,
    interaction_enabled: bool,
    retained_selection_enabled: bool,
    focused: bool,
) -> crate::terminal::ProjectedViewport {
    let attached = session.shell.view_attached();
    let interaction_enabled = interaction_enabled && attached;
    let retained_selection_enabled = retained_selection_enabled && attached;
    let focused = focused && attached;
    let held = session.terminal_presentation.settle(terminal, ctx);
    let scope = terminal.inline_text_scope();
    let terminal_size = terminal.get_dimensions();
    let cell_size = egui::vec2(renderer.char_width, renderer.line_height);
    let dragging = terminal.inline_text_dragging();
    let matching_selection_surface = retained_selection_enabled
        && (held || dragging)
        && session
            .terminal_presentation
            .last_frame
            .as_ref()
            .is_some_and(|frame| {
                frame.inline_text_scope == scope
                    && (scope.is_some()
                        || frame.viewport.scroll_offset() > 0
                        || terminal.native_grapheme_frame_available(&frame.viewport))
                    && frame.terminal_size == terminal_size
                    && frame.pane_rect == content_rect
                    && frame.cell_size == cell_size
                    && frame.viewport.unavailable_reason().is_none()
                    && terminal.projection_unavailable().is_none()
            });
    if dragging
        && (!matching_selection_surface
            || !ctx.input(|input| {
                input.focused
                    && (input.pointer.primary_down()
                        || input.pointer.button_released(egui::PointerButton::Primary))
            }))
    {
        terminal.finish_inline_text_selection(false);
    }
    if let Some(frame) = &session.terminal_presentation.last_frame {
        if held || terminal.inline_drag_holds_frame() {
            renderer.set_retained_graphics(frame.graphics.clone());
            renderer.set_retained_projection_frame(
                terminal,
                frame.viewport.clone(),
                frame.canvas,
                matching_selection_surface,
            );
            return frame.viewport.clone();
        }
    }
    renderer.prepare_canvas_scrollbar(
        terminal,
        &session.projection_policy,
        &mut session.projection_view_state,
        &mut session.transcript_canvas,
        ctx,
        content_rect,
        interaction_enabled,
        focused,
    );
    let viewport = renderer.canvas_viewport(
        terminal,
        &session.projection_policy,
        &mut session.projection_view_state,
        &mut session.transcript_canvas,
        ctx,
    );
    renderer.set_projection_frame(terminal, viewport.clone(), &session.projection_policy);
    session.terminal_presentation.last_frame =
        viewport
            .is_available()
            .then(|| crate::session::PublishedTerminalFrame {
                graphics: renderer.published_kitty_graphics(terminal, &viewport),
                observer: crate::observer::Frame::capture(viewport.clone(), renderer, terminal),
                viewport: viewport.clone(),
                canvas: renderer.canvas_geometry,
                inline_text_scope: scope,
                terminal_size,
                pane_rect: content_rect,
                cell_size,
            });
    viewport
}

fn copy_retained_terminal_selection(
    renderer: &mut crate::ui::TerminalRenderer,
    terminal: &crate::terminal::TerminalState,
    clipboard: Option<&crate::clipboard::ClipboardManager>,
    frame_pointer_input_blocked: bool,
) {
    if renderer.take_retained_selection_release() && frame_pointer_input_blocked {
        if let (Some(clipboard), Some(text)) = (clipboard, terminal.copy_selection()) {
            if !text.is_empty() {
                let _ = clipboard.copy_primary(&text);
            }
        }
    }
}

fn prune_permanently_unavailable_collapses(
    policy: &mut crate::terminal::ProjectionPolicy,
    terminal: &crate::terminal::TerminalState,
    checked: &mut Option<(u64, u64)>,
) {
    let finished_revision = terminal.finished_output_revision();
    let source = (policy.revision(), finished_revision);
    if !collapse_availability_check_needed(*checked, policy.revision(), finished_revision) {
        return;
    }
    if policy.is_identity() {
        *checked = (finished_revision != 0).then_some(source);
        return;
    }
    let stale: smallvec::SmallVec<[u64; 4]> = policy
        .collapsed_zone_ids()
        .filter(|zone_id| terminal.finished_output_range(*zone_id).is_none())
        .collect();
    for zone_id in stale {
        policy.expand(zone_id);
    }
    let finished_revision = terminal.finished_output_revision();
    *checked = (finished_revision != 0).then_some((policy.revision(), finished_revision));
}

fn collapse_availability_check_needed(
    cached: Option<(u64, u64)>,
    policy_revision: u64,
    finished_revision: u64,
) -> bool {
    finished_revision == 0 || cached != Some((policy_revision, finished_revision))
}

/// Only an explicit Type action can return text to the paste path. Release
/// the terminal lock before calling this, including for clipboard transfers.
fn route_replacement(
    panel: &mut search_replace_panel::SearchReplacePanel,
    action: search_replace_panel::SearchReplaceAction,
    selection: Option<&str>,
    copy: impl FnOnce(&str) -> Option<anyhow::Result<()>>,
) -> Option<String> {
    use search_replace_panel::SearchReplaceAction;
    let Some(text) = selection else {
        panel.selection_missing();
        return None;
    };
    match action {
        SearchReplaceAction::Preview => panel.preview(text),
        SearchReplaceAction::TypeIntoTerminal => return panel.apply(text),
        SearchReplaceAction::ReplaceToClipboard => {
            let output = panel.apply(text)?;
            match copy(&output) {
                Some(Ok(())) => panel.status.insert_str(0, "Copied · "),
                Some(Err(error)) => {
                    log::warn!("Replacement copy failed: {error}");
                    panel.status = "Copy failed. Check the system clipboard and try again.".into();
                }
                None => panel.status = "Clipboard is unavailable".into(),
            }
        }
    }
    None
}

// A retryable write always retains the pending payload, both on initial
// delivery and when a confirmation is retried.
fn replacement_write_error_status(error: &crate::PasteWriteError) -> String {
    if error.is_retryable() {
        "Awaiting paste confirmation".into()
    } else {
        format!("Terminal paste failed: {error}")
    }
}

fn report_replacement_paste(
    panel: &mut search_replace_panel::SearchReplacePanel,
    origin: crate::PasteOrigin,
    delivery: Option<&Result<bool, crate::PasteWriteError>>,
) {
    if origin != crate::PasteOrigin::SelectionReplacement || !panel.is_open {
        return;
    }
    panel.status = match delivery {
        None => "Paste canceled".into(),
        Some(Ok(true)) => "Typed into terminal".into(),
        Some(Ok(false)) => "Nothing to type".into(),
        Some(Err(error)) => replacement_write_error_status(error),
    };
}

fn paste_confirmation_decision(
    armed: bool,
    requested: Option<bool>,
    modal_should_close: bool,
    events: &[egui::Event],
) -> Option<bool> {
    if !armed {
        return None;
    }
    requested
        .or_else(|| modal_should_close.then_some(false))
        .or_else(|| {
            events
                .iter()
                .any(|event| {
                    matches!(
                        event,
                        egui::Event::Key {
                            key: egui::Key::Enter,
                            pressed: true,
                            repeat: false,
                            ..
                        }
                    )
                })
                .then_some(true)
        })
}

fn agent_input_route_is_clean(direct_input_blocked: bool, pending_input: bool) -> bool {
    !direct_input_blocked && !pending_input
}

fn terminal_frame_interaction_enabled(
    terminal_input_blocked: bool,
    frame_pointer_input_blocked: bool,
) -> bool {
    !terminal_input_blocked && !frame_pointer_input_blocked
}

pub(super) fn workspace_primary_press(input: &egui::InputState) -> Option<egui::Pos2> {
    if !input.pointer.button_down(egui::PointerButton::Primary) {
        return None;
    }
    input.events.iter().rev().find_map(|event| match event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            ..
        } => Some(*pos),
        _ => None,
    })
}

fn block_search_record_is_bookmarked(
    record_id: &str,
    live_record_sequences: &std::collections::HashMap<String, u64>,
    bookmarked_sequences: &std::collections::HashSet<u64>,
) -> bool {
    live_record_sequences
        .get(record_id)
        .is_some_and(|sequence| bookmarked_sequences.contains(sequence))
}

fn block_search_bookmarks_have_indexed_text(
    cache: &[crate::block_mode::CachedBlockSearchRecord],
    live_record_sequences: &std::collections::HashMap<String, u64>,
    bookmarked_sequences: &std::collections::HashSet<u64>,
    scope: crate::block_mode::BlockSearchScope,
) -> bool {
    cache.iter().any(|record| {
        live_record_sequences
            .get(&record.record_id)
            .is_some_and(|sequence| bookmarked_sequences.contains(sequence))
            && super::commands::metadata_browse_display(record, scope).is_some()
    })
}

fn block_search_bookmark_accessible_label(
    hit: &crate::block_mode::BlockSearchHit,
    index: usize,
    hit_count: usize,
    bookmarked: bool,
) -> String {
    let action = if bookmarked {
        "Remove bookmark from"
    } else {
        "Bookmark"
    };
    let context = if hit.is_output_line {
        let owner = if hit.command_preview.is_empty() {
            "a commandless block"
        } else {
            hit.command_preview.as_str()
        };
        hit.line_no.map_or_else(
            || format!("output for {owner}"),
            |line_no| format!("output line {line_no} for {owner}"),
        )
    } else {
        format!("command {}", hit.line_text)
    };
    format!(
        "{action} result {} of {hit_count}; {context}",
        index.saturating_add(1).min(hit_count)
    )
}

/// Paint the compact star while registering one authoritative semantic button
/// node. Using `interact` directly avoids the otherwise duplicated AccessKit
/// click event from a glyph-labelled `Button` followed by a second semantic
/// override.
fn block_search_bookmark_button(
    ui: &mut egui::Ui,
    id: egui::Id,
    rect: egui::Rect,
    bookmarked: bool,
    accessible_label: &str,
) -> egui::Response {
    let response = ui.interact(rect, id, egui::Sense::click());
    let visuals = ui.style().interact_selectable(&response, bookmarked);
    let star_color = if bookmarked {
        egui::Color32::from_rgb(245, 194, 108)
    } else {
        visuals.text_color()
    };
    if bookmarked && response.hovered() {
        ui.painter()
            .rect_filled(rect, 3.0, star_color.gamma_multiply(0.16));
    }
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        if bookmarked { "★" } else { "☆" },
        egui::TextStyle::Button.resolve(ui.style()),
        star_color,
    );
    if response.has_focus() {
        ui.painter()
            .rect_stroke(rect, 2.0, visuals.fg_stroke, egui::StrokeKind::Inside);
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Button,
            ui.is_enabled(),
            bookmarked,
            accessible_label,
        )
    });
    response
}

// Call only inside the result-content child Ui. Selectable Label widgets claim
// primary pointer presses over text, preventing the encompassing result Button
// from receiving them. The parent row and separate bookmark remain interactive.
fn block_search_result_display_labels(ui: &mut egui::Ui) {
    ui.style_mut().interaction.selectable_labels = false;
}

fn block_search_bookmark_owns_selection(response: &egui::Response) -> bool {
    response.has_focus()
        || (response.clicked() && !response.clicked_by(egui::PointerButton::Primary))
}

/// Result Enter/Shift+Enter is owned by the app input prepass. `Response::clicked`
/// also reports egui's keyboard fake click for a focused button, so accepting it
/// here would reveal twice (and Shift+Enter would close on the second reveal).
/// Render owns genuine primary-pointer activation, standard focused-button
/// Space, and a targeted AccessKit Click action; all still flow through the
/// stable hit revalidation path.
fn block_search_result_render_activation(response: &egui::Response) -> bool {
    response.clicked_by(egui::PointerButton::Primary)
        || (response.clicked()
            && response.ctx.input(|input| {
                input.key_pressed(egui::Key::Space)
                    || input
                        .has_accesskit_action_request(response.id, egui::accesskit::Action::Click)
            }))
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct BlockSearchRowWidgetIdentity<'a> {
    session_id: &'a str,
    record_version: crate::block_search::BlockSearchRecordVersion,
    record_id: &'a str,
    line_no: Option<usize>,
    is_output_line: bool,
}

fn block_search_row_widget_identity<'a>(
    session_id: &'a str,
    record_version: crate::block_search::BlockSearchRecordVersion,
    hit: &'a crate::block_mode::BlockSearchHit,
) -> BlockSearchRowWidgetIdentity<'a> {
    BlockSearchRowWidgetIdentity {
        session_id,
        record_version,
        record_id: &hit.record_id,
        line_no: hit.line_no,
        is_output_line: hit.is_output_line,
    }
}

pub(crate) struct BackloggedFrame {
    started: std::time::Instant,
    uninterrupted: bool,
    fast_primary: bool,
}

impl BackloggedFrame {
    pub(crate) fn after_poll(
        started: std::time::Instant,
        progress: &crate::shell::OutputProgress,
        budget: usize,
        parse_time: std::time::Duration,
        uninterrupted: bool,
        primary_batch: bool,
    ) -> Option<Self> {
        let fast_primary = primary_batch
            && budget >= MIN_ADAPTIVE_SAMPLE_BYTES
            && !parse_time.is_zero()
            && parse_time <= TARGET_PARSE_TIME;
        (progress.has_more
            && progress.bytes_applied == budget
            && !progress.parked
            && progress.notice.is_none()
            && (uninterrupted || fast_primary))
            .then_some(Self {
                started,
                uninterrupted,
                fast_primary,
            })
    }

    pub(crate) fn budget(
        self,
        nominal: usize,
        now: std::time::Instant,
        uninterrupted: bool,
        primary_batch: bool,
    ) -> usize {
        let interval = now.saturating_duration_since(self.started);
        let burst = burst_frame_budget(nominal, Some(interval));
        if uninterrupted && self.uninterrupted {
            burst
        } else if !uninterrupted && primary_batch && self.fast_primary {
            // The key is already on its way. At most one extra slice can
            // share its paint, and only after a cheap full primary poll.
            burst.min(nominal.saturating_mul(2))
        } else {
            nominal
        }
    }
}

/// Keep the 4 ms parser estimate separate so the extra bytes never
/// compound into later frames or follow an idle terminal into its next command.
/// This changes one poll's byte allowance, never the reader or reply queues.
pub(crate) fn burst_frame_budget(
    nominal: usize,
    backlogged_interval: Option<std::time::Duration>,
) -> usize {
    let nominal = nominal.clamp(MIN_FRAME_BUDGET, MAX_FRAME_BUDGET);
    let Some(interval) =
        backlogged_interval.filter(|d| *d <= std::time::Duration::from_millis(250))
    else {
        return nominal;
    };
    // Target half an observed frame, capped at three ordinary parser slices.
    let target = (interval / 2).clamp(TARGET_PARSE_TIME, TARGET_PARSE_TIME * 3);
    (nominal * target.as_micros() as usize / TARGET_PARSE_TIME.as_micros() as usize)
        .min(MAX_FRAME_BUDGET)
}

/// Adjust the next PTY parsing budget from measured parser work, not from the
/// interval between UI frames. The latter includes time spent completely idle
/// and used to collapse the budget after a cursor-blink repaint.
///
/// Samples are accepted only while output is backlogged. A short final chunk
/// is dominated by fixed per-frame work and does not describe parser
/// throughput. Each update is smoothed and rate-limited so one unusually
/// expensive escape sequence cannot make the controller oscillate.
pub(crate) fn adapt_frame_budget(
    current: usize,
    processed_bytes: usize,
    parse_time: std::time::Duration,
    output_backlogged: bool,
) -> usize {
    let current = current.clamp(MIN_FRAME_BUDGET, MAX_FRAME_BUDGET);
    if !output_backlogged || processed_bytes < MIN_ADAPTIVE_SAMPLE_BYTES || parse_time.is_zero() {
        return current;
    }

    let estimated = (processed_bytes as u128)
        .saturating_mul(TARGET_PARSE_TIME.as_nanos())
        .checked_div(parse_time.as_nanos())
        .unwrap_or(MAX_FRAME_BUDGET as u128)
        .min(usize::MAX as u128) as usize;
    let desired = estimated.clamp(MIN_FRAME_BUDGET, MAX_FRAME_BUDGET);

    // Limit one observation to ±25%, then move one quarter of the way toward
    // it. This behaves as a small EWMA without storing a second floating-point
    // state value in TerminalApp.
    let lower = current.saturating_mul(3) / 4;
    let upper = current.saturating_mul(5) / 4;
    let limited = desired.clamp(lower, upper);
    ((current.saturating_mul(3) + limited) / 4).clamp(MIN_FRAME_BUDGET, MAX_FRAME_BUDGET)
}

impl TerminalApp {
    /// Keep exactly one renderer per pane while split mode is active. This
    /// removes the old four-pane ceiling and also releases texture caches when
    /// panes are closed. Zoom keeps the underlying split renderers warm.
    fn ensure_pane_renderer_capacity(&mut self, ctx: &egui::Context) {
        let pane_count = self.layout().panes.len();
        let required = if pane_count > 1 { pane_count } else { 0 };
        self.pane_renderers.truncate(required);
        while self.pane_renderers.len() < required {
            let mut renderer = crate::ui::TerminalRenderer::new(
                self.renderer.font_size,
                self.renderer.padding,
                self.renderer.line_spacing,
                self.renderer.scrollbar_visibility.clone(),
                self.renderer.theme.clone(),
            );
            renderer.opacity = self.renderer.opacity;
            renderer.font_ligatures = self.renderer.font_ligatures;
            renderer.click_moves_cursor = self.renderer.click_moves_cursor;
            renderer.select_presentation(self.config.effective_terminal_mode());
            renderer.block_compact = self.renderer.block_compact;
            renderer.gpu_rendering = self.renderer.gpu_rendering;
            renderer.wgpu_render_state = self.renderer.wgpu_render_state.clone();
            renderer.set_window_stream_audio(self.stream_audio.clone());
            renderer.sync_font_metrics(ctx);
            self.pane_renderers.push(renderer);
        }
    }

    /// Assemble one pane's header line.
    ///
    /// The working directory and the foreground command are read from `/proc`,
    /// so the result goes through a per-session cache that refreshes a few
    /// times a second instead of on every frame.
    pub(super) fn pane_status(
        &mut self,
        session_idx: usize,
        now: std::time::Instant,
    ) -> crate::pane_header::PaneStatus {
        // This feeds both split headers and the optional bottom bar. Bypass
        // the cache too: the tab may have been made private this very frame.
        if self.tabs.flags(self.tabs.active_index()).private_title {
            return crate::pane_header::PaneStatus::private();
        }
        let Some(session) = self.session_manager.sessions().get(session_idx) else {
            return crate::pane_header::PaneStatus::default();
        };
        let session_id = session.metadata.session_id.clone();
        let custom_name = session
            .metadata
            .custom_name
            .clone()
            .filter(|name| !name.is_empty());
        let fallback_name = session.metadata.name.clone();
        let shell_pid = session.get_shell_pid();
        // OSC 7 outranks /proc: under ssh or tmux the local shell's own cwd
        // does not describe where the user actually is.
        let (reported_cwd, reported_command) = {
            let terminal = session.terminal.lock();
            (
                terminal.current_working_dir.clone(),
                terminal.running_command().map(str::to_string),
            )
        };

        let git_strip_cache = &mut self.git_strip_cache;
        // The pane headers and the bottom bar share one probe; skipping it
        // entirely needs both consumers switched off.
        let probe_git = self.config.show_repo_strip || self.config.bottom_bar;
        self.pane_status_cache
            .get(&session_id, now, || {
                let raw_cwd = reported_cwd.or_else(|| jterm_core::process::process_cwd(shell_pid));
                // The git probe rides the same sub-second cadence as the /proc
                // reads, and its own cache only runs git when the session is
                // new, changed directory, or finished a command.
                let git = probe_git
                    .then(|| {
                        git_strip_cache.meta(&session_id, raw_cwd.as_deref(), |cwd| {
                            jterm_core::git_meta::read(std::path::Path::new(cwd))
                        })
                    })
                    .flatten();
                let cwd = raw_cwd.map(|cwd| crate::pane_header::abbreviate_home(&cwd));
                let title = custom_name
                    .or_else(|| cwd.as_deref().map(crate::pane_header::path_leaf))
                    .unwrap_or(fallback_name);
                // Shells without OSC 133 integration report no command; the
                // PTY's foreground process group still names one.
                let running_command = reported_command
                    .or_else(|| crate::session_manager::get_foreground_command(shell_pid))
                    .map(|command| crate::review_text::visible_bounded(&command, 512));
                crate::pane_header::PaneStatus {
                    title,
                    cwd,
                    running_command,
                    git,
                }
            })
            .clone()
    }

    /// Draw the family-wide bottom status bar across the full window width.
    ///
    /// Declared before the sidebar (like the top bar) so egui hands it the
    /// entire bottom edge; the CentralPanel then re-grids the terminal from
    /// whatever height remains. Content is composed by
    /// `jterm_core::bottom_bar` from the focused session's state, so the bar
    /// reads the same in every jterm.
    pub(crate) fn render_bottom_bar(&mut self, root_ui: &mut egui::Ui) {
        if !self.config.bottom_bar {
            return;
        }
        let active_idx = self.session_manager.active_index();
        let status = self.pane_status(active_idx, std::time::Instant::now());

        // The last *complete* record carries the exit/duration to show. Only
        // a tail record past its C mark counts as running: a Prompt/Editing
        // record is merely the shell waiting at an idle prompt, and treating
        // it as running would pin an ellipsis to the bar forever.
        let (cols, rows, last_exit, last_duration_ms, tail_running) =
            match self.session_manager.sessions().get(active_idx) {
                Some(session) => {
                    let terminal = session.terminal.lock();
                    let records = terminal.command_records();
                    let last = records.iter().rev().find(|record| record.complete);
                    (
                        terminal.vt.screen.grid.row_len() as u16,
                        terminal.vt.screen.grid.rows() as u16,
                        last.and_then(|record| record.exit_code),
                        last.and_then(|record| record.duration_ms),
                        records.back().is_some_and(|record| {
                            record.state == crate::terminal::CommandState::Running
                        }),
                    )
                }
                None => (0, 0, None, None, false),
            };

        let snapshot = jterm_core::bottom_bar::Snapshot {
            // PaneStatus.cwd is already `~`-abbreviated, so compose needs no
            // home directory to collapse it again.
            cwd: status.cwd.as_deref().map(std::path::Path::new),
            home: None,
            git: status.git.as_ref(),
            running: status.running_command.is_some() || tail_running,
            last_exit,
            last_duration_ms,
            cols,
            rows,
            tab_index: self.tabs.active_index(),
            tab_count: self.tabs.len(),
        };
        let content = jterm_core::bottom_bar::compose(&snapshot);

        let clicked = egui::Panel::bottom("bottom_bar")
            .exact_size(jterm_core::bottom_bar::BAR_HEIGHT)
            .frame(egui::Frame::NONE)
            .show_separator_line(false)
            .show(root_ui, |ui| {
                crate::bottom_bar::draw(ui, &self.current_theme, &content)
            })
            .inner;
        if clicked == Some(jterm_core::bottom_bar::SegmentKind::Cwd) {
            self.request_files_at_session_cwd(active_idx, root_ui.ctx());
        }
    }

    fn request_files_at_session_cwd(&mut self, session_idx: usize, ctx: &egui::Context) {
        let Some(session) = self.session_manager.sessions().get(session_idx) else {
            return;
        };
        self.reference_inspector.pending = Some(
            super::state::ReferenceInspectorRequest::RevealPaneDirectory(
                session.metadata.session_id.clone(),
            ),
        );
        ctx.request_repaint();
    }

    pub(crate) fn reveal_files_at_session_cwd(&mut self, session_id: &str, ctx: &egui::Context) {
        let Some(session) = self
            .session_manager
            .index_of(session_id)
            .and_then(|index| self.session_manager.sessions().get(index))
        else {
            return;
        };
        let reported = session
            .terminal
            .lock()
            .current_working_dir
            .clone()
            .or_else(|| jterm_core::process::process_cwd(session.get_shell_pid()));
        let Some(path) = crate::bottom_bar::local_files_path(reported.as_deref()) else {
            self.set_status("Working directory is not an absolute local path");
            return;
        };
        self.reveal_files_at_local_directory(path);
        self.reference_inspector.selected_tab = super::state::ReferenceInspectorTab::Files;
        self.reference_open_inspector(ctx);
    }

    pub(crate) fn reveal_files_at_local_directory(&mut self, path: std::path::PathBuf) {
        self.sidebar.note_files_user_intent();
        self.sidebar.visible = true;
        self.sidebar.view = crate::sidebar::SidebarView::Files;
        self.sidebar.set_follow_local_cwd(true);
        if let Some(error) = self
            .sidebar
            .set_location(crate::remote_fs::FsLocation::Local)
        {
            self.set_status_for(
                format!("Files location switch failed: {error}"),
                std::time::Duration::from_secs(5),
            );
            return;
        }
        if let Some(error) = self.sidebar.follow_to_dir(path) {
            self.set_status_for(
                format!("Files directory switch failed: {error}"),
                std::time::Duration::from_secs(5),
            );
        }
    }

    /// Draw the per-pane headers and handle clicks and drags.
    ///
    /// Pressing a header focuses its pane through the ordinary click-to-focus
    /// path. Clicking reveals its directory in Files. Dragging it onto another
    /// pane swaps the sessions while preserving the split geometry.
    fn render_pane_headers(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        panes: &[layout::Pane],
        pane_chrome: &[(Option<egui::Rect>, egui::Rect)],
        interaction_enabled: bool,
    ) {
        // Keep the status cache from growing with a long-lived window's tab churn.
        let live_session_ids: std::collections::HashSet<String> = self
            .session_manager
            .sessions()
            .iter()
            .map(|session| session.metadata.session_id.clone())
            .collect();
        self.pane_status_cache.retain_sessions(&live_session_ids);
        self.git_strip_cache.retain_sessions(&live_session_ids);

        if !interaction_enabled {
            self.pane_drag = None;
        }

        let now = std::time::Instant::now();
        let mut statuses: Vec<crate::pane_header::PaneStatus> = panes
            .iter()
            .map(|pane| self.pane_status(pane.session_idx, now))
            .collect();
        // The status may carry git metadata probed for the bottom bar; the
        // headers' repo strip stays gated by its own toggle.
        if !self.config.show_repo_strip {
            for status in &mut statuses {
                status.git = None;
            }
        }

        let handles: Vec<(usize, egui::Response)> = panes
            .iter()
            .enumerate()
            .filter_map(|(pane_idx, pane)| {
                let header_rect = pane_chrome[pane_idx].0?;
                let session = self.session_manager.sessions().get(pane.session_idx)?;
                let response = ui
                    .interact(
                        header_rect,
                        ui.id()
                            .with(("pane-header", session.metadata.session_id.as_str())),
                        egui::Sense::click_and_drag(),
                    )
                    .on_hover_text("Click to show this directory in Files · drag to rearrange");
                Some((pane.session_idx, response))
            })
            .collect();

        let pointer_pos = ctx.input(|input| {
            super::tabs::workspace_drag_pointer_pos(
                input.pointer.interact_pos(),
                input.pointer.hover_pos(),
            )
        });

        let primary = egui::PointerButton::Primary;
        if interaction_enabled {
            if self.pane_drag.is_none() && self.dragging_tab_session_id.is_none() {
                // Capture the press before egui recognizes motion. A single
                // large pointer move can already be over the target pane.
                self.pane_drag = ui.input(workspace_primary_press).and_then(|origin| {
                    let (session_idx, _) = handles.iter().find(|(_, response)| {
                        response.interact_rect.contains(origin)
                            && response.is_pointer_button_down_on()
                    })?;
                    let session = self.session_manager.sessions().get(*session_idx)?;
                    Some(super::state::PaneDrag {
                        session_id: session.metadata.session_id.clone(),
                        origin,
                        active: false,
                    })
                });
            }
            if let (Some(drag), Some(pos)) = (self.pane_drag.as_mut(), pointer_pos) {
                if !drag.active
                    && (pos - drag.origin).length() > crate::pane_header::PANE_DRAG_THRESHOLD
                {
                    drag.active = true;
                }
            }
        }

        let drag_source = self
            .pane_drag
            .as_ref()
            .filter(|drag| drag.active)
            .and_then(|drag| self.session_manager.index_of(&drag.session_id))
            .filter(|session_idx| panes.iter().any(|pane| pane.session_idx == *session_idx));
        let drop_target = drag_source.and_then(|source| {
            pointer_pos
                .and_then(|pos| self.layout().session_at(pos))
                .filter(|target| *target != source)
        });
        let tab_bar_drop_target = drag_source.filter(|source| {
            self.tabs
                .tab_of_session(*source)
                .is_some_and(|tab_idx| self.tabs.sessions_in(tab_idx).len() > 1)
                && pointer_pos.is_some_and(|pos| {
                    self.tab_bar_drop_rects
                        .iter()
                        .any(|rect| rect.contains(pos))
                })
        });

        if drag_source.is_some() {
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        }

        let painter = ui.painter();
        let accent = crate::theme::Theme::rgb_to_color32(self.current_theme.tabbar.active_border);
        for (pane_idx, pane) in panes.iter().enumerate() {
            let is_target = drop_target == Some(pane.session_idx);
            if is_target {
                // Tint the whole pane, not just its strip: the strip is only a
                // few pixels tall and the pointer is usually far from it.
                painter.rect_filled(
                    pane.rect,
                    egui::CornerRadius::ZERO,
                    accent.gamma_multiply(0.15),
                );
                painter.rect_stroke(
                    pane.rect.shrink(1.0),
                    egui::CornerRadius::ZERO,
                    egui::Stroke::new(2.0, accent),
                    egui::StrokeKind::Inside,
                );
            }
            let Some(header_rect) = pane_chrome[pane_idx].0 else {
                continue;
            };
            crate::pane_header::draw_pane_header(
                painter,
                header_rect,
                &self.current_theme,
                crate::pane_header::PaneHeaderVisual {
                    index: pane_idx + 1,
                    status: &statuses[pane_idx],
                    focused: pane.focused,
                    drag_source: drag_source == Some(pane.session_idx),
                    drop_target: is_target,
                },
                self.config.font_size,
            );
        }

        // Resolve the gesture only after painting, so the swap's new geometry
        // is drawn by the next frame rather than half-applied to this one.
        if interaction_enabled && ctx.input(|input| input.pointer.button_released(primary)) {
            let pane_drag = self.pane_drag.take();
            if let Some(source) = tab_bar_drop_target {
                if self.tabs.promote_split_pane_to_tab(source) {
                    self.renaming_tab = None;
                    self.sync_active_session_to_focused_pane();
                    self.force_resize_session = true;
                    self.schedule_session_save();
                    self.set_status("Moved pane to a new tab");
                    ctx.request_repaint();
                }
            } else if let (Some(source), Some(target)) = (drag_source, drop_target) {
                if self.layout_mut().swap_sessions(source, target) {
                    self.sync_active_session_to_focused_pane();
                    self.schedule_session_save();
                    self.set_status("Swapped panes");
                    ctx.request_repaint();
                }
            } else if self.dragging_tab_session_id.is_none()
                && pane_drag.as_ref().is_none_or(|drag| !drag.active)
            {
                // Ordinary clicks may press and release in one frame. A slow,
                // stationary release can instead be reported as a stopped drag.
                let press_source = pane_drag
                    .as_ref()
                    .and_then(|drag| self.session_manager.index_of(&drag.session_id));
                if let Some((session_idx, _)) = handles.iter().find(|(index, response)| {
                    response.clicked_by(primary)
                        || (press_source == Some(*index) && response.drag_stopped_by(primary))
                }) {
                    self.request_files_at_session_cwd(*session_idx, ctx);
                }
            }
        }
    }

    /// Paint and consume the tab-to-pane half of workspace drag/drop. The
    /// source is re-resolved from its stable session ID on every frame; target
    /// indices come from the current active layout, so background session exits
    /// cannot redirect a drop to a different PTY.
    fn render_tab_to_pane_drop_zones(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pane_targets: &[(usize, egui::Rect)],
        interaction_enabled: bool,
    ) {
        if self.dragging_tab_session_id.is_none() {
            return;
        }

        let released =
            ctx.input(|input| input.pointer.button_released(egui::PointerButton::Primary));
        let active = interaction_enabled && self.tab_drag_is_active(ctx);
        let source = active
            .then(|| self.resolved_dragging_tab())
            .flatten()
            .filter(|(source_tab_idx, source_session_idx)| {
                self.tabs.sessions_in(*source_tab_idx) == vec![*source_session_idx]
                    && *source_tab_idx != self.tabs.active_index()
            });
        let pointer_pos = ctx.input(|input| {
            super::tabs::workspace_drag_pointer_pos(
                input.pointer.interact_pos(),
                input.pointer.hover_pos(),
            )
        });
        let hovered_target = source.and_then(|_| {
            pointer_pos.and_then(|pos| {
                pane_targets
                    .iter()
                    .find(|(_, rect)| rect.contains(pos))
                    .copied()
            })
        });
        let minimum_pane_size = self.renderer.minimum_split_pane_size();
        let selected_drop = hovered_target.and_then(|(target_session_idx, target_rect)| {
            let direction = pointer_pos.and_then(|pos| layout::pane_drop_zone(target_rect, pos))?;
            self.layout()
                .can_split_session_pane(
                    target_session_idx,
                    direction.horizontal(),
                    minimum_pane_size,
                )
                .then_some((target_session_idx, direction))
        });

        if let Some((target_session_idx, target_rect)) = hovered_target {
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            let accent =
                crate::theme::Theme::rgb_to_color32(self.current_theme.tabbar.active_border);
            let painter = ui.painter();
            for (direction, arrow) in [
                (layout::PaneDropDirection::Left, "←"),
                (layout::PaneDropDirection::Right, "→"),
                (layout::PaneDropDirection::Top, "↑"),
                (layout::PaneDropDirection::Bottom, "↓"),
            ] {
                let valid = self.layout().can_split_session_pane(
                    target_session_idx,
                    direction.horizontal(),
                    minimum_pane_size,
                );
                let Some(zone) = layout::pane_drop_zone_rect(target_rect, direction) else {
                    continue;
                };
                let selected = selected_drop == Some((target_session_idx, direction));
                painter.rect_filled(
                    zone.shrink(2.0),
                    egui::CornerRadius::same(4),
                    accent.gamma_multiply(if selected {
                        0.32
                    } else if valid {
                        0.10
                    } else {
                        0.03
                    }),
                );
                painter.rect_stroke(
                    zone.shrink(2.0),
                    egui::CornerRadius::same(4),
                    egui::Stroke::new(
                        if selected { 2.0 } else { 1.0 },
                        accent.gamma_multiply(if valid { 0.9 } else { 0.25 }),
                    ),
                    egui::StrokeKind::Inside,
                );
                painter.text(
                    zone.center(),
                    egui::Align2::CENTER_CENTER,
                    arrow,
                    egui::FontId::proportional(18.0),
                    accent.gamma_multiply(if valid { 1.0 } else { 0.3 }),
                );
            }
            ctx.request_repaint();
        }

        // CentralPanel is rendered after both tab bars, so it is the final
        // consumer for a tab release outside the reorder strips. Success or
        // failure, release is one-shot and an invalid/self drop is a no-op.
        if released {
            let mut moved = false;
            if let (Some((_, source_session_idx)), Some((target_session_idx, direction))) =
                (source, selected_drop)
            {
                if self.tabs.move_single_pane_tab_to_split(
                    source_session_idx,
                    target_session_idx,
                    direction,
                ) {
                    self.renaming_tab = None;
                    self.sync_active_session_to_focused_pane();
                    self.force_resize_session = true;
                    self.schedule_session_save();
                    self.set_status("Moved tab into a split pane");
                    ctx.request_repaint();
                    moved = true;
                }
            }
            if moved {
                self.finish_workspace_drag();
            } else {
                self.clear_workspace_drag();
            }
        }
    }

    pub(crate) fn chat_reading_context(&self) -> Option<(String, String, u64, String)> {
        if !self.config.chat_mode_enabled() {
            return None;
        }
        let session = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())?;
        let terminal = session.terminal.lock();
        if terminal.is_alt_buffer_active()
            || terminal.application_owns_pointer()
            || session.projection_view_state.offset_from_bottom() == 0
        {
            return None;
        }
        let frame = session.terminal_presentation.last_frame.as_ref()?;
        if !frame.viewport.is_available() {
            return None;
        }
        let (execution, sequence, label) = pinned_output_command(&terminal, &frame.viewport)
            .or_else(|| {
                let raw = frame
                    .viewport
                    .first_raw_anchor_in_row(frame.viewport.top_padding())?;
                let top = terminal.raw_cell_anchor_to_buffer_anchor(raw)?;
                let record = terminal
                    .command_records()
                    .iter()
                    .rev()
                    .find(|record| record.prompt_start <= top)?;
                if top >= record.output_start?
                    || terminal
                        .buffer_anchor_to_absolute(record.prompt_start)
                        .is_none()
                {
                    return None;
                }
                let label =
                    crate::review_text::visible_bounded(record.command.as_deref()?.trim(), 160)
                        .replace(['\n', '\r', '\t'], " ");
                (!label.is_empty()).then(|| (record.id.clone(), record.sequence, label))
            })?;
        Some((
            session.metadata.session_id.clone(),
            execution,
            sequence,
            label,
        ))
    }

    pub(crate) fn activate_chat_reading_context(
        &mut self,
        ctx: &egui::Context,
        context: &(String, String, u64, String),
        live: bool,
    ) {
        if self.chat_reading_context().as_ref() != Some(context) || self.terminal_input_blocked(ctx)
        {
            return;
        }
        if live {
            let session = self.session_manager.get_active_session_mut();
            session.terminal.lock().scroll_to_bottom();
            session.projection_view_state.scroll_to_bottom();
            self.smooth_scroll_velocity = 0.0;
            self.smooth_scroll_pixel_offset = 0.0;
            self.renderer.scroll_pixel_offset = 0.0;
            for renderer in &mut self.pane_renderers {
                renderer.scroll_pixel_offset = 0.0;
            }
        } else {
            self.jump_to_sidebar_command(&super::commands::CommandTarget {
                session_id: context.0.clone(),
                execution_id: context.1.clone(),
            });
        }
        self.return_focus_to_terminal(ctx);
    }

    fn render_block_workspace(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, enabled: bool) {
        self.reading_history.retain_sessions(
            self.session_manager
                .sessions()
                .iter()
                .map(|s| s.metadata.session_id.as_str()),
        );
        let active_index = self.session_manager.active_index();
        let Some(session) = self.session_manager.sessions().get(active_index) else {
            return;
        };
        let mut terminal = session.terminal.lock();
        let workspace_height = block_workspace_height(ui);
        let running_command = terminal.running_command();
        let mut should_show = block_workspace_should_show(
            self.config.command_cards_enabled() && !self.config.chat_mode_enabled(),
            self.block_bar_user_hidden,
            terminal.is_alt_buffer_active(),
            self.renderer.native_vim9_frame.is_some(),
            running_command,
        ) && block_workspace_has_room(
            ui.available_size(),
            self.renderer.line_height,
            workspace_height,
        );
        // A foreground fallback matters only when an otherwise visible bar
        // has no OSC command or ready prompt to establish its ownership.
        if should_show && running_command.is_none() && !terminal.shell_is_prompt_ready() {
            drop(terminal);
            should_show = !session.block_foreground_is_immersive();
            terminal = session.terminal.lock();
        }
        let geometry_id = egui::Id::new("block-workspace-allocated-height");
        let next_height = if should_show { workspace_height } else { 0.0 };
        // Focusing a pane can show or hide the shared toolbar. Keep the
        // painted link under the pointer until its matching release.
        if self
            .pending_link_activation
            .as_ref()
            .is_some_and(|link| link.hold_block_workspace_geometry && link.released_at.is_none())
        {
            let previous_height = ctx.data(|data| data.get_temp::<f32>(geometry_id));
            if let Some(height) = previous_height.filter(|height| *height != next_height) {
                if height > 0.0 {
                    ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), height),
                        egui::Sense::hover(),
                    );
                }
                return;
            }
        }
        ctx.data_mut(|data| data.insert_temp(geometry_id, next_height));
        if !should_show {
            drop(terminal);
            if block_workspace_has_focus(ctx) {
                self.return_focus_to_terminal(ctx);
            }
            ctx.data_mut(|data| data.remove::<BlockWorkspaceFocus>(block_workspace_focus_id()));
            return;
        }
        let session_id = &session.metadata.session_id;
        let selection = block_workspace_selection(self.block_selection.as_ref(), session_id);
        let records = terminal.command_records();
        let selected_count = selection.map_or(0, |selection| selection.selected_ids.len());
        let retained_records: std::collections::HashMap<&str, &crate::terminal::CommandRecord> =
            records
                .iter()
                .filter(|record| record.complete)
                .map(|record| (record.id.as_str(), record))
                .collect();
        let active = selection
            .filter(|selection| {
                selection
                    .selected_ids
                    .iter()
                    .all(|id| retained_records.contains_key(id.as_str()))
            })
            .and_then(|selection| retained_records.get(selection.active_id.as_str()).copied());
        let selected_collapsed_count = selection.map_or(0, |selection| {
            selection
                .selected_ids
                .iter()
                .filter_map(|id| retained_records.get(id.as_str()))
                .filter(|record| session.projection_policy.is_collapsed(record.sequence))
                .count()
        });
        let running = records.back().filter(|record| {
            record.state == crate::terminal::CommandState::Running && !record.complete
        });
        let status_record = active
            .or(running)
            .or_else(|| records.iter().rev().find(|record| record.complete));
        let (status, failed) = status_record.map_or_else(
            || (String::new(), false),
            |record| block_workspace_status(record, active.is_none()),
        );
        if running.is_some() && active.is_none() && !terminal.is_alt_buffer_active() {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
        let in_history =
            block_workspace_in_history(&session.projection_view_state, terminal.scroll_offset);
        let unseen_completed = self.reading_history.update(
            session_id,
            records,
            in_history || selected_count > 0 || self.block_review.is_some(),
        );
        let snapshot = BlockWorkspaceSnapshot {
            unseen_completed,
            session_id: session_id.clone(),
            completed_count: retained_records.len(),
            selected_count,
            selected_collapsed_count,
            active_record_id: active.map(|record| record.id.clone()),
            command_preview: active
                .and_then(|record| record.command.as_deref())
                .map(|command| {
                    crate::review_text::visible_bounded(command, 240).replace(['\n', '\r'], " ")
                })
                .unwrap_or_else(|| "Background output".to_owned()),
            status,
            failed,
            bookmarked: active.is_some_and(|record| {
                self.block_bookmarks
                    .get(session_id)
                    .is_some_and(|bookmarks| bookmarks.contains(&record.sequence))
            }),
            collapsed: active
                .is_some_and(|record| session.projection_policy.is_collapsed(record.sequence)),
            collapse_available: active
                .is_some_and(|record| terminal.finished_output_range(record.sequence).is_some()),
            in_history,
            pinned_command: session
                .terminal_presentation
                .last_frame
                .as_ref()
                .filter(|_| in_history && selected_count == 0 && !terminal.is_alt_buffer_active())
                .and_then(|frame| pinned_output_command(&terminal, &frame.viewport)),
            prompt_ready: terminal.shell_is_prompt_ready(),
            has_prompt_marks: terminal.has_prompt_marks(),
            read_only: session.purpose == crate::session::SessionPurpose::RetainedCommand,
            alternate_screen: terminal.is_alt_buffer_active(),
            search_shortcut: self
                .keybindings
                .pretty_bindings_for("block:search")
                .join(" / "),
            unified_mode: self.config.effective_terminal_mode()
                == crate::config::TerminalMode::Unified,
        };
        drop(retained_records);
        drop(terminal);
        if snapshot.alternate_screen && self.block_chrome_owns_keyboard(ctx) {
            self.return_focus_to_terminal(ctx);
        }
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), workspace_height),
            egui::Sense::hover(),
        );
        let fill = crate::glass_shell::rgba(crate::glass_shell::token::TOP);
        let border = crate::glass_shell::rgba(crate::glass_shell::token::BORDER);
        let accent = crate::theme::Theme::rgb_to_color32(self.current_theme.tabbar.active_border);
        ui.painter().rect_filled(rect, 0.0, fill);
        ui.painter().hline(
            rect.x_range(),
            rect.bottom(),
            egui::Stroke::new(1.0, border),
        );
        let mut focus = BlockWorkspaceFocus::default();
        let mut toolbar_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(("block-workspace", &snapshot.session_id))
                .max_rect(rect),
        );
        crate::reference_workspace::chrome_style(
            &mut toolbar_ui,
            self.config.effective_ui_font_size() / crate::config::DEFAULT_FONT_SIZE,
        );
        if !enabled || snapshot.alternate_screen {
            toolbar_ui.disable();
        }
        let action = draw_block_workspace(
            &mut toolbar_ui,
            rect,
            &snapshot,
            &mut focus,
            &self.keybindings,
            accent,
            self.config.font_size,
        );
        ctx.data_mut(|data| data.insert_temp(block_workspace_focus_id(), focus));
        let Some(action) = action else {
            return;
        };
        match action {
            BlockWorkspaceAction::JumpToPinned => {
                if let Some((execution_id, sequence, _)) = snapshot.pinned_command {
                    let current = self.session_manager.get_active_session_mut();
                    if current.metadata.session_id == snapshot.session_id
                        && current
                            .terminal
                            .lock()
                            .command_record(&execution_id)
                            .is_some_and(|record| record.sequence == sequence)
                    {
                        self.jump_to_sidebar_command(&super::commands::CommandTarget {
                            session_id: snapshot.session_id,
                            execution_id,
                        });
                        self.return_focus_to_terminal(ctx);
                    }
                }
            }
            BlockWorkspaceAction::Review => self.open_block_review(),
            BlockWorkspaceAction::Command(command) => {
                self.dispatch_command(ctx, command);
            }
            BlockWorkspaceAction::Target(action) => {
                if let Some(record_id) = snapshot.active_record_id {
                    self.execute_block_menu_action(
                        &snapshot.session_id,
                        crate::block_mode::BlockMenuRequest { record_id, action },
                    );
                    if action == crate::block_mode::BlockMenuAction::Reinput
                        && self.block_selection.is_none()
                    {
                        self.return_focus_to_terminal(ctx);
                    }
                }
            }
            BlockWorkspaceAction::Deselect | BlockWorkspaceAction::Live => {
                self.clear_block_selection();
                if action == BlockWorkspaceAction::Live {
                    let session = self.session_manager.get_active_session_mut();
                    session.terminal.lock().scroll_to_bottom();
                    session.projection_view_state.scroll_to_bottom();
                    self.smooth_scroll_velocity = 0.0;
                    self.smooth_scroll_pixel_offset = 0.0;
                    self.renderer.scroll_pixel_offset = 0.0;
                    for renderer in &mut self.pane_renderers {
                        renderer.scroll_pixel_offset = 0.0;
                    }
                }
                self.return_focus_to_terminal(ctx);
            }
        }
        ctx.request_repaint();
    }

    pub fn render_terminal_content(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        frame_pointer_input_blocked: bool,
        frame_selection_input_blocked: bool,
        frame_companion_input_blocked: bool,
    ) {
        // Hidden canvases retain reading intent without animating accumulated
        // output, including sibling panes while one pane is zoomed.
        let visible_sessions = self.layout().visible_session_indices();
        for (index, session) in self.session_manager.sessions_mut().iter_mut().enumerate() {
            if !visible_sessions.contains(&index) {
                session.transcript_canvas.suspend();
            }
        }
        // Capture keyboard invocation before the modal disables its workspace.
        self.remember_block_review_invoker(ctx);
        let interaction_enabled = terminal_frame_interaction_enabled(
            self.terminal_input_blocked(ctx),
            frame_pointer_input_blocked,
        );
        let workspace_drag_active = self.tab_drag_is_active(ctx) || self.pane_drag.is_some();
        let terminal_interaction_enabled = interaction_enabled && !workspace_drag_active;
        // Static is the same companion at rest, not a separate status mascot.
        let mouse_follow = self.organism.eva.mouse_follow_enabled();
        let companion_enabled = (self.config.ascii_organism_enabled || self.organism.eva.enabled())
            && (self.config.command_cards_enabled() || mouse_follow)
            && !jterm_core::reference_conversation::fixture_enabled();
        self.renderer.companion_enabled = companion_enabled;
        self.renderer.companion_mouse_follow = mouse_follow;
        let divider_enabled = terminal_interaction_enabled && ctx.input(|input| input.focused);
        if !divider_enabled || visible_sessions.len() < 2 {
            self.dragging_divider = None;
        }
        // Each IDE owns its text size and GUI frame; switching back to a shell
        // restores that shell's configured font without changing any settings.
        let active_id = self
            .session_manager
            .get_active_session_mut()
            .metadata
            .session_id
            .clone();
        let native_editor = self.vim9_editors.get(&active_id);
        self.renderer.native_vim9_identity = native_editor.map(|editor| editor.session.entry_id());
        self.renderer.native_vim9_input =
            native_editor.map(|editor| std::sync::Arc::clone(&editor.native_input));
        self.renderer.native_vim9_smooth_scroll = self.config.vim9.smooth_scroll;
        self.renderer.codex_smooth_scroll = self.config.codex_smooth_scroll;
        self.renderer.native_vim9_input_snapshot = native_editor
            .filter(|_| self.config.vim9.native_buffer)
            .map(|editor| editor.session.input_snapshot());
        self.renderer.native_vim9_frame = self
            .renderer
            .native_vim9_input_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.frame.clone());
        self.renderer.native_vim9_font_size =
            native_editor.map(|editor| editor.font_size(self.config.font_size));
        self.renderer.font_size = self
            .renderer
            .native_vim9_font_size
            .unwrap_or(self.config.font_size);
        // 终端显示区域
        self.renderer.sync_font_metrics(ctx);
        // Toolbar space is reserved before BOTH pane layout and PTY sizing;
        // renderer hit testing and shell rows therefore use the same geometry.
        self.render_block_workspace(ui, ctx, terminal_interaction_enabled);
        // A toolbar action can open Search/Settings in this very frame. Keep
        // earlier blocking sticky and prevent the remaining terminal render
        // from accepting input beneath the newly opened surface.
        let interaction_enabled = interaction_enabled && !self.terminal_input_blocked(ctx);
        let terminal_interaction_enabled = interaction_enabled && !workspace_drag_active;
        let companion_interaction_enabled = if self.organism.eva.enabled() {
            terminal_frame_interaction_enabled(
                self.eva_body_input_blocked(ctx),
                frame_companion_input_blocked,
            ) && !workspace_drag_active
        } else {
            terminal_interaction_enabled
        };
        self.renderer.companion_body_eligible =
            self.organism.eva.enabled() && companion_interaction_enabled;
        let retained_selection_enabled = !frame_selection_input_blocked
            && !workspace_drag_active
            && !self.terminal_input_blocked(ctx);
        let chat_controls_enabled = super::input::chat_controls_allow_enter_state(
            self.prompt_fill_enter_down,
            self.prompt_fill_enter_latch,
        );
        self.renderer.chat_controls_enabled = chat_controls_enabled;
        let tools_height = self.reference_layout(ctx).composer.height;
        self.renderer.reference_tools_height = tools_height;
        let outer = ui.available_rect_before_wrap();
        // The renderer already owns the configured cell padding. Additional chrome
        // insets cost native columns and must not be applied a second time.
        let available_rect = outer;
        // Keep the focused pane's geometry current even in single-pane mode,
        // so split commands can validate the resulting child sizes before
        // creating another shell session.
        self.layout_mut().compute_pane_rects(available_rect);
        let pane_drop_targets: Vec<(usize, egui::Rect)> = {
            let panes = self.layout().panes();
            let multi_pane = panes.len() > 1;
            panes
                .iter()
                .map(|pane| {
                    let content_rect = if multi_pane {
                        crate::pane_header::split_header(pane.rect, self.config.font_size).1
                    } else {
                        pane.rect
                    };
                    (pane.session_idx, content_rect)
                })
                .collect()
        };
        self.ensure_pane_renderer_capacity(ctx);
        let wallpaper = crate::ui::wallpaper::Wallpaper {
            theme: self.config.welcome_theme,
            keep: self.config.workspace_wallpaper,
            animate: self.config.wallpaper_animation && !self.terminal_input_blocked(ctx),
            welcome_scale: None,
        };
        for renderer in &mut self.pane_renderers {
            renderer.wallpaper = Some(wallpaper);
            renderer.reference_tools_height = tools_height;
        }
        if self.layout().panes().len() == 1 {
            let session = self.session_manager.get_active_session_mut();
            self.renderer.sync_glass_presentation(
                ctx,
                self.config.chat_mode_enabled(),
                &session.terminal.lock(),
                available_rect.height(),
            );
        }
        // Native size is independent of docking and input length. Resolve the
        // presentation below, after resize has reflowed the real prompt rows.
        // Both stages use the same compact/adaptive chrome allocation.
        let docked = self.config.effective_terminal_mode().docked();
        let single_pty_rect = crate::ui::reference_terminal_rects_with_height(
            available_rect,
            docked,
            docked,
            tools_height,
        )
        .0;
        let (cols, rows) = self.renderer.grid_dimensions(single_pty_rect.size());
        let pixels_per_point = ctx.pixels_per_point();
        crate::debug_log!("[RESIZE] grid_dimensions => {}x{}", cols, rows);

        // 单窗格才按整窗口尺寸 resize 活跃会话;多窗格时各窗格在下方
        // 各自按自己的 rect 尺寸 resize(否则活跃会话会被错误地撑成整窗口大小)。
        let multi_pane = self.layout().panes().len() > 1;
        if !multi_pane {
            let session = self.session_manager.get_active_session_mut();
            let terminal = std::sync::Arc::clone(&session.terminal);
            session.resize_terminal(
                &mut terminal.lock(),
                (cols, rows),
                self.renderer.grid_pixels((cols, rows), pixels_per_point),
                self.force_resize_session,
                ctx,
            );
            self.cols = cols;
            self.rows = rows;
            if self.force_resize_session {
                // Session 切换时重置 renderer 的 IME 状态缓存
                // 这样下一帧会重新发送 IMEAllowed(true)，确保 IME 不会丢失
                self.renderer.reset_ime_state();
            }
            self.force_resize_session = false;
        }

        let single_presentation_rect = {
            let session = self.session_manager.get_active_session_mut();
            self.renderer
                .resolve_glass_layout(&session.terminal.lock(), available_rect)
        };

        // Block-mode gutter clicks reported by whichever renderer drew the
        // clicked pane this frame, applied after every pane has rendered.
        let mut companion_surface = None;
        let mut pending_block_click: Option<(String, crate::block_mode::BlockClick)> = None;
        let mut pending_block_menu: Option<(String, crate::block_mode::BlockMenuRequest)> = None;

        // 多窗格支持：如果有多于一个窗格，则进行分屏渲染
        let mut reattach_views = Vec::new();
        let inactive_search = crate::search::SearchState::default();
        if self.layout().panes().len() > 1 {
            // 获取所有窗格信息
            let panes = self.layout().panes().to_vec();
            let divider_rects = self.layout().divider_rects_snapshot();

            // 每个窗格顶部让出一条状态栏；终端内容渲染在它下方的矩形里，
            // 于是 shell 的 grid 尺寸、鼠标坐标映射、链接命中都基于同一个
            // content rect,不会被标题栏挤偏一行。
            let pane_chrome: Vec<(Option<egui::Rect>, egui::Rect)> = panes
                .iter()
                .map(|pane| crate::pane_header::split_header(pane.rect, self.config.font_size))
                .collect();

            // 为每个窗格渲染
            for (pane_idx, pane) in panes.iter().enumerate() {
                if pane_idx >= self.pane_renderers.len() {
                    break;
                }

                let pane_outer_rect = pane_chrome[pane_idx].1;
                let session_idx = pane.session_idx;
                let native_editor = self
                    .session_manager
                    .sessions()
                    .get(session_idx)
                    .and_then(|session| self.vim9_editors.get(&session.metadata.session_id));
                let renderer = &mut self.pane_renderers[pane_idx];
                renderer.native_vim9_identity =
                    native_editor.map(|editor| editor.session.entry_id());
                renderer.native_vim9_input =
                    native_editor.map(|editor| std::sync::Arc::clone(&editor.native_input));
                renderer.native_vim9_smooth_scroll = self.config.vim9.smooth_scroll;
                renderer.codex_smooth_scroll = self.config.codex_smooth_scroll;
                renderer.native_vim9_input_snapshot = native_editor
                    .filter(|_| self.config.vim9.native_buffer)
                    .map(|editor| editor.session.input_snapshot());
                renderer.native_vim9_frame = renderer
                    .native_vim9_input_snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.frame.clone());
                renderer.native_vim9_font_size =
                    native_editor.map(|editor| editor.font_size(self.config.font_size));
                renderer.font_size = renderer
                    .native_vim9_font_size
                    .unwrap_or(self.config.font_size);
                if let Some(session) = self.session_manager.sessions().get(session_idx) {
                    renderer.sync_glass_presentation(
                        ctx,
                        self.config.chat_mode_enabled(),
                        &session.terminal.lock(),
                        pane_outer_rect.height(),
                    );
                } else {
                    renderer.sync_font_metrics(ctx);
                }
                let pty_rect = crate::ui::reference_terminal_rects_with_height(
                    pane_outer_rect,
                    docked,
                    docked,
                    tools_height,
                )
                .0;
                let (pane_cols, pane_rows) = renderer.grid_dimensions(pty_rect.size());
                let pane_pixels = renderer.grid_pixels((pane_cols, pane_rows), pixels_per_point);
                if let Some(session) = self.session_manager.get_session_mut(session_idx) {
                    let terminal_ptr = std::sync::Arc::as_ptr(&session.terminal) as usize;
                    let terminal_arc = std::sync::Arc::clone(&session.terminal);
                    let mut terminal_guard = terminal_arc.lock();
                    session.resize_terminal(
                        &mut terminal_guard,
                        (pane_cols, pane_rows),
                        pane_pixels,
                        false,
                        ctx,
                    );
                    let content_rect = self.pane_renderers[pane_idx]
                        .resolve_glass_layout(&terminal_guard, pane_outer_rect);
                    prune_permanently_unavailable_collapses(
                        &mut session.projection_policy,
                        &terminal_guard,
                        &mut session.collapse_availability_cache,
                    );
                    session
                        .projection_policy
                        .set_block_spacing(self.pane_renderers[pane_idx].block_spacer_rows());
                    session.projection_policy.set_block_chrome(
                        self.pane_renderers[pane_idx].block_mode
                            && !self.pane_renderers[pane_idx].continuous_block,
                        0,
                    );
                    session
                        .projection_policy
                        .set_retain_identity_canvas(self.pane_renderers[pane_idx].continuous_block);
                    session
                        .projection_policy
                        .set_chat_mode(self.pane_renderers[pane_idx].chat_mode);
                    session
                        .projection_policy
                        .set_chat_footer_rows(self.pane_renderers[pane_idx].chat_footer_rows());
                    session.projection_policy.set_chat_command_bubbles(
                        self.pane_renderers[pane_idx].chat_command_bubbles,
                    );
                    // per-pane 链接缓存:仅当 grid 或滚动变化时重建,避免每帧重做
                    // 链接检测(含逐行 String 分配)。失效条件与单窗格路径一致。
                    let renderer = &mut self.pane_renderers[pane_idx];
                    renderer.chat_controls_enabled = chat_controls_enabled;
                    renderer.chat_native_owner = session
                        .shell
                        .foreground_pgid()
                        .map(|foreground| (session.shell.get_child_pid(), foreground));
                    let viewport = prepare_terminal_projection(
                        renderer,
                        session,
                        &mut terminal_guard,
                        ctx,
                        content_rect,
                        terminal_interaction_enabled,
                        retained_selection_enabled,
                        terminal_interaction_enabled && pane.focused,
                    );
                    if !session.shell.view_attached() {
                        let ticket = session.shell.view_ticket();
                        if crate::terminal_views::placeholder(
                            ui,
                            pane_outer_rect,
                            session.get_shell_pid(),
                            &ticket,
                        ) {
                            reattach_views.push(ticket);
                        }
                        continue;
                    }
                    let projection_view_state = &mut session.projection_view_state;
                    let projection_key = viewport.key();
                    if renderer.cached_links_projection_key != Some(projection_key)
                        || terminal_ptr != renderer.cached_links_terminal_ptr
                    {
                        renderer.cached_links = std::sync::Arc::new(
                            self.link_detector
                                .detect_links_in_projected_viewport(&viewport, |id| {
                                    terminal_guard.hyperlink_uri(id).map(str::to_owned)
                                }),
                        );
                        renderer.cached_links_projection_key = Some(projection_key);
                        renderer.cached_links_terminal_ptr = terminal_ptr;
                    }
                    // O(1) clone Arc,规避 &mut renderer 与 &renderer.cached_links 借用冲突。
                    let links = renderer.cached_links.clone();
                    let pane_cursor_visible = terminal_guard.is_projected_cursor_visible(&viewport)
                        && (!pane.focused || self.cursor_visible);
                    let pane_search = if pane.focused
                        && self.search_state.can_present(
                            &terminal_guard,
                            session_idx,
                            &session.metadata.session_id,
                            projection_key.grid_version,
                        ) {
                        position_find_panel(
                            &mut self.search_state,
                            renderer,
                            &terminal_guard,
                            &viewport,
                            content_rect,
                            ctx.viewport_rect(),
                        );
                        &self.search_state
                    } else {
                        &inactive_search
                    };
                    let pane_hovered_link = if pane.focused {
                        &self.hovered_link
                    } else {
                        &None
                    };

                    // 本 pane 的会话若持有 block 选中,让 renderer 高亮它。
                    let pane_block_selection = self
                        .block_selection
                        .as_ref()
                        .filter(|selection| selection.session_id == session.metadata.session_id);
                    renderer.set_block_selection(pane_block_selection);
                    renderer.set_block_bookmarks(
                        self.block_bookmarks.get(&session.metadata.session_id),
                    );

                    // Only the focused enabled owner needs a
                    // bounded safe-area scan; disabled/background panes do none.
                    renderer.companion_enabled = companion_enabled && pane.focused;
                    renderer.companion_mouse_follow = mouse_follow && pane.focused;
                    renderer.companion_body_eligible = self.organism.eva.enabled()
                        && companion_interaction_enabled
                        && pane.focused;
                    let codex = crate::codex_gui::prepare(
                        ctx,
                        &terminal_guard,
                        &session.metadata.session_id,
                        session.shell.get_child_pid(),
                        crate::codex_gui::Pane {
                            area: content_rect,
                            renderer,
                            viewport: &viewport,
                            in_history: block_workspace_in_history(
                                projection_view_state,
                                terminal_guard.scroll_offset,
                            ),
                        },
                    );
                    let original_clip = ui.clip_rect();
                    if let Some(view) = &codex {
                        ui.set_clip_rect(original_clip.intersect(view.native_clip(content_rect)));
                    }
                    // 在指定矩形内渲染（多窗格模式专用方法）
                    let response = renderer.render_in_rect(
                        ui,
                        &mut terminal_guard,
                        terminal_interaction_enabled
                            && !codex.as_ref().is_some_and(|view| view.pointer_inside(ctx)),
                        terminal_interaction_enabled && pane.focused,
                        pane_cursor_visible,
                        pane_search,
                        &links,
                        pane_hovered_link,
                        content_rect,
                    );
                    renderer.finish_canvas_history_press(
                        &response,
                        &terminal_guard,
                        projection_view_state,
                        &mut session.transcript_canvas,
                    );
                    ui.set_clip_rect(original_clip);
                    if let Some(view) = codex {
                        if let Some((owner, target, cwd)) = view.show(ui) {
                            let _ = self
                                .local_preview_panel
                                .open_codex_reference(owner, &target, &cwd);
                        }
                    }
                    copy_retained_terminal_selection(
                        renderer,
                        &terminal_guard,
                        self.clipboard.as_ref(),
                        frame_pointer_input_blocked,
                    );
                    if pane.focused {
                        companion_surface =
                            renderer
                                .companion_surface
                                .clone()
                                .map(|(block, projection, rect)| {
                                    (session.metadata.session_id.clone(), block, projection, rect)
                                });
                    }
                    if let Some(request) = renderer.take_projected_scroll_request() {
                        if pane.focused {
                            companion_surface = None;
                        }
                        match request {
                            crate::ui::ProjectedScrollRequest::SetPixelOffset(pixels) => {
                                if !session.transcript_canvas.seek_pixels(pixels) {
                                    projection_view_state.set_offset(
                                        (pixels / f64::from(renderer.line_height.max(1.0))).round()
                                            as usize,
                                        &viewport,
                                    );
                                }
                            }
                            crate::ui::ProjectedScrollRequest::Delta(lines) => {
                                if !session.transcript_canvas.page(lines, renderer.line_height) {
                                    projection_view_state.scroll(lines, &viewport);
                                }
                            }
                        }
                    }

                    if let Some(click) = renderer.block_click.take() {
                        pending_block_click = Some((session.metadata.session_id.clone(), click));
                    }
                    if let Some(action) = renderer.block_menu_action.take() {
                        pending_block_menu = Some((session.metadata.session_id.clone(), action));
                    }
                }
            }

            // 窗格标题栏。注册在分隔线之前:两者的命中区在窗格顶角重叠,
            // 后注册的分隔线在那里胜出,拖动边界不会被标题栏抢走。
            self.render_pane_headers(ui, ctx, &panes, &pane_chrome, interaction_enabled);

            // 用主题强调色标出当前输入 pane。边框画在终端内容之后，确保
            // GPU/Glow 两条渲染路径下都不会被背景覆盖。
            let painter = ui.painter();
            if let Some(focused_pane) = panes.iter().find(|pane| pane.focused) {
                painter.rect_stroke(
                    focused_pane.rect.shrink(1.0),
                    egui::CornerRadius::ZERO,
                    egui::Stroke::new(
                        1.5,
                        crate::theme::Theme::rgb_to_color32(
                            self.current_theme.tabbar.active_border,
                        ),
                    ),
                    egui::StrokeKind::Inside,
                );
            }

            // 给分隔线注册真正的交互控件。它们晚于 terminal response 注册，
            // 因此双击/拖动不会穿透到相邻终端触发选词或鼠标协议。
            let divider_interactions: Vec<(&layout::SplitDivider, egui::Response)> = divider_rects
                .iter()
                .map(|divider| {
                    let cursor = match divider.axis {
                        layout::SplitAxis::Vertical => egui::CursorIcon::ResizeHorizontal,
                        layout::SplitAxis::Horizontal => egui::CursorIcon::ResizeVertical,
                    };
                    let response = ui
                        .interact(
                            divider.rect,
                            ui.id().with(("terminal-split-divider", &divider.id)),
                            egui::Sense::click_and_drag(),
                        )
                        .on_hover_cursor(cursor)
                        .on_hover_text("Drag to resize · double-click to reset");
                    (divider, response)
                })
                .collect();
            let hovered_divider = divider_interactions
                .iter()
                .find(|(_, response)| response.hovered())
                .map(|(divider, _)| *divider);
            let active_divider = self
                .dragging_divider
                .as_ref()
                .and_then(|split_id| divider_rects.iter().find(|divider| &divider.id == split_id));
            if let Some(divider) = active_divider.or(hovered_divider) {
                ctx.set_cursor_icon(match divider.axis {
                    layout::SplitAxis::Vertical => egui::CursorIcon::ResizeHorizontal,
                    layout::SplitAxis::Horizontal => egui::CursorIcon::ResizeVertical,
                });
            }

            // 命中区域为 10px，但只画细线；hover/drag 时加粗并使用强调色。
            for divider in divider_rects.iter() {
                let highlighted = self.dragging_divider.as_ref() == Some(&divider.id)
                    || hovered_divider.is_some_and(|hovered| hovered.id == divider.id);
                let divider_color = if highlighted {
                    crate::theme::Theme::rgb_to_color32(self.current_theme.tabbar.active_border)
                } else {
                    crate::theme::Theme::rgb_to_color32(self.current_theme.ui.border)
                };
                let stroke = egui::Stroke::new(if highlighted { 2.0 } else { 1.0 }, divider_color);
                let center = divider.rect.center();
                match divider.axis {
                    layout::SplitAxis::Vertical => {
                        painter.vline(
                            center.x,
                            divider.container_rect.top()..=divider.container_rect.bottom(),
                            stroke,
                        );
                    }
                    layout::SplitAxis::Horizontal => {
                        painter.hline(
                            divider.container_rect.left()..=divider.container_rect.right(),
                            center.y,
                            stroke,
                        );
                    }
                }
            }

            let primary = egui::PointerButton::Primary;
            let reset_divider = divider_interactions
                .iter()
                .find(|(_, response)| divider_enabled && response.double_clicked_by(primary));
            if let Some((divider, _)) = reset_divider {
                if self.layout_mut().set_split_ratio(&divider.id, 0.5) {
                    self.schedule_session_save();
                }
                self.dragging_divider = None;
                self.set_status("Reset split to 50/50");
                ctx.request_repaint();
            } else if divider_enabled && self.dragging_divider.is_none() {
                // egui's down-on flag also covers secondary and middle
                // buttons. Capture only a primary press on the divider.
                self.dragging_divider = ui
                    .input(workspace_primary_press)
                    .and_then(|pos| {
                        divider_interactions.iter().find(|(divider, response)| {
                            divider.rect.contains(pos) && response.is_pointer_button_down_on()
                        })
                    })
                    .map(|(divider, _)| divider.id.clone());
            }

            if self.dragging_divider.is_some() {
                let dragged = divider_interactions.iter().find(|(divider, response)| {
                    self.dragging_divider.as_ref() == Some(&divider.id)
                        && (response.dragged_by(primary) || response.drag_stopped_by(primary))
                });
                if let Some((divider, response)) = dragged {
                    if let Some(pos) = response.interact_pointer_pos() {
                        if self.layout_mut().drag_divider_to(&divider.id, pos) {
                            self.schedule_session_save();
                        }
                    }
                }
                if !ui.input(|i| i.pointer.button_down(primary)) {
                    self.dragging_divider = None;
                }
            }

            // 点击某个窗格 → 切换输入焦点到该窗格(忽略落在分隔线上的点击,
            // 那是用于拖拽调整比例的)。
            if (terminal_interaction_enabled
                || (!self.session_manager.sessions()[self.session_manager.active_index()]
                    .shell
                    .view_attached()
                    && !self.terminal_input_blocked(ctx)
                    && !self.reference_inspector_drawer_owns_pointer(ctx)))
                && self.dragging_divider.is_none()
                && ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Primary))
            {
                if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                    let on_divider = divider_rects
                        .iter()
                        .any(|divider| divider.rect.contains(pos));
                    if !on_divider && self.layout_mut().focus_pane_at(pos).is_some() {
                        self.sync_active_session_to_focused_pane();
                    }
                }
            }
        } else {
            // 单窗格渲染（原有逻辑）
            {
                let session_idx = self.session_manager.active_index();
                let session = self.session_manager.get_active_session_mut();
                let session_id = session.metadata.session_id.clone();
                let block_selection = self
                    .block_selection
                    .as_ref()
                    .filter(|selection| selection.session_id == session_id);
                self.renderer.set_block_selection(block_selection);
                self.renderer
                    .set_block_bookmarks(self.block_bookmarks.get(&session_id));
                let terminal_ptr = std::sync::Arc::as_ptr(&session.terminal) as usize;
                let terminal_arc = std::sync::Arc::clone(&session.terminal);
                let mut terminal_guard = terminal_arc.lock();
                prune_permanently_unavailable_collapses(
                    &mut session.projection_policy,
                    &terminal_guard,
                    &mut session.collapse_availability_cache,
                );
                session
                    .projection_policy
                    .set_block_spacing(self.renderer.block_spacer_rows());
                session.projection_policy.set_block_chrome(
                    self.renderer.block_mode && !self.renderer.continuous_block,
                    0,
                );
                session
                    .projection_policy
                    .set_retain_identity_canvas(self.renderer.continuous_block);
                session
                    .projection_policy
                    .set_chat_mode(self.renderer.chat_mode);
                session
                    .projection_policy
                    .set_chat_footer_rows(self.renderer.chat_footer_rows());
                session
                    .projection_policy
                    .set_chat_command_bubbles(self.renderer.chat_command_bubbles);
                // 获取链接列表用于渲染（使用缓存）
                let viewport = prepare_terminal_projection(
                    &mut self.renderer,
                    session,
                    &mut terminal_guard,
                    ctx,
                    single_presentation_rect,
                    terminal_interaction_enabled,
                    retained_selection_enabled,
                    terminal_interaction_enabled,
                );
                if !session.shell.view_attached() {
                    let ticket = session.shell.view_ticket();
                    let pid = session.get_shell_pid();
                    drop(terminal_guard);
                    if crate::terminal_views::placeholder(ui, available_rect, pid, &ticket) {
                        self.change_terminal_view(ctx, ticket, true);
                    }
                    return;
                }
                let projection_view_state = &mut session.projection_view_state;
                let projection_key = viewport.key();

                if self.cached_links_projection_key != Some(projection_key)
                    || terminal_ptr != self.cached_links_terminal_ptr
                {
                    self.cached_links = self
                        .link_detector
                        .detect_links_in_projected_viewport(&viewport, |id| {
                            terminal_guard.hyperlink_uri(id).map(str::to_owned)
                        });
                    self.cached_links_projection_key = Some(projection_key);
                    self.cached_links_terminal_ptr = terminal_ptr;
                }
                self.renderer.chat_native_owner = session
                    .shell
                    .foreground_pgid()
                    .map(|foreground| (session.shell.get_child_pid(), foreground));
                let pane_search = if self.search_state.can_present(
                    &terminal_guard,
                    session_idx,
                    &session_id,
                    projection_key.grid_version,
                ) {
                    position_find_panel(
                        &mut self.search_state,
                        &self.renderer,
                        &terminal_guard,
                        &viewport,
                        single_presentation_rect,
                        ctx.viewport_rect(),
                    );
                    &self.search_state
                } else {
                    &inactive_search
                };
                let codex = crate::codex_gui::prepare(
                    ctx,
                    &terminal_guard,
                    &session_id,
                    session.shell.get_child_pid(),
                    crate::codex_gui::Pane {
                        area: single_presentation_rect,
                        renderer: &self.renderer,
                        viewport: &viewport,
                        in_history: block_workspace_in_history(
                            projection_view_state,
                            terminal_guard.scroll_offset,
                        ),
                    },
                );
                let original_clip = ui.clip_rect();
                if let Some(view) = &codex {
                    ui.set_clip_rect(
                        original_clip.intersect(view.native_clip(single_presentation_rect)),
                    );
                }
                let welcome_scale =
                    self.config.effective_ui_font_size() / crate::config::DEFAULT_FONT_SIZE;
                let welcome = session.purpose == crate::session::SessionPurpose::Interactive
                    && session.entry == crate::session::EntryPhase::Welcome;
                self.renderer.wallpaper = Some(crate::ui::wallpaper::Wallpaper {
                    theme: if welcome && terminal_interaction_enabled {
                        crate::terminal_entry::preview_theme(ctx, wallpaper.theme, &session_id)
                    } else {
                        wallpaper.theme
                    },
                    welcome_scale: welcome.then_some(welcome_scale),
                    ..wallpaper
                });
                let response = self.renderer.render_in_rect(
                    ui,
                    &mut terminal_guard,
                    terminal_interaction_enabled
                        && !codex.as_ref().is_some_and(|view| view.pointer_inside(ctx)),
                    terminal_interaction_enabled,
                    self.cursor_visible,
                    pane_search,
                    &self.cached_links,
                    &self.hovered_link,
                    single_presentation_rect,
                );
                self.renderer.finish_canvas_history_press(
                    &response,
                    &terminal_guard,
                    projection_view_state,
                    &mut session.transcript_canvas,
                );
                ui.set_clip_rect(original_clip);
                if let Some(view) = codex {
                    if let Some((owner, target, cwd)) = view.show(ui) {
                        let _ = self
                            .local_preview_panel
                            .open_codex_reference(owner, &target, &cwd);
                    }
                }
                if let Some(area) = self.renderer.entry_area {
                    if session.purpose == crate::session::SessionPurpose::Interactive
                        && session.entry != crate::session::EntryPhase::Dismissed
                    {
                        let action = crate::terminal_entry::show(
                            ui,
                            area,
                            &session_id,
                            session.entry,
                            &self.keybindings,
                            welcome_scale,
                            terminal_interaction_enabled,
                            self.config.show_welcome_on_startup,
                            self.config.welcome_theme,
                            self.config.workspace_wallpaper,
                        );
                        if let Some(action) = action {
                            drop(terminal_guard);
                            match action {
                                crate::terminal_entry::Action::Focus => {
                                    session.entry = crate::session::EntryPhase::Dismissed;
                                    self.return_focus_to_terminal(ctx);
                                }
                                crate::terminal_entry::Action::Remote => {
                                    session.entry = crate::session::EntryPhase::Dismissed;
                                    self.dispatch_command(
                                        ctx,
                                        crate::keybindings::Command::RemotePicker,
                                    );
                                }
                                crate::terminal_entry::Action::New => {
                                    session.entry = crate::session::EntryPhase::Dismissed;
                                    self.dispatch_command(
                                        ctx,
                                        crate::keybindings::Command::SessionNew,
                                    );
                                }
                                crate::terminal_entry::Action::ToggleWelcomeOnStartup(enabled) => {
                                    self.config.show_welcome_on_startup = enabled;
                                    self.config_panel.sync_from_config(&self.config);
                                    let _ = self.save_config_now();
                                }
                                crate::terminal_entry::Action::SetWelcomeTheme(theme) => {
                                    self.claim_enter_for_prompt_recall();
                                    self.config.welcome_theme = theme;
                                    self.config_panel.sync_from_config(&self.config);
                                    let _ = self.save_config_now();
                                    self.return_focus_to_terminal(ctx);
                                }
                                crate::terminal_entry::Action::KeepBackground(keep) => {
                                    self.config.workspace_wallpaper = keep;
                                    self.config_panel.sync_from_config(&self.config);
                                    let _ = self.save_config_now();
                                    self.return_focus_to_terminal(ctx);
                                }
                            }
                            ctx.request_repaint();
                            return;
                        }
                    }
                }
                copy_retained_terminal_selection(
                    &mut self.renderer,
                    &terminal_guard,
                    self.clipboard.as_ref(),
                    frame_pointer_input_blocked,
                );
                companion_surface = self
                    .renderer
                    .companion_surface
                    .clone()
                    .map(|(block, projection, rect)| (session_id.clone(), block, projection, rect));
                if let Some(request) = self.renderer.take_projected_scroll_request() {
                    companion_surface = None;
                    match request {
                        crate::ui::ProjectedScrollRequest::SetPixelOffset(pixels) => {
                            if !session.transcript_canvas.seek_pixels(pixels) {
                                projection_view_state.set_offset(
                                    (pixels / f64::from(self.renderer.line_height.max(1.0))).round()
                                        as usize,
                                    &viewport,
                                );
                            }
                        }
                        crate::ui::ProjectedScrollRequest::Delta(lines) => {
                            if !session
                                .transcript_canvas
                                .page(lines, self.renderer.line_height)
                            {
                                projection_view_state.scroll(lines, &viewport);
                            }
                        }
                    }
                }
                drop(terminal_guard);
                if let Some(click) = self.renderer.block_click.take() {
                    pending_block_click = Some((session_id.clone(), click));
                }
                if let Some(action) = self.renderer.block_menu_action.take() {
                    pending_block_menu = Some((session_id, action));
                }
            }
        }

        self.render_native_organism(ui, companion_surface, companion_interaction_enabled);

        self.render_tab_to_pane_drop_zones(ui, ctx, &pane_drop_targets, interaction_enabled);
        let actions: Vec<_> = self
            .renderer
            .chat_input_action
            .take()
            .into_iter()
            .chain(
                self.pane_renderers
                    .iter_mut()
                    .filter_map(|renderer| renderer.chat_input_action.take()),
            )
            .collect();
        if terminal_interaction_enabled
            && self.config.command_cards_enabled()
            && super::input::chat_controls_allow_enter_state(
                self.prompt_fill_enter_down,
                self.prompt_fill_enter_latch,
            )
        {
            let mouse_barrier = self
                .terminal_mouse_capture
                .as_ref()
                .filter(|capture| capture.reported_to_app && !capture.pending_controls.is_empty())
                .map(|capture| capture.session_id.clone());
            for (target, action, foreground) in actions {
                let index = self
                    .session_manager
                    .sessions()
                    .iter()
                    .position(|session| session.terminal.data_ptr() as usize == target);
                let responses =
                    index.and_then(|index| self.session_manager.protocol_response_sender(index));
                let result = index.zip(responses).and_then(|(index, responses)| {
                    self.session_manager.get_session_mut(index).map(|session| {
                        let bytes =
                            self.renderer
                                .chat_action_bytes(ctx, &session.terminal.lock(), action);
                        let accepted = session.try_chat_input(
                            action,
                            &bytes,
                            foreground,
                            mouse_barrier.as_deref(),
                            &self.osc_paste_input_barriers,
                            &responses,
                        );
                        (session.metadata.session_id.clone(), accepted)
                    })
                });
                if let Some((session_id, accepted)) = result {
                    if accepted {
                        self.clear_block_selection_for_session(&session_id);
                        self.organism.accepted_input(&session_id);
                        ctx.request_repaint();
                    } else {
                        self.set_status(
                            "Shell state changed or input is busy; the Chat action was not sent. Use the native keyboard.",
                        );
                    }
                }
            }
        }

        for ticket in reattach_views {
            self.change_terminal_view(ctx, ticket, true);
        }
        if let Some((session_id, click)) = pending_block_click {
            match click {
                crate::block_mode::BlockClick::Select { record_id, gesture } => {
                    self.apply_block_pointer_selection(&session_id, &record_id, gesture);
                }
                crate::block_mode::BlockClick::Clear => {
                    // Full-duplex sync: deselecting either view also drops
                    // the Commands-sidebar row highlight it mirrored.
                    self.clear_block_selection();
                }
            }
        }
        if let Some((session_id, request)) = pending_block_menu {
            self.execute_block_menu_action(&session_id, request);
        }
    }

    #[allow(deprecated)]
    pub fn render_floating_panels(&mut self, ctx: &egui::Context) {
        if let Some(panel) = self.remote_desktop.as_mut() {
            if panel.show(ctx) {
                self.remote_desktop = None;
                self.return_focus_to_terminal(ctx);
            }
            return;
        }
        self.render_block_review(ctx);
        self.render_agent_sessions(ctx);
        self.render_workspace_missions(ctx);
        const LIVE_SEARCH_REFRESH_INTERVAL: std::time::Duration =
            std::time::Duration::from_millis(300);
        if self.search_state.is_open && self.search_state.projection_message.is_some() {
            let (session_id, policy_revision) = {
                let session = self.session_manager.get_active_session_mut();
                (
                    session.metadata.session_id.clone(),
                    session.projection_policy.revision(),
                )
            };
            if !self
                .search_state
                .projection_diagnostic_is_current(&session_id, policy_revision)
            {
                // A mode/chrome change invalidates this explanation, not the
                // user's reading position. Only explicit search navigation
                // may reveal a match; maintenance must preserve Return Live.
                self.search_state.clear_projection_diagnostic();
            }
        }
        let (search_needs_refresh, delayed_refresh) = if self.search_state.is_open {
            let session_idx = self.session_manager.active_index();
            let (grid_changed, session_changed) = {
                let session = self.session_manager.get_active_session_mut();
                (
                    !self.search_state.content_current(&session.terminal.lock()),
                    self.search_state.results_session_idx != Some(session_idx)
                        || self.search_state.results_session_id.as_deref()
                            != Some(session.metadata.session_id.as_str()),
                )
            };
            let elapsed = self
                .search_state
                .results_refreshed_at
                .map(|refreshed| refreshed.elapsed())
                .unwrap_or(LIVE_SEARCH_REFRESH_INTERVAL);
            (
                session_changed || (grid_changed && elapsed >= LIVE_SEARCH_REFRESH_INTERVAL),
                grid_changed
                    .then_some(LIVE_SEARCH_REFRESH_INTERVAL.saturating_sub(elapsed))
                    .filter(|remaining| !remaining.is_zero()),
            )
        } else {
            (false, None)
        };
        if search_needs_refresh {
            let editing_number = self.search_state.number_draft.is_some();
            self.refresh_search_matches();
            if editing_number && self.search_state.number_draft.is_none() {
                self.deferred_find
                    .push(super::input::DeferredFind::RefocusQuery);
            }
            // Terminal content was painted before the floating panel refreshed.
            ctx.request_repaint();
        } else if let Some(delay) = delayed_refresh {
            ctx.request_repaint_after(delay);
        }

        // Keep the floating search controls away from the active result.
        if self.search_state.is_open {
            let screen_rect = ctx.viewport_rect();
            let search_width = (screen_rect.width() - 24.0).clamp(1.0, 520.0);
            let mut reveal_hidden_match = false;
            let shortcuts = super::input::FindShortcuts::unbound(&self.keybindings);
            let (anchor, y) = if self.search_state.panel_below {
                (egui::Align2::RIGHT_BOTTOM, -FIND_BOTTOM)
            } else {
                (egui::Align2::RIGHT_TOP, FIND_TOP)
            };
            egui::Window::new("Search")
                .title_bar(false)
                .resizable(false)
                .anchor(anchor, egui::vec2(-12.0, y))
                .default_width(search_width)
                .max_width(search_width)
                .frame(crate::theme::workspace_frame(6))
                .show(ctx, |ui| {
                    let mut query_events = None;
                    let query_id = ui
                        .horizontal_wrapped(|ui| {
                            // 搜索输入框
                            let refocus = std::mem::take(&mut self.search_state.search_focused);
                            let search_response =
                                find_query_edit(ui, &mut self.search_state.query, refocus);
                            self.find_query_focus_id = Some(search_response.id);

                            let controls =
                                find_mode_controls(ui, &search_response, &mut self.search_state);
                            if search_response.changed()
                                || controls.iter().any(egui::Response::clicked)
                            {
                                if search_response.changed() {
                                    let query = std::mem::take(&mut self.search_state.query);
                                    self.search_state.set_query(query);
                                }
                                self.refresh_search_matches();
                            }
                            for action in std::mem::take(&mut self.deferred_find) {
                                use super::input::DeferredFind;
                                match action {
                                    DeferredFind::Step(step) => {
                                        self.reveal_search_match(Some(step))
                                    }
                                    DeferredFind::Copy(part, owner) => {
                                        let session = self.session_manager.get_active_session_mut();
                                        if session.metadata.session_id == owner {
                                            self.copy_find_result(part);
                                        }
                                    }
                                    DeferredFind::OpenNumber(after) => {
                                        query_events = Some(ui.input_mut(|i| {
                                            std::mem::replace(&mut i.events, after)
                                        }));
                                        open_find_number(
                                            ctx,
                                            search_response.id,
                                            &mut self.search_state,
                                        );
                                    }
                                    DeferredFind::RefocusQuery => {
                                        refocus_find_query(ctx, search_response.id)
                                    }
                                }
                                ctx.request_repaint();
                            }

                            if ui
                                .button("↑")
                                .on_hover_text(if shortcuts.previous {
                                    "Previous match (Shift+Enter or Shift+F3)"
                                } else {
                                    "Previous match (Shift+Enter)"
                                })
                                .clicked()
                            {
                                self.select_prev_search_match();
                                self.search_state.search_focused = true;
                            }
                            if ui
                                .button("↓")
                                .on_hover_text(if shortcuts.next {
                                    "Next match (Enter or F3)"
                                } else {
                                    "Next match (Enter)"
                                })
                                .clicked()
                            {
                                self.select_next_search_match();
                                self.search_state.search_focused = true;
                            }
                            if ui.button("✕").on_hover_text("Close search (Esc)").clicked() {
                                self.search_state.close();
                                self.save_ui_history();
                            }

                            // 显示匹配计数（带语义胶囊反馈）
                            let accent =
                                crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT);
                            if !self.search_state.matches.is_empty() {
                                let count_str = self.search_state.match_count_label();
                                egui::Frame::NONE
                                    .fill(accent.gamma_multiply(0.18))
                                    .stroke(egui::Stroke::new(1.0, accent.gamma_multiply(0.45)))
                                    .corner_radius(egui::CornerRadius::same(8))
                                    .inner_margin(egui::Margin::symmetric(6, 1))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(count_str)
                                                .monospace()
                                                .size(
                                                    (crate::theme::workspace_font_size(ui) - 0.5)
                                                        .max(9.0),
                                                )
                                                .color(egui::Color32::from_rgb(192, 214, 255)),
                                        );
                                    });
                            } else if !self.search_state.query.is_empty()
                                && self.search_state.error_message.is_none()
                            {
                                egui::Frame::NONE
                                    .fill(egui::Color32::from_rgba_unmultiplied(245, 188, 108, 28))
                                    .stroke(egui::Stroke::new(
                                        1.0,
                                        egui::Color32::from_rgba_unmultiplied(245, 188, 108, 90),
                                    ))
                                    .corner_radius(egui::CornerRadius::same(8))
                                    .inner_margin(egui::Margin::symmetric(6, 1))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(
                                                self.search_state.empty_match_label(),
                                            )
                                            .size(
                                                (crate::theme::workspace_font_size(ui) - 0.5)
                                                    .max(9.0),
                                            )
                                            .color(egui::Color32::from_rgb(245, 198, 118)),
                                        );
                                    });
                            }
                            search_response.id
                        })
                        .inner;

                    if self.search_state.is_open {
                        if let Some(step) =
                            find_jump_controls(ui, query_id, &mut self.search_state, shortcuts)
                        {
                            if matches!(step, crate::search::FindStep::Number(_)) {
                                self.claim_enter_for_prompt_recall();
                            }
                            self.reveal_search_match(Some(step));
                            if self.search_state.number_draft.is_none() {
                                refocus_find_query(ctx, query_id);
                            }
                            ctx.request_repaint();
                        }
                    }
                    if self.search_state.is_open
                        && !self.search_state.matches.is_empty()
                        && self.search_state.number_draft.is_none()
                    {
                        let index = self.session_manager.active_index();
                        let available =
                            self.clipboard.is_some()
                                && self.session_manager.sessions().get(index).is_some_and(
                                    |session| {
                                        session.terminal.try_lock().is_some_and(|terminal| {
                                            self.search_state.can_copy_find(
                                                &terminal,
                                                index,
                                                &session.metadata.session_id,
                                            )
                                        })
                                    },
                                );
                        if let Some(part) =
                            find_copy_controls(ui, &self.search_state, shortcuts, available)
                        {
                            self.copy_find_result(part);
                            refocus_find_query(ctx, query_id);
                            ctx.request_repaint();
                        }
                    }
                    if let Some(mut before) = query_events {
                        ui.input_mut(|i| {
                            before.append(&mut i.events);
                            i.events = before;
                        });
                    }
                    // 显示错误信息（如正则表达式错误）
                    if let Some(error) = &self.search_state.error_message {
                        ui.label(
                            egui::RichText::new(crate::search::find_error_summary(error))
                                .size(crate::theme::workspace_font_size(ui))
                                .color(egui::Color32::from_rgb(252, 148, 148)),
                        )
                        .on_hover_ui(|ui| {
                            ui.set_max_width((search_width - 16.0).clamp(1.0, 280.0));
                            ui.add(egui::Label::new(error).wrap());
                        });
                    } else if let Some(message) = &self.search_state.projection_message {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(message)
                                    .size(crate::theme::workspace_font_size(ui))
                                    .color(egui::Color32::from_rgb(245, 198, 118)),
                            );
                            if self.search_state.hidden_projection_zone.is_some()
                                && ui.button("Reveal match").clicked()
                            {
                                reveal_hidden_match = true;
                            }
                        });
                    } else if let Some(message) = self.search_state.limit_message() {
                        ui.label(
                            egui::RichText::new(message)
                                .size(crate::theme::workspace_font_size(ui))
                                .color(egui::Color32::from_rgb(245, 198, 118)),
                        );
                    }
                });
            if reveal_hidden_match {
                self.reveal_hidden_search_match();
                self.search_state.search_focused = true;
            }
        }

        // 命令调色板 UI（中央弹窗）
        let mut clicked_palette_command = None;
        let mut quick_copy = None;
        let mut quick_refresh = false;
        let mut hovered_palette_index = None;
        let mut accepted_ask_ai = None;
        let mut accepted_tab = None;
        if self.command_palette.tab_picker.is_some() {
            let choices = self.tab_switch_choices();
            self.command_palette.refresh_tab_choices(choices);
        }
        let palette_pointer_moved = ctx.input(|input| input.pointer.delta() != egui::Vec2::ZERO);
        if self.command_palette.is_open {
            let screen_rect = ctx.viewport_rect();
            let palette_width = (screen_rect.width() - 32.0).clamp(1.0, 720.0);
            let (palette_top, bottom) =
                if self.command_palette.quick_select.is_some() && screen_rect.height() < 300.0 {
                    (8.0, 8.0)
                } else {
                    ((screen_rect.height() * 0.10).clamp(8.0, 48.0), 20.0)
                };
            let palette_height = (screen_rect.height() - palette_top - bottom).clamp(1.0, 520.0);
            let ask_ai_mode = self.command_palette.ask_ai_mode();

            egui::Window::new("Command Palette")
                .id(self.command_palette.window_id())
                .title_bar(false)
                .resizable(false)
                .movable(false)
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, palette_top))
                .fixed_size([palette_width, palette_height])
                .frame(crate::theme::workspace_frame(8))
                .show(ctx, |ui| {
                    // 搜索输入框
                    ui.horizontal(|ui| {
                        if self.command_palette.quick_select.is_some() {
                            if ui.available_width() >= 26.0 * crate::theme::workspace_font_size(ui) {
                                ui.strong("Quick Select");
                            }
                            quick_refresh = ui.add_enabled(
                                self.command_palette.can_refresh_quick_select(),
                                egui::Button::new("Refresh").small(),
                            )
                                .on_hover_text("Refresh terminal snapshot (F5)")
                                .clicked();
                        } else if self.command_palette.tab_picker.is_some() {
                            ui.strong("Switch Tab");
                        } else {
                            ui.label(if ask_ai_mode { "✨" } else { "🔍" });
                        }
                        self.command_palette.query_edit(ui);
                    });

                    ui.separator();
                    let ready = self.command_palette.query_ready(ctx);
                    if !ready {
                        // The query remains editable, but a result row or a
                        // copy button must not activate an unfinished draft.
                        quick_refresh = false;
                        ui.disable();
                    }

                    let font_size = crate::theme::workspace_font_size(ui);
                    let compact_palette = ui.available_width() < (26.0 * font_size).max(480.0)
                        || palette_height < 12.0 * font_size;
                    if self.command_palette.quick_select.is_none()
                        && self.command_palette.tab_picker.is_none()
                        && !self.command_palette.ask_ai_mode()
                        && palette_height >= 14.0 * font_size
                        && ui.available_width() >= 16.0 * font_size
                    {
                        self.command_palette.category_bar(ui);
                        ui.separator();
                    }
                    let list_height = (ui.available_height() - 1.8 * font_size).max(1.0);
                    if self.command_palette.quick_select.is_some() {
                        (hovered_palette_index, quick_copy) = quick_select_results(
                            ui,
                            &mut self.command_palette,
                            &self.keybindings,
                            compact_palette,
                            palette_pointer_moved,
                        );
                        return;
                    }
                    if self.command_palette.tab_picker.is_some() {
                        (hovered_palette_index, accepted_tab)=tab_switch_results(ui,&mut self.command_palette,palette_pointer_moved);
                        return;
                    }
                    let ask_ai_mode = self.command_palette.ask_ai_mode();
                    let ask_ai_request = self.command_palette.ask_ai_request();
                    let ask_ai_too_large = self.command_palette.ask_ai_request_too_large();
                    let accent = crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT);
                    let border_color = crate::glass_shell::rgba(crate::glass_shell::token::BORDER);
                    let result_count = if ask_ai_mode {
                        usize::from(ask_ai_request.is_some())
                    } else {
                        self.command_palette.ranked_commands().len()
                    };
                    if ask_ai_mode {
                        // anvil/forge 的 Ask-AI 模式：固定命令列表被替换为一条
                        // AI 行。Enter/点击只起草命令供审阅——绝不直接执行。
                        match ask_ai_request {
                            Some(request) => {
                                let row = egui::Frame::NONE
                                    .fill(egui::Color32::from_rgba_unmultiplied(92, 126, 240, 26))
                                    .stroke(egui::Stroke::new(
                                        1.0,
                                        egui::Color32::from_rgba_unmultiplied(120, 152, 255, 110),
                                    ))
                                    .corner_radius(egui::CornerRadius::same(6))
                                    .inner_margin(egui::Margin::symmetric(10, 8))
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            egui::Frame::NONE
                                                .fill(egui::Color32::from_rgba_unmultiplied(
                                                    130, 145, 255, 42,
                                                ))
                                                .corner_radius(egui::CornerRadius::same(8))
                                                .inner_margin(egui::Margin::symmetric(6, 2))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        egui::RichText::new("Ask AI")
                                                            .strong()
                                                            .size(
                                                                (crate::theme::workspace_font_size(ui) - 1.0)
                                                                    .max(9.0),
                                                            )
                                                            .color(egui::Color32::from_rgb(
                                                                178, 194, 255,
                                                            )),
                                                    );
                                                });
                                            ui.vertical(|ui| {
                                                ui.label(
                                                    egui::RichText::new(format!("Ask AI: {request}"))
                                                        .strong(),
                                                );
                                                ui.label(
                                                    egui::RichText::new(
                                                        "Draft a shell command with the configured AI provider; the result is inserted for review only and never runs automatically",
                                                    )
                                                    .size(crate::theme::workspace_font_size(ui))
                                                    .color(ui.visuals().weak_text_color()),
                                                );
                                            });
                                        });
                                    });
                                let click_response = ui
                                    .interact(
                                        row.response.rect,
                                        self.command_palette.ask_ai_row_id(&request),
                                        egui::Sense::click(),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                                if click_response.clicked() {
                                    accepted_ask_ai = Some(request);
                                }
                            }
                            None if ask_ai_too_large => {
                                // Fail closed and say so: core would elide the
                                // middle of a request this long, so the draft
                                // would answer an instruction with a hole in it.
                                ui.colored_label(
                                    ui.visuals().error_fg_color,
                                    format!(
                                        "AI request is too large ({} KiB limit)",
                                        crate::command_palette::MAX_AI_QUERY_BYTES / 1024
                                    ),
                                );
                            }
                            None => {
                                ui.add_space(18.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        egui::RichText::new(
                                            "Describe the command you want after the ? — e.g. ? find large files",
                                        )
                                        .color(ui.visuals().weak_text_color()),
                                    );
                                });
                            }
                        }
                    } else {
                        // 命令列表
                        let scroll_to_selected = self.command_palette.take_scroll_to_selected();
                        let list_resized = ctx.data_mut(|data| {
                            let id = egui::Id::new("command-palette-list-size");
                            let size = egui::vec2(palette_width, list_height);
                            let changed = data
                                .get_temp::<egui::Vec2>(id)
                                .is_some_and(|previous| previous != size);
                            data.insert_temp(id, size);
                            changed
                        });
                        // Borrow command rows while reusing the geometry allocation.
                        let mut page = std::mem::take(&mut self.command_palette.viewport);
                        page.reset(list_height);
                        let results = self.command_palette.ranked_commands();
                        let localized = !self.command_palette.search_query.is_ascii();
                        let shortcuts = self.palette_shortcuts.labels(&self.keybindings);
                        let selected_index = self.command_palette.selected_index;

                        egui::ScrollArea::vertical()
                            .max_height(list_height)
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 3.0;
                                for (idx, (cmd_info, _score)) in results.enumerate() {
                                    let is_selected = idx == selected_index;
                                    let command_id = self.command_palette.ranked_command_id(idx)
                                        .expect("ranked command has a catalog ID");
                                    let row_id =
                                        self.command_palette.command_row_id(&cmd_info.command);
                                    let current_wallpaper = matches!(cmd_info.command, crate::keybindings::Command::WallpaperSet(theme) if theme==self.config.welcome_theme);
                                    let name = match self.command_palette.ranked_chinese_name(idx) {
                                        _ if current_wallpaper => egui::RichText::new(format!("{} · Current / 当前", cmd_info.name)),
                                        Some(_) if matches!(cmd_info.command,crate::keybindings::Command::WallpaperSet(_))=>egui::RichText::new(&cmd_info.name),
                                        Some(title) if localized => {
                                            egui::RichText::new(format!("{title} · {}", cmd_info.name))
                                        }
                                        _ => egui::RichText::new(&cmd_info.name),
                                    }.strong();

                                    let item_response = egui::Frame::NONE
                                        .fill(if is_selected {
                                            ui.visuals().selection.bg_fill
                                        } else {
                                            egui::Color32::TRANSPARENT
                                        })
                                        .corner_radius(egui::CornerRadius::same(6))
                                        .inner_margin(egui::Margin {
                                            left: 10,
                                            right: 8,
                                            top: 5,
                                            bottom: 5,
                                        })
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width());
                                            if compact_palette {
                                                ui.add(
                                                    egui::Label::new(name)
                                                    .wrap()
                                                    .selectable(false),
                                                );
                                                return;
                                            }

                                            ui.horizontal_top(|ui| {
                                                let labels_width = ui.available_width() * 0.72;
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(labels_width, 0.0),
                                                    egui::Layout::top_down(egui::Align::Min),
                                                    |ui| {
                                                        ui.set_width(labels_width);
                                                        ui.add(
                                                            egui::Label::new(name)
                                                            .wrap()
                                                            .selectable(false),
                                                        );
                                                        ui.add(
                                                            egui::Label::new(
                                                                egui::RichText::new(&cmd_info.description)
                                                                    .size(font_size)
                                                                    .color(ui.visuals().weak_text_color()),
                                                            )
                                                            .wrap()
                                                            .selectable(false),
                                                        );
                                                    },
                                                );

                                                let binding = shortcuts.get(command_id)
                                                    .map_or(command_id, String::as_str);
                                                ui.vertical(|ui| {
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(cmd_info.category.name())
                                                                .size((font_size - 1.0).max(9.0))
                                                                .color(ui.visuals().weak_text_color()),
                                                        )
                                                        .truncate()
                                                        .selectable(false),
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(binding)
                                                                .monospace()
                                                                .size((font_size - 1.0).max(9.0)),
                                                        )
                                                        .truncate()
                                                        .selectable(false),
                                                    );
                                                });
                                            });
                                        });

                                    let row_rect = item_response.response.rect;
                                    page.record(row_rect.top(), row_rect.bottom());
                                    if is_selected {
                                        let bar = egui::Rect::from_min_max(
                                            row_rect.min + egui::vec2(1.0, 4.0),
                                            egui::pos2(
                                                row_rect.left() + 4.0,
                                                row_rect.bottom() - 4.0,
                                            ),
                                        );
                                        ui.painter().rect_filled(bar, 2.0, accent);
                                    }

                                    // Keep the active row in view after navigation or resizing.
                                    if is_selected && (scroll_to_selected || list_resized) {
                                        let align = if row_rect.height() > list_height {
                                            egui::Align::Min
                                        } else {
                                            egui::Align::Center
                                        };
                                        item_response.response.scroll_to_me(Some(align));
                                    }

                                    let click_response = ui
                                        .interact(row_rect, row_id, egui::Sense::click())
                                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                                    let click_response = click_response.on_hover_ui(|ui| {
                                        if compact_palette {
                                            ui.label(&cmd_info.description);
                                        }
                                        ui.monospace(command_id);
                                    });
                                    if !is_selected && click_response.hovered() {
                                        ui.painter().rect_stroke(
                                            row_rect,
                                            egui::CornerRadius::same(6),
                                            egui::Stroke::new(1.0, border_color),
                                            egui::StrokeKind::Inside,
                                        );
                                    }
                                    if click_response.hovered() && palette_pointer_moved {
                                        hovered_palette_index = Some(idx);
                                    }
                                    if click_response.clicked() {
                                        clicked_palette_command = Some(cmd_info.command.clone());
                                    }
                                }

                                // 如果没有结果
                                if result_count == 0 {
                                    ui.add_space(28.0);
                                    ui.vertical_centered(|ui| {
                                        ui.label(
                                            egui::RichText::new("No commands found")
                                                .color(ui.visuals().weak_text_color()),
                                        );
                                        ui.label(self.command_palette.empty_result_hint());
                                    });
                                }
                            });
                        self.command_palette.viewport = page;
                    }

                    ui.separator();
                    ui.horizontal(|ui| {
                        if !ready {
                            ui.weak("Finish or edit the search");
                            return;
                        }
                        let hints = if ask_ai_mode {
                            "Enter Draft command · Esc Cancel"
                        } else if result_count == 0 {
                            "Ctrl+A Edit search · Esc Cancel"
                        } else {
                            "↑↓ Navigate · PgUp/PgDn Page · Enter Execute · Ctrl+Enter Copy ID · Esc Cancel"
                        };
                        let count_text = if ask_ai_mode {
                            "AI mode".to_owned()
                        } else if result_count > 1 {
                            format!("{} / {result_count}", self.command_palette.selected_index + 1)
                        } else if result_count == 1 {
                            "1 command".to_owned()
                        } else {
                            format!("{result_count} commands")
                        };
                        let count = ui.label(
                            egui::RichText::new(count_text)
                                .size((font_size - 0.5).max(9.0))
                                .color(ui.visuals().weak_text_color()),
                        );
                        if compact_palette {
                            count.on_hover_text(hints);
                            if !ask_ai_mode && result_count > 0 {
                                ui.add(egui::Label::new(egui::RichText::new("Ctrl+Enter Copy ID").weak().small()).truncate());
                            }
                        } else {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(hints)
                                        .size((font_size - 1.0).max(9.0))
                                        .color(ui.visuals().weak_text_color()),
                                )
                                .truncate(),
                            );
                        }
                    });
                });
        }

        // A copy must never turn into a launch if a click or IME edit arrives
        // with it, even when that edit leaves no valid command to copy.
        let ctrl_enter = self.command_palette.ctrl_enter_pending();
        if ctrl_enter {
            clicked_palette_command = None;
            accepted_ask_ai = None;
        }
        if let Some(action) = self.command_palette.take_confirm_action() {
            match action {
                command_palette::PaletteAction::QuickCopy(id) if ctrl_enter => {
                    self.finish_palette_id_copy(ctx, &id);
                }
                command_palette::PaletteAction::Command(command) => {
                    clicked_palette_command = Some(command);
                    accepted_ask_ai = None;
                }
                command_palette::PaletteAction::QuickCopy(value) => {
                    quick_copy = Some(value);
                }
                command_palette::PaletteAction::AskAi(request) => {
                    accepted_ask_ai = Some(request);
                    clicked_palette_command = None;
                }
                command_palette::PaletteAction::SwitchTab(target, query) => {
                    accepted_tab = Some((target, query));
                    clicked_palette_command = None;
                    accepted_ask_ai = None;
                }
            }
        }
        if let Some(index) = hovered_palette_index {
            self.command_palette.selected_index = index;
        }
        if quick_refresh {
            self.refresh_quick_select(ctx);
        } else if let Some(text) = quick_copy {
            self.finish_quick_select(ctx, text);
        }
        if let Some(request) = accepted_ask_ai {
            self.command_palette.close();
            self.start_ai_command_suggestion(request);
        }
        if let Some((target, query)) = accepted_tab {
            self.finish_tab_switcher(ctx, target, query);
        }
        if let Some(command) = clicked_palette_command {
            self.dispatch_palette_command(ctx, command);
        }

        // 历史命令选择器（history:picker）：与命令面板同款的中央浮层。
        // Enter/点击只回填提示符，绝不执行。
        if let Some(state) = self.history_picker.as_mut() {
            if let Some(action) = draw_history_picker(ctx, state, &self.current_theme) {
                match action {
                    HistoryPickerAction::Refresh => {
                        if let Some(path) = state.source_path().map(std::path::Path::to_owned) {
                            self.refresh_history_library(path);
                        }
                    }
                    HistoryPickerAction::CopyDirectory(directory) => {
                        let target = state.target_session_id().map(str::to_owned);
                        let current = self
                            .session_manager
                            .sessions()
                            .get(self.session_manager.active_index());
                        let allowed =
                            current.is_some_and(|session| {
                                target.as_deref() == Some(session.metadata.session_id.as_str())
                                    && session.shell.view_attached()
                            }) && !self.tabs.flags(self.tabs.active_index()).private_title;
                        if !allowed {
                            self.set_status("The original history pane is unavailable or private");
                        } else {
                            match self
                                .clipboard
                                .as_ref()
                                .map(|clipboard| clipboard.copy(&directory))
                            {
                                Some(Ok(())) => self.set_status("Copied recorded directory"),
                                Some(Err(_)) => self.set_status(
                                    "Copy failed. Check the system clipboard and try again.",
                                ),
                                None => self.set_status("Clipboard is unavailable"),
                            }
                        }
                    }
                    HistoryPickerAction::Copy(command) => {
                        match self
                            .clipboard
                            .as_ref()
                            .map(|clipboard| clipboard.copy(&command))
                        {
                            Some(Ok(())) => {
                                self.history_picker = None;
                                self.set_status("Copied history command");
                            }
                            Some(Err(_)) => self.set_status(
                                "Copy failed. Check the system clipboard and try again.",
                            ),
                            None => self.set_status("Clipboard is unavailable"),
                        }
                    }
                    HistoryPickerAction::Fill(command) => {
                        let target = state.target_session_id().map(str::to_owned);
                        self.history_picker = None;
                        self.fill_prompt_with_history_command(&command, target.as_deref());
                    }
                    HistoryPickerAction::Close => self.history_picker = None,
                }
            }
        }

        if let Some(state) = self.workflow_picker.as_mut() {
            if let Some(action) = draw_workflow_picker(ctx, state, &self.current_theme) {
                match action {
                    WorkflowPickerAction::Close => self.workflow_picker = None,
                    WorkflowPickerAction::Accept(workflow) => {
                        self.workflow_picker_accept(workflow, false)
                    }
                    WorkflowPickerAction::Copy(workflow) => {
                        self.workflow_picker_accept(workflow, true)
                    }
                    WorkflowPickerAction::Refresh => self.refresh_workflow_library(),
                }
            }
        }
        if let Some(state) = self.workflow_args.as_mut() {
            match draw_workflow_args(ctx, state, &self.current_theme) {
                Some(WorkflowArgsAction::Cancel) => self.workflow_args = None,
                Some(WorkflowArgsAction::Submit) => self.submit_workflow_args(),
                Some(WorkflowArgsAction::Copy) => self.copy_workflow_args(),
                None => {}
            }
        }

        // 跨块搜索选择器(block:search):与命令面板同款的中央浮层。
        let mut clicked_hit_target = None;
        let mut clicked_bookmark_target = None;
        let mut clicked_bookmark_preserve_focus = false;
        let mut hovered_hit_index = None;
        let mut focused_hit_index = None;
        let mut restored_bookmark_focus = false;
        let block_search_pointer_moved =
            ctx.input(|input| input.pointer.delta() != egui::Vec2::ZERO);
        if self.block_search.is_open {
            // Hits always describe the active session, finalized-record
            // version, query and filter. Query edits only rescan the cache;
            // pane changes and new/evicted completed blocks rebuild it.
            // This is cheap when current: it compares the stable finalized-
            // record version and query, then returns without touching output
            // text. A completed block (including same-length deque rotation)
            // rebuilds the bounded index before any old hit can be accepted.
            self.refresh_block_search_hits();
            if self.block_search.is_loading()
                || self.block_search.record_version.is_none()
                || self.block_search.computed_query.as_deref()
                    != Some(self.block_search.query.as_str())
            {
                ctx.request_repaint_after(std::time::Duration::from_millis(16));
            }

            let active_index = self.session_manager.active_index();
            let picker_session_id = self.block_search.session_id.clone();
            let bookmarked_sequences = picker_session_id
                .as_deref()
                .and_then(|session_id| self.block_bookmarks.get(session_id))
                .cloned()
                .unwrap_or_default();
            // "Is any bookmark still on a live block?" is the one question the
            // cache cannot answer: it distinguishes a bookmark whose block has
            // been evicted from one whose text simply is not indexed, and the
            // two produce different empty-state messages. Answer it by
            // scanning the deque, which allocates nothing, instead of by
            // materializing every completed record's id.
            let (pane_has_prompt_marks, has_live_bookmarks) = self
                .session_manager
                .sessions()
                .get(active_index)
                .map(|session| {
                    let terminal = session.terminal.lock();
                    let live_bookmarks = picker_session_id.as_deref()
                        == Some(session.metadata.session_id.as_str())
                        && terminal.command_records().iter().any(|record| {
                            record.complete && bookmarked_sequences.contains(&record.sequence)
                        });
                    (terminal.has_prompt_marks(), live_bookmarks)
                })
                .unwrap_or_default();
            let live_record_sequences = std::sync::Arc::clone(&self.block_search.record_sequences);
            let has_bookmarked_indexed_text = block_search_bookmarks_have_indexed_text(
                &self.block_search.cache,
                &live_record_sequences,
                &bookmarked_sequences,
                self.block_search.scope,
            );
            let pane_has_completed_blocks = self
                .block_search
                .record_version
                .is_some_and(|version| version.len > 0);

            let picker_rect = history_picker_rect(ctx.content_rect());
            let compact_controls = picker_rect.height() < 340.0;
            let mut intent_control_focused = false;
            let mut history_action = None;

            egui::Window::new("Block Search")
                .title_bar(false)
                .resizable(false)
                .movable(false)
                .fixed_rect(picker_rect)
                .frame(crate::theme::workspace_frame(8))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("🔍");
                        let search_response = ui.add_sized(
                            [ui.available_width(), ui.spacing().interact_size.y],
                            crate::edit_guard::query_widget(
                                egui::TextEdit::singleline(&mut self.block_search.query)
                                    .hint_text("Search block commands and output…"),
                            ),
                        );
                        if search_response.changed() {
                            self.block_search.query =
                                crate::block_mode::bounded_block_search_query(std::mem::take(
                                    &mut self.block_search.query,
                                ));
                            self.refresh_block_search_hits();
                        }
                        if self.block_search.needs_focus {
                            search_response.request_focus();
                            self.block_search.needs_focus = false;
                            self.block_search.needs_bookmark_focus = false;
                        }
                    });

                    // Short windows retain every control and the virtualized
                    // result list. Compact labels keep two control rows usable.
                    ui.horizontal_wrapped(|ui| {
                        if compact_controls {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            ui.spacing_mut().button_padding.x = 3.0;
                        }
                        if !compact_controls {
                            ui.label(egui::RichText::new("Match").small());
                        }
                        let case_button = block_search_control(ui, "match-case", "Aa", Some(self.block_search.case_sensitive))
                            .on_hover_text("Match case");
                        let regex_button = block_search_control(ui, "match-regex", ".*", Some(self.block_search.regex))
                            .on_hover_text("Regular expression");
                        let whole_word_button = block_search_control(ui, "match-word", "W", Some(self.block_search.whole_word))
                            .on_hover_text("Match whole words");
                        case_button.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Button,
                                true,
                                self.block_search.case_sensitive,
                                "Match case (Ctrl+I)",
                            )
                        });
                        regex_button.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Button,
                                true,
                                self.block_search.regex,
                                "Regular expression (Ctrl+R)",
                            )
                        });
                        whole_word_button.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Button,
                                true,
                                self.block_search.whole_word,
                                "Match whole words (Ctrl+W)",
                            )
                        });
                        intent_control_focused |= case_button.has_focus()
                            || regex_button.has_focus()
                            || whole_word_button.has_focus();
                        if case_button.clicked() {
                            self.block_search.case_sensitive = !self.block_search.case_sensitive;
                            self.block_search.computed_query = None;
                            self.block_search.needs_focus = true;
                            self.refresh_block_search_hits();
                        }
                        if regex_button.clicked() {
                            self.block_search.regex = !self.block_search.regex;
                            self.block_search.computed_query = None;
                            self.block_search.needs_focus = true;
                            self.refresh_block_search_hits();
                        }
                        if whole_word_button.clicked() {
                            self.block_search.whole_word = !self.block_search.whole_word;
                            self.block_search.computed_query = None;
                            self.block_search.needs_focus = true;
                            self.refresh_block_search_hits();
                        }
                        let refresh_button = block_search_control(ui, "refresh", if compact_controls { "↻" } else { "Refresh" }, None)
                            .on_hover_text("Refresh block search results (F5)");
                        refresh_button.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                true,
                                "Refresh block search results (F5)",
                            )
                        });
                        intent_control_focused |= refresh_button.has_focus();
                        if refresh_button.clicked() {
                            self.block_search_manual_refresh();
                        }
                        let reset_button = block_search_control(ui, "reset", if compact_controls { "↺" } else { "Reset" }, None)
                            .on_hover_text("Reset query, matching options, scope, and filters");
                        reset_button.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                true,
                                "Reset block search intent (Ctrl+Shift+U)",
                            )
                        });
                        intent_control_focused |= reset_button.has_focus();
                        if reset_button.clicked() {
                            self.block_search.reset_intent();
                            self.refresh_block_search_hits();
                        }
                        if compact_controls {
                            ui.separator();
                        } else {
                            ui.end_row();
                            ui.label(egui::RichText::new("Scope").small());
                        }
                        for (label, scope) in [
                            ("All", crate::block_mode::BlockSearchScope::All),
                            ("Cmd", crate::block_mode::BlockSearchScope::Command),
                            ("Out", crate::block_mode::BlockSearchScope::Output),
                        ] {
                            let scope_button = block_search_control(ui, ("scope", label), label,
                                Some(self.block_search.scope == scope));
                            scope_button.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::Button,
                                    true,
                                    self.block_search.scope == scope,
                                    format!("Search scope: {label}"),
                                )
                            });
                            intent_control_focused |= scope_button.has_focus();
                            if scope_button.clicked() {
                                self.block_search.scope = scope;
                                self.block_search.computed_query = None;
                                self.block_search.needs_focus = true;
                                self.refresh_block_search_hits();
                            }
                        }
                    });

                    ui.horizontal_wrapped(|ui| {
                        for (label, filter) in [
                            ("All", crate::block_search::BlockSearchFilter::All),
                            ("Failed", crate::block_search::BlockSearchFilter::Failed),
                            ("Slow", crate::block_search::BlockSearchFilter::Slow),
                            (
                                "Bookmarked",
                                crate::block_search::BlockSearchFilter::Bookmarked,
                            ),
                            (
                                "Background",
                                crate::block_search::BlockSearchFilter::Background,
                            ),
                        ] {
                            let display_label = if compact_controls {
                                match filter {
                                    crate::block_search::BlockSearchFilter::Bookmarked => "★",
                                    _ => label,
                                }
                            } else { label };
                            let filter_button = block_search_control(ui, ("filter", label), display_label,
                                Some(self.block_search.filter == filter)).on_hover_text(format!("Block filter: {label}"));
                            filter_button.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::Button,
                                    true,
                                    self.block_search.filter == filter,
                                    format!("Block filter: {label}"),
                                )
                            });
                            intent_control_focused |= filter_button.has_focus();
                            if filter_button.clicked() {
                                self.block_search.filter = filter;
                                self.block_search.computed_query = None;
                                self.block_search.needs_focus = true;
                                self.refresh_block_search_hits();
                            }
                        }
                    });

                    let (action, focused) = block_search_history_controls(ui, &self.block_search);
                    history_action = action;
                    intent_control_focused |= focused;
                    ui.separator();
                    let query_error = self.block_search.query_error.clone();
                    if let Some(error) = &query_error {
                        let label = egui::Label::new(
                            egui::RichText::new(error)
                                .small()
                                .color(egui::Color32::from_rgb(252, 148, 148)),
                        );
                        ui.add(if compact_controls { label.truncate() } else { label.wrap() })
                            .on_hover_text(error);
                    } else {
                        ui.label(
                            egui::RichText::new(self.block_search.count_label())
                                .small()
                                .color(ui.visuals().weak_text_color()),
                        );
                    }

                    // Give ScrollArea the complete row count while it builds
                    // widgets only for the visible range. Pre-slicing around
                    // the keyboard highlight made the scrollbar describe just
                    // that slice, so pointer users could not jump to later
                    // results in a broad query.
                    let block_search_row_height = ui.text_style_height(&egui::TextStyle::Body) * 2.0 + 10.0;
                    let hit_count = if query_error.is_none() {
                        self.block_search.hits.len()
                    } else {
                        0
                    };
                    let selected_index = self.block_search.selected_index;
                    let query_is_empty = self.block_search.query.trim().is_empty();
                    const FULL_HELP: &str = "F5 Refresh  ↑↓ Navigate  Enter Jump  Shift+Enter Jump & Next  Ctrl+Shift+B Bookmark  Ctrl+U Clear  Ctrl+Shift+U Reset  Esc Close";
                    let help = if compact_controls {
                        "↑↓ Navigate · Enter Jump · Esc Close"
                    } else { FULL_HELP };
                    let help_height = ui.painter().layout(
                        help.to_owned(), egui::FontId::proportional(crate::theme::workspace_font_size(ui)),
                        ui.visuals().weak_text_color(), ui.available_width(),
                    ).size().y;
                    let list_height = (ui.available_height() - help_height
                        - ui.spacing().item_spacing.y * 2.0 - 8.0).max(1.0);
                    let scroll_to_selected =
                        std::mem::take(&mut self.block_search.scroll_to_selected);

                    if hit_count > 0 {
                        let mut scroll = block_search_result_scroll_area(list_height);
                        // Pointer movement wins if both devices act in one
                        // frame. A stationary cursor cannot cancel keyboard
                        // traversal simply because recentering moved a row
                        // underneath it.
                        if scroll_to_selected && !block_search_pointer_moved {
                            let stride =
                                block_search_row_height + ui.spacing().item_spacing.y;
                            scroll = scroll.vertical_scroll_offset(
                                crate::block_mode::block_search_centered_scroll_offset(
                                    hit_count,
                                    selected_index,
                                    stride,
                                    list_height,
                                ),
                            );
                        }
                        scroll.show_rows(
                            ui,
                            block_search_row_height,
                            hit_count,
                            |ui, row_range| {
                                for idx in row_range {
                                    let Some(hit) = self.block_search.hits.get(idx) else {
                                        continue;
                                    };
                                    let is_selected = idx == selected_index;
                                    let width = ui.available_width();
                                    let (rect, _) = ui.allocate_exact_size(
                                        egui::vec2(width, block_search_row_height),
                                        egui::Sense::hover(),
                                    );
                                    let bookmark_width = 30.0;
                                    let row_rect = egui::Rect::from_min_max(
                                        rect.min,
                                        egui::pos2(rect.right() - bookmark_width, rect.bottom()),
                                    );
                                    let bookmark_rect = egui::Rect::from_min_max(
                                        egui::pos2(row_rect.right(), rect.top()),
                                        rect.max,
                                    );
                                    let record_version = self
                                        .block_search
                                        .record_version
                                        .unwrap_or_default();
                                    let stable_row_identity = block_search_row_widget_identity(
                                        picker_session_id.as_deref().unwrap_or_default(),
                                        record_version,
                                        hit,
                                    );
                                    let response = ui.interact(
                                        row_rect,
                                        ui.make_persistent_id((
                                            "block-search-result",
                                            stable_row_identity,
                                        )),
                                        egui::Sense::click(),
                                    );
                                    let accent = crate::glass_shell::paint_color(
                                        crate::glass_shell::color::ACCENT,
                                    );
                                    if is_selected {
                                        ui.painter().rect_filled(
                                            rect,
                                            4.0,
                                            ui.visuals().selection.bg_fill,
                                        );
                                        let bar = egui::Rect::from_min_max(
                                            rect.min + egui::vec2(1.0, 3.0),
                                            egui::pos2(rect.left() + 4.0, rect.bottom() - 3.0),
                                        );
                                        ui.painter().rect_filled(bar, 2.0, accent);
                                    } else if response.hovered() {
                                        ui.painter().rect_filled(
                                            rect,
                                            4.0,
                                            ui.visuals().widgets.hovered.weak_bg_fill,
                                        );
                                    }

                                    let content_rect = row_rect.shrink2(egui::vec2(8.0, 2.0));
                                    ui.scope_builder(
                                        egui::UiBuilder::new()
                                            .max_rect(content_rect)
                                            .layout(egui::Layout::left_to_right(
                                                egui::Align::Center,
                                            )),
                                        |ui| {
                                            block_search_result_display_labels(ui);
                                            let (marker, marker_color) = match hit.line_no {
                                                Some(line_no) => (
                                                    if self.block_search.raw.displayed { "RAW".to_owned() } else { format!("L{line_no}") },
                                                    egui::Color32::from_rgb(245, 198, 114),
                                                ),
                                                None => (
                                                    "cmd".to_string(),
                                                    egui::Color32::from_rgb(168, 196, 255),
                                                ),
                                            };
                                            egui::Frame::NONE
                                                .fill(marker_color.gamma_multiply(0.16))
                                                .stroke(egui::Stroke::new(
                                                    1.0,
                                                    marker_color.gamma_multiply(0.36),
                                                ))
                                                .corner_radius(egui::CornerRadius::same(4))
                                                .inner_margin(egui::Margin::symmetric(5, 1))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        egui::RichText::new(marker)
                                                            .monospace()
                                                            .size(
                                                                (crate::theme::workspace_font_size(ui)
                                                                    - 1.0)
                                                                    .max(9.0),
                                                            )
                                                            .color(marker_color),
                                                    );
                                                });

                                            let text_width = ui.available_width();
                                            ui.vertical(|ui| {
                                                ui.add_sized(
                                                    [text_width, 18.0],
                                                    egui::Label::new(
                                                        egui::RichText::new(&hit.line_text)
                                                            .monospace()
                                                            .strong(),
                                                    )
                                                    .truncate(),
                                                );
                                                let context = if hit.is_output_line {
                                                    let owner = if hit.command_preview.is_empty() {
                                                        "(no command)"
                                                    } else {
                                                        hit.command_preview.as_str()
                                                    };
                                                    hit.line_no.map_or_else(
                                                        || owner.to_string(),
                                                        |line_no| if self.block_search.raw.displayed { format!("{owner} · retained output") } else { format!("{owner} · L{line_no}") },
                                                    )
                                                } else {
                                                    "command".to_string()
                                                };
                                                let weak = ui.visuals().weak_text_color();
                                                ui.add_sized(
                                                    [text_width, 14.0],
                                                    egui::Label::new(
                                                        egui::RichText::new(context)
                                                            .monospace()
                                                            .size(crate::theme::workspace_font_size(ui))
                                                            .color(weak),
                                                    )
                                                    .truncate(),
                                                );
                                            });
                                        },
                                    );
                                    ui.painter().line_segment(
                                        [rect.left_bottom(), rect.right_bottom()],
                                        ui.visuals().widgets.noninteractive.bg_stroke,
                                    );

                                    let bookmarked = block_search_record_is_bookmarked(
                                        &hit.record_id,
                                        &live_record_sequences,
                                        &bookmarked_sequences,
                                    );
                                    let bookmark_hover_label = if bookmarked {
                                        "Remove bookmark from this block"
                                    } else {
                                        "Bookmark this block for this running session"
                                    };
                                    let bookmark_accessible_label = if self.block_search.raw.displayed {
                                        format!("{} block bookmark; retained output result {} of {}", if bookmarked { "Remove" } else { "Add" }, idx + 1, hit_count)
                                    } else {
                                        block_search_bookmark_accessible_label(
                                            hit,
                                            idx,
                                            hit_count,
                                            bookmarked,
                                        )
                                    };
                                    let bookmark_response = block_search_bookmark_button(
                                        ui,
                                        ui.make_persistent_id((
                                            "block-search-bookmark",
                                            stable_row_identity,
                                        )),
                                        bookmark_rect.shrink2(egui::vec2(2.0, 4.0)),
                                        bookmarked,
                                        &bookmark_accessible_label,
                                    )
                                    .on_hover_text(bookmark_hover_label);
                                    if self.block_search.needs_bookmark_focus && is_selected {
                                        bookmark_response.request_focus();
                                        restored_bookmark_focus = true;
                                    }
                                    let bookmark_has_focus = bookmark_response.has_focus();
                                    intent_control_focused |= bookmark_has_focus;
                                    if block_search_bookmark_owns_selection(&bookmark_response) {
                                        // Tab focus and AccessKit focus/Click are
                                        // explicit row choices. Keep picker-wide
                                        // shortcuts, count text and refresh anchors
                                        // aligned with the star being operated.
                                        focused_hit_index = Some(idx);
                                    }
                                    if bookmark_response.clicked() {
                                        clicked_bookmark_target =
                                            Some(self.block_search.bookmark_target(idx));
                                        clicked_bookmark_preserve_focus = !bookmark_response
                                            .clicked_by(egui::PointerButton::Primary);
                                    }

                                    let response = response
                                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                                    let row_accessible_label = if self.block_search.raw.displayed {
                                        format!("Result {} of {}; retained output; {}", idx + 1, hit_count, hit.line_text)
                                    } else if hit.is_output_line {
                                        let owner = if hit.command_preview.is_empty() {
                                            "a commandless block"
                                        } else {
                                            hit.command_preview.as_str()
                                        };
                                        hit.line_no.map_or_else(
                                            || {
                                                format!(
                                                    "Result {} of {}; {}; output for {owner}",
                                                    idx + 1,
                                                    hit_count,
                                                    hit.line_text,
                                                )
                                            },
                                            |line_no| {
                                                format!(
                                                    "Result {} of {}; {}; output line {line_no} for {owner}",
                                                    idx + 1,
                                                    hit_count,
                                                    hit.line_text,
                                                )
                                            },
                                        )
                                    } else {
                                        format!(
                                            "Result {} of {}; {}; command",
                                            idx + 1,
                                            hit_count,
                                            hit.line_text
                                        )
                                    };
                                    response.widget_info(|| {
                                        egui::WidgetInfo::selected(
                                            egui::WidgetType::Button,
                                            true,
                                            is_selected,
                                            &row_accessible_label,
                                        )
                                    });
                                    if response.hovered() {
                                        hovered_hit_index = Some(idx);
                                    }
                                    if response.has_focus() {
                                        focused_hit_index = Some(idx);
                                    }
                                    if block_search_result_render_activation(&response) {
                                        clicked_hit_target = self.block_search.activation_target(idx);
                                    }
                                }
                            },
                        );
                    } else if query_error.is_none() {
                        block_search_result_scroll_area(list_height)
                            .show(ui, |ui| {
                                let mut empty_message = if !pane_has_prompt_marks {
                                    "This pane has no command blocks: the shell is not reporting commands (OSC 133). Run “Install or update jsh” from the command palette.".to_string()
                                } else if !pane_has_completed_blocks {
                                    "This pane has no completed command blocks yet".to_string()
                                } else if self.block_search.filter
                                    == crate::block_search::BlockSearchFilter::Bookmarked
                                {
                                    crate::block_search::bookmarked_empty_message(
                                        has_live_bookmarks,
                                        has_bookmarked_indexed_text,
                                        self.block_search.scope,
                                    )
                                } else if query_is_empty {
                                    if self.block_search.filter
                                        == crate::block_search::BlockSearchFilter::All
                                    {
                                        "Type to search every command block in this session"
                                            .to_string()
                                    } else {
                                        "No matching blocks".to_string()
                                    }
                                } else {
                                    "No matches".to_string()
                                };
                                if self.block_search.older_not_indexed {
                                    empty_message.push_str(" · older blocks not indexed");
                                }
                                ui.label(
                                    egui::RichText::new(empty_message)
                                        .color(ui.visuals().weak_text_color()),
                                );
                            });
                    }

                    ui.separator();
                    let help_response = ui.add(egui::Label::new(
                        egui::RichText::new(help).size(crate::theme::workspace_font_size(ui))
                            .color(ui.visuals().weak_text_color()),
                    ).wrap()).on_hover_text(FULL_HELP);
                    help_response.widget_info(|| egui::WidgetInfo::labeled(
                        egui::WidgetType::Label, true, FULL_HELP,
                    ));
                });
            if restored_bookmark_focus {
                self.block_search.needs_bookmark_focus = false;
            }
            self.block_search.intent_control_focused = intent_control_focused;
            self.block_search.mark_hits_rendered();
            if let Some(action) = history_action {
                // Publish the entire old frame before mutating the controller.
                // Invalidate previously painted hit generations through the
                // unchanged controller methods; do not act on other old rows.
                match action {
                    BlockSearchHistoryAction::Earlier => {
                        if self.block_search.request_earlier_history() {
                            self.refresh_block_search_hits();
                        }
                    }
                    BlockSearchHistoryAction::Stop => self.block_search.stop_raw_operation(),
                    BlockSearchHistoryAction::Latest => {
                        if self.block_search.request_latest_history() {
                            self.refresh_block_search_hits();
                        }
                    }
                }
                clicked_hit_target = None;
                clicked_bookmark_target = None;
                hovered_hit_index = None;
                focused_hit_index = None;
                ctx.request_repaint();
            }
        }

        if let Some(index) = focused_hit_index {
            self.block_search.selected_index = index;
        }
        if let Some(index) = hovered_hit_index {
            self.block_search
                .select_hovered(index, block_search_pointer_moved);
        }
        if let Some(target) = clicked_bookmark_target {
            let toggled = self.block_search_toggle_bookmark(target);
            if clicked_bookmark_preserve_focus {
                // Keyboard and AccessKit activation stay on the operated star
                // after both success and a stale-target refresh. Under
                // Bookmarked, the stable anchor has already moved to the
                // nearest surviving row; an empty result set falls back to the
                // query editor.
                self.block_search.restore_focus_after_bookmark_activation();
            }
            if toggled || clicked_bookmark_preserve_focus {
                ctx.request_repaint();
            }
        } else if let Some(target) = clicked_hit_target {
            self.block_search_accept_target(target, false);
        }

        // 远程主机选择器（浮动窗口）
        if let Some(index) =
            self.remote_picker
                .show(ctx, &self.config.remote_hosts, &self.current_theme)
        {
            self.connect_remote_host(index);
        }

        // 文件树文件操作对话框（新建/重命名/删除确认，浮动窗口）
        self.render_sidebar_fs_dialogs(ctx);

        // 帮助面板 UI（浮动窗口）
        let mut help_open = self.help_panel.is_open;
        self.help_panel.show(
            ctx,
            &mut help_open,
            &self.command_palette,
            &self.keybindings,
            &self.current_theme,
        );
        if self.help_panel.is_open && !help_open {
            self.return_focus_to_terminal(ctx);
        }
        self.help_panel.is_open = help_open;

        // 配置面板 UI（浮动窗口）
        let config_actions = self.config_panel.show(ctx, &self.current_theme);
        for action in config_actions {
            match action {
                config_panel::ConfigAction::CustomThemeApplied(theme) => {
                    self.current_theme = *theme.clone();
                    self.apply_runtime_config(ctx);
                }
                config_panel::ConfigAction::SaveRequested => {
                    let bottom_bar_was = self.config.bottom_bar;
                    let keep_tasks_visible = self.agent_runtime.has_any_activity();
                    // Apply all buffered edit values to config
                    self.config_panel.apply_to_config(&mut self.config);
                    if keep_tasks_visible && !self.config.experimental_task_sidebar {
                        self.config.experimental_task_sidebar = true;
                        self.set_status_for(
                            "Tasks remains enabled while native work is active; turn it off after cleanup",
                            std::time::Duration::from_secs(5),
                        );
                    }
                    // The bottom bar takes/returns a strip of window height;
                    // re-grid the PTY at once instead of waiting for the next
                    // natural resize.
                    if self.config.bottom_bar != bottom_bar_was {
                        self.force_resize_session = true;
                    }
                    // Update theme
                    if let Some(t) = theme::Theme::get_theme(&self.config.theme) {
                        self.current_theme = t.clone();
                    }
                    // Apply runtime changes (fonts, GPU, renderer)
                    self.apply_runtime_config(ctx);
                    // Save to file
                    let save_result = self.save_config_now();
                    let saved = save_result.is_ok();
                    match save_result {
                        Ok(()) => {
                            let (invalid, inactive) = crate::config::remote_host_problem_counts(
                                &self.config.remote_hosts,
                            );
                            if invalid > 0 || inactive > 0 {
                                let mut details = Vec::new();
                                if invalid > 0 {
                                    details.push(format!(
                                        "{invalid} active remote draft(s) are invalid and cannot run"
                                    ));
                                }
                                if inactive > 0 {
                                    details.push(format!(
                                        "{inactive} remote draft(s) beyond the {}-host limit remain retained",
                                        crate::config::MAX_REMOTE_HOSTS
                                    ));
                                }
                                self.set_status(format!("Settings saved; {}", details.join("; ")));
                            } else {
                                self.set_status("Settings saved");
                            }
                        }
                        Err(error) => {
                            eprintln!("[Config] Failed to save: {}", error);
                            self.set_status_for(
                                format!("Settings are active but could not be saved: {error}"),
                                std::time::Duration::from_secs(6),
                            );
                        }
                    }
                    self.config_panel.finish_save(&self.config, saved);
                }
                config_panel::ConfigAction::ResetToDefaults => {
                    let bottom_bar_was = self.config.bottom_bar;
                    let keep_tasks_visible = self.agent_runtime.has_any_activity();
                    // Replacing the whole struct (never field-by-field) is what
                    // makes Reset the escape hatch out of `Config::load_error`:
                    // an explicit reset is the one time overwriting a broken
                    // config file is what the user asked for.
                    self.config = config::Config::default();
                    if keep_tasks_visible {
                        self.config.experimental_task_sidebar = true;
                    }
                    if self.config.bottom_bar != bottom_bar_was {
                        self.force_resize_session = true;
                    }
                    self.current_theme =
                        theme::Theme::get_theme(&self.config.theme).unwrap_or_default();
                    self.apply_runtime_config(ctx);
                    self.config_panel.sync_from_config(&self.config);
                    self.config_panel.edit_debug_overlay = self.debug_panel.is_open;
                    self.schedule_config_save();
                }
                config_panel::ConfigAction::OrganismChanged(enabled, motion, expanded) => {
                    if self.config.ascii_organism_enabled != enabled
                        || (enabled && self.config.ascii_organism_expanded != expanded)
                    {
                        self.force_resize_session = true;
                    }
                    self.config.ascii_organism_enabled = enabled;
                    self.config.ascii_organism_expanded = expanded;
                    self.config.ascii_organism_motion = motion;
                    self.prepare_organism(ctx);
                    ctx.request_repaint();
                }
                config_panel::ConfigAction::DebugPanelToggled(open) => {
                    self.debug_panel.is_open = open;
                }
            }
        }

        if let Some(action) = self.search_replace_panel.show(ctx, &self.current_theme) {
            let selection = {
                let session = self.session_manager.get_active_session_mut();
                session.terminal.lock().copy_selection()
            };
            if let Some(result) = route_replacement(
                &mut self.search_replace_panel,
                action,
                selection.as_deref(),
                |text| {
                    self.clipboard
                        .as_ref()
                        .map(|clipboard| clipboard.copy(text))
                },
            ) {
                let session_id = self
                    .session_manager
                    .get_active_session_mut()
                    .metadata
                    .session_id
                    .clone();
                let blocked = self.direct_input_is_blocked_for_session(&session_id);
                let paste_result = crate::paste_text_into_session(
                    self.session_manager.get_active_session_mut(),
                    result,
                    self.config.paste_confirm,
                    crate::PasteOrigin::SelectionReplacement,
                    false,
                    blocked,
                    &mut self.pending_paste_confirm,
                );
                self.search_replace_panel.status = match paste_result {
                    Ok(true) if self.pending_paste_confirm.is_some() => {
                        "Awaiting paste confirmation".into()
                    }
                    Ok(true) => {
                        self.clear_block_selection_for_session(&session_id);
                        "Typed into terminal".into()
                    }
                    Ok(false) => "Nothing to type".into(),
                    Err(crate::PasteRequestError::Write(error)) => {
                        replacement_write_error_status(&error)
                    }
                    Err(error) => format!("Terminal paste failed: {error}"),
                };
            }
            ctx.request_repaint();
        }

        if let Some(recovery) = &mut self.session_recovery {
            recovery.show(ctx);
        }

        // Render after every surface that can create a pending paste. This
        // gives the modal top focus in the same frame as Find & Replace's
        // "Type into terminal" action, so Enter/Escape cannot return to the
        // panel or leak into the PTY underneath.
        self.show_paste_confirm_dialog(ctx);

        // 状态 toast(右下角)——把分散在 input/main/window 里写入 status_message
        // 的反馈集中显示;过期由 current_status_for_display 内部判定后清理。
        self.render_status_toast(ctx);

        // Debug overlay panel — only gather stats (and lock the terminal) when open.
        if self.debug_panel.is_open {
            let session = self.session_manager.get_active_session_mut();
            let terminal = session.terminal.lock();
            let grid_cols = terminal.vt.screen.grid.cols();
            let grid_rows = terminal.vt.screen.grid.rows();
            let scrollback_used = terminal.scrollback.len();
            let kitty_images_count = terminal.kitty_graphics.image_count();
            let kitty_memory_bytes = terminal.kitty_graphics.image_memory_bytes();
            let scrollback_max = terminal.max_scrollback();
            drop(terminal);
            let pending_output_bytes = session.shell.buffered_output_bytes();
            let session_count = self.session_manager.len();
            // Include warm standalone and split-pane caches. These logical
            // cache charges are separate from backend allocation and residency.
            let (texture_cache_size, texture_cache_bytes) = std::iter::once(&self.renderer)
                .chain(self.pane_renderers.iter())
                .fold((0usize, 0usize), |(entries, bytes), renderer| {
                    (
                        entries.saturating_add(renderer.texture_cache_len()),
                        bytes.saturating_add(renderer.texture_cache_bytes()),
                    )
                });
            let frame_budget_kb = self.adaptive_frame_budget / 1024;
            self.debug_panel.show(
                ctx,
                grid_cols,
                grid_rows,
                session_count,
                scrollback_used,
                scrollback_max,
                kitty_images_count,
                kitty_memory_bytes,
                pending_output_bytes,
                texture_cache_size,
                texture_cache_bytes,
                frame_budget_kb,
            );
        }

        // AI agent panel: advance the session (harvest model replies, start
        // the next request), render, then apply approved-command effects.
        if self.agent_panel.is_open {
            // A task remains bound to its source terminal even if the user
            // inspects another tab while the model is working. Feeding the
            // active tab's cwd here would silently splice unrelated workspace
            // context into the next Agent turn.
            let bound_session_id = self.agent_panel.bound_session_id().map(str::to_owned);
            let bound_session = bound_session_id.as_deref().and_then(|session_id| {
                self.session_manager
                    .sessions()
                    .iter()
                    .find(|session| session.metadata.session_id == session_id)
            });
            let (cwd, trusted_local_cwd) = bound_session.map_or((None, None), |session| {
                let reported_cwd = session.terminal.lock().current_working_dir.clone();
                let process_cwd = jterm_core::process::process_cwd(session.get_shell_pid());
                let cwd = reported_cwd.or_else(|| process_cwd.clone());
                let trusted_local_cwd = process_cwd.filter(|local| cwd.as_deref() == Some(local));
                (cwd, trusted_local_cwd)
            });
            let shell = self
                .config
                .shell
                .clone()
                .unwrap_or_else(|| std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string()));
            if bound_session_id.is_some() && bound_session.is_none() {
                self.agent_panel.binding_lost();
            } else {
                self.agent_panel.drive(
                    &self.config,
                    cwd.as_deref(),
                    trusted_local_cwd.as_deref(),
                    &shell,
                );
            }
            let effects = self.agent_panel.show(ctx);
            for effect in effects {
                match effect {
                    crate::agent_panel::AgentEffect::RunCommand {
                        session_id,
                        command,
                        required_cwd,
                        epoch,
                        generation,
                    } => {
                        if !self.agent_panel.claim_run_effect(
                            &session_id,
                            &command,
                            epoch,
                            generation,
                        ) {
                            log::warn!(
                                "agent: dropped a stale run effect for terminal session {session_id}"
                            );
                            continue;
                        }
                        match self.session_manager.index_of(&session_id) {
                            Some(session_index) => {
                                let direct_input_blocked =
                                    self.direct_input_is_blocked_for_session(&session_id);
                                let Some(session) =
                                    self.session_manager.get_session_mut(session_index)
                                else {
                                    self.agent_panel.execution_start_failed(
                                        generation,
                                        "Agent session's terminal no longer exists",
                                    );
                                    continue;
                                };
                                if let Some(required_cwd) = required_cwd.as_deref() {
                                    let reported_cwd =
                                        session.terminal.lock().current_working_dir.clone();
                                    let process_cwd =
                                        jterm_core::process::process_cwd(session.get_shell_pid());
                                    let matches = crate::app::commands::verified_local_command_cwd(
                                        required_cwd,
                                        reported_cwd.as_deref(),
                                        process_cwd.as_deref(),
                                    );
                                    if !matches {
                                        self.agent_panel.execution_start_failed(
                                            generation,
                                            "Agent command was not started: the recorded cwd is not independently verified by the local shell process",
                                        );
                                        self.set_status(
                                            "Agent command was not started: return a local shell to the recorded working directory",
                                        );
                                        continue;
                                    }
                                }
                                if !agent_input_route_is_clean(
                                    direct_input_blocked,
                                    !session.pending_input.is_empty(),
                                ) {
                                    self.agent_panel.execution_start_failed(
                                        generation,
                                        "Agent command was not started: older terminal input is still pending",
                                    );
                                    self.set_status(
                                        "Agent command was not started: older terminal input is still pending",
                                    );
                                    continue;
                                }
                                if !session.shell_owns_foreground_pty() {
                                    self.agent_panel.execution_start_failed(
                                    generation,
                                    "Agent command was not started: the interactive shell does not own the foreground PTY",
                                );
                                    continue;
                                }
                                let bracketed = {
                                    let mut terminal = session.terminal.lock();
                                    if let Err(error) =
                                        terminal.arm_agent_execution(generation, &command)
                                    {
                                        drop(terminal);
                                        self.agent_panel.execution_start_failed(
                                            generation,
                                            format!("Agent command was not started: {error}"),
                                        );
                                        continue;
                                    }
                                    terminal.is_bracketed_paste_enabled()
                                };
                                let bytes = crate::encode_submitted_command(&command, bracketed);
                                if !session.queue_agent_input(&bytes) {
                                    session.terminal.lock().disarm_agent_execution(generation);
                                    self.agent_panel.execution_start_failed(
                                        generation,
                                        "Agent command rejected: input queue is full",
                                    );
                                    self.set_status("Agent command rejected: input queue is full");
                                } else {
                                    self.clear_block_selection_for_session(&session_id);
                                }
                            }
                            None => {
                                self.agent_panel.execution_start_failed(
                                    generation,
                                    "Agent session's terminal no longer exists",
                                );
                                self.set_status("Agent session's terminal no longer exists");
                            }
                        }
                    }
                    crate::agent_panel::AgentEffect::ReviewDiff {
                        session_id,
                        recorded_cwd,
                        epoch,
                    } => {
                        if !self.agent_panel.claim_context_effect(&session_id, epoch) {
                            log::warn!(
                                "agent: dropped a stale diff effect for terminal session {session_id}"
                            );
                            continue;
                        }
                        let trusted_cwd = self
                            .session_manager
                            .sessions()
                            .iter()
                            .find(|session| session.metadata.session_id == session_id)
                            .and_then(|session| {
                                jterm_core::process::process_cwd(session.get_shell_pid())
                            });
                        let Some(trusted_cwd) = trusted_cwd else {
                            self.set_status_for(
                                "Native diff is unavailable because the local source process cwd could not be verified",
                                std::time::Duration::from_secs(6),
                            );
                            continue;
                        };
                        let trusted_path = std::path::Path::new(&trusted_cwd);
                        let recorded_matches = recorded_cwd
                            .as_deref()
                            .is_some_and(|recorded| std::path::Path::new(recorded) == trusted_path);
                        if !trusted_path.is_absolute() || !recorded_matches {
                            self.set_status_for(
                                "Native diff requires the recorded command cwd to match the verified local shell cwd",
                                std::time::Duration::from_secs(6),
                            );
                            continue;
                        }
                        if let Err(error) = self.agent_diff.request(trusted_path.to_path_buf()) {
                            self.set_status_for(
                                format!("Could not open Agent diff: {error}"),
                                std::time::Duration::from_secs(5),
                            );
                        }
                    }
                }
            }
        }
        // AI chats library panel: harvest streaming replies every frame (also
        // while hidden, so background chats complete and persist), then render.
        self.ai_chat_panel.drive(ctx);
        self.ai_chat_panel.drive_workspace(ctx, &self.config);
        self.sync_organism_agent();
        // Palette `?` AI command suggestion: harvest the reply, render the
        // review card for its bound session, and apply an accept through the
        // same guarded prompt-write path as command correction. The generated
        // command is insert-only; Enter remains the user's own keypress.
        let suggestion_outcome = if let Some(suggestion) = self.ai_command_suggestion.as_mut() {
            suggestion.drive(&self.config, ctx);
            let suggestion_active = self
                .session_manager
                .sessions()
                .get(self.session_manager.active_index())
                .map(|session| session.metadata.session_id.as_str());
            let suggestion_prompt_clean_idle = self
                .session_manager
                .sessions()
                .get(self.session_manager.active_index())
                .map(|session| {
                    let clean = {
                        let terminal = session.terminal.lock();
                        terminal.shell_is_prompt_ready()
                            && !terminal.is_alt_buffer()
                            && terminal.prompt_input_is_empty()
                    };
                    clean && session.pending_input.is_empty()
                })
                .unwrap_or(false);
            suggestion.show(
                ctx,
                &self.config,
                &self.current_theme,
                suggestion_active,
                suggestion_prompt_clean_idle,
            )
        } else {
            crate::ai_command_suggestion::SuggestionUiOutcome::None
        };
        // Dismiss/Escape/✕ must actually remove the card: the session is
        // otherwise cleared only by a *successful* insert or by closing the
        // bound terminal, and `show` re-renders it on the very next frame.
        if matches!(
            suggestion_outcome,
            crate::ai_command_suggestion::SuggestionUiOutcome::Dismissed
        ) {
            self.ai_command_suggestion = None;
        }
        if let crate::ai_command_suggestion::SuggestionUiOutcome::Accepted(effect) =
            suggestion_outcome
        {
            let generation = effect.generation;
            let session_id = effect.session_id.clone();
            let result = self.apply_ai_command_suggestion(&effect);
            if result.is_ok() {
                self.ai_command_suggestion = None;
            } else if let Some(suggestion) = self.ai_command_suggestion.as_mut() {
                // Keep the card open with the refusal inline (anvil keeps the
                // card and shows the reason in place). A newer `?` request may
                // have replaced the session meanwhile; settle only the exact
                // one the effect came from.
                if suggestion.session_id() == session_id {
                    suggestion.complete_accept(generation, result);
                }
            }
        }
        // Review-first command correction: harvest worker replies, enforce the
        // shared deadline, render the active session's card, then apply an
        // accepted decision through the same guarded prompt-write path as
        // history Fill/Run. The card keeps the reason inline on any refusal.
        let correction_agent_active = self.agent_panel.session_active();
        self.command_correction
            .drive(&self.config, correction_agent_active, ctx);
        let (correction_session_id, correction_prompt_clean_idle) = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .map(|session| {
                let clean = {
                    let terminal = session.terminal.lock();
                    terminal.shell_is_prompt_ready()
                        && !terminal.is_alt_buffer()
                        && terminal.prompt_input_is_empty()
                };
                (
                    Some(session.metadata.session_id.clone()),
                    clean && session.pending_input.is_empty(),
                )
            })
            .unwrap_or((None, false));
        if let crate::command_correction::CorrectionUiOutcome::Accepted(effect) =
            self.command_correction.show(
                ctx,
                &self.current_theme,
                correction_session_id.as_deref(),
                correction_prompt_clean_idle,
            )
        {
            let session_id = effect.session_id.clone();
            let generation = effect.generation;
            let result = self.apply_command_correction(&effect);
            self.command_correction
                .complete_accept(&session_id, generation, result);
        }
        self.agent_diff.show(ctx);
    }

    /// 状态消息 toast。固定锚在屏幕右下角,过期后下一帧自动消失。
    /// 之前 status_message 被多处写入却没有渲染端,所有反馈都被悄悄丢弃。
    fn render_status_toast(&mut self, ctx: &egui::Context) {
        use std::time::{Duration, Instant};

        // The tooltip layer can cover foreground controls in a small window.
        if self.terminal_close_confirmation_pending()
            || self.pending_paste_confirm.is_some()
            || self.help_panel.is_open
        {
            return;
        }

        const FADE: Duration = Duration::from_millis(350);
        let Some(message) = self.current_status_for_display().map(|s| s.to_string()) else {
            return;
        };
        let remaining = self
            .status_expires_at
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let fade_alpha = remaining.map_or(1.0, |remaining| {
            (remaining.as_secs_f32() / FADE.as_secs_f32()).clamp(0.0, 1.0)
        });
        if fade_alpha <= 0.0 {
            return;
        }

        let panel_bg = crate::theme::workspace_visuals().window_fill;
        let border = crate::theme::workspace_visuals().window_stroke.color;
        let text_color = crate::theme::workspace_visuals().text_color();
        let alpha = (fade_alpha * 230.0) as u8;
        let bg =
            egui::Color32::from_rgba_unmultiplied(panel_bg.r(), panel_bg.g(), panel_bg.b(), alpha);
        let ssh_retry = self
            .ssh_files_follow
            .retry_available_for_observation(&self.active_ssh_files_observation())
            && (message.contains("Click Retry") || message.contains("configure one and retry"));
        let mut retry_clicked = false;

        let lower_msg = message.to_ascii_lowercase();
        let stripe_color = if lower_msg.contains("error")
            || lower_msg.contains("failed")
            || lower_msg.contains("refused")
            || lower_msg.contains("unable")
            || lower_msg.contains("invalid")
        {
            egui::Color32::from_rgb(245, 118, 128)
        } else if lower_msg.contains("warn")
            || lower_msg.contains("limit")
            || lower_msg.contains("retry")
            || lower_msg.contains("paused")
            || lower_msg.contains("unsafe")
        {
            egui::Color32::from_rgb(245, 194, 108)
        } else if lower_msg.contains("copied")
            || lower_msg.contains("saved")
            || lower_msg.contains("restored")
            || lower_msg.contains("reloaded")
            || lower_msg.contains("inserted")
        {
            egui::Color32::from_rgb(88, 214, 152)
        } else {
            crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT)
        };

        egui::Area::new(egui::Id::new("status_toast"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -16.0))
            .order(egui::Order::Tooltip)
            .interactable(ssh_retry)
            .show(ctx, |ui| {
                let frame_resp = egui::Frame {
                    fill: bg,
                    stroke: egui::Stroke::new(1.0, border.gamma_multiply(fade_alpha)),
                    corner_radius: crate::theme::workspace_visuals().window_corner_radius,
                    inner_margin: egui::Margin {
                        left: 14,
                        right: 12,
                        top: 8,
                        bottom: 8,
                    },
                    ..Default::default()
                }
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(message)
                            .color(text_color.gamma_multiply(fade_alpha))
                            .size(crate::theme::workspace_font_size(ui)),
                    );
                    if ssh_retry
                        && ui
                            .button("Retry Remote Files")
                            .on_hover_text("Re-check the same live SSH process and retry safely")
                            .clicked()
                    {
                        retry_clicked = true;
                    }
                });
                let rect = frame_resp.response.rect;
                let stripe = egui::Rect::from_min_max(
                    rect.min + egui::vec2(2.0, 5.0),
                    egui::pos2(rect.left() + 5.0, rect.bottom() - 5.0),
                );
                ui.painter()
                    .rect_filled(stripe, 2.0, stripe_color.gamma_multiply(fade_alpha));
            });

        if retry_clicked {
            self.ssh_files_follow.request_retry();
            self.status_message = "Retrying remote Files…".to_string();
            self.status_expires_at = Some(Instant::now() + Duration::from_secs(5));
            ctx.request_repaint();
        } else if let Some(remaining) = remaining {
            if remaining <= FADE {
                ctx.request_repaint();
            } else {
                // Keep the fully opaque toast static until its fade begins.
                // egui subtracts the predicted frame time from repaint delays.
                let prediction = ctx.input(|input| {
                    Duration::try_from_secs_f32(input.predicted_dt).unwrap_or_default()
                });
                ctx.request_repaint_after((remaining - FADE).saturating_add(prediction));
            }
        }
    }

    pub(crate) fn cancel_pending_paste(&mut self) {
        self.paste_dont_ask_again = false;
        if let Some(pending) = self.pending_paste_confirm.take() {
            report_replacement_paste(&mut self.search_replace_panel, pending.origin, None);
        }
    }

    fn show_paste_confirm_dialog(&mut self, ctx: &egui::Context) {
        // Snapshot what we need from the pending paste and decide outside of
        // the dialog closure so we can mutably touch session_manager / shell
        // without holding any borrow on self.pending_paste_confirm.
        let Some(pending) = self.pending_paste_confirm.as_ref() else {
            return;
        };
        let decision_armed = pending.decision_armed;

        let text_color = crate::theme::workspace_visuals().text_color();

        let line_count = pending.text.lines().count();
        let byte_len = pending.text.len();
        // 剪贴板里嵌有 ESC[200~/ESC[201~ 只可能是括号粘贴注入尝试:编码器已经
        // 剔除,但用户有权知道自己复制到了什么。
        let had_embedded_marker = pending.risk.had_embedded_paste_marker;
        let had_visual_spoofing = pending.had_visual_spoofing;
        // First few lines as a preview; truncate long single lines too.
        let mut clipped_line = false;
        let preview: String = pending
            .text
            .lines()
            .take(8)
            .map(|l| {
                // The preview itself is part of the approval boundary: never
                // let bidi/default-ignorable scalars disguise what will be
                // delivered after confirmation.
                let visible = crate::review_text::visible_bounded(l, 8 * 1024);
                if visible.chars().count() > 200 {
                    clipped_line = true;
                    let clipped: String = visible.chars().take(200).collect();
                    format!("{}…", clipped)
                } else {
                    visible
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let truncated_preview = line_count > 8 || clipped_line;

        // Keep Enter owned from the opening frame until its physical release,
        // even when the review closes before native auto-repeat has stopped.
        self.claim_enter_for_prompt_recall();
        let mut decision: Option<bool> = None;
        // 通过引用让 checkbox 在 self 上持久(对话框可能跨多帧)。
        let mut dont_ask_again = if had_visual_spoofing {
            false
        } else {
            self.paste_dont_ask_again
        };
        // Some(true) = paste, Some(false) = cancel.
        let accent = crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT);
        let dim_color = crate::glass_shell::rgba(crate::glass_shell::token::MUTED_TEXT);
        let border_color = crate::glass_shell::rgba(crate::glass_shell::token::BORDER);
        let frame = crate::theme::workspace_frame(14);
        let available =
            ctx.content_rect().size() - frame.total_margin().sum() - egui::vec2(16.0, 16.0);
        let modal_response = egui::Modal::new(egui::Id::new("paste_confirmation_modal"))
            .frame(frame)
            .show(ctx, |ui| {
                let width = available.x.clamp(1.0, 640.0);
                ui.set_width(width);
                let cancel_text = egui::WidgetText::from("Cancel");
                let paste_text = egui::WidgetText::from(
                    egui::RichText::new("Paste").strong().color(egui::Color32::WHITE),
                );
                let (stacked, footer_height) =
                    super::window::confirmation_footer_layout(ui, width, &cancel_text, &paste_text);
                let body_height =
                    (available.y - footer_height - ui.spacing().item_spacing.y - 8.0).max(1.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, true])
                    .min_scrolled_height(1.0)
                    .max_height(body_height)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new("⚠")
                                    .size(16.0)
                                    .color(egui::Color32::from_rgb(245, 188, 108)),
                            );
                            ui.add(egui::Label::new(egui::RichText::new("Confirm paste").heading()).wrap());
                        });
                        ui.label(
                            egui::RichText::new(format!(
                                "Paste contains {line_count} lines / {byte_len} bytes. Review it before sending:"
                            ))
                            .color(dim_color),
                        );
                        if had_embedded_marker {
                            ui.add_space(4.0);
                            egui::Frame::NONE
                                .fill(egui::Color32::from_rgba_unmultiplied(245, 188, 108, 22))
                                .stroke(egui::Stroke::new(
                                    1.0,
                                    egui::Color32::from_rgba_unmultiplied(245, 188, 108, 84),
                                ))
                                .corner_radius(egui::CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(
                                            "⚠ The clipboard contained an embedded bracketed-paste terminator (ESC[201~); it was removed. That usually means someone wanted the remaining text executed by the shell.",
                                        )
                                        .color(egui::Color32::from_rgb(248, 206, 132)),
                                    );
                                });
                        }
                        if had_visual_spoofing {
                            ui.add_space(4.0);
                            egui::Frame::NONE
                                .fill(egui::Color32::from_rgba_unmultiplied(245, 188, 108, 22))
                                .stroke(egui::Stroke::new(
                                    1.0,
                                    egui::Color32::from_rgba_unmultiplied(245, 188, 108, 84),
                                ))
                                .corner_radius(egui::CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(
                                            "⚠ The clipboard contains invisible, bidirectional, or nonstandard whitespace; the preview shows it escaped. This kind of paste always requires confirmation.",
                                        )
                                        .color(egui::Color32::from_rgb(248, 206, 132)),
                                    );
                                });
                        }
                        ui.add_space(6.0);
                        egui::Frame::NONE
                            .fill(egui::Color32::from_rgb(10, 15, 26))
                            .stroke(egui::Stroke::new(1.0, border_color))
                            .corner_radius(egui::CornerRadius::same(6))
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&preview).monospace().color(text_color),
                                    )
                                    .wrap(),
                                );
                                if truncated_preview {
                                    ui.label(
                                        egui::RichText::new("… (preview truncated)").color(dim_color),
                                    );
                                }
                            });
                        ui.add_space(8.0);
                        if !had_visual_spoofing {
                            ui.add_enabled(
                                decision_armed,
                                egui::Checkbox::new(
                                    &mut dont_ask_again,
                                    "Don't ask again (re-enable in Settings)",
                                ),
                            );
                        }
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new("Enter Paste · Esc Cancel")
                                .small()
                                .color(dim_color),
                        );
                    });

                ui.add_space(8.0);
                let cancel = egui::Button::new(cancel_text).wrap();
                let paste = egui::Button::new(paste_text)
                    .wrap()
                    .fill(accent)
                    .stroke(egui::Stroke::new(1.0, accent));
                let mut action = |ui: &mut egui::Ui, button, confirm| {
                    if ui.add_enabled(decision_armed, button).clicked() {
                        decision = Some(confirm);
                    }
                };
                if stacked {
                    ui.with_layout(
                        egui::Layout::top_down_justified(egui::Align::Center),
                        |ui| {
                            action(ui, cancel, false);
                            action(ui, paste, true);
                        },
                    );
                } else {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        action(ui, paste, true);
                        action(ui, cancel, false);
                    });
                }
                // Keep Escape as a cancellation even with modifiers held.
                if decision_armed && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    decision = Some(false);
                }
            });
        decision = paste_confirmation_decision(
            decision_armed,
            decision,
            modal_response.should_close(),
            if modal_response.is_top_modal {
                &self.frame_events
            } else {
                &[]
            },
        );

        self.paste_dont_ask_again = dont_ask_again;

        if !decision_armed {
            if let Some(pending) = self.pending_paste_confirm.as_mut() {
                pending.decision_armed = true;
            }
            ctx.request_repaint();
            return;
        }

        let Some(confirmed) = decision else {
            return;
        };
        // 用户做出选择后:若勾选"不再询问"则关掉确认对话框并落盘。
        // 取消粘贴时也尊重选择,符合"我不想再被打扰"的语义。
        if dont_ask_again && self.config.paste_confirm {
            self.config.paste_confirm = false;
            match self.save_config_now() {
                Ok(()) => {}
                Err(error) => {
                    eprintln!(
                        "[Config] failed to save paste_confirm preference: {}",
                        error
                    );
                    self.set_status_for(
                        format!("Paste preference changed for this run but was not saved: {error}"),
                        std::time::Duration::from_secs(6),
                    );
                }
            }
        }
        // A closed or changed pane cannot receive another pane's paste.
        let active = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index());
        if !confirmed
            || self.pending_paste_confirm.as_ref().is_none_or(|pending| {
                active.is_none_or(|session| session.metadata.session_id != pending.session_id)
            })
        {
            self.cancel_pending_paste();
            return;
        }
        self.paste_dont_ask_again = false;
        let pending = self.pending_paste_confirm.take().expect("pending was Some");
        // Encoded here rather than when the dialog opened: the shell may have
        // entered or left bracketed-paste mode while the modal was up, and the
        // framing has to match the mode that is live at delivery time.
        let direct_input_blocked = self.direct_input_is_blocked_for_session(&pending.session_id);
        let write_result = {
            let session = self.session_manager.get_active_session_mut();
            crate::write_paste_to_session(
                session,
                &pending.text,
                pending.submit_after_paste,
                direct_input_blocked,
            )
        };
        report_replacement_paste(
            &mut self.search_replace_panel,
            pending.origin,
            Some(&write_result),
        );
        match write_result {
            Ok(true) => self.clear_block_selection_for_session(&pending.session_id),
            Ok(false) => {}
            Err(error) => {
                let retryable = error.is_retryable();
                self.set_status_for(
                    format!("Paste failed: {error}"),
                    std::time::Duration::from_secs(4),
                );
                if retryable {
                    // Busy/Full admitted zero bytes, so reopening with the
                    // normalized source is a safe delivery-time-mode retry.
                    self.pending_paste_confirm = Some(pending);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_shortcuts_follow_live_remaps_and_unbinding() {
        let mut keys = crate::keybindings::KeyBindings::new();
        keys.bindings.clear();
        let mut shortcuts = PaletteShortcuts::default();
        keys.bindings.insert("ctrl+k".into(), "edit:copy".into());
        assert_eq!(shortcuts.labels(&keys)["edit:copy"], "Ctrl+K");
        keys.bindings.insert("ctrl+k".into(), "edit:paste".into());
        assert!(!shortcuts.labels(&keys).contains_key("edit:copy"));
        assert_eq!(shortcuts.labels(&keys)["edit:paste"], "Ctrl+K");
        keys.bindings.clear();
        assert!(shortcuts.labels(&keys).is_empty());
    }

    #[test]
    fn workspace_drag_captures_only_a_fresh_held_primary_press() {
        let ctx = egui::Context::default();
        let primary_pos = egui::pos2(10.0, 20.0);
        let other_pos = egui::pos2(30.0, 40.0);
        let primary = egui::PointerButton::Primary;
        let secondary = egui::PointerButton::Secondary;
        let middle = egui::PointerButton::Middle;
        let button = |pos, button, pressed| egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for (events, expected) in [
            (vec![button(other_pos, secondary, true)], None),
            (
                vec![
                    button(other_pos, secondary, false),
                    button(primary_pos, primary, true),
                    button(other_pos, middle, true),
                ],
                Some(primary_pos),
            ),
            (vec![egui::Event::PointerMoved(other_pos)], None),
            (vec![button(other_pos, middle, false)], None),
            (vec![button(other_pos, primary, false)], None),
            (
                vec![
                    button(primary_pos, primary, true),
                    button(primary_pos, primary, false),
                ],
                None,
            ),
        ] {
            run_frame(
                &ctx,
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| assert_eq!(ui.input(workspace_primary_press), expected),
            );
        }
    }

    #[test]
    fn block_search_history_actions_publish_coherent_frames() {
        use crate::block_search::{BlockSearchHistoryCursor, BlockSearchState};
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut state = BlockSearchState {
            query: "needle".into(),
            ..Default::default()
        };
        state.raw.eligible.push(BlockSearchHistoryCursor {
            sequence: 1,
            record_id: "record".into(),
        });
        let frame = |state: &BlockSearchState, events| {
            let mut action = None;
            let output = run_frame(
                &ctx,
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(720.0);
                    action = block_search_history_controls(ui, state).0;
                },
            );
            (output.platform_output.accesskit_update.unwrap(), action)
        };
        let button = |tree: &egui::accesskit::TreeUpdate, label: &str| {
            tree.nodes
                .iter()
                .find_map(|(id, node)| {
                    (node.role() == egui::accesskit::Role::Button && node.label() == Some(label))
                        .then_some(*id)
                })
                .unwrap()
        };
        let click = |target_node| {
            egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node,
                data: None,
            })
        };
        let (initial, _) = frame(&state, vec![]);
        let earlier = button(&initial, "Search this retained output");
        let (_, action) = frame(&state, vec![click(earlier)]);
        assert_eq!(action, Some(BlockSearchHistoryAction::Earlier));
        assert!(
            state.raw.operation.is_none(),
            "render must not start an operation"
        );
        state.mark_hits_rendered();
        assert!(state.request_earlier_history());
        assert!(state.rendered_generation.is_none());

        let (active, _) = frame(&state, vec![]);
        let stop = button(&active, "Stop search");
        button(&active, "Searching this output");
        let (_, action) = frame(&state, vec![click(stop)]);
        assert_eq!(action, Some(BlockSearchHistoryAction::Stop));
        assert!(state.raw.operation.as_ref().unwrap().active);
        assert!(!state.history_label().contains("Search stopped"));
        state.mark_hits_rendered();
        state.stop_raw_operation();
        assert!(state.rendered_generation.is_none());

        let (stopped, _) = frame(&state, vec![]);
        button(&stopped, "Restart this output");
        assert!(!stopped
            .nodes
            .iter()
            .any(|(_, node)| node.label() == Some("Stop search")));
        assert!(state.history_label().contains("Search stopped"));
    }

    #[test]
    fn block_search_progress_and_error_metadata_keep_result_geometry_stable() {
        let statuses = [
            "Retained blocks #1–#6 · Searching this retained output; 39 windows, 39936 rows; partial coverage",
            "Retained blocks #1–#6 · Searching retained output: 52 windows; current window 224 row decodes, 28672 cells; partial coverage",
            "Retained blocks #1–#6 · Output unavailable or invalidated (Unavailable); retained coverage incomplete",
            "Retained blocks #1–#6 · Stopped explicitly; partial coverage only",
        ];
        for width in [320.0, 620.0, 900.0] {
            for size in [12.0, 14.0, 18.0] {
                let ctx = egui::Context::default();
                let mut expected = None;
                for status in statuses {
                    let mut observed = None;
                    let output = run_frame(&ctx, Default::default(), |ui| {
                        crate::theme::configure_workspace_text(ui.style_mut(), size);
                        ui.set_width(width);
                        ui.horizontal_wrapped(|ui| {
                            ui.button("Searching this output")
                                .on_hover_text("Current output");
                            ui.button("Stop search")
                                .on_hover_text("Stop the search worker");
                            ui.button("Latest").on_hover_text("Latest retained window");
                        });
                        let metadata = block_search_history_status(ui, status);
                        ui.separator();
                        let result = ui.button("Retained row #21 · literal match: E03EARLYHIT");
                        observed = Some((metadata.rect, result.rect));
                    });
                    output.drop_without_applying_deltas();
                    let observed = observed.unwrap();
                    assert!(observed.0.width() > 0.0);
                    assert!(observed.0.height() <= size * 1.5);
                    if let Some(expected) = expected {
                        assert_eq!(observed, expected, "live metadata moved the hit control");
                    } else {
                        expected = Some(observed);
                    }
                }
            }
        }
    }

    #[test]
    fn block_search_status_accessible_text_retains_complete_progress_and_errors() {
        for status in [
            "Retained blocks #1–#6 · Output unavailable or invalidated (Unavailable); retained coverage incomplete".to_owned(),
            "Retained blocks #1–#6 · Complete for this retained output only; 98 windows, 100352 row decodes; partial session coverage".repeat(3),
        ] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut widget = None;
            let output = run_frame(&ctx, Default::default(), |ui| {
                ui.set_width(320.0);
                widget = Some(block_search_history_status(ui, &status).id);
            });
            let update = output.platform_output.accesskit_update.as_ref().unwrap();
            let nodes: std::collections::HashMap<_, _> = update.nodes.iter()
                .map(|(id, node)| (*id, node)).collect();
            let node = nodes[&widget.unwrap().accesskit_id()];
            assert_eq!(node.value(), Some(status.as_str()));
            let text: String = node.children().iter().filter_map(|id| nodes.get(id))
                .filter(|child| child.role() == egui::accesskit::Role::TextRun)
                .map(|child| child.value().unwrap_or("")).collect();
            assert_eq!(text, status, "AT Text must not inherit visual ellipsis");
            output.drop_without_applying_deltas();
        }
    }

    // egui 0.36 debug-asserts when a TexturesDelta with unapplied deltas is
    // dropped. These tests own no texture atlas, so clear it explicitly.
    fn run_frame(
        ctx: &egui::Context,
        input: egui::RawInput,
        f: impl FnMut(&mut egui::Ui),
    ) -> egui::FullOutput {
        let mut output = ctx.run_ui(input, f);
        output.textures_delta.clear();
        output
    }

    #[test]
    fn tab_switcher_only_accepts_enter_on_the_focused_result() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut palette = command_palette::CommandPalette::new();
        let tab = |index, id: &str| {
            crate::tab_picker::TabChoice::new(
                index,
                vec![id.into()],
                "work",
                false,
                false,
                false,
                index == 0,
            )
            .unwrap()
        };
        let mut first = tab(0, "one");
        let mut second = tab(1, "two");
        palette.open();
        palette.set_tab_choices(vec![first.clone(), second.clone()]);
        palette.set_query("work");
        let row = palette.window_id().with(("tab-choice", &second.target));
        let frame = |palette: &mut command_palette::CommandPalette, events| {
            let mut accepted = None;
            run_frame(
                &ctx,
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    palette.query_edit(ui);
                    let (hovered, clicked) = tab_switch_results(ui, palette, false);
                    accepted = clicked;
                    // A sidebar can overlap the list behind the overlay.
                    let rect = ctx.read_response(row).unwrap().rect;
                    ui.interact(
                        egui::Rect::from_center_size(
                            rect.center() - egui::vec2(0.0, rect.height() * 0.8),
                            egui::vec2(40.0, 12.0),
                        ),
                        egui::Id::new("background button"),
                        egui::Sense::click(),
                    );
                    if let Some(action) = palette.take_confirm_action() {
                        assert!(accepted.is_none(), "only one tab may activate");
                        let command_palette::PaletteAction::SwitchTab(target, query) = action
                        else {
                            panic!("unexpected non-tab action");
                        };
                        accepted = Some((target, query));
                    }
                    if let Some(index) = hovered {
                        palette.selected_index = index;
                    }
                },
            );
            accepted
        };
        assert!(frame(&mut palette, vec![]).is_none());
        for _ in 0..2 {
            let tab = egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
                repeat: false,
            };
            assert!(frame(&mut palette, vec![tab]).is_none());
        }
        assert_eq!(ctx.memory(|m| m.focused()), Some(row));
        palette.request_confirm();
        assert_eq!(
            frame(&mut palette, vec![]),
            Some((second.target.clone(), "work".into()))
        );
        assert!(frame(&mut palette, vec![]).is_none());

        // A simultaneous accessibility click belongs to its own target.
        let click = egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Click,
            target_tree: egui::accesskit::TreeId::ROOT,
            target_node: palette
                .window_id()
                .with(("tab-choice", &first.target))
                .accesskit_id(),
            data: None,
        });
        palette.request_confirm();
        assert_eq!(
            frame(&mut palette, vec![click]),
            Some((first.target.clone(), "work".into()))
        );

        // Navigation followed by Enter in one batch targets the new row,
        // even before egui can move focus away from the previous one.
        ctx.memory_mut(|mem| mem.request_focus(row));
        palette.selected_index = 1;
        palette.select_prev();
        palette.request_confirm();
        assert_eq!(
            frame(&mut palette, vec![]),
            Some((first.target.clone(), "work".into()))
        );

        // Even if Enter arrives a frame later, the background button
        // must never steal focus from the result chosen by the arrow key.
        ctx.memory_mut(|mem| mem.request_focus(row));
        palette.selected_index = 1;
        let up = egui::Event::Key {
            key: egui::Key::ArrowUp,
            physical_key: None,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
            repeat: false,
        };
        palette.select_prev();
        assert!(frame(&mut palette, vec![up]).is_none());
        assert_eq!(ctx.memory(|m| m.focused()), palette.query_widget_id);
        palette.request_confirm();
        assert_eq!(
            frame(&mut palette, vec![]),
            Some((first.target.clone(), "work".into()))
        );

        // A reorder cancels this Enter. A fresh press can still activate
        // the same tab by identity at its new position.
        ctx.memory_mut(|mem| mem.request_focus(row));
        palette.request_confirm();
        first.index = 1;
        second.index = 0;
        palette.refresh_tab_choices(vec![second.clone(), first]);
        assert!(frame(&mut palette, vec![]).is_none());
        palette.request_confirm();
        assert_eq!(
            frame(&mut palette, vec![]),
            Some((second.target, "work".into()))
        );
    }

    fn quick_select_frame(
        ctx: &egui::Context,
        palette: &mut command_palette::CommandPalette,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Option<String>) {
        quick_select_frame_at(ctx, palette, events, egui::vec2(440.0, 280.0))
    }

    fn quick_select_frame_at(
        ctx: &egui::Context,
        palette: &mut command_palette::CommandPalette,
        events: Vec<egui::Event>,
        size: egui::Vec2,
    ) -> (egui::FullOutput, Option<String>) {
        let mut copied = None;
        let keys = crate::keybindings::KeyBindings::new();
        let output = run_frame(
            ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            },
            |ui| {
                palette.query_edit(ui);
                if !palette.query_ready(ui.ctx()) {
                    ui.disable();
                }
                copied = quick_select_results(ui, palette, &keys, true, false).1;
            },
        );
        (output, copied)
    }

    fn quick_button(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
        let update = output.platform_output.accesskit_update.as_ref().unwrap();
        let rect = update
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(label))
            .unwrap_or_else(|| panic!("missing {label}"))
            .1
            .bounds()
            .unwrap();
        egui::pos2(
            (rect.x0 + rect.x1) as f32 / 2.0,
            (rect.y0 + rect.y1) as f32 / 2.0,
        )
    }

    fn quick_pointer(pos: egui::Pos2, pressed: bool) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    fn quick_shift_pointer(pos: egui::Pos2, pressed: bool) -> Vec<egui::Event> {
        let mut events = quick_pointer(pos, pressed);
        for event in &mut events {
            if let egui::Event::PointerButton { modifiers, .. } = event {
                *modifiers = egui::Modifiers::SHIFT;
            }
        }
        events
    }

    #[test]
    fn quick_select_shift_click_follows_the_start_and_keeps_hidden_marks() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut palette = command_palette::CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./one.rs ./keep.md ./two.rs ./three.rs");
        picker.filter("");
        assert!(picker.toggle_mark(1));
        palette.set_quick_select(1, picker);
        palette.set_query("ext:rs");
        let size = egui::vec2(720.0, 400.0);
        let mut click = |label: &str, shift: bool, expected: u128| {
            let mut frame = |events| quick_select_frame_at(&ctx, &mut palette, events, size);
            frame(vec![]);
            let pos = quick_button(&frame(vec![]).0, label);
            let pointer = if shift {
                quick_shift_pointer
            } else {
                quick_pointer
            };
            assert_eq!(frame(pointer(pos, true)).1, None);
            assert_eq!(frame(pointer(pos, false)).1, None);
            assert_eq!(
                palette.quick_select.as_ref().unwrap().1.mark_key(),
                expected
            );
            assert!(ctx.memory(|m| m.has_focus(palette.query_widget_id.unwrap())));
        };
        click("Mark ./three.rs", false, 0b1010);
        click("Mark ./one.rs", true, 0b1111);
        click("Mark ./one.rs", false, 0b1110);
        click("Mark ./three.rs", true, 0b0010);
        click("Invert", false, 0b1111);
        click("Clear visible", false, 0b0010);
        click("Clear all", false, 0);
    }

    #[test]
    fn quick_select_compact_summary_describes_hidden_marks() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut palette = command_palette::CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./one.rs ./two.md ./three.rs");
        palette.set_quick_select(1, picker);
        palette.quick_select.as_mut().unwrap().1.mark_visible();
        palette.set_query("ext:rs");
        let (output, copy) =
            quick_select_frame_at(&ctx, &mut palette, vec![], egui::vec2(240.0, 180.0));
        assert!(copy.is_none());
        assert!(output
            .platform_output
            .accesskit_update
            .unwrap()
            .nodes
            .iter()
            .any(|(_, node)| node.description() == Some("2 marked here · 1 hidden")));
    }

    #[test]
    fn quick_select_explains_an_unfinished_keycap_in_both_layouts() {
        for size in [egui::vec2(640.0, 360.0), egui::vec2(240.0, 140.0)] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut palette = command_palette::CommandPalette::new();
            palette.open();
            let mut picker = crate::quick_select::QuickSelect::new();
            picker.scan("./*️⃣.rs ./demo.rs");
            palette.set_quick_select(1, picker);
            palette.set_query("name:*\u{fe0f}");
            let (output, copied) = quick_select_frame_at(&ctx, &mut palette, vec![], size);
            assert!(copied.is_none());
            let nodes = output.platform_output.accesskit_update.unwrap().nodes;
            let query = palette.query_widget_id.unwrap().accesskit_id();
            let input = &nodes.iter().find(|(id, _)| *id == query).unwrap().1;
            assert!(nodes.iter().any(|(id, node)| {
                input.children().contains(id)
                    && node.role() == egui::accesskit::Role::TextRun
                    && node.value() == Some("name:*\u{fe0f}")
            }));
            for message in [
                "Incomplete keycap",
                "Finish the keycap or remove its emoji selector.",
            ] {
                assert!(
                    nodes.iter().any(|(_, node)| node.value() == Some(message)),
                    "{size:?} missing {message}"
                );
            }
        }
    }

    #[test]
    fn quick_select_clipping_keeps_marks_and_copy_failure_visible() {
        for (size, warning) in [
            (egui::vec2(540.0, 320.0), "Skipped clipped lines"),
            (egui::vec2(240.0, 120.0), "2/3 · Clipped"),
        ] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut palette = command_palette::CommandPalette::new();
            palette.open();
            let mut picker = crate::quick_select::QuickSelect::new();
            picker.scan("./one.rs ./two.md ./three.rs");
            picker.note_clipped_row();
            palette.set_quick_select(1, picker);
            palette.quick_select.as_mut().unwrap().1.mark_visible();
            palette.set_query("ext:rs");
            let output = quick_select_frame_at(&ctx, &mut palette, vec![], size).0;
            let nodes = output.platform_output.accesskit_update.unwrap().nodes;
            assert!(nodes.iter().any(|(_, node)| {
                node.value() == Some(warning)
                    && node.description().is_some_and(|hint| {
                        hint.contains("2 of 3 · Limited snapshot")
                            && hint.contains("Redraw the output and press F5")
                    })
            }));
            assert!(nodes.iter().any(|(_, node)| node
                .description()
                .is_some_and(|s| s.contains("2 marked here · 1 hidden"))));

            palette.quick_copy_failed = true;
            let output = quick_select_frame_at(&ctx, &mut palette, vec![], size).0;
            let nodes = output.platform_output.accesskit_update.unwrap().nodes;
            assert!(nodes
                .iter()
                .any(|(_, node)| node.value().is_some_and(|s| s.contains("Copy failed"))));
        }
    }

    #[test]
    fn quick_select_ignores_a_range_release_after_filter_or_anchor_changes() {
        for change_query in [false, true] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut palette = command_palette::CommandPalette::new();
            palette.open();
            let mut picker = crate::quick_select::QuickSelect::new();
            picker.scan("./a.rs ./b.rs ./c.rs");
            palette.set_quick_select(1, picker);
            palette.quick_select.as_mut().unwrap().1.toggle_mark(0);
            quick_select_frame(&ctx, &mut palette, vec![]);
            let output = quick_select_frame(&ctx, &mut palette, vec![]).0;
            let pos = quick_button(&output, "Mark ./c.rs");
            quick_select_frame(&ctx, &mut palette, quick_shift_pointer(pos, true));
            if change_query {
                palette.set_query("ext:rs");
            } else {
                // Different starting point, identical marked set.
                let picker = &mut palette.quick_select.as_mut().unwrap().1;
                picker.toggle_mark(1);
                picker.toggle_mark(1);
            }
            palette.request_copy_marked();
            assert_eq!(
                quick_select_frame(&ctx, &mut palette, quick_shift_pointer(pos, false)).1,
                None
            );
            assert!(palette.take_confirm_action().is_none());
            assert_eq!(palette.quick_select.as_ref().unwrap().1.mark_key(), 1);
        }
    }

    #[test]
    fn quick_select_checkboxes_refocus_query_and_keep_row_copy_separate() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut palette = command_palette::CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./main.rs ./test.py");
        palette.set_quick_select(1, picker);
        quick_select_frame(&ctx, &mut palette, vec![]);
        let output = quick_select_frame(&ctx, &mut palette, vec![]).0;
        let mark = quick_button(&output, "Mark ./test.py");
        let click = |palette: &mut command_palette::CommandPalette, pos| {
            assert!(quick_select_frame(&ctx, palette, quick_pointer(pos, true))
                .1
                .is_none());
            quick_select_frame(&ctx, palette, quick_pointer(pos, false)).1
        };
        assert_eq!(click(&mut palette, mark), None);
        assert!(ctx.memory(|m| m.has_focus(palette.query_widget_id.unwrap())));
        let output = quick_select_frame(&ctx, &mut palette, vec![]).0;
        assert_eq!(
            click(&mut palette, quick_button(&output, "Marked JSON")).as_deref(),
            Some(r#"["./test.py"]"#)
        );
        assert_eq!(click(&mut palette, quick_button(&output, "Mark all")), None);
        assert_eq!(palette.quick_select.as_ref().unwrap().1.marked_count(), 2);
        palette.set_query("ext:rs");
        let output = quick_select_frame(&ctx, &mut palette, vec![]).0;
        assert_eq!(
            click(&mut palette, quick_button(&output, "Copy marked")).as_deref(),
            Some("./main.rs")
        );
        assert_eq!(
            click(&mut palette, quick_button(&output, "Clear all")),
            None
        );
        assert_eq!(palette.quick_select.as_ref().unwrap().1.marked_count(), 0);
        let row = quick_button(&output, "Mark ./main.rs") + egui::vec2(64.0, 0.0);
        assert_eq!(click(&mut palette, row).as_deref(), Some("./main.rs"));
    }

    #[test]
    fn quick_select_small_view_keeps_rows_and_both_copy_scopes_reachable() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut palette = command_palette::CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./main.rs ./test.py");
        palette.set_quick_select(1, picker);
        let size = egui::vec2(240.0, 160.0);
        let mut frame = |events| quick_select_frame_at(&ctx, &mut palette, events, size);
        frame(vec![]);
        for (button, action, expected) in [
            ("Marks", "Mark all", None),
            ("Copy", "Copy marked", Some("./main.rs\n./test.py")),
            ("Marks", "Invert", None),
            ("Marks", "Mark all", None),
            ("Marks", "Clear visible", None),
            ("Copy", "Copy JSON", Some(r#"["./main.rs","./test.py"]"#)),
            ("Copy", "Copy paths", Some("./main.rs\n./test.py")),
            ("Copy", "Copy file names", Some("main.rs\ntest.py")),
        ] {
            let output = frame(vec![]).0;
            let row = quick_button(&output, "Mark ./main.rs");
            let menu = quick_button(&output, button);
            assert!(row.y > menu.y && row.y < size.y);
            frame(quick_pointer(menu, true));
            frame(quick_pointer(menu, false));
            frame(vec![]);
            let item = quick_button(&frame(vec![]).0, action);
            assert!(egui::Rect::from_min_size(egui::Pos2::ZERO, size).contains(item));
            frame(quick_pointer(item, true));
            let copied = frame(quick_pointer(item, false)).1;
            assert_eq!(copied.as_deref(), expected);
        }
    }

    #[test]
    fn quick_select_blur_retires_open_menus_and_pending_releases() {
        for (width, menu, label, popup) in [
            (300.0, "Marks", "Invert", "marks-menu"),
            (300.0, "Copy", "Copy matches", "copy-menu"),
            (520.0, "More", "Invert", "more-marks"),
            (700.0, "Files", "Copy file names", "files-menu"),
        ] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut palette = command_palette::CommandPalette::new();
            palette.open();
            let mut picker = crate::quick_select::QuickSelect::new();
            picker.scan("./a.rs ./b.rs");
            palette.set_quick_select(1, picker);
            let id = palette.quick_results_id().with(popup);
            let size = egui::vec2(width, 320.0);
            let mut frame = |events| quick_select_frame_at(&ctx, &mut palette, events, size);
            frame(vec![]);
            let pos = quick_button(&frame(vec![]).0, menu);
            frame(quick_pointer(pos, true));
            frame(quick_pointer(pos, false));
            frame(vec![]);
            let target = quick_button(&frame(vec![]).0, label);
            assert!(egui::Popup::is_id_open(&ctx, id));
            frame(quick_pointer(target, true));
            let mut release = quick_pointer(target, false);
            release.push(egui::Event::WindowFocused(false));
            assert_eq!(frame(release).1, None);
            assert!(!egui::Popup::is_id_open(&ctx, id));
            assert_eq!(frame(vec![egui::Event::WindowFocused(true)]).1, None);
            assert_eq!(palette.quick_select.as_ref().unwrap().1.marked_count(), 0);
        }
    }

    #[test]
    fn quick_select_bulk_click_cannot_follow_a_different_mark_or_filter() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut palette = command_palette::CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./main.rs ./test.py");
        palette.set_quick_select(1, picker);
        palette.quick_select.as_mut().unwrap().1.toggle_mark(0);
        quick_select_frame(&ctx, &mut palette, vec![]);
        for change_query in [false, true] {
            let output = quick_select_frame(&ctx, &mut palette, vec![]).0;
            let pos = quick_button(&output, "Copy marked");
            quick_select_frame(&ctx, &mut palette, quick_pointer(pos, true));
            if change_query {
                palette.set_query("type:path");
            } else {
                let picker = &mut palette.quick_select.as_mut().unwrap().1;
                picker.toggle_mark(0);
                picker.toggle_mark(1);
            }
            assert_eq!(
                quick_select_frame(&ctx, &mut palette, quick_pointer(pos, false)).1,
                None
            );
        }
    }

    fn find_focus_frame(
        ctx: &egui::Context,
        query: &mut String,
        events: Vec<egui::Event>,
    ) -> (egui::Id, [egui::Rect; 4], [bool; 3]) {
        let mut result = None;
        run_frame(
            ctx,
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                ui.horizontal(|ui| {
                    let input = find_query_edit(ui, query, false);
                    let mut state = crate::search::SearchState::new();
                    let [case, regex, word] = find_mode_controls(ui, &input, &mut state);
                    let outside = ui.button("Other control");
                    result = Some((
                        input.id,
                        [case.rect, regex.rect, word.rect, outside.rect],
                        [state.case_sensitive, state.use_regex, state.whole_word],
                    ));
                });
            },
        );
        result.unwrap()
    }

    fn find_focus_key(key: egui::Key, shift: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                shift,
                ..Default::default()
            },
        }
    }

    fn seed_find_cursor(
        ctx: &egui::Context,
        id: egui::Id,
        start: usize,
        end: usize,
    ) -> egui::text::CCursorRange {
        let range = egui::text::CCursorRange::two(
            egui::text::CCursor::new(start),
            egui::text::CCursor::new(end),
        );
        let mut state = egui::TextEdit::load_state(ctx, id).unwrap();
        state.cursor.set_char_range(Some(range));
        state.store(ctx, id);
        ctx.memory_mut(|m| m.request_focus(id));
        range
    }

    #[test]
    fn find_match_numbers_reject_ambiguous_and_out_of_range_input() {
        for invalid in [
            "",
            "0",
            " 2",
            "2 ",
            "+2",
            "-2",
            "2.0",
            "1\n2",
            "1\u{200b}2",
            "000002",
            "20001",
            "100000000000000",
        ] {
            assert_eq!(parse_match_number(invalid, 20000), None, "{invalid:?}");
        }
        assert_eq!(parse_match_number("１2", 12), Some(12));
        assert_eq!(parse_match_number("１２", 11), None);
        assert_eq!(parse_match_number("20000", 20000), Some(20000));
    }

    #[test]
    fn find_copy_buttons_wrap_and_retire_their_press_on_a_changed_target() {
        use crate::search::{FindStep, SearchState};
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut state = SearchState::new();
        let mut terminal = crate::terminal::TerminalState::new(24, 2);
        terminal.process_batch(b"abc abc abc");
        state.open();
        state.set_query("abc");
        state.refresh_for_terminal(&terminal, 0, "source", 0);
        let frame = |state: &SearchState, ready: bool, events| {
            let mut action = None;
            let output = run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(212.0, 180.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let shortcuts = super::super::input::FindShortcuts::unbound(
                        &crate::keybindings::KeyBindings::default(),
                    );
                    action = find_copy_controls(ui, state, shortcuts, ready);
                },
            );
            (output, action)
        };
        for (label, part) in [
            ("Copy hit", FindCopy::Match),
            ("Copy row", FindCopy::Line),
            ("Copy all rows", FindCopy::Rows),
            ("Copy all hits", FindCopy::Matches),
        ] {
            let pos = quick_button(&frame(&state, true, vec![]).0, label);
            assert!(pos.x <= 212.0 && pos.y <= 180.0);
            frame(&state, true, quick_pointer(pos, true));
            assert_eq!(frame(&state, true, quick_pointer(pos, false)).1, Some(part));
            frame(&state, true, quick_pointer(pos, true));
            state.navigate_to(&terminal, 0, "source", 0, FindStep::Next);
            assert_eq!(frame(&state, true, quick_pointer(pos, false)).1, None);
            frame(&state, false, quick_pointer(pos, true));
            assert_eq!(frame(&state, false, quick_pointer(pos, false)).1, None);
        }
        state.results_truncated = true;
        let pos = quick_button(&frame(&state, true, vec![]).0, "Copy all hits");
        frame(&state, true, quick_pointer(pos, true));
        assert_eq!(frame(&state, true, quick_pointer(pos, false)).1, None);
    }

    #[test]
    fn find_number_field_waits_for_explicit_confirmation_and_rejects_clipped_pastes() {
        use crate::search::{FindStep, SearchState};
        use egui::{Event, Key};
        let ctx = egui::Context::default();
        let mut state = SearchState::new();
        let mut terminal = crate::terminal::TerminalState::new(24, 2);
        terminal.process_batch(b"abc abc abc");
        state.set_query("abc");
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        let query = egui::Id::new("test-find");
        let mut frame = |open: bool, events| {
            let mut step = None;
            run_frame(
                &ctx,
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    if open {
                        open_find_number(ui.ctx(), query, &mut state);
                    }
                    let shortcuts = super::super::input::FindShortcuts::unbound(
                        &crate::keybindings::KeyBindings::default(),
                    );
                    step = find_jump_controls(ui, query, &mut state, shortcuts);
                },
            );
            step
        };
        let enter = || find_focus_key(Key::Enter, false);
        let release = || Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert_eq!(frame(true, vec![]), None);
        assert_eq!(frame(false, vec![Event::Text("２".into())]), None);
        assert_eq!(frame(false, vec![enter()]), Some(FindStep::Number(2)));
        // A held confirmation cannot trigger a second jump.
        assert_eq!(frame(false, vec![enter(), release()]), None);
        assert_eq!(
            frame(
                true,
                vec![Event::Paste("0000111111".into()), enter(), release()]
            ),
            None
        );
        assert_eq!(
            frame(true, vec![Event::Paste("3".into()), enter(), release()]),
            Some(FindStep::Number(3))
        );
        // A fast Alt+G, digit and Return can straddle the editor's X11
        // context switch. Preedit and commit still own the same Return.
        #[allow(deprecated)]
        let reopen = [
            Event::Ime(egui::ImeEvent::Disabled),
            Event::Ime(egui::ImeEvent::Enabled),
        ];
        for lifecycle in reopen {
            assert_eq!(
                frame(
                    true,
                    vec![Event::Text("2".into()), lifecycle, enter(), release()]
                ),
                Some(FindStep::Number(2))
            );
        }
        assert_eq!(
            frame(
                true,
                vec![
                    Event::Ime(egui::ImeEvent::Commit("2".into())),
                    enter(),
                    release()
                ]
            ),
            None
        );
        assert_eq!(
            frame(false, vec![Event::WindowFocused(false), enter()]),
            None
        );
        assert_eq!(state.query, "abc");
    }

    #[test]
    fn find_blur_ignores_late_edits_and_preserves_a_directed_selection() {
        let ctx = egui::Context::default();
        let mut query = "a界🙂z".to_owned();
        let (id, _, _) = find_focus_frame(&ctx, &mut query, vec![]);
        let range = seed_find_cursor(&ctx, id, 3, 1);
        find_focus_frame(&ctx, &mut query, vec![]);
        for events in [
            vec![
                egui::Event::WindowFocused(false),
                egui::Event::Text("迟".into()),
                find_focus_key(egui::Key::Backspace, false),
            ],
            vec![egui::Event::Ime(egui::ImeEvent::Commit("迟".into()))],
        ] {
            run_frame(
                &ctx,
                egui::RawInput {
                    focused: false,
                    events,
                    ..Default::default()
                },
                |ui| {
                    let before = ui.input(|input| input.events.clone());
                    ui.horizontal(|ui| {
                        find_query_edit(ui, &mut query, false);
                    });
                    assert_eq!(ui.input(|input| input.events.clone()), before);
                },
            );
            assert_eq!(query, "a界🙂z");
            let state = egui::TextEdit::load_state(&ctx, id).unwrap();
            assert_eq!(state.cursor.char_range(), Some(range));
        }
        find_focus_frame(
            &ctx,
            &mut query,
            vec![
                egui::Event::WindowFocused(true),
                egui::Event::Text("新".into()),
                egui::Event::WindowFocused(false),
                egui::Event::Paste("迟".into()),
                egui::Event::WindowFocused(true),
                egui::Event::Text("增".into()),
            ],
        );
        assert_eq!(query, "a新增z");
    }

    #[test]
    fn find_refocus_accepts_text_in_the_same_frame() {
        let ctx = egui::Context::default();
        let mut query = "a界🙂z".to_owned();
        let (id, _, _) = find_focus_frame(&ctx, &mut query, vec![]);
        seed_find_cursor(&ctx, id, 3, 1);
        find_focus_frame(&ctx, &mut query, vec![]);
        ctx.memory_mut(|memory| memory.surrender_focus(id));
        find_focus_frame(&ctx, &mut query, vec![]);

        run_frame(
            &ctx,
            egui::RawInput {
                events: vec![egui::Event::Text("X".into())],
                ..Default::default()
            },
            |ui| {
                ui.horizontal(|ui| {
                    assert!(find_query_edit(ui, &mut query, true).has_focus());
                });
            },
        );
        assert_eq!(query, "aXz");
    }

    #[test]
    fn find_opening_focuses_the_query_for_the_following_frame() {
        let ctx = egui::Context::default();
        let mut query = String::new();
        for opening in [true, false] {
            run_frame(
                &ctx,
                egui::RawInput {
                    events: if opening {
                        vec![]
                    } else {
                        vec![egui::Event::Text("query".into())]
                    },
                    ..Default::default()
                },
                |ui| {
                    egui::Window::new("Find")
                        .title_bar(false)
                        .show(ui.ctx(), |ui| {
                            find_query_edit(ui, &mut query, opening);
                        });
                },
            );
        }
        assert_eq!(query, "query");
    }

    #[test]
    fn find_options_restore_native_focus_and_directed_unicode_selection() {
        for control in 0..3 {
            for (start, end) in [(2, 2), (1, 3), (3, 1)] {
                let ctx = egui::Context::default();
                let mut query = "a界🙂z".to_owned();
                let (id, rects, _) = find_focus_frame(&ctx, &mut query, vec![]);
                let range = seed_find_cursor(&ctx, id, start, end);
                find_focus_frame(&ctx, &mut query, vec![]);
                let pos = rects[control].center();
                for pressed in [true, false] {
                    let (_, _, clicked) = find_focus_frame(
                        &ctx,
                        &mut query,
                        vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                    );
                    if !pressed {
                        assert_eq!(clicked, std::array::from_fn(|i| i == control));
                    } else {
                        find_focus_frame(&ctx, &mut query, vec![]);
                        find_focus_frame(&ctx, &mut query, vec![]);
                    }
                }
                assert!(ctx.memory(|m| m.has_focus(id)));
                assert_eq!(
                    egui::TextEdit::load_state(&ctx, id)
                        .unwrap()
                        .cursor
                        .char_range(),
                    Some(range)
                );
                assert_eq!(query, "a界🙂z");
                // The next text event edits the saved range, never appends blindly.
                find_focus_frame(&ctx, &mut query, vec![egui::Event::Text("X".into())]);
                assert_eq!(query, if start == end { "a界X🙂z" } else { "aXz" });
            }
        }
    }

    #[test]
    fn find_enter_navigation_keeps_focus_and_selection_for_next_edit() {
        for shift in [false, true] {
            let ctx = egui::Context::default();
            let mut query = "a界🙂z".to_owned();
            let (id, _, _) = find_focus_frame(&ctx, &mut query, vec![]);
            let range = seed_find_cursor(&ctx, id, 3, 1);
            find_focus_frame(
                &ctx,
                &mut query,
                vec![find_focus_key(egui::Key::Enter, shift)],
            );
            assert!(ctx.memory(|m| m.has_focus(id)));
            assert_eq!(
                egui::TextEdit::load_state(&ctx, id)
                    .unwrap()
                    .cursor
                    .char_range(),
                Some(range)
            );
            assert_eq!(query, "a界🙂z");
            find_focus_frame(&ctx, &mut query, vec![egui::Event::Text("X".into())]);
            assert_eq!(query, "aXz");
        }
    }

    #[test]
    fn find_options_allow_keyboard_activation_then_resume_query_editing() {
        for control in 0..3 {
            let ctx = egui::Context::default();
            let mut query = "a界🙂z".to_owned();
            let (id, _, _) = find_focus_frame(&ctx, &mut query, vec![]);
            let range = seed_find_cursor(&ctx, id, 3, 1);
            find_focus_frame(&ctx, &mut query, vec![]);
            for _ in 0..=control {
                find_focus_frame(
                    &ctx,
                    &mut query,
                    vec![find_focus_key(egui::Key::Tab, false)],
                );
                find_focus_frame(&ctx, &mut query, vec![]);
            }
            let (_, _, clicked) = find_focus_frame(
                &ctx,
                &mut query,
                vec![find_focus_key(egui::Key::Space, false)],
            );
            assert_eq!(clicked, std::array::from_fn(|i| i == control));
            assert!(ctx.memory(|m| m.has_focus(id)));
            assert_eq!(
                egui::TextEdit::load_state(&ctx, id)
                    .unwrap()
                    .cursor
                    .char_range(),
                Some(range)
            );
            find_focus_frame(&ctx, &mut query, vec![egui::Event::Text("X".into())]);
            assert_eq!(query, "aXz");
        }
    }

    #[test]
    fn find_changed_query_invalidates_blurred_selection() {
        let ctx = egui::Context::default();
        let mut query = "a界🙂z".to_owned();
        let (id, _, _) = find_focus_frame(&ctx, &mut query, vec![]);
        seed_find_cursor(&ctx, id, 3, 1);
        find_focus_frame(&ctx, &mut query, vec![]);
        find_focus_frame(
            &ctx,
            &mut query,
            vec![find_focus_key(egui::Key::Tab, false)],
        );
        find_focus_frame(&ctx, &mut query, vec![]);
        query = "new history query".into();
        find_focus_frame(&ctx, &mut query, vec![]);
        assert!(ctx
            .data(|data| data
                .get_temp::<(String, egui::text::CCursorRange)>(id.with("find_selection")))
            .is_none());
        let (_, _, clicked) = find_focus_frame(
            &ctx,
            &mut query,
            vec![find_focus_key(egui::Key::Space, false)],
        );
        assert!(clicked[0]);
        assert!(ctx.memory(|m| m.has_focus(id)));
        assert_eq!(query, "new history query");
        // Editing the new query replaces the old saved range for later controls.
        let latest = seed_find_cursor(&ctx, id, 4, 7);
        find_focus_frame(&ctx, &mut query, vec![]);
        assert_eq!(
            ctx.data(|data| data
                .get_temp::<(String, egui::text::CCursorRange)>(id.with("find_selection"))),
            Some((query, latest))
        );
    }

    #[test]
    fn find_focus_does_not_capture_tab_or_unrelated_clicks() {
        let ctx = egui::Context::default();
        let mut query = "draft".to_owned();
        let (id, rects, _) = find_focus_frame(&ctx, &mut query, vec![]);
        seed_find_cursor(&ctx, id, 2, 2);
        find_focus_frame(
            &ctx,
            &mut query,
            vec![find_focus_key(egui::Key::Tab, false)],
        );
        find_focus_frame(&ctx, &mut query, vec![]);
        assert!(!ctx.memory(|m| m.has_focus(id)));
        seed_find_cursor(&ctx, id, 2, 2);
        for pressed in [true, false] {
            let pos = rects[3].center();
            find_focus_frame(
                &ctx,
                &mut query,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert!(!ctx.memory(|m| m.has_focus(id)));
        assert_eq!(query, "draft");
    }

    #[test]
    fn workflow_loading_keeps_typed_query_without_delayed_acceptance() {
        let ctx = egui::Context::default();
        let mut state = crate::workflow_picker::WorkflowPickerState::new(Vec::new())
            .with_target("original".into());
        state.begin_loading(0);
        let input = |events| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(500.0, 360.0),
            )),
            events,
            ..Default::default()
        };
        for _ in 0..3 {
            run_frame(&ctx, input(vec![]), |_ui| {
                assert!(draw_workflow_picker(&ctx, &mut state, &theme::Theme::default()).is_none());
            });
        }
        state.request_confirm();
        run_frame(
            &ctx,
            input(vec![
                egui::Event::Paste("run".into()),
                egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]),
            |_ui| {
                assert!(draw_workflow_picker(&ctx, &mut state, &theme::Theme::default()).is_none());
            },
        );
        assert!(
            ctx.text_edit_focused(),
            "a loading Enter must not blur the query"
        );
        let mut workflow = workflow_ui_fixture(0);
        workflow.name = "run".into();
        state.apply_library_snapshot(&jterm_core::workflows::RefreshSnapshot {
            value: std::sync::Arc::new(crate::workflows::LibraryScan {
                workflows: vec![workflow],
                refused: Vec::new(),
            }),
            revision: 2,
            loading: false,
            error: None,
        });
        assert_eq!(state.query(), "run");
        assert_eq!(state.target_session_id(), Some("original"));
        run_frame(&ctx, input(vec![]), |_ui| {
            assert!(draw_workflow_picker(&ctx, &mut state, &theme::Theme::default()).is_none());
        });
        state.request_confirm();
        run_frame(&ctx, input(vec![]), |_ui| {
            assert!(matches!(
                draw_workflow_picker(&ctx, &mut state, &theme::Theme::default()),
                Some(WorkflowPickerAction::Accept(_))
            ));
        });
    }

    #[test]
    fn workflow_picker_tab_and_confirm_cannot_fill_the_old_highlight() {
        for (error, reverse) in [(false, false), (true, false), (false, true)] {
            let ctx = egui::Context::default();
            let workflows = ["first", "second"].map(|name| {
                let mut workflow = workflow_ui_fixture(0);
                workflow.name = name.into();
                workflow.command = format!("printf {name}");
                workflow
            });
            let mut state = crate::workflow_picker::WorkflowPickerState::new(workflows.to_vec());
            if error {
                state.apply_library_snapshot(&jterm_core::workflows::RefreshSnapshot {
                    value: std::sync::Arc::new(crate::workflows::LibraryScan {
                        workflows: workflows.to_vec(),
                        refused: Vec::new(),
                    }),
                    revision: 1,
                    loading: false,
                    error: Some("offline".into()),
                });
            }
            assert!(state.select(1));
            let mut frame = |events, confirm| {
                if confirm {
                    state.request_confirm();
                }
                let mut action = None;
                run_frame(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(800.0, 640.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |_ui| {
                        action = draw_workflow_picker(&ctx, &mut state, &theme::Theme::default());
                    },
                );
                action
            };
            for _ in 0..3 {
                assert!(frame(vec![], false).is_none());
            }
            assert!(ctx.text_edit_focused());
            // The prepass consumes Enter, leaving Tab for egui.
            let action = frame(vec![find_focus_key(egui::Key::Tab, reverse)], true);
            if reverse {
                assert!(action.is_none());
                assert!(frame(vec![], false).is_none(), "no deferred confirmation");
            } else if error {
                assert!(matches!(action, Some(WorkflowPickerAction::Refresh)));
            } else {
                assert!(matches!(
                    action,
                    Some(WorkflowPickerAction::Accept(workflow)) if workflow.command == "printf first"
                ));
            }
        }
    }

    #[test]
    fn workflow_picker_applies_metadata_before_enter_and_keeps_invalid_edits_open() {
        for (query, valid) in [("标签：qa args:yes", true), ("tag:qa args:", false)] {
            let ctx = egui::Context::default();
            let mut first = workflow_ui_fixture(0);
            first.name = "Alpha".into();
            let mut second = workflow_ui_fixture(1);
            second.name = "Beta".into();
            let mut state = crate::workflow_picker::WorkflowPickerState::new(vec![first, second]);
            let input = |events| egui::RawInput {
                events,
                ..Default::default()
            };
            for _ in 0..3 {
                run_frame(&ctx, input(vec![]), |_ui| {
                    assert!(
                        draw_workflow_picker(&ctx, &mut state, &theme::Theme::default()).is_none()
                    );
                });
            }
            state.request_confirm();
            let mut action = None;
            run_frame(&ctx, input(vec![egui::Event::Paste(query.into())]), |_ui| {
                action = draw_workflow_picker(&ctx, &mut state, &theme::Theme::default());
            });
            if valid {
                assert!(
                    matches!(action, Some(WorkflowPickerAction::Accept(wf)) if wf.name == "Beta")
                );
            } else {
                assert!(state.filter_error().is_some());
                assert!(action.is_none());
                assert!(!state.take_confirm_request());
            }
        }
    }

    #[test]
    fn workflow_picker_same_frame_query_edit_selects_latest_match() {
        let ctx = egui::Context::default();
        let mut first = workflow_ui_fixture(0);
        first.name = "choice A".into();
        let mut second = first.clone();
        second.name = "choice B".into();
        second.command = "printf B".into();
        let mut state = crate::workflow_picker::WorkflowPickerState::new(vec![first, second]);
        *state.query_buffer_mut() = "choice ".into();
        state.sync_query();
        let input = |events| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(280.0, 200.0),
            )),
            events,
            ..Default::default()
        };
        for _ in 0..3 {
            run_frame(&ctx, input(vec![]), |_ui| {
                assert!(draw_workflow_picker(&ctx, &mut state, &theme::Theme::default()).is_none());
            });
        }
        state.request_confirm();
        let mut action = None;
        run_frame(&ctx, input(vec![egui::Event::Text("B".into())]), |_ui| {
            action = draw_workflow_picker(&ctx, &mut state, &theme::Theme::default());
        });
        match action {
            Some(WorkflowPickerAction::Accept(workflow)) => {
                assert_eq!(workflow.command, "printf B")
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn workflow_picker_copy_uses_the_latest_match_and_ignores_empty_or_invalid_results() {
        for (query, expected) in [("second", true), ("missing", false), ("args:?", false)] {
            let ctx = egui::Context::default();
            let first = workflow_ui_fixture(0);
            let mut second = workflow_ui_fixture(1);
            second.name = "second".into();
            let mut state = crate::workflow_picker::WorkflowPickerState::new(vec![first, second]);
            let mut frame = |events, copy| {
                if copy {
                    state.request_copy();
                }
                let mut action = None;
                run_frame(
                    &ctx,
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |_ui| {
                        action = draw_workflow_picker(&ctx, &mut state, &theme::Theme::default());
                    },
                );
                action
            };
            for _ in 0..3 {
                assert!(frame(vec![], false).is_none());
            }
            let action = frame(vec![egui::Event::Paste(query.into())], true);
            if expected {
                assert!(matches!(action, Some(WorkflowPickerAction::Copy(wf))
                    if wf.name == "second" && !wf.args.is_empty()));
            } else {
                assert!(action.is_none());
            }
            assert!(frame(vec![], false).is_none());
        }
    }

    #[test]
    fn workflow_picker_drops_late_confirmations_while_unfocused() {
        let ctx = egui::Context::default();
        let mut state =
            crate::workflow_picker::WorkflowPickerState::new(vec![workflow_ui_fixture(0)]);
        for (focused, copy) in [
            (true, None),
            (false, Some(true)),
            (false, Some(false)),
            (true, None),
        ] {
            match copy {
                Some(true) => state.request_copy(),
                Some(false) => state.request_confirm(),
                None => {}
            }
            run_frame(
                &ctx,
                egui::RawInput {
                    focused,
                    ..Default::default()
                },
                |_ui| {
                    assert!(
                        draw_workflow_picker(&ctx, &mut state, &theme::Theme::default()).is_none()
                    );
                },
            );
        }
    }

    #[test]
    fn workflow_picker_manual_scroll_survives_idle_repaint() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut state = crate::workflow_picker::WorkflowPickerState::new(
            (0..15)
                .map(|index| {
                    let mut workflow = workflow_ui_fixture(0);
                    workflow.name = format!("Choice {index:02}");
                    workflow
                })
                .collect(),
        );
        let mut frame = |events| {
            run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(400.0, 300.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_ui| {
                    assert!(
                        draw_workflow_picker(&ctx, &mut state, &theme::Theme::default()).is_none()
                    );
                },
            )
        };
        for _ in 0..3 {
            frame(vec![]);
        }
        let position = egui::pos2(350.0, 120.0);
        frame(vec![egui::Event::PointerMoved(position)]);
        frame(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            phase: egui::TouchPhase::Move,
            delta: egui::vec2(0.0, -500.0),
            modifiers: egui::Modifiers::NONE,
        }]);
        let mut output = frame(vec![]);
        for _ in 0..30 {
            output = frame(vec![]);
        }
        let nodes = &output
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes;
        let first = nodes
            .iter()
            .find(|(_, n)| {
                n.label()
                    .is_some_and(|l| l.starts_with("Workflow Choice 00;"))
            })
            .unwrap()
            .1
            .bounds()
            .unwrap();
        assert!(
            first.y1 < 60.0,
            "idle repaint must not drag the reading position back to selected first row: {first:?}"
        );
    }

    #[test]
    fn workflow_arguments_same_frame_tab_then_confirm_honors_cancel() {
        for (reverse, blur) in [(false, false), (true, false), (true, true)] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut state = crate::workflow_picker::WorkflowArgsState::new(workflow_ui_fixture(1));
            let mut frame = |events, confirm| {
                if confirm {
                    state.request_confirm();
                }
                let mut action = None;
                let output = run_frame(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(800.0, 640.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        let _ = ui.button("Background action");
                        action = draw_workflow_args(&ctx, &mut state, &theme::Theme::default());
                    },
                );
                (output, action)
            };
            frame(vec![], false);
            frame(vec![], false);
            let output = frame(vec![], false).0;
            if !reverse {
                let insert = output
                    .platform_output
                    .accesskit_update
                    .unwrap()
                    .nodes
                    .iter()
                    .find(|(_, node)| {
                        node.role() == egui::accesskit::Role::Button
                            && node.label() == Some("Insert command")
                    })
                    .unwrap()
                    .0;
                frame(
                    vec![egui::Event::AccessKitActionRequest(
                        egui::accesskit::ActionRequest {
                            action: egui::accesskit::Action::Focus,
                            target_tree: egui::accesskit::TreeId::ROOT,
                            target_node: insert,
                            data: None,
                        },
                    )],
                    false,
                );
            }
            let modifiers = egui::Modifiers {
                shift: reverse,
                ..egui::Modifiers::NONE
            };
            let (_, action) = frame(
                vec![egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                true,
            );
            if reverse {
                assert_eq!(action, None);
                if blur {
                    assert_eq!(
                        frame(vec![egui::Event::WindowFocused(false)], false).1,
                        None
                    );
                    assert_eq!(frame(vec![egui::Event::WindowFocused(true)], false).1, None);
                } else {
                    assert_eq!(frame(vec![], false).1, Some(WorkflowArgsAction::Cancel));
                }
            } else {
                assert_eq!(action, Some(WorkflowArgsAction::Cancel));
            }
        }
    }

    #[test]
    fn workflow_page_controls_do_not_reuse_row_clicks_or_pending_confirmations() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut state = crate::workflow_picker::WorkflowPickerState::new(
            (0..33)
                .map(|index| {
                    let mut workflow = workflow_ui_fixture(0);
                    workflow.name = format!("Build {index:02}");
                    workflow.command = format!("printf {index}");
                    workflow
                })
                .collect(),
        );
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(280.0, 200.0));
        let frame = |state: &mut crate::workflow_picker::WorkflowPickerState, events| {
            let mut action = None;
            let output = run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |_ui| action = draw_workflow_picker(&ctx, state, &theme::Theme::default()),
            );
            (output, action)
        };
        let control = |output: &egui::FullOutput, label: &str| {
            let (id, node) = output
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|(_, node)| {
                    node.role() == egui::accesskit::Role::Button
                        && node.label().is_some_and(|s| s.starts_with(label))
                })
                .unwrap();
            let bounds = node.bounds().unwrap();
            assert!(
                bounds.x0 >= 0.0 && bounds.x1 <= 280.0 && bounds.y0 >= 0.0 && bounds.y1 <= 200.0,
                "{label}: {bounds:?}"
            );
            *id
        };
        let click = |target_node| {
            egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node,
                data: None,
            })
        };
        frame(&mut state, vec![]);
        frame(&mut state, vec![]);
        let first = frame(&mut state, vec![]).0;
        let next = control(&first, "Next");
        let old = control(&first, "Workflow Build 00;");
        state.request_confirm();
        assert!(frame(&mut state, vec![click(next)]).1.is_none());
        assert_eq!(state.visible_range(), 15..30);
        for _ in 0..3 {
            assert!(frame(&mut state, vec![]).1.is_none());
        }
        let second = frame(&mut state, vec![click(old)]);
        assert!(second.1.is_none());
        let current = control(&second.0, "Workflow Build 15;");
        assert_ne!(old, current);
        assert!(matches!(
            frame(&mut state, vec![click(current)]).1,
            Some(WorkflowPickerAction::Accept(workflow)) if workflow.command == "printf 15"
        ));
        let prev = control(&second.0, "Prev");
        assert!(frame(&mut state, vec![click(prev)]).1.is_none());
        assert_eq!(state.visible_range(), 0..15);
    }

    #[test]
    fn workflow_picker_assistive_click_preserves_full_command_and_query_identity() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut workflow = workflow_ui_fixture(0);
        workflow.name = "First workflow".into();
        workflow.command = format!("printf {}", "参数🙂".repeat(4000));
        let expected = workflow.command.clone();
        let mut other = workflow_ui_fixture(0);
        other.name = "Second workflow".into();
        let mut state = crate::workflow_picker::WorkflowPickerState::new(vec![workflow, other]);
        let frame = |state: &mut crate::workflow_picker::WorkflowPickerState, events| {
            let mut action = None;
            let output = run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(280.0, 200.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_ui| {
                    action = draw_workflow_picker(&ctx, state, &theme::Theme::default());
                },
            );
            (output, action)
        };
        frame(&mut state, vec![]);
        frame(&mut state, vec![]);
        let output = frame(&mut state, vec![]).0;
        let (node, row) = output
            .platform_output
            .accesskit_update
            .unwrap()
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == egui::accesskit::Role::Button
                    && node
                        .label()
                        .is_some_and(|label| label.starts_with("Workflow First workflow;"))
            })
            .map(|(id, node)| (*id, node.bounds().unwrap()))
            .unwrap();
        let click = || {
            egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: node,
                data: None,
            })
        };
        match frame(&mut state, vec![click()]).1 {
            Some(WorkflowPickerAction::Accept(workflow)) => assert_eq!(workflow.command, expected),
            action => panic!("unexpected {action:?}"),
        }
        let pointer = egui::pos2(row.x0 as f32 + 8.0, row.y0 as f32 + 8.0);
        frame(&mut state, vec![egui::Event::PointerMoved(pointer)]);
        state.select_next();
        state.request_confirm();
        let moved = egui::Event::PointerMoved(pointer + egui::vec2(1.0, 0.0));
        match frame(&mut state, vec![moved]).1 {
            Some(WorkflowPickerAction::Accept(workflow)) => {
                assert_eq!(workflow.name, "Second workflow")
            }
            action => panic!("pointer motion retargeted Enter: {action:?}"),
        }
        *state.query_buffer_mut() = "Second".into();
        state.sync_query();
        frame(&mut state, vec![]);
        assert!(
            frame(&mut state, vec![click()]).1.is_none(),
            "stale assistive click must not retarget a different workflow"
        );
    }

    #[test]
    fn workflow_refused_enter_keeps_the_field_ready_for_correction() {
        let ctx = egui::Context::default();
        let mut workflow = workflow_ui_fixture(1);
        workflow.args[0].default = None;
        let mut state = crate::workflow_picker::WorkflowArgsState::new(workflow);
        let input = |events| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 640.0),
            )),
            events,
            ..Default::default()
        };
        for _ in 0..3 {
            run_frame(&ctx, input(vec![]), |_ui| {
                draw_workflow_args(&ctx, &mut state, &theme::Theme::default());
            });
        }
        let field = ctx
            .memory(|memory| memory.focused())
            .expect("argument input focused");
        state.request_confirm();
        let mut action = None;
        run_frame(
            &ctx,
            input(vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]),
            |_ui| {
                action = draw_workflow_args(&ctx, &mut state, &theme::Theme::default());
            },
        );
        assert_eq!(action, Some(WorkflowArgsAction::Submit));
        state.error = Some(state.render().unwrap_err());
        assert_eq!(ctx.memory(|memory| memory.focused()), Some(field));
        run_frame(
            &ctx,
            input(vec![egui::Event::Text("RECOVERED".into())]),
            |_ui| {
                assert_eq!(
                    draw_workflow_args(&ctx, &mut state, &theme::Theme::default()),
                    None
                );
            },
        );
        assert_eq!(state.render().unwrap(), "printf RECOVERED");
        assert!(
            state.error.is_none(),
            "a real edit clears the obsolete refusal"
        );
    }

    #[test]
    fn workflow_refusal_stays_visible_outside_a_long_form() {
        for size in [egui::vec2(280.0, 200.0), egui::vec2(1000.0, 680.0)] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut workflow = workflow_ui_fixture(64);
            for arg in &mut workflow.args {
                arg.default = None;
            }
            workflow.command = format!(
                "printf {}",
                workflow
                    .args
                    .iter()
                    .map(|arg| format!("{{{}}}", arg.name))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            let mut state = crate::workflow_picker::WorkflowArgsState::new(workflow);
            state.error = Some(state.render().unwrap_err());
            let accessible_error =
                crate::workflow_picker::display_label(state.error.as_deref().unwrap());
            assert!(accessible_error.len() > 200, "exercise visual truncation");
            let mut output = None;
            for _ in 0..3 {
                output = Some(run_frame(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                        ..Default::default()
                    },
                    |_ui| {
                        draw_workflow_args(&ctx, &mut state, &theme::Theme::default());
                    },
                ));
            }
            let output = output.unwrap();
            let error = output
                .platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .into_iter()
                .find(|(_, node)| {
                    // TextRun children carry visually elided glyphs; IdMap
                    // iteration does not guarantee the full Label comes first.
                    node.role() == egui::accesskit::Role::Label
                        && node
                            .value()
                            .is_some_and(|value| value.contains("missing values: arg0"))
                })
                .expect("the refusal remains accessible")
                .1;
            assert_eq!(
                error.value(),
                Some(accessible_error.as_str()),
                "visual ellipsis must preserve the full bounded accessible error"
            );
            let bounds = error.bounds().unwrap();
            assert!(
                bounds.y0 >= 0.0 && bounds.y1 <= size.y as f64,
                "error is outside the viewport: {bounds:?}"
            );
            assert!(
                state.error.is_some(),
                "idle repaint does not erase feedback"
            );
        }
    }

    fn workflow_ui_fixture(count: usize) -> crate::workflows::Workflow {
        crate::workflows::Workflow {
            name: "Review workflow".into(),
            description: "A bounded parameter form".into(),
            command: "printf {arg0}".into(),
            tags: vec!["qa".into()],
            shell: None,
            source_path: None,
            args: (0..count)
                .map(|index| crate::workflows::WorkflowArg {
                    name: format!("arg{index}"),
                    description: format!("Argument {index}"),
                    default: Some("A".into()),
                })
                .collect(),
        }
    }

    #[test]
    fn workflow_arguments_keep_actions_inside_small_and_large_windows() {
        for size in [egui::vec2(280.0, 200.0), egui::vec2(1000.0, 680.0)] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut state = crate::workflow_picker::WorkflowArgsState::new(workflow_ui_fixture(64));
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
            let mut output = None;
            for _ in 0..3 {
                output = Some(run_frame(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |_ui| {
                        assert_eq!(
                            draw_workflow_args(&ctx, &mut state, &theme::Theme::default()),
                            None
                        );
                    },
                ));
            }
            let output = output.unwrap();
            let nodes = &output
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes;
            for label in ["Insert command", "Cancel", "Copy"] {
                let node = nodes
                    .iter()
                    .find(|(_, node)| {
                        node.role() == egui::accesskit::Role::Button && node.label() == Some(label)
                    })
                    .unwrap();
                let bounds = node.1.bounds().unwrap();
                assert!(
                    bounds.x0 >= 0.0
                        && bounds.y0 >= 0.0
                        && bounds.x1 <= size.x as f64
                        && bounds.y1 <= size.y as f64,
                    "{label} outside {size:?}: {bounds:?}"
                );
            }
        }
    }

    #[test]
    fn workflow_arguments_focused_reset_and_cancel_own_enter() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut state = crate::workflow_picker::WorkflowArgsState::new(workflow_ui_fixture(1));
        *state.row_mut(0).unwrap().1 = "edited".into();
        state.sync();
        let mut frame = |events, confirm| {
            if confirm {
                state.request_confirm();
            }
            let mut action = None;
            let output = run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 640.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_ui| {
                    action = draw_workflow_args(&ctx, &mut state, &theme::Theme::default());
                },
            );
            (output, action, state.render().unwrap())
        };
        frame(vec![], false);
        frame(vec![], false);
        let output = frame(vec![], false).0;
        let nodes = output.platform_output.accesskit_update.unwrap().nodes;
        let focus = |label| {
            let target_node = nodes
                .iter()
                .find(|(_, node)| {
                    node.role() == egui::accesskit::Role::Button && node.label() == Some(label)
                })
                .unwrap()
                .0;
            egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Focus,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node,
                data: None,
            })
        };
        assert_eq!(frame(vec![focus("Reset")], false).2, "printf edited");
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let (_, action, command) = frame(vec![enter], true);
        assert_eq!(action, None, "reset cannot also submit");
        assert_eq!(command, "printf A");
        assert_eq!(frame(vec![], false).1, None);
        assert_eq!(frame(vec![focus("Copy")], false).1, None);
        assert_eq!(frame(vec![], true).1, Some(WorkflowArgsAction::Copy));
        assert_eq!(frame(vec![focus("Cancel")], false).1, None);
        assert_eq!(frame(vec![], true).1, Some(WorkflowArgsAction::Cancel));
    }

    #[test]
    fn workflow_copy_waits_for_committed_arguments_and_uses_same_frame_edits() {
        use egui::{Event, ImeEvent};
        let ctx = egui::Context::default();
        let mut state = crate::workflow_picker::WorkflowArgsState::new(workflow_ui_fixture(1));
        let mut frame = |events, copy| {
            if copy {
                state.request_copy();
            }
            let mut action = None;
            run_frame(
                &ctx,
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |_ui| {
                    action = draw_workflow_args(&ctx, &mut state, &theme::Theme::default());
                },
            );
            action
        };
        for _ in 0..3 {
            assert_eq!(frame(vec![], false), None);
        }
        let preedit = Event::Ime(ImeEvent::Preedit {
            text: "B".into(),
            active_range_chars: Some(0..1),
        });
        assert_eq!(frame(vec![preedit], true), None);
        assert_eq!(frame(vec![], true), None);
        assert_eq!(
            frame(vec![Event::Ime(ImeEvent::Commit("C".into()))], false),
            None
        );
        assert_eq!(
            frame(vec![Event::Text("D".into())], true),
            Some(WorkflowArgsAction::Copy)
        );
        assert_eq!(state.render().unwrap(), "printf ACD");
    }

    #[test]
    fn workflow_draft_survives_ime_disable_and_tab_until_reset() {
        use egui::{Event, ImeEvent};
        let ctx = egui::Context::default();
        let mut state = crate::workflow_picker::WorkflowArgsState::new(workflow_ui_fixture(1));
        let mut frame = |events, intent| {
            match intent {
                Some(WorkflowArgsAction::Copy) => state.request_copy(),
                Some(WorkflowArgsAction::Submit) => state.request_confirm(),
                _ => {}
            }
            let mut action = None;
            run_frame(
                &ctx,
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |_ui| {
                    action = draw_workflow_args(&ctx, &mut state, &theme::Theme::default());
                },
            );
            action
        };
        for _ in 0..3 {
            assert_eq!(frame(vec![], None), None);
        }
        let preedit = Event::Ime(ImeEvent::Preedit {
            text: "pinyin".into(),
            active_range_chars: None,
        });
        let copy = || Some(WorkflowArgsAction::Copy);
        assert_eq!(frame(vec![preedit], None), None);
        #[allow(deprecated)]
        let disabled = Event::Ime(ImeEvent::Disabled);
        assert_eq!(frame(vec![disabled], copy()), None);
        let tab = Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert_eq!(frame(vec![tab], None), None);
        assert_eq!(frame(vec![], copy()), None);
        assert_eq!(frame(vec![], Some(WorkflowArgsAction::Submit)), None);
        assert_eq!(frame(vec![], copy()), copy());
        assert_eq!(state.render().unwrap(), "printf A");
    }

    #[test]
    fn workflow_arguments_confirmation_observes_actual_text_edit() {
        let ctx = egui::Context::default();
        let mut state = crate::workflow_picker::WorkflowArgsState::new(workflow_ui_fixture(1));
        let input = |events| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 640.0),
            )),
            events,
            ..Default::default()
        };
        for _ in 0..3 {
            run_frame(&ctx, input(vec![]), |_ui| {
                draw_workflow_args(&ctx, &mut state, &theme::Theme::default());
            });
        }
        state.request_confirm();
        let mut action = None;
        run_frame(&ctx, input(vec![egui::Event::Text("B".into())]), |_ui| {
            action = draw_workflow_args(&ctx, &mut state, &theme::Theme::default());
        });
        assert_eq!(action, Some(WorkflowArgsAction::Submit));
        assert_eq!(state.render().unwrap(), "printf AB");
    }

    #[test]
    fn compact_block_search_controls_preserve_focus_across_resize() {
        let ctx = egui::Context::default();
        let frame = |compact: bool, events, focus: bool| {
            let mut result = None;
            run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(280.0, 240.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if !compact {
                            ui.label("Match");
                        }
                        let _ = block_search_control(ui, "match-case", "Aa", Some(false));
                        let response = block_search_control(
                            ui,
                            "reset",
                            if compact { "↺" } else { "Reset" },
                            None,
                        );
                        if focus {
                            response.request_focus();
                        }
                        result = Some((response.id, response.has_focus(), response.clicked()));
                    });
                },
            );
            result.unwrap()
        };
        let original = frame(false, vec![], true).0;
        assert!(frame(false, vec![], false).1);
        let resized = frame(true, vec![], false);
        assert_eq!(resized.0, original);
        assert!(
            resized.1,
            "compact labels must not transfer focus to another action"
        );
        let pressed = frame(
            true,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            false,
        );
        assert!(pressed.2, "Enter still activates the same Reset button");
    }

    #[test]
    fn compact_block_search_viewport_stays_bounded_and_virtualized() {
        for height in [1.0, 24.0, 40.0, 120.0] {
            let ctx = egui::Context::default();
            let mut drawn = 0;
            let mut last_visible = false;
            for _ in 0..3 {
                run_frame(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(280.0, 240.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        let output = block_search_result_scroll_area(height)
                            .vertical_scroll_offset(9_999.0 * 44.0)
                            .show_rows(ui, 40.0, 10_000, |ui, range| {
                                drawn = range.len();
                                last_visible = range.contains(&9_999);
                                for _ in range {
                                    ui.allocate_exact_size(
                                        egui::vec2(240.0, 40.0),
                                        egui::Sense::hover(),
                                    );
                                }
                            });
                        assert!(output.inner_rect.height() <= height + 0.1);
                        assert!(ui.label("Search keyboard help").rect.bottom() <= 240.0);
                    },
                );
            }
            assert!(drawn <= 5, "only visible rows may be built: {drawn}");
            assert!(
                last_visible,
                "navigation can still reveal the final indexed result"
            );
        }
    }

    #[test]
    fn history_picker_bounds_follow_narrow_and_short_viewports() {
        for (width, height) in [
            (1000.0, 680.0),
            (360.0, 640.0),
            (360.0, 300.0),
            (280.0, 200.0),
        ] {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height));
            let panel = history_picker_rect(screen);
            assert!(screen.contains_rect(panel));
            assert!(panel.width() <= width - 32.0);
            assert!(panel.height() <= height - 32.0);
        }
    }

    #[test]
    fn workflow_picker_row_text_does_not_steal_pointer_activation() {
        let ctx = egui::Context::default();
        let record = workflow_ui_fixture(0);
        let theme = theme::Theme::default();
        let mut rect = egui::Rect::NOTHING;
        let mut clicked = false;
        let mut frame = |events| {
            run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(360.0, 200.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(240.0);
                    let response = workflow_picker_row(
                        ui,
                        egui::Id::new("pointer-workflow-row"),
                        &record,
                        false,
                        &theme,
                    );
                    rect = response.rect;
                    clicked = response.clicked_by(egui::PointerButton::Primary);
                },
            );
            (rect, clicked)
        };
        let (row, _) = frame(vec![]);
        frame(vec![]);
        let pos = row.min + egui::vec2(8.0, 8.0);
        frame(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let (_, clicked) = frame(vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(
            clicked,
            "row labels are display-only; their hit boxes must not intercept the button"
        );
    }

    #[test]
    fn history_picker_row_text_does_not_steal_pointer_activation() {
        let ctx = egui::Context::default();
        let record = jterm_core::command_history::CommandHistoryRecord {
            command: "printf row-click".into(),
            cwd: Some("/work/ember".into()),
            exit_code: 0,
            end_time_ms: None,
        };
        let theme = theme::Theme::default();
        let mut rect = egui::Rect::NOTHING;
        let mut clicked = false;
        let mut frame = |events| {
            run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(360.0, 200.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(240.0);
                    let response = history_picker_row(
                        ui,
                        egui::Id::new("pointer-history-row"),
                        &record,
                        None,
                        false,
                        &theme,
                        None,
                    );
                    rect = response.rect;
                    clicked = response.clicked_by(egui::PointerButton::Primary);
                },
            );
            (rect, clicked)
        };
        let (row, _) = frame(vec![]);
        frame(vec![]);
        let pos = row.min + egui::vec2(8.0, 8.0);
        frame(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let (_, clicked) = frame(vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(
            clicked,
            "row labels are display-only; their hit boxes must not intercept the button"
        );
    }

    #[test]
    fn history_picker_row_is_bounded_accessible_and_activates_exact_payload() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let record = jterm_core::command_history::CommandHistoryRecord {
            command: format!("printf {}", "编译🙂".repeat(200)),
            cwd: Some(format!("/{}", "very-long-directory/".repeat(200))),
            exit_code: 101,
            end_time_ms: None,
        };
        let theme = theme::Theme::default();
        let row_id = egui::Id::new("history-test-row");
        let mut clicked = false;
        let render = |ui: &mut egui::Ui| {
            ui.set_width(240.0);
            let response = history_picker_row(ui, row_id, &record, None, true, &theme, None);
            assert!(response.rect.width() <= 240.0);
            response.clicked()
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(280.0, 200.0),
            )),
            ..Default::default()
        };
        let output = run_frame(&ctx, input.clone(), |ui| {
            clicked = render(ui);
        });
        assert!(!clicked);
        let node = output
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find_map(|(id, node)| {
                (node.role() == egui::accesskit::Role::Button
                    && node
                        .label()
                        .is_some_and(|label| label.starts_with("Recall printf")))
                .then_some((*id, node))
            })
            .expect("row exposes a semantic recall button");
        let bounds = node.1.bounds().unwrap();
        assert!(bounds.x0 >= 0.0 && bounds.x1 <= 280.0);
        assert!(node.1.label().unwrap().contains("fills prompt only"));
        let mut click = input;
        click.events.push(egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: node.0,
                data: None,
            },
        ));
        run_frame(&ctx, click, |ui| {
            clicked = render(ui);
        });
        assert!(clicked, "direct assistive activation reaches the real row");
        assert_eq!(
            record.command.len(),
            "printf ".len() + "编译🙂".len() * 200,
            "display never rewrites the accepted payload"
        );
    }

    #[test]
    fn history_picker_assistive_activation_returns_full_review_only_command() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let command = format!("printf {}", "long-argument-".repeat(200));
        let mut state = crate::history_picker::HistoryPickerState::new(vec![
            jterm_core::command_history::CommandHistoryRecord {
                command: command.clone(),
                cwd: Some("/work/ember".into()),
                exit_code: 0,
                end_time_ms: None,
            },
        ]);
        let theme = theme::Theme::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(360.0, 640.0),
            )),
            ..Default::default()
        };
        let mut accepted = None;
        let mut output = run_frame(&ctx, input.clone(), |_ui| {
            accepted = draw_history_picker(&ctx, &mut state, &theme);
        });
        for _ in 0..2 {
            output = run_frame(&ctx, input.clone(), |_ui| {
                accepted = draw_history_picker(&ctx, &mut state, &theme);
            });
        }
        assert!(accepted.is_none());
        let node = output
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find_map(|(id, node)| {
                (node.role() == egui::accesskit::Role::Button
                    && node
                        .label()
                        .is_some_and(|label| label.starts_with("Recall printf")))
                .then_some(*id)
            })
            .expect("history result is an accessible button");
        let mut click = input;
        click.events.push(egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: node,
                data: None,
            },
        ));
        let output = run_frame(&ctx, click, |_ui| {
            accepted = draw_history_picker(&ctx, &mut state, &theme);
        });
        assert_eq!(
            accepted,
            Some(HistoryPickerAction::Fill(command.clone())),
            "the display ellipsis never enters the returned payload"
        );
        assert!(
            output.platform_output.commands.is_empty(),
            "the picker returns intent only; it cannot execute or copy"
        );
    }

    #[test]
    fn history_reopen_retires_pointer_and_accessibility_actions() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let state_for = |command: &str| {
            crate::history_picker::HistoryPickerState::new(vec![
                jterm_core::command_history::CommandHistoryRecord {
                    command: command.into(),
                    cwd: None,
                    exit_code: 0,
                    end_time_ms: None,
                },
            ])
        };
        let frame = |state: &mut crate::history_picker::HistoryPickerState, events| {
            let mut action = None;
            let output = run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 480.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_ui| {
                    action = draw_history_picker(&ctx, state, &theme::Theme::default());
                },
            );
            (output, action)
        };
        let row = |output: &egui::FullOutput, command: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find_map(|(id, node)| {
                    (node.role() == egui::accesskit::Role::Button
                        && node
                            .label()
                            .is_some_and(|label| label.starts_with(&format!("Recall {command};"))))
                    .then(|| {
                        let bounds = node.bounds().unwrap();
                        (
                            *id,
                            egui::pos2(bounds.x0 as f32 + 8.0, bounds.y0 as f32 + 8.0),
                        )
                    })
                })
                .expect("history row is accessible")
        };
        let pointer = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let activate = |target_node| {
            egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node,
                data: None,
            })
        };
        let mut state = state_for("printf old");
        let mut output = frame(&mut state, vec![]).0;
        for _ in 0..2 {
            output = frame(&mut state, vec![]).0;
        }
        let (old_node, pos) = row(&output, "printf old");
        frame(&mut state, vec![egui::Event::PointerMoved(pos)]);
        assert!(frame(&mut state, vec![pointer(pos, true)]).1.is_none());

        // Another command was appended to the shared history between openings.
        state = state_for("printf new");
        for _ in 0..3 {
            output = frame(&mut state, vec![]).0;
        }
        let (new_node, new_pos) = row(&output, "printf new");
        assert_ne!(old_node, new_node);
        assert!(frame(&mut state, vec![pointer(new_pos, false)]).1.is_none());
        assert!(frame(&mut state, vec![activate(old_node)]).1.is_none());
        assert_eq!(
            frame(&mut state, vec![activate(new_node)]).1,
            Some(HistoryPickerAction::Fill("printf new".into()))
        );
    }

    #[test]
    fn history_picker_row_focus_and_stale_actions_respect_current_query() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut state = crate::history_picker::HistoryPickerState::new(
            ["cargo test", "git status", "pwd"]
                .into_iter()
                .map(
                    |command| jterm_core::command_history::CommandHistoryRecord {
                        command: command.into(),
                        cwd: (command == "git status").then(|| "/work".into()),
                        exit_code: 0,
                        end_time_ms: None,
                    },
                )
                .chain(
                    (3..32).map(|i| jterm_core::command_history::CommandHistoryRecord {
                        command: format!("build {i}"),
                        cwd: None,
                        exit_code: 1,
                        end_time_ms: None,
                    }),
                )
                .chain(std::iter::once(
                    jterm_core::command_history::CommandHistoryRecord {
                        command: "pwd".into(),
                        cwd: None,
                        exit_code: 0,
                        end_time_ms: None,
                    },
                ))
                .collect(),
        )
        .with_current_directory(Some("/work".into()));
        let theme = theme::Theme::default();
        let frame = |state: &mut crate::history_picker::HistoryPickerState, events| {
            let mut accepted = None;
            let output = run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(360.0, 640.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_ui| {
                    accepted = draw_history_picker(&ctx, state, &theme);
                },
            );
            (output, accepted)
        };
        let mut output = frame(&mut state, vec![]).0;
        for _ in 0..2 {
            output = frame(&mut state, vec![]).0;
        }
        let find = |output: &egui::FullOutput, role, prefix: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find_map(|(id, node)| {
                    (node.role() == role
                        && node.label().is_some_and(|label| label.starts_with(prefix)))
                    .then_some(*id)
                })
                .unwrap()
        };
        let old_node = find(&output, egui::accesskit::Role::Button, "Recall cargo test");
        let second = find(&output, egui::accesskit::Role::Button, "Recall git status");
        let unique = find(&output, egui::accesskit::Role::CheckBox, "Unique");
        let folder = find(&output, egui::accesskit::Role::CheckBox, "Folder");
        let frequent = find(&output, egui::accesskit::Role::CheckBox, "Frequent");
        let activate = |target_node, kind| {
            egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                action: kind,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node,
                data: None,
            })
        };
        state.request_confirm();
        assert!(matches!(
            frame(&mut state, vec![activate(second, egui::accesskit::Action::Focus)]).1,
            Some(HistoryPickerAction::Fill(command)) if command == "git status"
        ));
        let action = |kind| activate(old_node, kind);
        assert!(
            frame(&mut state, vec![action(egui::accesskit::Action::Focus)])
                .1
                .is_none()
        );
        state.select_next();
        frame(&mut state, vec![]);
        assert_eq!(
            state.selected_command().as_deref(),
            Some("git status"),
            "old row focus cannot undo keyboard navigation"
        );
        state.change_page(true);
        assert!(
            frame(&mut state, vec![action(egui::accesskit::Action::Click)])
                .1
                .is_none()
        );
        assert_eq!(state.selected_command().as_deref(), Some("build 15"));
        state.toggle_failed();
        assert!(
            frame(&mut state, vec![action(egui::accesskit::Action::Click)])
                .1
                .is_none()
        );
        assert_eq!(state.selected_command().as_deref(), Some("build 3"));
        state.toggle_failed();
        state.request_confirm();
        assert!(
            frame(
                &mut state,
                vec![activate(unique, egui::accesskit::Action::Click)]
            )
            .1
            .is_none(),
            "changing the filter must cancel the previously queued confirmation"
        );
        assert!(state.unique_only());
        let (grouped, accepted) = frame(&mut state, vec![action(egui::accesskit::Action::Click)]);
        assert!(
            accepted.is_none(),
            "an action from the unfiltered view cannot activate a Unique row"
        );
        let old_first = find(&grouped, egui::accesskit::Role::Button, "Recall cargo test");
        state.request_copy();
        let (sorted, accepted) = frame(
            &mut state,
            vec![activate(frequent, egui::accesskit::Action::Click)],
        );
        assert!(accepted.is_none());
        assert_eq!(state.selected_command().as_deref(), Some("pwd"));
        assert!(sorted
            .platform_output
            .accesskit_update
            .unwrap()
            .nodes
            .iter()
            .any(|(_, node)| node
                .label()
                .is_some_and(|label| label.starts_with("Recall pwd") && label.contains("2 runs"))));
        assert!(
            frame(
                &mut state,
                vec![activate(old_first, egui::accesskit::Action::Click)]
            )
            .1
            .is_none(),
            "an old Unique row must not recall a different command after sorting"
        );
        state.toggle_unique();
        state.request_confirm();
        assert!(frame(
            &mut state,
            vec![activate(folder, egui::accesskit::Action::Click)]
        )
        .1
        .is_none());
        assert!(state.directory_only());
        assert_eq!(state.match_count(), 1);
        assert_eq!(state.selected_command().as_deref(), Some("git status"));
        assert!(
            frame(&mut state, vec![action(egui::accesskit::Action::Click)])
                .1
                .is_none(),
            "a click from the full history must not fill the new first row"
        );
        state.toggle_directory();
        state.set_query("git");
        assert!(
            frame(&mut state, vec![action(egui::accesskit::Action::Click)])
                .1
                .is_none(),
            "a stale click cannot retarget the replacement result at the same row index"
        );
        assert_eq!(state.selected_command().as_deref(), Some("git status"));
    }

    #[test]
    fn history_mixed_filter_reports_each_directory_and_retires_old_actions() {
        use egui::accesskit::{Action, ActionRequest, Role, TreeId};
        use jterm_core::command_history::CommandHistoryRecord;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut state = crate::history_picker::HistoryPickerState::new(
            [
                ("pwd", "/work", 0),
                ("cargo test", "/work", 0),
                ("cargo test", "/other", 1),
                ("cargo test", "/work", 1),
                ("cargo test", "/work", 0),
            ]
            .map(|(command, cwd, exit_code)| CommandHistoryRecord {
                command: command.into(),
                cwd: Some(cwd.into()),
                exit_code,
                end_time_ms: None,
            })
            .to_vec(),
        );
        state.toggle_unique();
        let theme = theme::Theme::default();
        let frame = |state: &mut crate::history_picker::HistoryPickerState, events| {
            let mut action = None;
            let output = run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 430.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_ui| action = draw_history_picker(&ctx, state, &theme),
            );
            (
                output.platform_output.accesskit_update.unwrap().nodes,
                action,
            )
        };
        let click = |target_node| {
            egui::Event::AccessKitActionRequest(ActionRequest {
                action: Action::Click,
                target_tree: TreeId::ROOT,
                target_node,
                data: None,
            })
        };
        frame(&mut state, vec![]);
        let (nodes, _) = frame(&mut state, vec![]);
        let id = |role, prefix: &str| {
            nodes
                .iter()
                .find_map(|(id, node)| {
                    (node.role() == role
                        && node.label().is_some_and(|text| text.starts_with(prefix)))
                    .then_some(*id)
                })
                .unwrap()
        };
        let mixed = id(Role::CheckBox, "Mixed");
        let old_row = id(Role::Button, "Recall pwd");
        state.request_copy();
        let (results, action) = frame(&mut state, vec![click(mixed)]);
        assert_eq!(action, None);
        assert!(state.mixed_only() && state.unique_only());
        assert_eq!(state.match_count(), 1);
        let (row, node) = results
            .iter()
            .find(|(_, node)| {
                node.label()
                    .is_some_and(|text| text.starts_with("Recall cargo test"))
            })
            .unwrap();
        let label = node.label().unwrap();
        assert!(label.contains("3 runs · 2 OK · 1 failed") && label.contains("/work"));
        assert_eq!(frame(&mut state, vec![click(old_row)]).1, None);
        assert_eq!(
            frame(&mut state, vec![click(*row)]).1,
            Some(HistoryPickerAction::Fill("cargo test".into()))
        );
        state.toggle_failed();
        let (empty, action) = frame(&mut state, vec![]);
        assert_eq!(action, None);
        assert!(empty.iter().any(|(_, node)| {
            node.value()
                .or_else(|| node.label())
                .is_some_and(|s| s.contains("Turn off Failed"))
        }));
    }

    #[test]
    fn history_loading_keeps_query_and_requires_fresh_confirmation() {
        let ctx = egui::Context::default();
        let mut state = crate::history_picker::HistoryPickerState::new(Vec::new())
            .with_target("original pane".into());
        let path = std::path::PathBuf::from("/history.jsonl");
        state.begin_loading(path.clone(), 0);
        let frame = |state: &mut crate::history_picker::HistoryPickerState, events| {
            let mut action = None;
            run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 480.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_ui| {
                    action = draw_history_picker(&ctx, state, &theme::Theme::default());
                },
            );
            action
        };
        for _ in 0..3 {
            assert!(frame(&mut state, vec![]).is_none());
        }
        state.request_confirm();
        assert!(frame(&mut state, vec![egui::Event::Text("new".into())]).is_none());
        state.apply_library_snapshot(&jterm_core::workflows::RefreshSnapshot {
            value: std::sync::Arc::new(crate::history_picker::HistoryLibrary {
                path: Some(path),
                records: vec![jterm_core::command_history::CommandHistoryRecord {
                    command: "printf new".into(),
                    cwd: None,
                    exit_code: 0,
                    end_time_ms: None,
                }],
                error: None,
                tail_truncated: false,
            }),
            revision: 2,
            loading: false,
            error: None,
        });
        assert_eq!(state.query(), "new");
        assert_eq!(state.target_session_id(), Some("original pane"));
        assert!(frame(&mut state, vec![]).is_none());
        state.request_confirm();
        assert_eq!(
            frame(&mut state, vec![]),
            Some(HistoryPickerAction::Fill("printf new".into()))
        );
    }

    #[test]
    fn history_copy_resolves_full_command_after_paste_without_filling_or_closing_on_error() {
        use egui::{Event, ImeEvent};
        for (edit, matches) in [
            (Event::Paste("退出码：127".into()), true),
            (Event::Paste("exit:0-".into()), false),
            (Event::Paste("exit:99".into()), false),
            (
                Event::Ime(ImeEvent::Preedit {
                    text: "exit:127".into(),
                    active_range_chars: None,
                }),
                false,
            ),
        ] {
            let ctx = egui::Context::default();
            let long = format!("printf {}", "long-".repeat(64));
            let mut state = crate::history_picker::HistoryPickerState::new(
                [("echo first".to_owned(), 0), (long.clone(), 127)]
                    .into_iter()
                    .map(
                        |(command, exit_code)| jterm_core::command_history::CommandHistoryRecord {
                            command,
                            cwd: None,
                            exit_code,
                            end_time_ms: None,
                        },
                    )
                    .collect(),
            );
            let input = |events| egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(360.0, 260.0),
                )),
                events,
                ..Default::default()
            };
            for _ in 0..3 {
                run_frame(&ctx, input(vec![]), |_ui| {
                    assert!(
                        draw_history_picker(&ctx, &mut state, &theme::Theme::default()).is_none()
                    );
                });
            }
            let is_preedit = matches!(edit, Event::Ime(ImeEvent::Preedit { .. }));
            state.request_copy();
            let mut action = None;
            run_frame(&ctx, input(vec![edit]), |_ui| {
                action = draw_history_picker(&ctx, &mut state, &theme::Theme::default());
            });
            assert_eq!(action, matches.then_some(HistoryPickerAction::Copy(long)));
            assert!(!state.take_copy_request());
            assert!(!state.take_confirm_request());
            if is_preedit {
                state.request_confirm();
                run_frame(&ctx, input(vec![]), |_ui| {
                    assert!(
                        draw_history_picker(&ctx, &mut state, &theme::Theme::default()).is_none()
                    );
                });
                state.request_copy();
                let select_all = Event::Key {
                    key: egui::Key::A,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::CTRL | egui::Modifiers::COMMAND,
                };
                run_frame(
                    &ctx,
                    input(vec![select_all, Event::Paste("exit:0".into())]),
                    |_ui| {
                        action = draw_history_picker(&ctx, &mut state, &theme::Theme::default());
                    },
                );
                assert_eq!(action, Some(HistoryPickerAction::Copy("echo first".into())));
            }
        }
    }

    #[test]
    fn history_confirmation_uses_same_frame_text_paste_and_ime_commit() {
        for kind in ["text", "paste", "ime", "no-match", "unsafe"] {
            let ctx = egui::Context::default();
            let mut picker = Some(crate::history_picker::HistoryPickerState::new(
                ["printf EMBER_RACE_A", "printf EMBER_RACE_B"]
                    .into_iter()
                    .map(
                        |command| jterm_core::command_history::CommandHistoryRecord {
                            command: command.into(),
                            cwd: None,
                            exit_code: 0,
                            end_time_ms: None,
                        },
                    )
                    .collect(),
            ));
            picker.as_mut().unwrap().set_query("EMBER_RACE_");
            let theme = theme::Theme::default();
            let input = |events| egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 640.0),
                )),
                events,
                ..Default::default()
            };
            for _ in 0..3 {
                run_frame(&ctx, input(vec![]), |_ui| {
                    assert!(draw_history_picker(&ctx, picker.as_mut().unwrap(), &theme).is_none());
                });
            }
            if kind == "ime" {
                run_frame(
                    &ctx,
                    input(vec![egui::Event::Ime(egui::ImeEvent::Preedit {
                        text: "B".into(),
                        active_range_chars: Some(0..1),
                    })]),
                    |_ui| {
                        assert!(
                            draw_history_picker(&ctx, picker.as_mut().unwrap(), &theme).is_none()
                        );
                    },
                );
            }
            let edit = match kind {
                "paste" => egui::Event::Paste("B".into()),
                "ime" => egui::Event::Ime(egui::ImeEvent::Commit("B".into())),
                "no-match" => egui::Event::Text("MISSING".into()),
                "unsafe" => egui::Event::Text("\u{202e}".into()),
                _ => egui::Event::Text("B".into()),
            };
            let events = vec![
                edit,
                egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let mut routed = events.clone();
            let mut held = super::super::input::PromptFillEnterLatch::default();
            assert!(super::super::input::route_history_picker_events(
                &mut picker,
                &mut held,
                &mut routed
            ));
            let mut action = None;
            let output = run_frame(&ctx, input(events), |_ui| {
                action = draw_history_picker(&ctx, picker.as_mut().unwrap(), &theme);
            });
            let expected = if matches!(kind, "no-match" | "unsafe") {
                HistoryPickerAction::Close
            } else {
                HistoryPickerAction::Fill("printf EMBER_RACE_B".into())
            };
            assert_eq!(
                action,
                Some(expected),
                "{kind} must be applied before confirming"
            );
            assert!(output.platform_output.commands.is_empty());
            assert_eq!(held, super::super::input::PromptFillEnterLatch::Held);
            assert!(!picker.as_mut().unwrap().take_confirm_request());
        }
    }

    #[test]
    fn preview_find_in_excel_csv_uses_the_declared_columns_and_repeated_keys() {
        use egui::{Event, Key, Modifiers};

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::apply_theme_visuals(&ctx, &theme::Theme::default());
        let path = std::env::temp_dir().join(format!("pipeline-{}.csv", uuid::Uuid::new_v4()));
        std::fs::write(
            &path,
            "sep=|\r\nStage|Status|Duration\r\nCompile|Ready|13 s\r\nLint|Running|2 s\r\nUnit tests|Ready|28 s\r\nPackage|Queued|-\r\nDesktop|Ready|16 s\r\n",
        )
        .unwrap();
        let mut panel = crate::local_preview_panel::LocalPreviewPanel::default();
        panel.open_codex_file("owner".into(), path.clone());
        let key = |key, modifiers| Event::Key {
            key,
            modifiers,
            physical_key: None,
            pressed: true,
            repeat: false,
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            panel.poll(&ctx);
            if panel.route_shortcut(
                &key(Key::F, Modifiers::CTRL),
                ctx.cumulative_frame_nr(),
                false,
            ) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "preview did not open");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::remove_file(&path).unwrap();

        let destination = std::env::var_os("EMBER_UI_SNAPSHOT_DIR").map(std::path::PathBuf::from);
        let mut capture = super::super::visual_test_support::OffscreenCapture::default();
        let mut draw = |panel: &mut crate::local_preview_panel::LocalPreviewPanel,
                        events,
                        name: &str| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640.0, 430.0),
                    )),
                    events,
                    ..Default::default()
                },
                |root| {
                    egui::CentralPanel::default().show(root, |ui| panel.show(ui));
                },
            );
            if let Some(dir) = &destination {
                std::fs::create_dir_all(dir).unwrap();
                capture.save(
                    &ctx,
                    &mut output,
                    [640, 430],
                    &dir.join(format!("preview-{name}.png")),
                );
            } else {
                output.textures_delta.clear();
            }
            output
                .platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .into_iter()
                .filter_map(|(_, node)| node.label().or_else(|| node.value()).map(str::to_owned))
                .collect::<Vec<_>>()
        };
        draw(&mut panel, vec![], "open");
        let labels = draw(&mut panel, vec![Event::Text("Ready".into())], "query");
        assert!(labels.iter().any(|s| s == "3 matches"), "{labels:?}");
        assert!(
            labels
                .iter()
                .any(|s| s.contains("Stage") && s.contains('│')),
            "{labels:?}"
        );
        assert!(!labels.iter().any(|s| s.contains("sep=|")));
        for _ in 0..2 {
            assert!(panel.route_shortcut(
                &key(Key::F3, Modifiers::NONE),
                ctx.cumulative_frame_nr(),
                true
            ));
        }
        let labels = draw(&mut panel, vec![], "second");
        assert!(labels.iter().any(|s| s == "Match 2 of 3"), "{labels:?}");
        assert!(labels.iter().any(|s| s == "Line 5"), "{labels:?}");
    }

    #[test]
    fn history_picker_offscreen_layout_snapshots() {
        let destination = std::env::var_os("EMBER_UI_SNAPSHOT_DIR").map(std::path::PathBuf::from);
        if let Some(path) = &destination {
            std::fs::create_dir_all(path).unwrap();
        }
        for (name, width, height, size) in [
            ("history-wide", 1000, 680, 14.0),
            ("history-narrow", 360, 640, 14.0),
            ("history-short", 280, 200, 14.0),
            ("history-large-type", 280, 200, 18.0),
        ] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let theme = theme::Theme::default();
            crate::apply_theme_visuals(&ctx, &theme);
            ctx.all_styles_mut(|style| crate::theme::configure_workspace_text(style, size));
            let mut state = crate::history_picker::HistoryPickerState::new(
                (0..crate::history_picker::PICKER_MAX_ENTRIES)
                    .map(|index| jterm_core::command_history::CommandHistoryRecord {
                        command: format!(
                            "cargo test {} {}",
                            "long-command-argument-".repeat(40),
                            if size > 14.0 { index / 2 } else { index }
                        ),
                        cwd: Some(format!("/work/{}", "deep-directory/".repeat(40))),
                        exit_code: if index == 0 || (size > 14.0 && index % 2 == 0) {
                            101
                        } else {
                            0
                        },
                        end_time_ms: None,
                    })
                    .collect(),
            )
            .with_current_directory(Some(format!("/work/{}", "deep-directory/".repeat(40))));
            if size > 14.0 {
                state.toggle_mixed();
            }
            let mut capture = super::super::visual_test_support::OffscreenCapture::default();
            for pass in 0..3 {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        time: Some(pass as f64 * 0.25),
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width as f32, height as f32),
                        )),
                        ..Default::default()
                    },
                    |_ui| {
                        assert!(draw_history_picker(&ctx, &mut state, &theme).is_none());
                    },
                );
                if let Some(path) = &destination {
                    capture.save(
                        &ctx,
                        &mut output,
                        [width, height],
                        &path.join(format!("{name}.png")),
                    );
                } else {
                    output.textures_delta.clear();
                }
                if pass == 2 {
                    let nodes = &output
                        .platform_output
                        .accesskit_update
                        .as_ref()
                        .unwrap()
                        .nodes;
                    let bounds = |prefix: &str| {
                        nodes
                            .iter()
                            .filter_map(|(_, node)| {
                                node.label()
                                    .or_else(|| node.value())
                                    .filter(|s| s.starts_with(prefix))
                                    .and_then(|_| node.bounds())
                            })
                            .min_by(|a, b| a.y0.total_cmp(&b.y0))
                            .unwrap_or_else(|| panic!("{name}: missing {prefix}"))
                    };
                    let first = bounds("Recall cargo test");
                    assert!(bounds("Refresh command history (F5)").y1 <= first.y0);
                    assert!(bounds("Copy directory").y1 <= first.y0);
                    assert!(bounds("Mixed").y1 <= first.y0);
                    assert!(bounds("Next").y1 <= first.y0);
                    if size > 14.0 {
                        assert!(first.y1 <= height as f64);
                        let counts = bounds("1 OK · 1 failed");
                        assert!(counts.y0 >= first.y0 && counts.y1 <= first.y1);
                    } else {
                        let footer = bounds("Enter Fill · Ctrl+Enter Copy");
                        assert!(first.y1 <= footer.y0 && footer.y1 <= height as f64);
                    }
                    for (_, node) in nodes {
                        if matches!(
                            node.role(),
                            egui::accesskit::Role::CheckBox | egui::accesskit::Role::Button
                        ) {
                            let bounds = node.bounds().unwrap();
                            assert!(
                                bounds.x0 >= 0.0 && bounds.x1 <= width as f64,
                                "{name}: control exceeds viewport {bounds:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn history_picker_keyboard_selection_survives_repaint() {
        let ctx = egui::Context::default();
        let mut state = crate::history_picker::HistoryPickerState::new(
            ["first", "second", "third"]
                .into_iter()
                .map(
                    |command| jterm_core::command_history::CommandHistoryRecord {
                        command: command.into(),
                        cwd: None,
                        exit_code: 0,
                        end_time_ms: None,
                    },
                )
                .collect(),
        );
        let theme = theme::Theme::default();
        let frame = |state: &mut crate::history_picker::HistoryPickerState, events| {
            run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 640.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_ui| {
                    assert!(draw_history_picker(&ctx, state, &theme).is_none());
                },
            );
        };
        frame(&mut state, vec![]);
        let focus = ctx.memory(|memory| memory.focused()).unwrap();
        state.select_next();
        assert_eq!(state.selected, 1);
        frame(
            &mut state,
            vec![egui::Event::Key {
                key: egui::Key::ArrowDown,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(ctx.memory(|memory| memory.focused()), Some(focus));
        assert_eq!(
            state.selected, 1,
            "render must not undo ArrowDown navigation"
        );
        assert_eq!(state.selected_command().as_deref(), Some("second"));
        frame(&mut state, vec![]);
        assert_eq!(state.selected, 1, "idle frames preserve keyboard selection");
        frame(&mut state, vec![egui::Event::Text("th".into())]);
        assert_eq!(state.query(), "th");
        assert_eq!(state.selected_command().as_deref(), Some("third"));
    }

    #[test]
    fn history_picker_stationary_pointer_does_not_undo_keyboard_selection() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut state = crate::history_picker::HistoryPickerState::new(
            ["first", "second", "third"]
                .into_iter()
                .map(
                    |command| jterm_core::command_history::CommandHistoryRecord {
                        command: command.into(),
                        cwd: None,
                        exit_code: 0,
                        end_time_ms: None,
                    },
                )
                .collect(),
        );
        let theme = theme::Theme::default();
        let frame = |state: &mut crate::history_picker::HistoryPickerState, events| {
            run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 640.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_ui| {
                    assert!(draw_history_picker(&ctx, state, &theme).is_none());
                },
            )
        };
        let mut output = frame(&mut state, vec![]);
        for _ in 0..2 {
            output = frame(&mut state, vec![]);
        }
        let bounds = output
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find_map(|(_, node)| {
                (node.value() == Some("first") || node.label() == Some("first"))
                    .then(|| node.bounds())
                    .flatten()
            })
            .expect("first history row has accessible text bounds");
        let pointer = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        frame(&mut state, vec![egui::Event::PointerMoved(pointer)]);
        assert_eq!(state.selected, 0);
        state.select_next();
        frame(&mut state, vec![]);
        assert_eq!(
            state.selected, 1,
            "continued hover is not new pointer input"
        );
        frame(&mut state, vec![]);
        assert_eq!(state.selected, 1);

        state.request_confirm();
        let mut action = None;
        run_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 640.0),
                )),
                events: vec![egui::Event::PointerMoved(pointer + egui::vec2(1.0, 0.0))],
                ..Default::default()
            },
            |_ui| action = draw_history_picker(&ctx, &mut state, &theme),
        );
        assert_eq!(
            action,
            Some(HistoryPickerAction::Fill("second".into())),
            "incidental pointer motion cannot retarget a keyboard confirmation"
        );
    }

    #[test]
    fn block_workspace_selection_is_scoped_to_focused_session() {
        let selection =
            crate::block_mode::BlockSelection::single("left".to_owned(), "record".to_owned());
        assert_eq!(
            block_workspace_selection(Some(&selection), "left"),
            Some(&selection)
        );
        assert!(block_workspace_selection(Some(&selection), "right").is_none());
        assert!(block_workspace_selection(None, "left").is_none());
    }

    #[test]
    fn block_workspace_history_distinguishes_motion_from_a_paused_tail() {
        use crate::terminal::{
            HistoryProjection, ProjectionPolicy, ProjectionViewState, TerminalState,
        };
        let mut state = ProjectionViewState::default();
        assert!(!block_workspace_in_history(&state, 0));
        assert!(block_workspace_in_history(&state, 1));

        let mut terminal = TerminalState::new(40, 8);
        let mut policy = ProjectionPolicy::default();
        policy.set_retain_identity_canvas(true);
        let project = |terminal: &mut TerminalState, state: &mut ProjectionViewState| {
            terminal.projected_viewport_with_state(
                HistoryProjection::identity(),
                true,
                &policy,
                state,
            )
        };
        terminal.process_batch(&b"line\r\n".repeat(20));
        assert!(project(&mut terminal, &mut state).is_transformed());

        // A live spring still has a margin row when the last line appears.
        state.set_canvas_offset(1, true, true);
        assert!(!block_workspace_in_history(&state, 1));
        terminal.process_batch(b"more\r\n");
        assert_eq!(project(&mut terminal, &mut state).scroll_offset(), 0);

        // A selection can hold the tail before another row arrives.
        state.pause_canvas_follow();
        assert!(block_workspace_in_history(&state, 0));
        terminal.process_batch(b"later\r\n");
        assert!(project(&mut terminal, &mut state).scroll_offset() > 0);
        assert!(block_workspace_in_history(&state, 0));
        state.scroll_to_bottom();
        assert!(!block_workspace_in_history(&state, 0));
    }

    #[test]
    fn block_workspace_preserves_minimum_terminal_room() {
        let height = BLOCK_WORKSPACE_HEIGHT;
        assert!(block_workspace_has_room(
            egui::vec2(180.0, height + 80.0),
            20.0,
            height
        ));
        assert!(!block_workspace_has_room(
            egui::vec2(179.0, 500.0),
            20.0,
            height
        ));
        assert!(!block_workspace_has_room(
            egui::vec2(800.0, height + 79.0),
            20.0,
            height
        ));
        assert!(!block_workspace_has_room(
            egui::vec2(800.0, height + 127.0),
            32.0,
            height
        ));
        assert!(!block_workspace_has_room(
            egui::vec2(f32::NAN, 500.0),
            20.0,
            height
        ));
    }

    #[test]
    fn block_workspace_auto_hides_only_for_immersive_sessions() {
        use super::{block_workspace_should_show as visible, immersive_block_command as tui};
        for executable in [
            "vim", "nvim", "codex", "claude", "gemini", "opencode", "htop", "tmux",
        ] {
            assert!(tui(executable));
            assert!(!visible(true, false, false, false, Some(executable)));
        }
        assert!(tui("/usr/bin/vim README.md"));
        assert!(tui("npx @openai/codex"));
        assert!(tui("pnpm dlx codex"));
        assert!(!tui("echo codex"));
        assert!(!tui("cargo test"));
        assert!(!tui("codex exec --json"));
        assert!(!tui("npx @openai/codex exec"));
        assert!(!tui("claude -p hello"));
        assert!(!tui("gemini --prompt hello"));
        assert!(!tui("vim --version"));
        assert!(tui("codex --no-alt-screen"));
        assert!(tui("npx @openai/codex --no-alt-screen"));
        assert!(visible(true, false, false, false, Some("cargo test")));
        assert!(visible(true, false, false, false, None));
        assert!(!visible(true, false, true, false, None));
        assert!(!visible(true, false, false, true, None));
        assert!(!visible(true, true, false, false, None));
        assert!(!visible(false, false, false, false, None));
        // A finished TUI restores full shell controls unless hidden by the user.
        assert!(visible(true, false, false, false, None));
    }

    #[test]
    fn block_workspace_pins_only_the_owner_of_retained_output() {
        use crate::terminal::{
            HistoryProjection, ProjectionPolicy, ProjectionViewState, TerminalState,
        };
        let mut terminal = TerminalState::new(60, 7);
        terminal
            .process_input(b"\x1b]133;A\x07$ \x1b]133;C;id=abc;cmdline_url=cargo%20test\x07\r\n");
        for i in 0..25 {
            terminal.process_input(format!("output {i}\r\n").as_bytes());
        }
        terminal.process_input(b"\x1b]133;D;0;id=abc\x07\x1b]133;A\x07$ ");
        let mut policy = ProjectionPolicy::default();
        policy.set_block_chrome(true, 0);
        let mut state = ProjectionViewState::default();
        let viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut state,
        );
        state.scroll(6, &viewport);
        let viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut state,
        );
        let (id, seq, label) = pinned_output_command(&terminal, &viewport).unwrap();
        assert_eq!(id, "abc");
        assert_eq!(seq, terminal.command_record("abc").unwrap().sequence);
        assert_eq!(label, "cargo test");
        state.scroll(100, &viewport);
        let first = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut state,
        );
        assert!(pinned_output_command(&terminal, &first).is_none());
    }

    #[test]
    fn block_workspace_status_keeps_unknown_failed_and_running_distinct() {
        let mut terminal = crate::terminal::TerminalState::new(80, 24);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;C;id=status\x07output\r\n\x1b]133;D;0;id=status\x07",
        );
        let mut record = terminal
            .command_records()
            .back()
            .expect("completed record")
            .clone();
        record.command = Some("cargo test".to_owned());
        record.duration_ms = Some(1234);
        record.exit_code = Some(0);
        assert_eq!(
            block_workspace_status(&record, true),
            ("Succeeded · 1.2s".to_owned(), false)
        );
        record.exit_code = None;
        assert_eq!(
            block_workspace_status(&record, true),
            ("Exit status unknown · 1.2s".to_owned(), false)
        );
        record.exit_code = Some(2);
        assert_eq!(
            block_workspace_status(&record, true),
            ("Failed · exit 2 · 1.2s".to_owned(), true)
        );
        record.state = crate::terminal::CommandState::Running;
        record.complete = false;
        record.started_at = None;
        assert_eq!(
            block_workspace_status(&record, true),
            ("Running".to_owned(), false)
        );
    }

    #[test]
    fn block_workspace_controls_fit_narrow_and_wide_rows_without_changing_grid_rect() {
        for font_size in [11.0, 14.0, 28.0, 48.0] {
            for width in [180.0, 240.0, 360.0, 500.0, 720.0, 1200.0] {
                for selected_count in [0, 1, 1024] {
                    for alternate_screen in [false, true] {
                        let ctx = egui::Context::default();
                        let snapshot = BlockWorkspaceSnapshot {
                            selected_count,
                            in_history: true,
                            pinned_command: Some((
                                "record".to_owned(),
                                1,
                                "long command ".repeat(20),
                            )),
                            active_record_id: (selected_count > 0)
                                .then(|| "stable-record".to_owned()),
                            completed_count: 1024,
                            command_preview: "long command ".repeat(20),
                            status: "Failed · exit 255 · 1h25m".to_owned(),
                            has_prompt_marks: true,
                            alternate_screen,
                            ..Default::default()
                        };
                        let input = egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(width + 16.0, 400.0),
                            )),
                            ..Default::default()
                        };
                        let _output = run_frame(&ctx, input, |ui| {
                            crate::theme::configure_workspace_text(ui.style_mut(), font_size);
                            ui.spacing_mut().item_spacing.y = 0.0;
                            let height = block_workspace_height(ui);
                            let top = ui.available_rect_before_wrap().top();
                            let (rect, _) = ui.allocate_exact_size(
                                egui::vec2(width, height),
                                egui::Sense::hover(),
                            );
                            let terminal_rect = ui.available_rect_before_wrap();
                            let mut focus = BlockWorkspaceFocus::default();
                            let mut toolbar_ui =
                                ui.new_child(egui::UiBuilder::new().max_rect(rect));
                            if alternate_screen {
                                toolbar_ui.disable();
                            }
                            assert_eq!(
                                draw_block_workspace(
                                    &mut toolbar_ui,
                                    rect,
                                    &snapshot,
                                    &mut focus,
                                    &crate::keybindings::KeyBindings::default_bindings(),
                                    egui::Color32::WHITE,
                                    font_size,
                                ),
                                None
                            );
                            assert_eq!(ui.available_rect_before_wrap(), terminal_rect);
                            assert_eq!(terminal_rect.top(), top + height);
                            for control in &focus.control_rects {
                                assert!(
                                rect.contains_rect(*control),
                                "control {control:?} outside {rect:?} at width {width}, font {font_size}"
                            );
                            }
                            for (index, control) in focus.control_rects.iter().enumerate() {
                                for next in &focus.control_rects[index + 1..] {
                                    assert!(
                                        !control.intersects(*next),
                                        "overlapping controls at width {width}, font {font_size}"
                                    );
                                }
                            }
                        });
                    }
                }
            }
        }
    }

    #[test]
    fn block_workspace_search_is_a_real_accessible_button_and_claims_focus() {
        use std::cell::{Cell, RefCell};
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let id = Cell::new(None);
        let action = RefCell::new(None);
        let snapshot = BlockWorkspaceSnapshot::default();
        let render = |ui: &mut egui::Ui| {
            let mut focus = BlockWorkspaceFocus::default();
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(500.0, BLOCK_WORKSPACE_HEIGHT),
                egui::Sense::hover(),
            );
            *action.borrow_mut() = draw_block_workspace(
                ui,
                rect,
                &snapshot,
                &mut focus,
                &crate::keybindings::KeyBindings::default_bindings(),
                egui::Color32::WHITE,
                crate::config::DEFAULT_FONT_SIZE,
            );
            id.set(focus.controls.first().copied());
            ui.ctx()
                .data_mut(|data| data.insert_temp(block_workspace_focus_id(), focus));
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(600.0, 200.0),
            )),
            ..Default::default()
        };
        let first = run_frame(&ctx, input.clone(), render);
        let id = id.get().expect("search control");
        let update = first
            .platform_output
            .accesskit_update
            .expect("accessible toolbar tree");
        let node = update
            .nodes
            .iter()
            .find_map(|(node_id, node)| (*node_id == id.accesskit_id()).then_some(node))
            .expect("search node");
        assert_eq!(node.role(), egui::accesskit::Role::Button);
        assert_eq!(node.label(), Some("Search"));
        assert!(node.supports_action(egui::accesskit::Action::Click));
        assert!(node.supports_action(egui::accesskit::Action::Focus));
        let mut clicked = input.clone();
        clicked.events.push(egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: id.accesskit_id(),
                data: None,
            },
        ));
        let _clicked = run_frame(&ctx, clicked, render);
        assert_eq!(
            *action.borrow(),
            Some(BlockWorkspaceAction::Command(
                crate::keybindings::Command::BlockSearchToggle
            ))
        );
        ctx.memory_mut(|memory| memory.request_focus(id));
        assert!(block_workspace_has_focus(&ctx));
        ctx.memory_mut(|memory| memory.request_focus(egui::Id::new("unrelated-terminal")));
        // Move to a clean frame; the previous AccessKit click correctly owns
        // its original frame even after focus has changed.
        let _clean = run_frame(&ctx, input, render);
        assert!(!block_workspace_has_focus(&ctx));
    }

    #[test]
    fn block_workspace_status_dot_tracks_semantic_states() {
        let accent = egui::Color32::from_rgb(120, 180, 255);
        let live = BlockWorkspaceSnapshot {
            has_prompt_marks: true,
            prompt_ready: true,
            ..Default::default()
        };
        assert_eq!(
            block_workspace_status_tone(&live),
            BlockWorkspaceStatusTone::LiveOk
        );
        assert_eq!(
            block_workspace_status_dot_color(block_workspace_status_tone(&live), accent),
            egui::Color32::from_rgb(88, 214, 152)
        );

        let failed = BlockWorkspaceSnapshot {
            has_prompt_marks: true,
            failed: true,
            ..Default::default()
        };
        assert_eq!(
            block_workspace_status_tone(&failed),
            BlockWorkspaceStatusTone::Failed
        );
        assert_eq!(
            block_workspace_status_dot_color(block_workspace_status_tone(&failed), accent),
            egui::Color32::from_rgb(245, 118, 128)
        );

        let selected = BlockWorkspaceSnapshot {
            has_prompt_marks: true,
            selected_count: 1,
            active_record_id: Some("cmd-1".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            block_workspace_status_tone(&selected),
            BlockWorkspaceStatusTone::ReadingSelected
        );
        assert_eq!(
            block_workspace_status_dot_color(block_workspace_status_tone(&selected), accent),
            accent
        );

        let reading = BlockWorkspaceSnapshot {
            has_prompt_marks: true,
            in_history: true,
            ..Default::default()
        };
        assert_eq!(
            block_workspace_status_tone(&reading),
            BlockWorkspaceStatusTone::ReadingSelected
        );

        let paused = BlockWorkspaceSnapshot {
            has_prompt_marks: true,
            alternate_screen: true,
            failed: true,
            ..Default::default()
        };
        assert_eq!(
            block_workspace_status_tone(&paused),
            BlockWorkspaceStatusTone::PausedWaiting
        );
        assert_eq!(
            block_workspace_status_dot_color(block_workspace_status_tone(&paused), accent),
            egui::Color32::from_rgb(245, 194, 108)
        );

        let waiting = BlockWorkspaceSnapshot {
            has_prompt_marks: false,
            ..Default::default()
        };
        assert_eq!(
            block_workspace_status_tone(&waiting),
            BlockWorkspaceStatusTone::PausedWaiting
        );
    }

    #[test]
    fn block_workspace_compact_bookmark_and_go_live_fit_narrow_and_wide_panes() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let bindings = crate::keybindings::KeyBindings::default_bindings();
        let accent = egui::Color32::from_rgb(120, 180, 255);
        for (width, bookmarked, unseen) in [
            (420.0_f32, true, 2usize),
            (420.0_f32, false, 0usize),
            (900.0_f32, true, 3usize),
        ] {
            let mut focus = BlockWorkspaceFocus::default();
            let snapshot = BlockWorkspaceSnapshot {
                completed_count: 5,
                selected_count: 1,
                active_record_id: Some("cmd-5".to_owned()),
                status: "OK · 12ms".to_owned(),
                bookmarked,
                in_history: true,
                unseen_completed: unseen,
                has_prompt_marks: true,
                unified_mode: true,
                ..Default::default()
            };
            let output = run_frame(&ctx, egui::RawInput::default(), |ui| {
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2(width, BLOCK_WORKSPACE_HEIGHT),
                    egui::Sense::hover(),
                );
                let _ = draw_block_workspace(
                    ui,
                    rect,
                    &snapshot,
                    &mut focus,
                    &bindings,
                    accent,
                    crate::config::DEFAULT_FONT_SIZE,
                );
                for control_rect in &focus.control_rects {
                    assert!(
                        control_rect.right() <= rect.right() + 0.5,
                        "control {control_rect:?} overflowed bar {rect:?} at width {width}"
                    );
                }
            });
            let tree = output.platform_output.accesskit_update.unwrap();
            let expected_bookmark_label = if bookmarked {
                "Remove bookmark"
            } else {
                "Bookmark block"
            };
            assert!(
                tree.nodes.iter().any(|(_, node)| {
                    node.role() == egui::accesskit::Role::Button
                        && node.label() == Some(expected_bookmark_label)
                }),
                "bookmark button ({expected_bookmark_label}) should remain accessible at width {width}"
            );
            assert!(
                tree.nodes.iter().any(|(_, node)| {
                    node.role() == egui::accesskit::Role::Button && node.label() == Some("Go live")
                }),
                "Go live button should remain accessible at width {width}"
            );
        }
    }

    #[test]
    fn go_live_remains_accessible_when_the_unread_count_changes() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let frame = |unseen_completed, events| {
            let mut action = None;
            let output = run_frame(
                &ctx,
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let (rect, _) = ui.allocate_exact_size(
                        egui::vec2(900.0, BLOCK_WORKSPACE_HEIGHT),
                        egui::Sense::hover(),
                    );
                    action = draw_block_workspace(
                        ui,
                        rect,
                        &BlockWorkspaceSnapshot {
                            in_history: true,
                            unseen_completed,
                            ..Default::default()
                        },
                        &mut BlockWorkspaceFocus::default(),
                        &crate::keybindings::KeyBindings::default_bindings(),
                        egui::Color32::WHITE,
                        crate::config::DEFAULT_FONT_SIZE,
                    );
                },
            );
            let tree = output.platform_output.accesskit_update.unwrap();
            let mut controls = tree.nodes.iter().filter(|(_, node)| {
                node.role() == egui::accesskit::Role::Button && node.label() == Some("Go live")
            });
            let (id, node) = controls.next().expect("Go live button");
            assert!(controls.next().is_none());
            assert!(node.supports_action(egui::accesskit::Action::Click));
            if unseen_completed != 0 {
                assert_eq!(
                    node.description().unwrap(),
                    format!("{unseen_completed} new")
                );
            }
            (*id, action)
        };
        let (target_node, _) = frame(0, vec![]);
        assert_eq!(frame(1, vec![]).0, target_node);
        let click = egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Click,
            target_tree: egui::accesskit::TreeId::ROOT,
            target_node,
            data: None,
        });
        assert_eq!(frame(2, vec![click]).1, Some(BlockWorkspaceAction::Live));
    }

    #[test]
    fn duplicate_search_hits_share_one_sequence_bookmark_state() {
        let live = std::collections::HashMap::from([
            ("same-record".to_string(), 42),
            ("other-record".to_string(), 43),
        ]);
        let bookmarks = std::collections::HashSet::from([42]);
        // Command and output hits carry the same record id; every virtual row
        // therefore reflects the same sequence truth without per-row state.
        assert!(block_search_record_is_bookmarked(
            "same-record",
            &live,
            &bookmarks
        ));
        assert!(block_search_record_is_bookmarked(
            "same-record",
            &live,
            &bookmarks
        ));
        assert!(!block_search_record_is_bookmarked(
            "other-record",
            &live,
            &bookmarks
        ));
    }

    #[test]
    fn bookmarked_scope_text_is_independent_of_query_matches() {
        let cache = vec![
            crate::block_mode::CachedBlockSearchRecord::new(
                "command-only",
                Some("build"),
                Some("\n\n".to_string()),
            ),
            crate::block_mode::CachedBlockSearchRecord::new(
                "with-output",
                Some("test"),
                Some("\nmeaningful output".to_string()),
            ),
        ];
        let live = std::collections::HashMap::from([
            ("command-only".to_string(), 41),
            ("with-output".to_string(), 42),
        ]);
        let command_only = std::collections::HashSet::from([41]);
        assert!(block_search_bookmarks_have_indexed_text(
            &cache,
            &live,
            &command_only,
            crate::block_mode::BlockSearchScope::Command,
        ));
        assert!(!block_search_bookmarks_have_indexed_text(
            &cache,
            &live,
            &command_only,
            crate::block_mode::BlockSearchScope::Output,
        ));
        assert!(block_search_bookmarks_have_indexed_text(
            &cache,
            &live,
            &std::collections::HashSet::from([42]),
            crate::block_mode::BlockSearchScope::Output,
        ));
    }

    #[test]
    fn virtual_row_widget_identity_follows_hit_not_visual_index() {
        let hit = |record_id: &str, line_no: Option<usize>| crate::block_mode::BlockSearchHit {
            record_id: record_id.to_string(),
            is_output_line: line_no.is_some(),
            line_no,
            match_span: None,
            line_text: String::new(),
            command_preview: String::new(),
        };
        let version = crate::block_search::BlockSearchRecordVersion {
            len: 2,
            oldest_sequence: Some(7),
            newest_sequence: Some(8),
        };
        let first = hit("record-a", Some(2));
        let second = hit("record-b", None);
        let before_reorder = block_search_row_widget_identity("pane", version, &first);
        let reordered_hits = [second, first.clone()];
        assert_eq!(
            before_reorder,
            block_search_row_widget_identity("pane", version, &reordered_hits[1]),
            "moving the same hit to another visual index keeps pointer ownership"
        );
        assert_ne!(
            before_reorder,
            block_search_row_widget_identity("pane", version, &reordered_hits[0])
        );
        assert_ne!(
            before_reorder,
            block_search_row_widget_identity(
                "pane",
                crate::block_search::BlockSearchRecordVersion {
                    newest_sequence: Some(9),
                    ..version
                },
                &first,
            ),
            "a retained-record generation change cancels an in-flight click"
        );
    }

    #[test]
    fn bookmark_accessible_labels_identify_their_result_and_real_context() {
        let output = crate::block_mode::BlockSearchHit {
            record_id: "record-a".to_string(),
            is_output_line: true,
            line_no: Some(3),
            match_span: None,
            line_text: "failed assertion".to_string(),
            command_preview: "cargo test".to_string(),
        };
        assert_eq!(
            block_search_bookmark_accessible_label(&output, 1, 5, false),
            "Bookmark result 2 of 5; output line 3 for cargo test"
        );
        assert_eq!(
            block_search_bookmark_accessible_label(&output, 1, 5, true),
            "Remove bookmark from result 2 of 5; output line 3 for cargo test"
        );

        let missing_line = crate::block_mode::BlockSearchHit {
            line_no: None,
            ..output
        };
        assert_eq!(
            block_search_bookmark_accessible_label(&missing_line, 0, 1, false),
            "Bookmark result 1 of 1; output for cargo test",
            "defensive malformed output metadata must never announce line zero"
        );
    }

    #[test]
    fn bookmark_control_exposes_and_executes_real_accesskit_semantics() {
        use std::cell::Cell;

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let widget_id = Cell::new(None);
        let clicked = Cell::new(false);
        let focused = Cell::new(false);
        let owns_selection = Cell::new(false);
        let render = |ui: &mut egui::Ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(30.0, 24.0), egui::Sense::hover());
            let response = block_search_bookmark_button(
                ui,
                ui.make_persistent_id("block-search-accesskit-bookmark"),
                rect,
                false,
                "Bookmark result 2 of 5; output line 3 for cargo test",
            );
            widget_id.set(Some(response.id));
            clicked.set(response.clicked());
            focused.set(response.has_focus());
            owns_selection.set(block_search_bookmark_owns_selection(&response));
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(200.0, 80.0),
            )),
            ..Default::default()
        };
        let first = run_frame(&ctx, input.clone(), render);
        let id = widget_id.get().expect("stable bookmark widget id");
        let update = first
            .platform_output
            .accesskit_update
            .expect("AccessKit tree update");
        let node = update
            .nodes
            .iter()
            .find_map(|(node_id, node)| (*node_id == id.accesskit_id()).then_some(node))
            .expect("bookmark node in AccessKit tree");
        assert_eq!(node.role(), egui::accesskit::Role::Button);
        assert_eq!(
            node.label(),
            Some("Bookmark result 2 of 5; output line 3 for cargo test")
        );
        assert_eq!(node.toggled(), Some(egui::accesskit::Toggled::False));
        assert!(node.supports_action(egui::accesskit::Action::Focus));
        assert!(node.supports_action(egui::accesskit::Action::Click));

        let mut activated_input = input.clone();
        activated_input.events = vec![egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: id.accesskit_id(),
                data: None,
            },
        )];
        let activated = run_frame(&ctx, activated_input, render);
        assert!(
            !focused.get(),
            "a direct AccessKit Click need not synthesize Focus"
        );
        assert!(
            clicked.get(),
            "AccessKit Click must activate the real control"
        );
        assert!(
            owns_selection.get(),
            "a direct AccessKit Click must still select its stable result before refresh"
        );
        assert_eq!(activated.platform_output.events.len(), 1);
        assert!(matches!(
            &activated.platform_output.events[0],
            egui::output::OutputEvent::Clicked(info)
                if info.label.as_deref()
                    == Some("Bookmark result 2 of 5; output line 3 for cargo test")
                    && info.selected == Some(false)
        ));

        let mut focus_input = input;
        focus_input.events = vec![egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Focus,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: id.accesskit_id(),
                data: None,
            },
        )];
        let focused_output = run_frame(&ctx, focus_input, render);
        assert!(focused.get(), "AccessKit Focus must focus the real control");
        assert_eq!(
            focused_output
                .platform_output
                .accesskit_update
                .expect("focused AccessKit update")
                .focus,
            id.accesskit_id()
        );
    }

    #[test]
    fn result_display_text_pointer_clicks_activate_parent_and_isolate_bookmark() {
        use std::cell::Cell;

        // Marker, main text and context must all activate the parent result;
        // the separate bookmark and blank outside area must not.
        for (target, passive) in (0..5)
            .map(|target| (target, true))
            .chain((0..3).map(|target| (target, false)))
        {
            let ctx = egui::Context::default();
            let points = Cell::new([egui::Pos2::ZERO; 5]);
            let result_clicked = Cell::new(false);
            let bookmark_clicked = Cell::new(false);
            let render = |ui: &mut egui::Ui| {
                assert!(ui.style().interaction.selectable_labels);
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(340.0, 72.0), egui::Sense::hover());
                let row = egui::Rect::from_min_max(
                    rect.min,
                    egui::pos2(rect.right() - 40.0, rect.bottom()),
                );
                let bookmark =
                    egui::Rect::from_min_max(egui::pos2(row.right(), rect.top()), rect.max);
                let response = ui.interact(
                    row,
                    ui.make_persistent_id("actual-result-parent"),
                    egui::Sense::click(),
                );
                let mut observed = [egui::Pos2::ZERO; 5];
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(row.shrink(2.0))
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        if passive {
                            block_search_result_display_labels(ui);
                        }
                        for (index, label) in ["L17", "E03SNAPSHOT00 ROW000016", "owner context"]
                            .into_iter()
                            .enumerate()
                        {
                            observed[index] = ui.label(label).rect.center();
                        }
                    },
                );
                assert!(ui.style().interaction.selectable_labels);
                let star = block_search_bookmark_button(
                    ui,
                    ui.make_persistent_id("separate-bookmark"),
                    bookmark,
                    false,
                    "Bookmark result",
                );
                observed[3] = bookmark.center();
                observed[4] = rect.right_bottom() + egui::vec2(20.0, 20.0);
                points.set(observed);
                result_clicked.set(block_search_result_render_activation(&response));
                bookmark_clicked.set(star.clicked_by(egui::PointerButton::Primary));
            };
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(420.0, 180.0),
                )),
                ..Default::default()
            };
            let _ = run_frame(&ctx, input.clone(), render);
            let _ = run_frame(&ctx, input.clone(), render);
            let position = points.get()[target];
            let mut moved = input.clone();
            moved.events = vec![egui::Event::PointerMoved(position)];
            let _ = run_frame(&ctx, moved, render);
            for pressed in [true, false] {
                let mut pointer = input.clone();
                pointer.events = vec![egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }];
                let _ = run_frame(&ctx, pointer, render);
                if pressed {
                    assert!(!result_clicked.get());
                    assert!(!bookmark_clicked.get());
                }
            }
            assert_eq!(
                result_clicked.get(),
                target < 3 && passive,
                "target {target}, passive {passive}"
            );
            assert_eq!(bookmark_clicked.get(), target == 3, "target {target}");
        }
    }

    #[test]
    fn focused_result_shift_enter_is_prepass_only_and_accesskit_click_is_render_owned() {
        use std::cell::Cell;

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let widget_id = Cell::new(None);
        let request_initial_focus = Cell::new(true);
        let raw_clicked = Cell::new(false);
        let render_activated = Cell::new(false);
        let render = |ui: &mut egui::Ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(160.0, 28.0), egui::Sense::hover());
            let response = ui.interact(
                rect,
                ui.make_persistent_id("block-search-accesskit-result"),
                egui::Sense::click(),
            );
            response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::Button,
                    true,
                    true,
                    "Result 1 of 2; cargo test; command",
                )
            });
            if request_initial_focus.replace(false) {
                response.request_focus();
            }
            widget_id.set(Some(response.id));
            raw_clicked.set(response.clicked());
            render_activated.set(block_search_result_render_activation(&response));
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(240.0, 80.0),
            )),
            ..Default::default()
        };
        let _ = run_frame(&ctx, input.clone(), render);
        let id = widget_id.get().expect("stable result widget id");

        let mut shift_enter = input.clone();
        shift_enter.events = vec![
            egui::Event::ModifiersChanged(egui::Modifiers::SHIFT),
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: Some(egui::Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::SHIFT,
            },
        ];
        let _ = run_frame(&ctx, shift_enter, render);
        assert!(
            raw_clicked.get(),
            "egui exposes focused Shift+Enter as a keyboard fake click"
        );
        assert!(
            !render_activated.get(),
            "render must not accept the same Shift+Enter owned by the prepass"
        );
        let prepass_accept_count = 1usize;
        let render_accept_count = usize::from(render_activated.get());
        assert_eq!(prepass_accept_count + render_accept_count, 1);

        let mut space = input.clone();
        space.events = vec![egui::Event::Key {
            key: egui::Key::Space,
            physical_key: Some(egui::Key::Space),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        let _ = run_frame(&ctx, space, render);
        assert!(raw_clicked.get());
        assert!(
            render_activated.get(),
            "focused Space remains a standard single button activation"
        );
        let prepass_accept_count = 0usize;
        let render_accept_count = usize::from(render_activated.get());
        assert_eq!(prepass_accept_count + render_accept_count, 1);

        let mut accesskit_click = input;
        accesskit_click.events = vec![egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: id.accesskit_id(),
                data: None,
            },
        )];
        let _ = run_frame(&ctx, accesskit_click, render);
        assert!(raw_clicked.get());
        assert!(
            render_activated.get(),
            "a targeted AccessKit Click remains a render-owned activation"
        );
    }

    #[test]
    fn plain_key_backlog_combines_slices_without_losing_the_tail() {
        use std::time::{Duration, Instant};

        let base = 64 * 1024;
        let mut remaining = 5 * base + 13;
        let mut prior: Option<BackloggedFrame> = None;
        let mut now = Instant::now();
        let mut painted = Vec::new();
        while remaining != 0 {
            let budget = prior
                .take()
                .map_or(base, |last| last.budget(base, now, false, true));
            let bytes = remaining.min(budget);
            remaining -= bytes;
            painted.push(bytes);
            let poll = crate::shell::OutputProgress {
                bytes_applied: bytes,
                has_more: remaining != 0,
                ..Default::default()
            };
            prior = BackloggedFrame::after_poll(now, &poll, budget, TARGET_PARSE_TIME, false, true);
            now += Duration::from_millis(25);
        }
        assert_eq!(painted, [base, 2 * base, 2 * base, 13]);
        assert!(prior.is_none());
    }

    #[test]
    fn plain_key_backlog_requires_a_fast_full_primary_poll() {
        use crate::shell::{OutputNotice, OutputProgress};
        use std::time::{Duration, Instant};

        let base = 64 * 1024;
        let start = Instant::now();
        let full = || OutputProgress {
            bytes_applied: base,
            has_more: true,
            ..Default::default()
        };
        let next = |poll: &OutputProgress, elapsed, quiet, primary| {
            BackloggedFrame::after_poll(start, poll, base, elapsed, quiet, primary)
        };
        let fast = TARGET_PARSE_TIME;
        let slow = fast + Duration::from_nanos(1);
        let key = || next(&full(), fast, false, true).unwrap();
        let later = start + Duration::from_millis(32);
        assert_eq!(key().budget(base, later, false, true), 2 * base);
        assert_eq!(key().budget(base, later, true, true), base);
        assert_eq!(key().budget(base, later, false, false), base);
        let stale = start + Duration::from_millis(251);
        assert_eq!(key().budget(base, stale, false, true), base);
        assert_eq!(
            key().budget(MAX_FRAME_BUDGET, later, false, true),
            MAX_FRAME_BUDGET
        );
        let active = || next(&full(), fast, true, true).unwrap();
        assert_eq!(active().budget(base, later, false, true), 2 * base);
        assert_eq!(active().budget(base, later, true, true), 3 * base);
        let quiet = next(&full(), slow, true, true).unwrap();
        assert_eq!(quiet.budget(base, later, false, true), base);
        let alternate = next(&full(), fast, true, false).unwrap();
        assert_eq!(alternate.budget(base, later, false, true), base);
        assert!(next(&full(), fast, false, false).is_none());
        assert!(next(&full(), slow, false, true).is_none());
        assert!(next(&full(), Duration::ZERO, false, true).is_none());
        let mut poll = full();
        poll.parked = true;
        assert!(next(&poll, fast, false, true).is_none());
        poll = full();
        poll.has_more = false;
        assert!(next(&poll, fast, false, true).is_none());
        poll = full();
        poll.bytes_applied -= 1;
        assert!(next(&poll, fast, false, true).is_none());
        poll = full();
        poll.notice = Some(OutputNotice::Error("closed".into()));
        assert!(next(&poll, fast, false, true).is_none());
    }

    #[test]
    fn slow_display_backlog_is_bounded_and_never_raises_the_default_budget() {
        let base = 64 * 1024;
        let interval = |ms| Some(std::time::Duration::from_millis(ms));
        assert_eq!(burst_frame_budget(base, None), base);
        assert_eq!(burst_frame_budget(base, interval(6)), base);
        assert_eq!(burst_frame_budget(base, interval(16)), 2 * base);
        assert_eq!(burst_frame_budget(base, interval(100)), 3 * base);
        assert_eq!(burst_frame_budget(base, interval(251)), base);
        assert_eq!(
            burst_frame_budget(usize::MAX, interval(100)),
            MAX_FRAME_BUDGET
        );
        assert_eq!(burst_frame_budget(0, None), MIN_FRAME_BUDGET);
        let full = burst_frame_budget(base, interval(16));
        let next = adapt_frame_budget(base, full, TARGET_PARSE_TIME * 2, true);
        assert_eq!(next, base);
        assert_eq!(burst_frame_budget(next, None), base);
    }

    #[test]
    fn idle_and_short_tail_samples_do_not_change_the_budget() {
        let budget = 64 * 1024;
        assert_eq!(
            adapt_frame_budget(budget, 0, std::time::Duration::from_secs(1), false),
            budget
        );
        assert_eq!(
            adapt_frame_budget(
                budget,
                MIN_ADAPTIVE_SAMPLE_BYTES - 1,
                std::time::Duration::from_millis(20),
                true,
            ),
            budget
        );
        assert_eq!(
            adapt_frame_budget(budget, budget, std::time::Duration::from_millis(20), false,),
            budget
        );
    }

    #[test]
    fn saturated_fast_and_slow_samples_move_in_the_expected_direction() {
        let budget = 64 * 1024;
        let faster = adapt_frame_budget(budget, budget, std::time::Duration::from_millis(1), true);
        let slower = adapt_frame_budget(budget, budget, std::time::Duration::from_millis(16), true);
        assert!(faster > budget);
        assert!(slower < budget);
        assert!(faster <= budget * 5 / 4);
        assert!(slower >= budget * 3 / 4);
    }

    #[test]
    fn adaptive_budget_always_respects_hard_bounds() {
        assert_eq!(
            adapt_frame_budget(1, usize::MAX, std::time::Duration::from_nanos(1), true,),
            MIN_FRAME_BUDGET * 17 / 16
        );

        let mut high = MAX_FRAME_BUDGET;
        for _ in 0..8 {
            high = adapt_frame_budget(high, usize::MAX, std::time::Duration::from_nanos(1), true);
        }
        assert_eq!(high, MAX_FRAME_BUDGET);

        let mut low = MIN_FRAME_BUDGET;
        for _ in 0..8 {
            low = adapt_frame_budget(
                low,
                MIN_ADAPTIVE_SAMPLE_BYTES,
                std::time::Duration::from_secs(1),
                true,
            );
        }
        assert_eq!(low, MIN_FRAME_BUDGET);
    }

    #[test]
    fn replacement_preview_and_copy_cannot_reach_the_paste_path() {
        use search_replace_panel::SearchReplaceAction::{
            Preview, ReplaceToClipboard, TypeIntoTerminal,
        };
        let mut panel = search_replace_panel::SearchReplacePanel::new();
        panel.search_input = "cat".into();
        panel.replace_input = "猫".into();
        let no_copy =
            |_: &str| -> Option<anyhow::Result<()>> { panic!("unexpected clipboard write") };
        assert!(route_replacement(&mut panel, Preview, Some("cat"), no_copy).is_none());
        assert!(route_replacement(&mut panel, ReplaceToClipboard, Some("cat!"), no_copy).is_none());
        assert!(route_replacement(&mut panel, Preview, Some("cat"), no_copy).is_none());
        assert!(route_replacement(&mut panel, TypeIntoTerminal, None, no_copy).is_none());
        assert_eq!(panel.status, "No selection");
        assert!(route_replacement(&mut panel, TypeIntoTerminal, Some("cat!"), no_copy).is_none());
        assert!(panel.status.contains("Selection changed"));
        assert!(route_replacement(&mut panel, Preview, None, no_copy).is_none());
        assert!(route_replacement(&mut panel, ReplaceToClipboard, Some("cat!"), no_copy).is_none());
        assert!(route_replacement(&mut panel, Preview, Some("cat!"), no_copy).is_none());
        assert_eq!(
            route_replacement(&mut panel, TypeIntoTerminal, Some("cat!"), no_copy).as_deref(),
            Some("猫!")
        );
        let mut copied = String::new();
        assert!(
            route_replacement(&mut panel, ReplaceToClipboard, Some("cat!"), |value| {
                copied.push_str(value);
                Some(Ok(()))
            })
            .is_none()
        );
        assert_eq!(copied, "猫!");
        assert!(panel.status.contains("Copied"));
    }

    #[test]
    fn replacement_reports_missing_or_failed_clipboard_without_sending_text() {
        use search_replace_panel::SearchReplaceAction::ReplaceToClipboard;
        let mut panel = search_replace_panel::SearchReplacePanel::new();
        panel.search_input = "old".into();
        panel.replace_input = "new".into();
        assert!(route_replacement(&mut panel, ReplaceToClipboard, Some("old"), |_| None).is_none());
        assert_eq!(panel.status, "Clipboard is unavailable");
        assert!(
            route_replacement(&mut panel, ReplaceToClipboard, Some("old"), |_| {
                Some(Err(anyhow::anyhow!("private backend detail")))
            })
            .is_none()
        );
        assert!(panel.status.starts_with("Copy failed"));
        assert!(!panel.status.contains("private"));
    }

    #[test]
    fn replacement_write_status_separates_pending_retries_from_closed_terminals() {
        use crate::{shell::ShellWriteError, PasteWriteError};
        let full = ShellWriteError::Full {
            requested_bytes: 1,
            queued_bytes: 10,
            byte_capacity: 10,
            queued_messages: 1,
            message_capacity: 1,
        };
        for error in [PasteWriteError::Busy, PasteWriteError::Write(full)] {
            assert_eq!(
                replacement_write_error_status(&error),
                "Awaiting paste confirmation"
            );
        }
        let closed = PasteWriteError::Write(ShellWriteError::Closed);
        assert!(replacement_write_error_status(&closed).starts_with("Terminal paste failed"));
    }

    #[test]
    fn replacement_paste_status_tracks_only_its_own_confirmation() {
        use crate::PasteOrigin::{Clipboard, PromptInsert, SelectionReplacement};
        let mut panel = search_replace_panel::SearchReplacePanel::new();
        panel.toggle();
        panel.status = "Preview".into();
        for origin in [Clipboard, PromptInsert] {
            report_replacement_paste(&mut panel, origin, Some(&Ok(true)));
            report_replacement_paste(&mut panel, origin, None);
            assert_eq!(panel.status, "Preview");
        }
        report_replacement_paste(
            &mut panel,
            SelectionReplacement,
            Some(&Err(crate::PasteWriteError::Busy)),
        );
        assert_eq!(panel.status, "Awaiting paste confirmation");
        report_replacement_paste(&mut panel, SelectionReplacement, None);
        assert_eq!(panel.status, "Paste canceled");
        report_replacement_paste(&mut panel, SelectionReplacement, Some(&Ok(true)));
        assert_eq!(panel.status, "Typed into terminal");
        panel.toggle();
        report_replacement_paste(&mut panel, SelectionReplacement, None);
        assert!(panel.status.is_empty());
    }

    #[test]
    fn risky_paste_opening_batch_cannot_confirm_or_cancel_its_first_render() {
        assert_eq!(
            paste_confirmation_decision(false, Some(true), false, &[]),
            None
        );
        assert_eq!(
            paste_confirmation_decision(false, Some(false), true, &[]),
            None
        );
        assert_eq!(
            paste_confirmation_decision(true, Some(true), false, &[]),
            Some(true)
        );
        assert_eq!(
            paste_confirmation_decision(true, None, true, &[]),
            Some(false)
        );
    }

    #[test]
    fn paste_confirmation_requires_a_fresh_enter_and_respects_cancellation() {
        let enter = |pressed, repeat| egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed,
            repeat,
            modifiers: egui::Modifiers::NONE,
        };
        let fresh = [enter(true, false)];
        assert_eq!(
            paste_confirmation_decision(false, None, false, &fresh),
            None
        );
        assert_eq!(
            paste_confirmation_decision(true, None, false, &fresh),
            Some(true)
        );
        assert_eq!(
            paste_confirmation_decision(true, Some(false), false, &fresh),
            Some(false)
        );
        assert_eq!(
            paste_confirmation_decision(true, None, true, &fresh),
            Some(false)
        );
        let inherited = [enter(true, true), enter(false, false)];
        assert_eq!(
            paste_confirmation_decision(true, None, false, &inherited),
            None
        );
    }

    #[test]
    fn agent_command_rejects_barriers_and_pending_input_before_arming() {
        assert!(agent_input_route_is_clean(false, false));
        assert!(!agent_input_route_is_clean(true, false));
        assert!(!agent_input_route_is_clean(false, true));
        assert!(!agent_input_route_is_clean(true, true));
    }

    #[test]
    fn accepted_paste_frame_disables_all_terminal_render_interaction() {
        assert!(terminal_frame_interaction_enabled(false, false));
        assert!(!terminal_frame_interaction_enabled(false, true));
        assert!(!terminal_frame_interaction_enabled(true, false));
        assert!(!terminal_frame_interaction_enabled(true, true));
    }

    #[test]
    fn permanently_evicted_collapse_requests_return_to_the_identity_fast_path() {
        let mut terminal = crate::terminal::TerminalState::new(12, 6);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;C;id=fold\x07OUT\r\n\x1b]133;D;0;id=fold\x07",
        );
        let zone_id = terminal.command_records().back().unwrap().sequence;
        assert!(terminal.finished_output_range(zone_id).is_some());
        let mut policy = crate::terminal::ProjectionPolicy::new();
        assert!(policy.collapse(zone_id));

        // A real resize deliberately invalidates exact raw output ownership.
        // Keeping the request would make every identity frame resolve a stale
        // policy forever even though no menu target can restore it.
        terminal.on_resize(13, 6);
        let mut checked = None;
        prune_permanently_unavailable_collapses(&mut policy, &terminal, &mut checked);
        assert!(policy.is_identity());
        assert_eq!(
            checked,
            Some((policy.revision(), terminal.finished_output_revision()))
        );
        assert!(!collapse_availability_check_needed(
            checked,
            policy.revision(),
            terminal.finished_output_revision(),
        ));
        assert!(collapse_availability_check_needed(
            checked,
            policy.revision().saturating_add(1),
            terminal.finished_output_revision(),
        ));
        assert!(collapse_availability_check_needed(
            checked,
            policy.revision(),
            0
        ));
    }
    #[test]
    fn workspace_wallpaper_sits_below_ansi_cells_in_all_four_presentations() {
        use crate::config::{TerminalMode, WelcomeTheme};
        let snapshots = std::env::var_os("EMBER_UI_SNAPSHOT_DIR").map(std::path::PathBuf::from);
        if let Some(path) = &snapshots {
            std::fs::create_dir_all(path).unwrap();
        }
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(920., 540.));
        for mode in TerminalMode::PRESENTATIONS {
            for (alternate, dynamic_background) in [(false, false), (true, false), (true, true)] {
                let ctx = egui::Context::default();
                let mut capture = super::super::visual_test_support::OffscreenCapture::default();
                let mut renderer = crate::ui::TerminalRenderer::new(
                    15.,
                    8.,
                    1.25,
                    config::ScrollbarVisibility::Auto,
                    theme::Theme::default(),
                );
                renderer.gpu_rendering = false;
                renderer.select_presentation(mode);
                let (cols, rows) = renderer.grid_dimensions(screen.size());
                let mut terminal = crate::terminal::TerminalState::new(cols, rows);
                terminal.process_input(b"\x1b]133;A\x07\x1b[36m~/winter\x1b[0m $ \x1b]133;B;jsh_id=check\x07cargo test\r\n\x1b]133;C;jsh_id=check\x07running tests\r\n\x1b[48;2;37;94;80m PASS \x1b[0m  rendering\r\n\x1b]133;D;0;jsh_id=check\x07\r\n\x1b]133;A\x07\x1b[36m~/winter\x1b[0m $ \x1b]133;B;jsh_id=live\x07");
                if alternate {
                    // Codex CLI takes the alternate screen, while retaining the
                    // default terminal background outside its explicit accents.
                    terminal.process_input(b"\x1b[?1049h\x1b[2J\x1b[HDefault background\r\n\x1b[48;2;37;94;80m PASS \x1b[0m\r\n");
                    assert!(terminal.is_alt_buffer_active());
                }
                if dynamic_background {
                    terminal.process_input(b"\x1b]11;rgb:1212/2323/3434\x07");
                    assert!(terminal.colors.background_override().is_some());
                }
                let cursor = terminal.get_cursor_pos();
                for choice in WelcomeTheme::ALL.into_iter().map(Some).chain([None]) {
                    renderer.wallpaper = Some(crate::ui::wallpaper::Wallpaper {
                        theme: choice.unwrap_or_default(),
                        keep: choice.is_some(),
                        animate: true,
                        welcome_scale: None,
                    });
                    let mut output = ctx.run_ui(
                        egui::RawInput {
                            time: Some(2.1),
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ui| {
                            renderer.render_in_rect(
                                ui,
                                &mut terminal,
                                true,
                                true,
                                true,
                                &crate::search::SearchState::default(),
                                &[],
                                &None,
                                screen,
                            );
                        },
                    );
                    let ansi = output
                        .shapes
                        .iter()
                        .position(|s| {
                            matches!(&s.shape, egui::Shape::Rect(rect)
                        if rect.fill == egui::Color32::from_rgb(37,94,80))
                        })
                        .expect("the program's explicit background must be preserved");
                    let wallpaper_vertices = output.shapes[..ansi]
                        .iter()
                        .filter_map(|s| match &s.shape {
                            egui::Shape::Mesh(mesh) => Some(mesh.vertices.len()),
                            _ => None,
                        })
                        .sum::<usize>();
                    assert_eq!(
                        wallpaper_vertices > 500,
                        choice.is_some() && !dynamic_background,
                        "{mode:?} {choice:?} alternate={alternate} dynamic={dynamic_background}"
                    );
                    assert_eq!(terminal.get_cursor_pos(), cursor);
                    if let (Some(path), Some(choice)) = (&snapshots, choice) {
                        capture.save(
                            &ctx,
                            &mut output,
                            [920, 540],
                            &path.join(format!(
                                "{}-{}-alt{alternate}-osc11{dynamic_background}.png",
                                mode.label(),
                                choice.as_str()
                            )),
                        );
                    } else {
                        output.textures_delta.clear();
                    }
                }
            }
        }
    }

    /// Compare actual native-card paint with/without the former full-row spacer.
    /// Output, cursor, grid size and the live companion surface remain unchanged.
    #[test]
    fn native_block_spacing_offscreen_regression() {
        let destination = std::env::var_os("EMBER_UI_SNAPSHOT_DIR").map(std::path::PathBuf::from);
        if let Some(path) = &destination {
            std::fs::create_dir_all(path).unwrap();
        }
        for (name, width, font_size, collapsed, running, status_rows) in [
            ("native-wide", 1000, 14.0, false, false, 0),
            ("native-large", 1000, 24.0, false, false, 0),
            ("native-narrow", 360, 14.0, false, false, 0),
            ("native-collapsed", 1000, 14.0, true, false, 0),
            ("native-running", 1000, 14.0, false, true, 0),
            ("native-organism", 1000, 14.0, false, false, 4),
        ] {
            for spacing in [true, false] {
                let ctx = egui::Context::default();
                let theme = crate::theme::Theme::default();
                crate::apply_theme_visuals(&ctx, &theme);
                let mut renderer = crate::ui::TerminalRenderer::new(
                    font_size,
                    8.0,
                    1.0,
                    crate::config::ScrollbarVisibility::Always,
                    theme,
                );
                renderer.gpu_rendering = false;
                renderer.block_mode = true;
                let mut terminal = None;
                let mut capture = super::super::visual_test_support::OffscreenCapture::default();
                for pass in 0..3 {
                    let mut output = ctx.run_ui(egui::RawInput {
                        time: Some(pass as f64 * 0.25),
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width as f32, 720.0))),
                        ..Default::default()
                    }, |ui| {
                        let (cols, rows) = renderer.grid_dimensions(ui.available_size());
                        let terminal = terminal.get_or_insert_with(|| {
                            let mut terminal = crate::terminal::TerminalState::new(cols, rows);
                            for (id, command, result) in [("one", "cd assets/", ""), ("two", "ls", "wallpapers\r\n"), ("three", "printf lines", "first\r\n\r\nthird\r\n")] {
                                terminal.process_input(format!("\x1b]133;A\x07~/projects/demo\r\n$ \x1b]133;B;jsh_id={id}\x07{command}\r\n\x1b]133;C;jsh_id={id}\x07{result}\x1b]133;D;0;jsh_id={id}\x07").as_bytes());
                            }
                            terminal.process_input(b"\x1b]133;A\x07~/projects/demo\r\n$ \x1b]133;B;jsh_id=live\x07");
                            if running {
                                terminal.process_input(b"cargo test\r\n\x1b]133;C;jsh_id=live\x07running tests\r\n");
                            }
                            terminal
                        });
                        let raw_grid = format!("{:?}", terminal.vt.screen.grid.to_vec());
                        let raw_cursor = terminal.get_cursor_pos();
                        let mut policy = crate::terminal::ProjectionPolicy::default();
                        policy.set_block_spacing(spacing);
                        policy.set_block_chrome(true, status_rows);
                        if collapsed {
                            policy.collapse(terminal.command_record("three").unwrap().sequence);
                        }
                        let viewport = renderer.projected_viewport_with_state(terminal, &policy, &mut crate::terminal::ProjectionViewState::default());
                        if !spacing {
                            assert!((0..viewport.rows()).all(|row| !matches!(viewport.row_kind(row), Some(crate::terminal::ProjectedRowKind::BlockSpacer { .. }))));
                        }
                        renderer.set_projection_frame(terminal, viewport, &policy);
                        renderer.render(ui, terminal, true, true, &crate::search::SearchState::default(), &[], &None);
                        assert_eq!(format!("{:?}", terminal.vt.screen.grid.to_vec()), raw_grid);
                        assert_eq!(terminal.get_cursor_pos(), raw_cursor);
                        assert_eq!((terminal.vt.screen.grid.row_len(), terminal.vt.screen.grid.rows()), (cols, rows));
                    });
                    if let Some(path) = &destination {
                        capture.save(
                            &ctx,
                            &mut output,
                            [width, 720],
                            &path.join(format!(
                                "{name}-{}.png",
                                if spacing { "before" } else { "after" }
                            )),
                        );
                    } else {
                        output.textures_delta.clear();
                    }
                }
            }
        }
    }

    /// Set EMBER_UI_SNAPSHOT_DIR to export actual egui/CPU-terminal meshes.
    /// The fixture intentionally needs no display server or GPU socket.
    #[test]
    fn block_workspace_offscreen_visual_smoke() {
        let destination = std::env::var_os("EMBER_UI_SNAPSHOT_DIR").map(std::path::PathBuf::from);
        if let Some(path) = &destination {
            std::fs::create_dir_all(path).unwrap();
        }
        for (name, width, selected, running) in [
            ("wide-empty", 1000, 0, false),
            ("wide-idle", 1000, 0, false),
            ("wide-collapsed", 1000, 1, false),
            ("wide-failed", 1000, 1, false),
            ("wide-menu", 1000, 1, false),
            ("wide-header-menu", 1000, 1, false),
            ("wide-multiple", 1000, 2, false),
            ("wide-running", 1000, 0, true),
            ("narrow-failed", 360, 1, false),
            ("narrow-running", 360, 0, true),
        ] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let theme = crate::theme::Theme::default();
            crate::apply_theme_visuals(&ctx, &theme);
            let accent = crate::theme::Theme::rgb_to_color32(theme.tabbar.active_border);
            let mut renderer = crate::ui::TerminalRenderer::new(
                14.0,
                8.0,
                1.35,
                crate::config::ScrollbarVisibility::Always,
                theme.clone(),
            );
            renderer.gpu_rendering = false;
            let mut terminal = None;
            let mut capture = super::super::visual_test_support::OffscreenCapture::default();
            let mut action_node = None;
            for pass in 0..3 {
                let mut output = ctx.run_ui(egui::RawInput {
                    time: Some(pass as f64 * 0.25),
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width as f32, 640.0))),
                    events: if name.ends_with("-menu") && pass == 1 {
                        vec![egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                            action: egui::accesskit::Action::Click,
                            target_tree: egui::accesskit::TreeId::ROOT,
                            target_node: action_node.expect("selected raw command has an accessible toolbar action button"),
                            data: None,
                        })]
                    } else { Vec::new() },
                    ..Default::default()
                }, |ui| {
                    let size = ui.available_size() - egui::vec2(0.0, BLOCK_WORKSPACE_HEIGHT + ui.spacing().item_spacing.y);
                    let (cols, rows) = renderer.grid_dimensions(size);
                    let terminal = terminal.get_or_insert_with(|| {
                        let mut terminal = crate::terminal::TerminalState::new(cols, rows);
                        if name != "wide-empty" {
                        terminal.process_input(b"\x1b]133;A\x07\x1b[36m~/projects/ember\x1b[0m $ \x1b]133;B;jsh_id=setup\x07git status --short\r\n\x1b]133;C;jsh_id=setup;cmdline_url=git%20status%20--short\x07 M src/ui.rs\r\n M src/app/rendering.rs\r\n\x1b]133;D;0;jsh_id=setup\x07\r\n");
                        terminal.process_input(b"\x1b]133;A\x07\x1b[36m~/projects/ember\x1b[0m $ \x1b]133;B;jsh_id=test\x07cargo test --lib\r\n\x1b]133;C;jsh_id=test;cmdline_url=cargo%20test%20--lib\x07running 42 tests\r\n\x1b[32mtest block_layout ... ok\x1b[0m\r\n\x1b[31mtest narrow_toolbar ... FAILED\x1b[0m\r\nExpected: controls stay inside the pane\r\n\x1b]133;D;101;jsh_id=test\x07\r\n");
                        }
                        terminal.process_input(b"\x1b]133;A\x07\x1b[36m~/projects/ember\x1b[0m $ \x1b]133;B;jsh_id=live\x07");
                        if running {
                            terminal.process_input(b"cargo build\r\n\x1b]133;C;jsh_id=live;cmdline_url=cargo%20build\x07   Compiling ember v0.4.0\r\n");
                        }
                        terminal
                    });
                    let selection = if selected > 0 {
                        let mut selection = crate::block_mode::BlockSelection::single("visual".into(), "test".into());
                        if selected > 1 { selection.selected_ids.insert(0, "setup".into()); }
                        Some(selection)
                    } else { None };
                    renderer.set_block_selection(selection.as_ref());
                    let status_record = if selected > 0 { terminal.command_record("test") }
                        else if running { terminal.command_record("live") }
                        else { terminal.command_records().iter().rev().find(|record| record.complete) };
                    let (status, failed) = status_record.map_or_else(|| (String::new(), false), |record| block_workspace_status(record, running));
                    let snapshot = BlockWorkspaceSnapshot {
                        session_id: "visual".into(), completed_count: if name == "wide-empty" { 0 } else { 2 }, selected_count: selected,
                        active_record_id: (selected > 0).then(|| "test".into()),
                        command_preview: "cargo test --lib".into(),
                        status, failed, prompt_ready: !running, has_prompt_marks: true,
                        collapsed: name == "wide-collapsed",
                        collapse_available: true, search_shortcut: "Ctrl+Shift+F".into(),
                        ..Default::default()
                    };
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), BLOCK_WORKSPACE_HEIGHT), egui::Sense::hover());
                    ui.painter().rect_filled(rect, 0.0, crate::theme::Theme::rgb_to_color32(theme.ui.panel_bg));
                    let mut focus = BlockWorkspaceFocus::default();
                    draw_block_workspace(ui, rect, &snapshot, &mut focus, &crate::keybindings::KeyBindings::default_bindings(), accent, crate::config::DEFAULT_FONT_SIZE);
                    if name == "wide-menu" && pass > 0 {
                        // Toolbar menu items are real controls outside the toolbar;
                        // their targets must remain within the popup's viewport.
                        assert!(focus.control_rects.iter().all(|control| ui.ctx().viewport_rect().contains_rect(*control)), "{name}: menu targets must stay on screen");
                    } else {
                        assert!(focus.control_rects.iter().all(|control| rect.contains_rect(*control)), "{name}: toolbar targets must remain in their reserved area");
                    }
                    if name == "wide-collapsed" || name == "wide-header-menu" {
                        let mut policy = crate::terminal::ProjectionPolicy::default();
                        if name == "wide-collapsed" {
                            policy.collapse(terminal.command_record("test").unwrap().sequence);
                        } else {
                            policy.set_block_chrome(true, 0);
                        }
                        let mut view_state = crate::terminal::ProjectionViewState::default();
                        let viewport = renderer.projected_viewport_with_state(terminal, &policy, &mut view_state);
                        renderer.set_projection_frame(terminal, viewport, &policy);
                    }
                    renderer.render(ui, terminal, true, true, &crate::search::SearchState::default(), &[], &None);
                    assert!(renderer.last_content_rect.unwrap().top() >= rect.bottom(), "{name}: chrome must never overlap terminal rows");
                });
                assert!(!output.shapes.is_empty());
                if selected > 0 && pass == 1 {
                    let review = output
                        .platform_output
                        .accesskit_update
                        .as_ref()
                        .unwrap()
                        .nodes
                        .iter()
                        .find_map(|(_, node)| (node.label() == Some("Review")).then_some(node))
                        .expect("primary Review remains visible at narrow widths");
                    let bounds = review.bounds().expect("Review has visible bounds");
                    assert!(bounds.x0 >= 0.0 && bounds.x1 <= width as f64 && bounds.y1 <= 80.0);
                }
                if pass == 0 {
                    action_node =
                        output
                            .platform_output
                            .accesskit_update
                            .as_ref()
                            .and_then(|update| {
                                update.nodes.iter().find_map(|(id, node)| {
                                    node.label()
                                        .is_some_and(|label| {
                                            if name == "wide-header-menu" {
                                                label.starts_with("Block actions for cargo test")
                                            } else {
                                                label == "Actions"
                                            }
                                        })
                                        .then_some(*id)
                                })
                            });
                }
                if name.ends_with("-menu") && pass > 0 {
                    assert!(
                        egui::Popup::is_any_open(&ctx),
                        "the selected-block toolbar menu must open and remain stable"
                    );
                }
                if let Some(path) = &destination {
                    capture.save(
                        &ctx,
                        &mut output,
                        [width, 640],
                        &path.join(format!("{name}.png")),
                    );
                } else {
                    output.textures_delta.clear();
                }
                if pass == 1 {
                    assert!(output.platform_output.accesskit_update.is_some());
                }
            }
        }
    }
    #[test]
    fn block_menu_shortcuts_follow_rebinding_and_unbinding() {
        let action = BlockWorkspaceAction::Target(crate::block_mode::BlockMenuAction::CopyOutputs);
        let mut bindings = crate::keybindings::KeyBindings::new();
        assert_eq!(block_workspace_shortcut(&action, &bindings), None);
        bindings
            .bindings
            .insert("ctrl+alt+o".into(), "block:copy_output".into());
        assert_eq!(
            block_workspace_shortcut(&action, &bindings),
            Some(
                bindings
                    .pretty_bindings_for("block:copy_output")
                    .join(" / ")
            )
        );
        bindings.bindings.clear();
        bindings
            .bindings
            .insert("ctrl+shift+y".into(), "block:copy_output".into());
        bindings
            .bindings
            .insert("ctrl+alt+x".into(), "block:copy_output".into());
        assert_eq!(
            block_workspace_shortcut(&action, &bindings),
            Some(
                bindings
                    .pretty_bindings_for("block:copy_output")
                    .join(" / ")
            )
        );
        bindings.bindings.clear();
        assert_eq!(block_workspace_shortcut(&action, &bindings), None);
    }

    #[test]
    fn block_menu_shortcuts_do_not_claim_non_equivalent_review_or_live_actions() {
        let bindings = crate::keybindings::KeyBindings::default_bindings();
        for action in [
            BlockWorkspaceAction::Review,
            BlockWorkspaceAction::Live,
            BlockWorkspaceAction::Deselect,
            BlockWorkspaceAction::Target(crate::block_mode::BlockMenuAction::Reinput),
            BlockWorkspaceAction::Target(crate::block_mode::BlockMenuAction::CollapseOutput),
        ] {
            assert_eq!(block_workspace_shortcut(&action, &bindings), None);
        }
        let action = BlockWorkspaceAction::Command(crate::keybindings::Command::BlockSearchToggle);
        assert_eq!(
            block_workspace_shortcut(&action, &bindings),
            Some(bindings.pretty_bindings_for("block:search").join(" / "))
        );
    }
    #[test]
    fn review_menu_label_describes_the_intermediate_review_step() {
        assert_eq!(review_commands_menu_label(1), "Review command…");
        assert_eq!(review_commands_menu_label(2), "Review commands…");
        assert_eq!(review_commands_menu_label(usize::MAX), "Review commands…");
        let source = include_str!("rendering.rs");
        let menu = source
            .split_once("fn block_workspace_selection_menu(")
            .unwrap()
            .1
            .split_once("fn block_workspace_overflow(")
            .unwrap()
            .0;
        assert!(menu.contains("review_commands_menu_label(snapshot.selected_count)"));
        assert!(menu.contains("insertion requires a separate explicit action"));
        assert!(menu.contains("BlockWorkspaceAction::Review"));
    }
}
