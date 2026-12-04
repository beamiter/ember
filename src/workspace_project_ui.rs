use jterm_core::agent_workspace::{
    controllers::project::ProjectWorkspace, ConversationKind, ProjectWorkingSetState,
    WorkspaceSshHost, WorkspaceViewportOperation as Operation,
};
use jterm_protocol::terminal::{self as wire, WireFrame};

#[derive(Default)]
pub(super) struct ProjectPanel {
    state: ProjectWorkspace,
    root: String,
    input: String,
    notice: Option<String>,
    painted: Option<(u32, u32, u64)>,
    acknowledged: Option<(u32, u32)>,
    rows: u16,
    cols: u16,
    focus_input: bool,
    paste: Option<(String, u32, String)>,
    visible_text: Option<String>,
    ime: crate::terminal_ime::Ownership,
    previous_modifiers: egui::Modifiers,
    processed_input_frame: Option<u64>,
}

impl ProjectPanel {
    pub(super) fn sync(&mut self, host: Option<WorkspaceSshHost>) {
        self.state.set_host(host);
        self.state.poll();
        if self.state.frame().is_none() && !self.state.is_attached() {
            self.clear();
        }
    }

    pub(super) fn disconnect(&mut self) {
        self.state.set_host(None);
        self.clear();
    }

    fn clear(&mut self) {
        self.input.clear();
        self.painted = None;
        self.acknowledged = None;
        self.paste = None;
        self.visible_text = None;
        self.ime.sync(None);
        self.focus_input = false;
    }

    fn result(&mut self, result: Result<(), String>) {
        self.notice = result.err();
    }

    pub(super) fn render(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        ui.heading("Project working set");
        ui.label("Project root");
        if ui
            .add(
                egui::TextEdit::singleline(&mut self.root)
                    .id_salt("remote-project-root")
                    .hint_text("Absolute project root on the connected host")
                    .desired_width(f32::INFINITY),
            )
            .changed()
        {
            self.state.invalidate();
            self.clear();
            self.notice = None;
        }
        let available = !self.state.is_busy() && !self.state.is_attached();
        if ui
            .add_enabled(
                available
                    && jterm_core::agent_workspace::normalize_project_working_set_root(&self.root)
                        .is_ok(),
                egui::Button::new("Review project"),
            )
            .clicked()
        {
            self.clear();
            let result = self.state.review(&self.root);
            self.result(result);
        }
        if let Some(message) = self.notice.as_deref().or(self.state.status()) {
            ui.label(message);
        }
        if let Some(snapshot) = self.state.snapshot().cloned() {
            if snapshot.truncated {
                ui.weak("More registered project activity exists on the host.");
            }
            for entry in snapshot.entries {
                ui.push_id(&entry.conversation.0, |ui| {
                    ui.group(|ui| {
                        ui.strong(&entry.title);
                        ui.label(format!(
                            "{} · {:?}",
                            if entry.kind == ConversationKind::Cli {
                                "Terminal"
                            } else {
                                "Task"
                            },
                            entry.state
                        ));
                        if let Some(directory) = entry.cwd.as_ref().or(entry.worktree.as_ref()) {
                            ui.label(directory);
                        }
                        if entry.kind == ConversationKind::Cli
                            && entry.state == ProjectWorkingSetState::Running
                        {
                            ui.horizontal_wrapped(|ui| {
                                let preview = ui
                                    .add_enabled(
                                        available,
                                        egui::Button::new("View terminal screen"),
                                    )
                                    .clicked();
                                let attach = ui
                                    .add_enabled(
                                        available,
                                        egui::Button::new("Continue terminal here"),
                                    )
                                    .clicked();
                                if preview || attach {
                                    self.clear();
                                    let result = if attach {
                                        self.state.attach(&entry.conversation, &snapshot.revision)
                                    } else {
                                        self.state.preview(&entry.conversation, &snapshot.revision)
                                    };
                                    self.focus_input = attach && result.is_ok();
                                    self.result(result);
                                }
                            });
                        }
                    });
                });
            }
        }
        let frame_number = ui.ctx().cumulative_frame_nr();
        if let Some((epoch, revision, offered)) = self.painted {
            if frame_number > offered
                && self.state.is_attached()
                && self
                    .state
                    .frame()
                    .is_some_and(|frame| (frame.epoch, frame.revision) == (epoch, revision))
            {
                let result = self.state.acknowledge(epoch, revision);
                if result.is_ok() {
                    self.acknowledged = Some((epoch, revision));
                }
                self.result(result);
                self.painted = None;
            }
        }
        if let Some(frame) = self.state.frame() {
            let (epoch, revision) = (frame.epoch, frame.revision);
            let response = egui::ScrollArea::both()
                .id_salt("remote-project-screen")
                .max_height(360.0)
                .show(ui, |ui| paint(ui, frame))
                .inner;
            if response.clicked() && self.state.is_writable() {
                self.focus_input = true;
            }
            if self.state.is_attached()
                && self.painted.is_none()
                && self.acknowledged != Some((epoch, revision))
            {
                self.painted = Some((epoch, revision, frame_number));
                ui.ctx().request_repaint();
            }
        } else {
            self.painted = None;
            self.acknowledged = None;
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.state.is_attached(),
                    egui::Button::new("Detach terminal"),
                )
                .clicked()
            {
                self.state.detach();
                self.clear();
            }
            if self.rows == 0 {
                self.rows = 24;
                self.cols = 80;
            }
            ui.label("Rows");
            ui.add(egui::DragValue::new(&mut self.rows).range(1..=120));
            ui.label("Columns");
            ui.add(egui::DragValue::new(&mut self.cols).range(1..=256));
            if ui
                .add_enabled(
                    self.state.is_writable(),
                    egui::Button::new("Apply terminal size"),
                )
                .clicked()
            {
                let result = self.state.send(Operation::Resize {
                    rows: self.rows,
                    cols: self.cols,
                });
                self.result(result);
            }
        });
        self.render_input(ui);
        if let Some((session, epoch, text)) = self.paste.clone() {
            ui.group(|ui| {
                ui.strong("Review terminal paste");
                ui.label(jterm_core::review_input::safe_multiline_display(
                    &text, 32768,
                ));
                ui.horizontal(|ui| {
                    if ui.button("Send reviewed paste").clicked() {
                        let current = self
                            .state
                            .frame()
                            .is_some_and(|frame| frame.session == session && frame.epoch == epoch);
                        if current && self.state.is_writable() {
                            let result = self.state.send(Operation::Paste { text });
                            self.result(result);
                        }
                        self.paste = None;
                    }
                    if ui.button("Cancel paste").clicked() {
                        self.paste = None;
                    }
                });
            });
        }
        if ui
            .add_enabled(
                self.state.frame().is_some(),
                egui::Button::new("Snapshot visible text"),
            )
            .clicked()
        {
            self.visible_text = self.state.frame().map(visible_text);
        }
        if let Some(text) = &mut self.visible_text {
            ui.add(
                egui::TextEdit::multiline(text)
                    .id_salt("remote-project-visible-text")
                    .font(egui::TextStyle::Monospace)
                    .desired_width(f32::INFINITY)
                    .desired_rows(6)
                    .interactive(true),
            );
        }
        if self.state.is_busy() || self.state.is_attached() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(80));
        }
        ui.separator();
    }

    fn render_input(&mut self, ui: &mut egui::Ui) {
        let writable = self.state.is_writable();
        let input_id = ui.make_persistent_id("remote-project-input");
        let focused = ui.memory(|memory| memory.has_focus(input_id));
        let owner = self
            .state
            .frame()
            .filter(|_| writable && focused)
            .map(|frame| crate::terminal_ime::Owner {
                epoch: u64::from(frame.epoch),
                instance: 1,
            });
        self.ime.sync(owner);
        let frame_number = ui.ctx().cumulative_frame_nr();
        let (events, final_modifiers) = ui.input(|input| (input.events.clone(), input.modifiers));
        let mut modifiers_at_event = self.previous_modifiers;
        let fresh_input = self.processed_input_frame != Some(frame_number);
        self.previous_modifiers = final_modifiers;
        self.processed_input_frame = Some(frame_number);
        let mut intercepted_clipboard = Vec::new();
        let mut operations = Vec::new();
        for (event_index, event) in events.iter().enumerate() {
            if let egui::Event::ModifiersChanged(modifiers) = event {
                modifiers_at_event = *modifiers;
            }
            if !fresh_input || !writable || !focused {
                continue;
            }
            use crate::terminal_ime::Event as Ime;
            #[allow(deprecated)] // Retain lifecycle events from older native integrations.
            let ime_event = match event {
                egui::Event::Ime(egui::ImeEvent::Enabled) => Ime::Opened,
                egui::Event::Ime(egui::ImeEvent::Disabled) => Ime::Closed,
                egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => Ime::Preedit {
                    empty: text.is_empty(),
                },
                egui::Event::Ime(egui::ImeEvent::Commit(_)) => Ime::Commit,
                _ => Ime::Other,
            };
            if !self.ime.admit(ime_event) {
                continue;
            }
            match event {
                egui::Event::Copy | egui::Event::Cut
                    if modifiers_at_event.ctrl
                        && !modifiers_at_event.shift
                        && !modifiers_at_event.alt
                        && !modifiers_at_event.mac_cmd
                        && !self.ime.has_composition() =>
                {
                    operations.push(Operation::Key {
                        name: if matches!(event, egui::Event::Copy) {
                            "c"
                        } else {
                            "x"
                        }
                        .into(),
                        shift: false,
                        alt: false,
                        ctrl: true,
                    });
                    intercepted_clipboard.push(event_index);
                }
                egui::Event::Paste(text) if !text.is_empty() && text.len() <= 4096 => {
                    if let Some(frame) = self.state.frame() {
                        self.paste = Some((frame.session.clone(), frame.epoch, text.clone()));
                    }
                }
                egui::Event::Text(text)
                    if !self.ime.has_composition() && !text.is_empty() && text.len() <= 4096 =>
                {
                    operations.push(Operation::Text { text: text.clone() });
                }
                egui::Event::Ime(egui::ImeEvent::Commit(text))
                    if !text.is_empty() && text.len() <= 4096 =>
                {
                    operations.push(Operation::Text { text: text.clone() });
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } if !modifiers.mac_cmd => {
                    if *key == egui::Key::Enter && self.ime.claim_enter() {
                        continue;
                    }
                    if self.ime.has_composition() {
                        continue;
                    }
                    if let Some(name) = key_name(*key, *modifiers) {
                        operations.push(Operation::Key {
                            name,
                            shift: modifiers.shift,
                            alt: modifiers.alt,
                            ctrl: modifiers.ctrl,
                        });
                    }
                }
                _ => {}
            }
        }
        if writable && focused {
            ui.input_mut(|input| {
                let mut index = 0;
                input.events.retain(|event| {
                    let intercepted = intercepted_clipboard.contains(&index);
                    index += 1;
                    !intercepted
                        && !matches!(
                            event,
                            egui::Event::Paste(_)
                                | egui::Event::Key {
                                    key: egui::Key::Enter
                                        | egui::Key::Tab
                                        | egui::Key::ArrowUp
                                        | egui::Key::ArrowDown
                                        | egui::Key::ArrowLeft
                                        | egui::Key::ArrowRight
                                        | egui::Key::Escape,
                                    ..
                                }
                        )
                })
            });
        }
        ui.label("Project terminal input");
        let response = ui.add_enabled(
            writable,
            egui::TextEdit::singleline(&mut self.input)
                .id(input_id)
                .hint_text("Type into the selected terminal")
                .desired_width(f32::INFINITY),
        );
        if self.focus_input && writable {
            response.request_focus();
            self.focus_input = false;
        }
        // TextEdit retains native IME preedit. Committed operations are sent in
        // their original event order, including edits preceding a cursor key.
        if !self.ime.has_composition() {
            self.input.clear();
        }
        for operation in operations {
            let result = self.state.send(operation);
            let failed = result.is_err();
            self.result(result);
            if failed {
                break;
            }
        }
    }
}

fn key_name(key: egui::Key, modifiers: egui::Modifiers) -> Option<String> {
    use egui::Key;
    let name = match key {
        Key::Enter => "Enter",
        Key::Tab => "Tab",
        Key::Escape => "Escape",
        Key::Backspace => "Backspace",
        Key::Delete => "Delete",
        Key::Insert => "Insert",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        Key::ArrowUp => "ArrowUp",
        Key::ArrowDown => "ArrowDown",
        Key::ArrowLeft => "ArrowLeft",
        Key::ArrowRight => "ArrowRight",
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        _ if modifiers.ctrl || modifiers.alt => {
            return key
                .symbol_or_name()
                .chars()
                .next()
                .filter(|_| key.symbol_or_name().chars().count() == 1)
                .map(|character| character.to_lowercase().to_string())
        }
        _ => return None,
    };
    Some(name.into())
}

fn color(value: &str) -> egui::Color32 {
    let Some(hex) = value.strip_prefix('#').filter(|hex| hex.len() == 6) else {
        return egui::Color32::WHITE;
    };
    u32::from_str_radix(hex, 16)
        .map(|rgb| egui::Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
        .unwrap_or(egui::Color32::WHITE)
}

fn paint(ui: &mut egui::Ui, frame: &WireFrame) -> egui::Response {
    let cell = egui::vec2(9.0, 18.0);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(frame.cols as f32 * cell.x, frame.rows.len() as f32 * cell.y),
        egui::Sense::click(),
    );
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    for (row, cells) in frame.rows.iter().enumerate() {
        for (column, wire) in cells.iter().enumerate() {
            let cell_rect = egui::Rect::from_min_size(
                rect.min + egui::vec2(column as f32 * cell.x, row as f32 * cell.y),
                cell,
            );
            painter.rect_filled(cell_rect, 0.0, color(&wire.background));
        }
        for (column, wire) in cells.iter().enumerate() {
            if wire.width == 0 || wire.rendition & wire::RENDITION_CONCEALED != 0 {
                continue;
            }
            let cell_rect = egui::Rect::from_min_size(
                rect.min + egui::vec2(column as f32 * cell.x, row as f32 * cell.y),
                cell,
            );
            let glyph_rect = egui::Rect::from_min_size(
                cell_rect.min,
                egui::vec2(f32::from(wire.width) * cell.x, cell.y),
            );
            painter
                .with_clip_rect(glyph_rect.intersect(painter.clip_rect()))
                .text(
                    cell_rect.min,
                    egui::Align2::LEFT_TOP,
                    &wire.text,
                    egui::FontId::monospace(14.0),
                    color(&wire.foreground),
                );
            if wire.style & 4 != 0 {
                painter.line_segment(
                    [
                        cell_rect.left_bottom() - egui::vec2(0.0, 2.0),
                        glyph_rect.right_bottom() - egui::vec2(0.0, 2.0),
                    ],
                    egui::Stroke::new(1.0, color(&wire.foreground)),
                );
            }
        }
    }
    if frame.cursor_visible {
        let cursor = egui::Rect::from_min_size(
            rect.min
                + egui::vec2(
                    frame.cursor_col as f32 * cell.x,
                    frame.cursor_row as f32 * cell.y,
                ),
            cell,
        );
        let (cursor, opacity) = match frame.cursor_shape {
            wire::CursorShape::Block => (cursor, 80u8),
            wire::CursorShape::Beam => (
                egui::Rect::from_min_size(cursor.min, egui::vec2(2.0, cell.y)),
                255u8,
            ),
            wire::CursorShape::Underline => (
                egui::Rect::from_min_size(
                    cursor.left_bottom() - egui::vec2(0.0, 2.0),
                    egui::vec2(cell.x, 2.0),
                ),
                255u8,
            ),
        };
        let tint = frame
            .cursor_color
            .map_or(egui::Color32::WHITE, |wire::RgbColor(r, g, b)| {
                egui::Color32::from_rgb(r, g, b)
            });
        painter.rect_filled(cursor, 0.0, tint.gamma_multiply(f32::from(opacity) / 255.0));
    }
    response
}

fn visible_text(frame: &WireFrame) -> String {
    frame
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .filter(|cell| cell.width != 0)
                .map(|cell| {
                    if cell.rendition & wire::RENDITION_CONCEALED != 0 {
                        " ".repeat(usize::from(cell.width))
                    } else {
                        cell.text.clone()
                    }
                })
                .collect::<String>()
                .trim_end_matches(' ')
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}
