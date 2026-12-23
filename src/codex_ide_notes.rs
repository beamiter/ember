//! Local review notes, scoped to the conversation file index.
use super::{egui, Action, Change, Reference};

const FILE_LIMIT: usize = 32;
const CHAR_LIMIT: usize = 2000;

#[derive(Clone, Debug)]
struct Note {
    path: String,
    text: String,
    // Once the evidence changes or leaves the index, even a later replay of
    // the original item requires the reader to confirm the note again.
    change: Option<Change>,
}

#[derive(Default, Debug)]
pub(super) struct Notes {
    saved: Vec<Note>,
    filter: String,
    editor: Option<Note>,
    // Never share egui cursor, selection or undo state between edits.
    epoch: u64,
    focus: bool,
    preedit: String,
}

impl Notes {
    pub(super) fn saved_only(self) -> Self {
        Self {
            saved: self.saved,
            ..Default::default()
        }
    }

    pub(super) fn rebind(&mut self, current: impl Fn(&str) -> Option<Change>) {
        for note in &mut self.saved {
            note.change = note.change.and_then(|old| old.rebind(current(&note.path)));
        }
    }

    pub(super) fn observe(&mut self, current: impl Fn(&str) -> Option<Change>) {
        for note in self.saved.iter_mut().chain(&mut self.editor) {
            if note.change != current(&note.path) {
                note.change = None;
            }
        }
    }

    pub(super) fn has_content(&self) -> bool {
        !self.saved.is_empty()
            || self
                .editor
                .as_ref()
                .is_some_and(|n| !n.text.trim().is_empty())
    }

    pub(super) fn count(&self) -> usize {
        self.saved.len()
    }

    pub(super) fn valid_count(&self) -> usize {
        self.saved.iter().filter(|n| n.change.is_some()).count()
    }

    pub(super) fn compose(&self) -> String {
        let mut addition = String::from(
            "请逐项核对以下文件变更和我的批注，说明依据、风险和建议。请先回答，不要修改文件。",
        );
        for note in self.saved.iter().filter(|n| n.change.is_some()) {
            addition.push_str("\n\n- ");
            addition.push_str(&note.path);
            for line in note.text.trim().lines() {
                addition.push_str("\n  ");
                addition.push_str(line);
            }
        }
        addition
    }

    fn get(&self, path: &str) -> Option<&Note> {
        self.saved.iter().find(|n| n.path == path)
    }

    pub(super) fn current(&self, path: &str, change: Change) -> Option<&str> {
        self.get(path)
            .filter(|note| note.change == Some(change))
            .map(|note| note.text.as_str())
    }

    fn filtered(&self) -> impl Iterator<Item = &Note> {
        let query = self.filter.trim().to_lowercase();
        self.saved.iter().filter(move |n| {
            query.is_empty()
                || n.path.to_lowercase().contains(&query)
                || n.text.to_lowercase().contains(&query)
        })
    }

    pub(super) fn open(&mut self, path: &str, change: Option<Change>) {
        // Closing the popup keeps unsaved text and undo history. A shortcut
        // must never replace that editor with a saved copy or another path.
        if let Some(editing) = self.editing() {
            if editing == path {
                self.focus = true;
            }
            return;
        }
        self.editor = self.get(path).cloned().or_else(|| {
            let change = change?;
            (self.count() < FILE_LIMIT).then(|| Note {
                path: path.to_owned(),
                text: String::new(),
                change: Some(change),
            })
        });
        self.epoch = self.epoch.wrapping_add(1);
        self.focus = true;
    }

    pub(super) fn save(&mut self, files: &[Reference]) -> Result<(), String> {
        let note = self.editor.as_ref().ok_or("请重新选择文件。")?;
        let change = current_change(files, &note.path).ok_or("变更已移出列表，请先复制批注。")?;
        if note.text.trim().is_empty() || note.text.chars().count() > CHAR_LIMIT {
            return Err("请输入 1 到 2000 个字符。".into());
        }
        let index = self.saved.iter().position(|n| n.path == note.path);
        if index.is_none() && self.count() >= FILE_LIMIT {
            return Err("最多为 32 个文件添加批注。".into());
        }
        let mut saved = self.editor.take().unwrap();
        saved.change = Some(change);
        if let Some(i) = index {
            self.saved[i] = saved;
        } else {
            self.saved.push(saved);
        }
        Ok(())
    }

    pub(super) fn editing(&self) -> Option<&str> {
        self.editor.as_ref().map(|n| n.path.as_str())
    }

    pub(super) fn shortcut(&self, ui: &mut egui::Ui, file: &Reference) -> egui::Response {
        if let Some(path) = self.editing() {
            return ui
                .add_enabled(path == file.path, egui::Button::new("继续批注").small())
                .on_hover_text("继续编辑此文件未保存的批注")
                .on_disabled_hover_text(format!("请先在会话文件中处理未完成的批注：{path}"));
        }
        let note = self.get(&file.path);
        let label = match note {
            Some(n) if n.change.is_none() => "待核对",
            Some(_) => "编辑批注",
            None => "批注",
        };
        ui.add_enabled(
            note.is_some() || self.count() < FILE_LIMIT,
            egui::Button::new(label).small(),
        )
        .on_hover_text("给此文件的最新变更写批注，仅保留在当前对话中")
        .on_disabled_hover_text("最多为 32 个文件添加批注")
    }

    pub(super) fn button(&mut self, ui: &mut egui::Ui, file: &Reference) {
        if self.shortcut(ui, file).clicked() {
            self.open(&file.path, file.change);
            ui.request_repaint();
        }
    }

    // TextEdit normally writes preedit text, including unconfirmed
    // phonetics, directly into its buffer and undo history. Keep the live
    // candidate separate and let the native widget handle only commits.
    fn composing(&mut self, ui: &egui::Ui, input: egui::Id) -> bool {
        let mut busy = !self.preedit.is_empty();
        if !ui.memory(|m| m.owns_ime_events(input)) {
            self.preedit.clear();
            return busy;
        }
        ui.input_mut(|i| {
            i.events.retain(|event| {
                match event {
                    egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                        self.preedit = text.chars().take(64).collect();
                        busy = true;
                        return false;
                    }
                    egui::Event::Ime(egui::ImeEvent::Commit(_)) => {
                        busy = true;
                        self.preedit.clear();
                    }
                    #[allow(deprecated)]
                    egui::Event::Ime(egui::ImeEvent::Disabled)
                    | egui::Event::WindowFocused(false) => {
                        self.preedit.clear();
                    }
                    _ => {}
                }
                true
            });
            // Some bridges deliver the composition key as well as its IME
            // result. Do not erase committed text or add a second newline.
            if busy {
                i.events.retain(|event| {
                    !matches!(
                        event,
                        egui::Event::Key {
                            key: egui::Key::Backspace | egui::Key::Delete | egui::Key::Enter,
                            pressed: true,
                            ..
                        }
                    )
                });
            }
        });
        busy
    }

    // Return to the exact list, scope and scroll offset after editing.
    pub(super) fn editor(
        &mut self,
        ui: &mut egui::Ui,
        popup: egui::Id,
        files: &[Reference],
        reopened: bool,
    ) -> bool {
        let Some(path) = self.editing() else {
            return false;
        };
        let saved = self.get(path).is_some();
        let current = current_change(files, path);
        let id = popup.with(("note", self.epoch));
        let composing = self.composing(ui, id.with("input"));
        let note = self.editor.as_mut().unwrap();
        let stale = note.change.is_none();
        if self.preedit.is_empty() {
            ui.strong("变更批注");
        } else {
            ui.add(egui::Label::new(format!("正在输入  {}", self.preedit)).truncate());
        }
        ui.add(egui::Label::new(egui::RichText::new(&note.path).monospace()).truncate())
            .on_hover_text(&note.path);
        if current.is_none() {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "变更已移出列表。可复制文字或清除旧批注。",
            );
        } else if stale {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "变更已更新。请核对批注后再关联到最新变更。",
            );
        } else {
            ui.weak("切换对话前请先保存。此窗口保留最近 8 个其他对话的审查记录。");
        }
        let height = (ui.ctx().content_rect().height() - 210.0).clamp(54.0, 168.0);
        egui::ScrollArea::vertical()
            .id_salt(id)
            .max_height(height)
            .show(ui, |ui| {
                let edit = ui.add(
                    egui::TextEdit::multiline(&mut note.text)
                        .id(id.with("input"))
                        .char_limit(CHAR_LIMIT)
                        .desired_width(f32::INFINITY)
                        .desired_rows(4)
                        .hint_text("记录问题、复现步骤或建议…"),
                );
                if std::mem::take(&mut self.focus) || reopened {
                    edit.request_focus();
                }
            });
        let mut cancel = false;
        let mut delete = false;
        let mut save = false;
        let controls = ui.push_id((id, current, stale, composing), |ui| {
            if composing {
                ui.disable();
            }
            ui.horizontal_wrapped(|ui| {
                ui.small(format!("{} / {CHAR_LIMIT}", note.text.chars().count()));
                let label = if stale {
                    "确认关联并保存"
                } else {
                    "保存批注"
                };
                save = ui
                    .add_enabled(
                        current.is_some() && !note.text.trim().is_empty(),
                        egui::Button::new(label),
                    )
                    .clicked();
                cancel = ui.button("取消").clicked();
                if saved {
                    delete = ui
                        .small_button("清除批注")
                        .on_hover_text("仅清除此文件的批注，保留已生成的草稿")
                        .clicked();
                }
            });
        });
        if composing && controls.response.contains_pointer() {
            ui.memory_mut(|m| m.request_focus(id.with("input")));
        }
        if delete {
            self.saved.retain(|n| n.path != note.path);
        }
        if delete || cancel {
            self.editor = None;
            ui.request_repaint();
        }
        save
    }

    // The notebook is independent of the live index so even evicted paths can
    // be recovered or deleted. Keep its own scroll position and insertion order.
    pub(super) fn list(
        &mut self,
        ui: &mut egui::Ui,
        files: &[Reference],
        popup: egui::Id,
        focus: bool,
    ) -> Option<usize> {
        let mut edit = None;
        let mut view = None;
        let filter = ui.add(
            egui::TextEdit::singleline(&mut self.filter)
                .id(popup.with("notes-filter"))
                .char_limit(256)
                .return_key(None)
                .desired_width(f32::INFINITY)
                .hint_text("筛选批注或文件路径"),
        );
        if focus {
            filter.request_focus();
        }
        let height = (ui.ctx().content_rect().height() - 242.0).clamp(60.0, 300.0);
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("notes")
            .max_height(height);
        if filter.changed() {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.show(ui, |ui| {
            let mut notes = self.filtered().peekable();
            if self.saved.is_empty() {
                ui.weak("在文件的变更记录旁点击「批注」即可添加。");
            } else if notes.peek().is_none() {
                ui.weak("没有匹配的批注或路径。");
            }
            for note in notes {
                let index = files
                    .iter()
                    .position(|f| f.path == note.path && f.change.is_some());
                let current = index.and_then(|i| files[i].change);
                ui.push_id((&note.path, current, note.change), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(&note.path).monospace()).wrap());
                    ui.add(egui::Label::new(note.text.trim()).truncate())
                        .on_hover_text(&note.text);
                    ui.horizontal_wrapped(|ui| {
                        if note.change.is_none() {
                            ui.colored_label(ui.visuals().warn_fg_color, "待核对");
                        }
                        if ui.small_button("编辑批注").clicked() {
                            edit = Some(note.path.clone());
                        }
                        if index.is_some() && ui.small_button("看变更").clicked() {
                            view = index;
                        }
                    });
                    ui.separator();
                });
            }
        });
        if let Some(path) = edit {
            self.open(&path, current_change(files, &path));
            ui.request_repaint();
        }
        view
    }

    pub(super) fn append_button(&self, ui: &mut egui::Ui, editable: bool) -> Option<Action> {
        if self.saved.is_empty() {
            return None;
        }
        let valid = self.valid_count();
        let skipped = self.count() - valid;
        let destinations: Vec<_> = self.saved.iter().map(|n| (&n.path, n.change)).collect();
        ui.push_id((self.epoch, destinations), |ui| {
            ui.horizontal_wrapped(|ui| {
                let add = ui
                    .add_enabled(
                        editable && valid > 0,
                        egui::Button::new(format!("追加批注 · {valid}")),
                    )
                    .on_hover_text("将所有有效批注和路径追加到追问草稿，不受筛选影响，不发送")
                    .clicked();
                if skipped > 0 {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!("跳过 {skipped} 条待核对"),
                    );
                }
                add.then_some(Action::Notes)
            })
            .inner
        })
        .inner
    }
}

pub(super) fn current_change(files: &[Reference], path: &str) -> Option<Change> {
    files.iter().find(|f| f.path == path).and_then(|f| f.change)
}

#[cfg(test)]
mod tests {
    use super::super::{Draft, Index, Snapshot};
    use super::*;
    use jterm_core::codex_ide::{Attachment, Entry};

    fn state(n: usize) -> Snapshot {
        Snapshot {
            root: "/work".into(),
            thread_id: Some("one".into()),
            ready: true,
            entries: (1..=n)
                .map(|i| Entry {
                    id: i as u64,
                    kind: "activity".into(),
                    item_type: "fileChange".into(),
                    paths: vec![format!("src/例{i}.rs:9:2")],
                    text: "变更".into(),
                    status: "completed".into(),
                    details: "+x".into(),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn write(index: &mut Index, state: &Snapshot, path: &str, text: &str) {
        index.notes.open(path, current_change(&index.files, path));
        index.notes.editor.as_mut().unwrap().text = text.into();
        index.save_note(state, state).unwrap();
    }

    #[test]
    fn review_note_shortcut_returns_focus_and_keeps_the_review_and_filters() {
        use super::super::{ChangeAction, Scope};
        let shown = state(2);
        let mut index = Index {
            filter: "does not match".into(),
            scope: Scope::Unread,
            ..Default::default()
        };
        index.refresh(&shown);
        index.add_visible(&[1]);
        let picks = index.picks.clone();
        index
            .change_action(0, ChangeAction::NextUnread, &shown, &shown)
            .unwrap();
        let active = index.reviewing.clone().unwrap();
        let ctx = egui::Context::default();
        let popup = egui::Id::new("review-note");
        let command = std::cell::Cell::new(None);
        let frame = |index: &mut Index, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(290.0, 460.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    command.set(super::super::super::panel_command(
                        ui.ctx(),
                        popup.with("composer"),
                        popup.with("find"),
                        false,
                    ));
                    let button = ui.button("会话文件");
                    assert!(index
                        .show(ui, &button, popup, &shown, true, || shown.clone().into())
                        .unwrap()
                        .is_none());
                },
            );
            output.textures_delta.clear();
            output
        };
        let click = |index: &mut Index, label: &str| {
            frame(index, vec![]);
            let output = frame(index, vec![]);
            let pos = output
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == label => {
                        let center = t.pos + t.galley.size() * 0.5;
                        assert!(s.clip_rect.contains(center));
                        Some(center)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {label}"));
            for pressed in [true, false] {
                frame(
                    index,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            pressed,
                            button: egui::PointerButton::Primary,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        click(&mut index, "批注");
        let origin = index.return_to_review.unwrap();
        frame(&mut index, vec![]);
        frame(&mut index, vec![]);
        frame(&mut index, vec![egui::Event::Paste("保留这一行".into())]);
        let preedit = egui::ImeEvent::Preedit {
            text: "ni".into(),
            active_range_chars: None,
        };
        frame(&mut index, vec![egui::Event::Ime(preedit.clone())]);
        assert_eq!(index.notes.preedit, "ni");
        click(&mut index, "保存批注");
        assert!(index.notes.saved.is_empty());
        assert_eq!(index.notes.editor.as_ref().unwrap().text, "保留这一行");
        frame(
            &mut index,
            vec![egui::Event::Ime(egui::ImeEvent::Preedit {
                text: String::new(),
                active_range_chars: None,
            })],
        );
        assert!(index.notes.preedit.is_empty());
        let epoch = index.notes.epoch;
        let escape = |pressed, repeat| egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: Some(egui::Key::Escape),
            pressed,
            repeat,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![escape(true, false)],
            vec![escape(true, true)],
            vec![egui::Event::WindowFocused(false)],
            vec![egui::Event::WindowFocused(true), escape(true, true)],
            vec![escape(false, false)],
        ] {
            frame(&mut index, events);
            assert!(!egui::Popup::is_id_open(&ctx, popup));
            assert_eq!(command.get(), None);
        }
        frame(&mut index, vec![escape(true, false), escape(false, false)]);
        assert_eq!(command.get(), Some(egui::Key::Escape));
        click(&mut index, "继续批注");
        frame(&mut index, vec![]);
        frame(&mut index, vec![]);
        frame(&mut index, vec![egui::Event::Ime(preedit)]);
        let key = |key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(
            &mut index,
            vec![
                key(egui::Key::Backspace),
                egui::Event::Ime(egui::ImeEvent::Preedit {
                    text: "n".into(),
                    active_range_chars: None,
                }),
            ],
        );
        assert_eq!(index.notes.editor.as_ref().unwrap().text, "保留这一行");
        click(&mut index, "取消");
        assert!(index.notes.editor.is_some());
        frame(
            &mut index,
            vec![
                egui::Event::Ime(egui::ImeEvent::Commit("你".into())),
                key(egui::Key::Enter),
            ],
        );
        assert_eq!(index.notes.epoch, epoch);
        click(&mut index, "保存批注");
        frame(&mut index, vec![]);
        assert!(ctx.memory(|m| m.has_focus(origin)));
        assert!(!egui::Popup::is_id_open(&ctx, popup));
        assert_eq!(
            index.notes.current(&active.0, active.1),
            Some("保留这一行你")
        );
        for label in ["取消", "清除批注"] {
            click(&mut index, "编辑批注");
            frame(&mut index, vec![]);
            frame(&mut index, vec![egui::Event::Paste("不要保存".into())]);
            click(&mut index, label);
            frame(&mut index, vec![]);
            assert!(ctx.memory(|m| m.has_focus(origin)));
            assert!(!egui::Popup::is_id_open(&ctx, popup));
            assert_eq!(
                index.notes.current(&active.0, active.1),
                (label == "取消").then_some("保留这一行你")
            );
        }
        assert!(index.reviewed.is_empty());
        assert_eq!(index.reviewing, Some(active));
        assert_eq!(index.scope, Scope::Unread);
        assert_eq!(index.filter, "does not match");
        assert_eq!(index.picks, picks);
    }

    #[test]
    fn review_note_shortcut_rejects_changed_evidence_and_never_replaces_hidden_edits() {
        use super::super::ChangeAction;
        let shown = state(2);
        let mut index = Index::default();
        index.refresh(&shown);
        index
            .change_action(0, ChangeAction::NextUnread, &shown, &shown)
            .unwrap();
        let mut newer = shown.clone();
        newer.revision += 1;
        newer.entries[1].details.push_str(" changed");
        let edit = ChangeAction::EditCurrent(egui::Id::new("edit"));
        assert!(index.change_action(0, edit, &shown, &newer).is_err());
        assert!(index.notes.editing().is_none());
        index.change_action(0, edit, &shown, &shown).unwrap();
        index.notes.editor.as_mut().unwrap().text = "unsaved".into();
        index
            .change_action(1, ChangeAction::NextUnread, &shown, &shown)
            .unwrap();
        assert!(index.change_action(1, edit, &shown, &shown).is_err());
        assert_eq!(index.notes.editing(), Some("src/例2.rs"));
        assert!(index.save_note(&shown, &newer).is_err());
        let pending = index.notes.editor.as_ref().unwrap();
        assert_eq!(pending.text, "unsaved");
        assert!(pending.change.is_none());
        assert!(index.notes.saved.is_empty());
    }

    #[test]
    fn notes_follow_save_order_across_filtering_and_leave_drafts_and_picks_intact() {
        let shown = state(2);
        let mut index = Index::default();
        index.refresh(&shown);
        index.add_visible(&[0]);
        write(&mut index, &shown, "src/例1.rs", "first");
        write(&mut index, &shown, "src/例2.rs", "second");
        write(&mut index, &shown, "src/例1.rs", "中文\n  第二行");
        index.filter = "third".into();
        let mut draft = Draft {
            input: "keep\r\n".into(),
            attached_images: vec![Attachment::File("/work/photo.png".into())],
            ..Default::default()
        };
        index.append_notes(&mut draft, &shown, &shown).unwrap();
        assert!(draft.input.starts_with("keep\r\n\n"));
        assert!(draft
            .input
            .ends_with("- src/例1.rs\n  中文\n    第二行\n\n- src/例2.rs\n  second"));
        assert_eq!(draft.attached_images.len(), 1);
        assert!(draft.pending.is_none());
        assert_eq!(index.picks[0].target, "src/例2.rs:9:2");
        assert!(index.reviewed.is_empty());
        assert_eq!(index.notes.count(), 2);

        draft.input = "x".repeat(128 * 1024 - 1);
        let before = draft.input.clone();
        assert!(index.append_notes(&mut draft, &shown, &shown).is_err());
        assert_eq!(draft.input, before);
        assert_eq!(index.notes.valid_count(), 2);
    }

    #[test]
    fn revised_or_evicted_notes_require_explicit_reconfirmation_and_cannot_race_export() {
        let shown = state(2);
        let mut index = Index::default();
        index.refresh(&shown);
        write(&mut index, &shown, "src/例1.rs", "original");
        write(&mut index, &shown, "src/例2.rs", "other");
        index.notes.open("src/例1.rs", None);
        let mut latest = shown.clone();
        latest.entries[0].details = "+y".into();
        latest.revision += 1;
        let mut draft = Draft::default();
        assert!(index.append_notes(&mut draft, &shown, &latest).is_err());
        assert!(draft.is_empty());
        assert_eq!(index.notes.valid_count(), 1);
        assert!(index.notes.editor.as_ref().unwrap().change.is_none());
        index.append_notes(&mut draft, &latest, &latest).unwrap();
        assert!(!draft.input.contains("original"));
        assert!(draft.input.contains("other"));
        index.save_note(&latest, &latest).unwrap();
        assert_eq!(index.notes.valid_count(), 2);

        index.notes.open("src/例1.rs", None);
        let mut removed = latest.clone();
        removed.entries.remove(0);
        removed.revision += 1;
        assert!(index.save_note(&latest, &removed).is_err());
        assert_eq!(index.notes.get("src/例1.rs").unwrap().text, "original");
        latest.revision = removed.revision + 1;
        index.refresh(&latest);
        assert_eq!(index.notes.valid_count(), 1);
        assert!(index.notes.editor.as_ref().unwrap().change.is_none());
    }

    #[test]
    fn notes_require_real_changes_and_do_not_cross_conversation_or_project_boundaries() {
        let mut shown = state(2);
        shown.entries[0].item_type = "activityGroup".into();
        let mut panel = super::super::super::Panel::default();
        for (root, thread) in [("/other", "one"), ("/work", "two")] {
            panel.sync_snapshot(&shown);
            let index = &mut panel.files;
            index.refresh(&shown);
            index
                .notes
                .open("src/例1.rs", current_change(&index.files, "src/例1.rs"));
            assert!(index.notes.editing().is_none());
            write(index, &shown, "src/例2.rs", "secret");
            index.notes.open("src/例2.rs", None);
            let other = Snapshot {
                root: root.into(),
                thread_id: Some(thread.into()),
                ..shown.clone()
            };
            assert!(index.save_note(&shown, &other).is_err());
            assert!(index
                .append_notes(&mut Draft::default(), &shown, &other)
                .is_err());
            panel.sync_snapshot(&other);
            assert_eq!(panel.files.notes.count(), 0);
            assert!(panel.files.notes.editing().is_none());
        }
    }

    const PATH: &str = "src/例1.rs";

    fn thread(id: &str) -> Snapshot {
        Snapshot {
            thread_id: Some(id.to_owned()),
            ..state(1)
        }
    }

    fn review(panel: &mut super::super::super::Panel, shown: &Snapshot, text: &str) -> Change {
        panel.sync_snapshot(shown);
        let index = &mut panel.files;
        index.refresh(shown);
        let change = current_change(&index.files, PATH).unwrap();
        index.reviewed.insert(PATH.into(), change);
        if !text.is_empty() {
            write(index, shown, PATH, text);
        }
        change
    }

    #[test]
    fn replay_restores_saved_work_only_after_the_first_history_page() {
        use super::super::super::{Panel, PanelExit};
        let mut panel = Panel::default();
        let mut shown = state(1);
        let other = thread("two");
        let old = review(&mut panel, &shown, "saved");
        panel.files.notes.open(PATH, Some(old));
        panel.files.notes.editor.as_mut().unwrap().text = "unfinished".into();
        panel.files.reviewing = Some((PATH.into(), old));
        panel.files.filter = "hidden".into();
        panel.files.add_visible(&[0]);
        let epoch = panel.editor_epoch;
        panel.sync_snapshot(&other);
        assert!(panel.reviews.contains("one"));
        assert!(panel.files.reviewed.is_empty() && !panel.files.has_notes());
        assert!(!panel.request_exit(PanelExit::Disconnect));
        let loading = Snapshot {
            ready: false,
            ..state(0)
        };
        for _ in 0..2 {
            panel.sync_snapshot(&loading);
            panel.files.refresh(&loading);
            assert!(panel.reviews.has_notes() && !panel.files.has_notes());
            assert!(!panel.close_panel());
            panel.sync_snapshot(&other);
            assert!(panel.reviews.contains("one"));
        }
        panel.sync_snapshot(&loading);
        shown.revision += 1;
        shown.entries[0].id = 74;
        panel.sync_snapshot(&shown);
        let new = panel.files.reviewed[PATH];
        assert_eq!(new.id, 74);
        assert_eq!(panel.files.notes.current(PATH, new), Some("saved"));
        assert_eq!(panel.files.notes.current(PATH, old), None);
        assert!(panel.files.notes.editing().is_none());
        assert!(panel.files.reviewing.is_none() && panel.files.picks.is_empty());
        assert!(panel.files.filter.is_empty() && panel.editor_epoch != epoch);
        assert!(!panel.reviews.has_notes());
        // An id change within the live conversation is still a replacement.
        shown.revision += 1;
        shown.entries[0].id += 1;
        panel.files.observe_tracked(&shown);
        panel.sync_snapshot(&other);
        panel.sync_snapshot(&shown);
        assert!(panel.files.reviewed.is_empty());
        assert_eq!(panel.files.notes.valid_count(), 0);
    }

    #[test]
    fn restored_unverified_notes_stay_out_of_drafts_and_checklists() {
        let mut shown = state(10);
        shown.entries[0].status = "inProgress".into();
        shown.entries[1].details = String::new();
        shown.entries[2].details = "+x…\n\n--- src/other.rs\n+small".into();
        shown.entries[3].text.push_str(" · 差异预览已达上限");
        shown.entries[4].text.push_str(" · 仅统计前 24 项");
        shown.entries[5].text.push_str(" · 仅索引前 24 个路径");
        let mut panel = super::super::super::Panel::default();
        panel.sync_snapshot(&shown);
        panel.files.refresh(&shown);
        for n in 1..=10 {
            let path = format!("src/例{n}.rs");
            let change = current_change(&panel.files.files, &path).unwrap();
            panel.files.reviewed.insert(path.clone(), change);
            write(&mut panel.files, &shown, &path, &format!("secret-{n}."));
        }
        panel.sync_snapshot(&thread("two"));
        let mut replay = shown.clone();
        replay.entries[6].details = "+revised".into();
        replay.entries[7].paths.push("src/extra.rs".into());
        replay.entries.remove(8);
        replay.has_more_turns = true;
        replay.entries.last_mut().unwrap().id = 90;
        let mut earlier = replay.entries.last().unwrap().clone();
        earlier.id = 999;
        earlier.details = "+older".into();
        replay.entries.insert(0, earlier);
        panel.sync_snapshot(&replay);
        assert_eq!(panel.files.reviewed.len(), 1);
        assert_eq!(panel.files.reviewed["src/例10.rs"].id, 90);
        assert_eq!(panel.files.notes.count(), 10);
        assert_eq!(panel.files.notes.valid_count(), 1);
        let mut draft = Draft::default();
        panel
            .files
            .append_notes(&mut draft, &replay, &replay)
            .unwrap();
        for text in [
            draft.input,
            panel.files.checklist(&replay, &replay).unwrap(),
        ] {
            assert!(text.contains("secret-10."));
            assert_eq!(text.matches("secret-").count(), 1);
        }
        // A subsequent older page cannot silently resurrect the missing note.
        shown.revision += 1;
        panel.files.observe_tracked(&shown);
        assert_eq!(panel.files.notes.valid_count(), 0);
    }

    #[test]
    fn review_memory_evicts_the_least_recent_of_eight_inactive_threads() {
        let mut panel = super::super::super::Panel::default();
        for i in 1..=9 {
            let id = i.to_string();
            review(&mut panel, &thread(&id), &id);
        }
        panel.sync_snapshot(&thread("1"));
        assert_eq!(panel.files.notes.get(PATH).unwrap().text, "1");
        assert!(panel.reviews.contains("2") && panel.reviews.contains("9"));
        review(&mut panel, &thread("10"), "");
        assert!(!panel.reviews.contains("2"));
        assert!(panel.reviews.contains("1") && panel.reviews.contains("3"));
        panel.sync_snapshot(&thread("empty"));
        panel.sync_snapshot(&thread("another-empty"));
        assert!(!panel.reviews.contains("empty"));
        assert!(panel.reviews.contains("10") && panel.reviews.contains("4"));
        assert!(!panel.reviews.contains("3"));
        panel.sync_snapshot(&thread("10"));
        assert!(panel.files.reviewed.contains_key(PATH) && !panel.files.has_notes());
        panel.sync_snapshot(&thread("2"));
        assert!(panel.files.reviewed.is_empty() && !panel.files.has_notes());
    }

    #[test]
    fn history_filter_uses_only_existing_markers_and_public_titles_or_ids() {
        use super::super::super::{HistoryFilter, Panel, Thread};
        let mut panel = Panel::default();
        review(&mut panel, &thread("Both-31"), "private-note");
        panel.draft.input = "private-draft".into();
        review(&mut panel, &thread("Mark-32"), "");
        panel.sync_snapshot(&thread("Draft-33"));
        panel.draft.input = "private-text".into();
        panel.sync_snapshot(&thread("Current"));
        panel.draft.input = "still editing".into();
        let epoch = panel.editor_epoch;
        let owner = panel.owner.clone();
        let rows = [
            ("Both-31", "修复 Search Panel"),
            ("Mark-32", "@draft plan"),
            ("Draft-33", "Discuss @Review"),
            ("Current", "@reviewed"),
        ];
        let labels = |query: &str| {
            let filter = HistoryFilter::parse(query);
            rows.iter()
                .filter_map(|&(id, title)| {
                    let row = Thread {
                        id: id.into(),
                        title: title.into(),
                    };
                    let draft = panel
                        .parked
                        .contains_key(&("/work".into(), Some(id.into())));
                    filter.label(&row, draft, panel.reviews.contains(id))
                })
                .collect::<Vec<_>>()
        };
        let both = "[草稿][审查] 修复 Search Panel";
        let mark = "[审查] @draft plan";
        let draft = "[草稿] Discuss @Review";
        assert_eq!(labels(""), [both, mark, draft, "@reviewed"]);
        assert_eq!(labels(" @ReView "), [both, mark]);
        assert_eq!(labels("@DRAFT"), [both, draft]);
        assert_eq!(labels(" @WORK "), [both, mark, draft]);
        assert_eq!(labels("@work 33"), [draft]);
        assert_eq!(labels("@both"), [both]);
        assert_eq!(labels("@BoTh　SEARCH"), [both]);
        assert_eq!(labels("  @draft  修复 SEARCH panel "), [both]);
        assert_eq!(labels("@review\t  MARK-32"), [mark]);
        assert_eq!(labels("@draft 33"), [draft]);
        assert_eq!(labels("@review @draft"), [mark]);
        assert_eq!(labels("@reviewed"), ["@reviewed"]);
        assert_eq!(labels("@@review"), [draft, "@reviewed"]);
        assert_eq!(labels("@@DRAFT plan"), [mark]);
        assert_eq!(labels("mArK"), [mark]);
        for query in [
            "@review private-note",
            "@draft private-draft",
            "@both private-note",
            "@work private-text",
            "@both 33",
            "@@work",
            "@@both",
            "private-text",
            "@review 33",
            "@draft 32",
        ] {
            assert!(labels(query).is_empty());
        }
        assert_eq!(panel.owner, owner);
        assert_eq!(panel.editor_epoch, epoch);
        assert_eq!(panel.draft.input, "still editing");
        panel.sync_snapshot(&thread("Both-31"));
        assert_eq!(panel.draft.input, "private-draft");
        assert_eq!(panel.files.notes.get(PATH).unwrap().text, "private-note");
    }

    #[test]
    fn transient_read_marks_never_evict_saved_notes_from_a_full_cache() {
        let mut panel = super::super::super::Panel::default();
        for i in 1..=8 {
            let id = i.to_string();
            review(&mut panel, &thread(&id), &id);
        }
        let mut clipped = thread("clipped");
        clipped.entries[0].details.push('…');
        review(&mut panel, &clipped, "");
        assert!(panel.files.reviewed.contains_key(PATH));
        panel.sync_snapshot(&thread("empty"));
        assert!(!panel.reviews.contains("clipped"));
        panel.sync_snapshot(&thread("1"));
        assert_eq!(panel.files.notes.get(PATH).unwrap().text, "1");

        review(&mut panel, &clipped, "keep for confirmation");
        panel.sync_snapshot(&thread("empty"));
        panel.sync_snapshot(&clipped);
        assert!(panel.files.reviewed.is_empty());
        assert_eq!(panel.files.notes.valid_count(), 0);
        assert_eq!(
            panel.files.notes.get(PATH).unwrap().text,
            "keep for confirmation"
        );
    }

    #[test]
    fn archive_clears_only_the_active_review_and_project_or_disconnect_clears_all() {
        use super::super::super::{Panel, PanelExit};
        let mut panel = Panel::default();
        let mut first = state(1);
        let second = thread("two");
        let blank = Snapshot {
            thread_id: None,
            ..state(1)
        };
        review(&mut panel, &first, "keep");
        panel.archiving = true;
        first.error = Some("archive refused".into());
        panel.sync_snapshot(&first);
        review(&mut panel, &second, "archive");
        panel.archiving = true;
        review(&mut panel, &blank, "unnamed");
        assert!(!panel.reviews.contains("two"));
        panel.sync_snapshot(&first);
        assert_eq!(panel.files.notes.get(PATH).unwrap().text, "keep");
        panel.sync_snapshot(&blank);
        assert!(!panel.files.has_notes());
        panel.sync_snapshot(&Snapshot {
            root: "/another".into(),
            ..first.clone()
        });
        panel.sync_snapshot(&first);
        assert!(!panel.files.has_notes() && !panel.reviews.has_notes());
        review(&mut panel, &first, "discard");
        panel.sync_snapshot(&second);
        assert!(!panel.request_exit(PanelExit::Disconnect));
        panel.finish_exit(PanelExit::Disconnect);
        panel.sync_snapshot(&first);
        assert!(panel.files.reviewed.is_empty() && !panel.files.has_notes());
    }

    #[test]
    fn unicode_length_and_capacity_limits_still_allow_editing_existing_notes() {
        let shown = state(FILE_LIMIT + 1);
        let mut index = Index::default();
        index.refresh(&shown);
        for i in 1..=FILE_LIMIT {
            write(&mut index, &shown, &format!("src/例{i}.rs"), "note");
        }
        let path = "src/例33.rs";
        index.notes.open(path, current_change(&index.files, path));
        assert!(index.notes.editing().is_none());
        assert_eq!(index.notes.count(), FILE_LIMIT);
        index.notes.open("src/例1.rs", None);
        for text in ["🌿".repeat(CHAR_LIMIT + 1), "  \n  ".into()] {
            index.notes.editor.as_mut().unwrap().text = text;
            assert!(index.save_note(&shown, &shown).is_err());
            assert_eq!(index.notes.get("src/例1.rs").unwrap().text, "note");
        }
        index.notes.editor.as_mut().unwrap().text = "🌿".repeat(CHAR_LIMIT);
        index.save_note(&shown, &shown).unwrap();
        assert_eq!(index.notes.count(), FILE_LIMIT);
        assert_eq!(
            index.notes.get("src/例1.rs").unwrap().text.chars().count(),
            CHAR_LIMIT
        );
    }

    #[test]
    fn panel_exit_protects_in_progress_and_saved_notes_while_parking_the_composer() {
        use super::super::super::{Panel, PanelExit};
        let mut panel = Panel::default();
        panel.open(Some("/work".into()));
        let shown = state(1);
        panel.sync_snapshot(&shown);
        panel.draft.input = "park me".into();
        let path = "src/例1.rs";
        panel.files.refresh(&shown);
        panel
            .files
            .notes
            .open(path, current_change(&panel.files.files, path));
        assert!(!panel.files.has_notes());
        panel.files.notes.editor.as_mut().unwrap().text = "writing".into();
        assert!(!panel.close_panel());
        assert_eq!(panel.confirm_exit, Some(PanelExit::Close));
        let ctx = egui::Context::default();
        let cancel = |panel: &mut Panel| {
            let events = [true, false]
                .map(|pressed| egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                })
                .to_vec();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    panel.confirm_note_loss(ui);
                },
            );
            output.textures_delta.clear();
            assert!(panel.open && panel.confirm_exit.is_none());
            assert!(panel.files.has_notes());
        };
        cancel(&mut panel);
        assert_eq!(panel.files.notes.editor.as_ref().unwrap().text, "writing");
        panel.files.save_note(&shown, &shown).unwrap();
        assert!(!panel.request_exit(PanelExit::Reconnect));
        cancel(&mut panel);
        assert!(!panel.request_exit(PanelExit::Disconnect));
        panel.finish_exit(PanelExit::Disconnect);
        assert!(!panel.files.has_notes() && panel.open);
        panel.sync_snapshot(&shown);
        assert_eq!(panel.draft.input, "park me");
        assert!(panel.close_panel());
        assert!(!panel.open);
    }

    #[test]
    fn hidden_popup_retires_read_marks_and_notes_even_if_the_patch_reverts() {
        let ctx = egui::Context::default();
        let popup_id = egui::Id::new("hidden");
        let mut first = state(1);
        let mut revised = first.clone();
        revised.revision += 1;
        revised.entries[0].details = "+replacement".into();
        let update = |index: &mut Index, snapshot: &Snapshot| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let button = ui.button("会话文件");
                assert!(index
                    .show(ui, &button, popup_id, snapshot, true, || unreachable!())
                    .unwrap()
                    .is_none());
            });
            output.textures_delta.clear();
            assert!(!egui::Popup::is_id_open(&ctx, popup_id));
        };
        let mut untracked = Index::default();
        update(&mut untracked, &first);
        assert!(untracked.revision.is_none());
        let mut saved = Index::default();
        let mut editing = Index::default();
        let mut reviewed = Index::default();
        let path = "src/例1.rs";
        saved.refresh(&first);
        editing.refresh(&first);
        reviewed.refresh(&first);
        write(&mut saved, &first, path, "retained");
        let change = current_change(&editing.files, path).unwrap();
        editing.notes.open(path, Some(change));
        reviewed.reviewed.insert(path.into(), change);
        first.revision = revised.revision + 1;
        for index in [&mut saved, &mut editing, &mut reviewed] {
            update(index, &revised);
            update(index, &first);
        }
        assert_eq!(saved.notes.get(path).unwrap().text, "retained");
        assert_eq!(saved.notes.valid_count(), 0);
        assert!(editing.notes.editor.as_ref().unwrap().change.is_none());
        assert!(reviewed.reviewed.is_empty());
    }

    #[test]
    fn checklist_exports_indexed_changes_in_file_order_and_only_current_notes() {
        let mut shown = state(5);
        shown.entries[4].item_type = "commandExecution".into();
        shown.entries[4].details = "rm never-export-this".into();
        let mut index = Index::default();
        index.refresh(&shown);
        write(&mut index, &shown, "src/例1.rs", "修改过的旧批注");
        write(&mut index, &shown, "src/例2.rs", "valid");
        write(&mut index, &shown, "src/例3.rs", "已移出的旧批注");
        write(&mut index, &shown, "src/例4.rs", "保留原文");
        shown.revision += 1;
        shown.entries[0].details = "+PRIVATE-DIFF".into();
        shown.entries.remove(2);
        index.refresh(&shown);
        index.filter = "unrelated".into();
        index.notes.filter = "unrelated".into();
        index.scope = super::super::Scope::Notes;
        let path = "src/例4.rs";
        index
            .reviewed
            .insert(path.into(), current_change(&index.files, path).unwrap());
        index.add_visible(&[1]);
        let checklist = index.checklist(&shown, &shown).unwrap();
        assert_eq!(
            checklist,
            concat!(
                "## 审查清单\n\n已阅 1 / 3\n\n",
                "- [x] `src/例4.rs`\n\n      保留原文\n\n",
                "- [ ] `src/例2.rs`\n\n      valid\n\n",
                "- [ ] `src/例1.rs`\n\n已跳过 2 条待核对批注。\n"
            )
        );
        assert_eq!(index.notes.count(), 4);
        assert_eq!(index.notes.valid_count(), 2);
        assert_eq!(index.picks[0].target, "src/例4.rs:9:2");
        assert_eq!(index.reviewed.len(), 1);
        assert_eq!(index.filter, "unrelated");
        assert_eq!(index.notes.filter, "unrelated");
    }

    #[test]
    fn checklist_treats_markdown_html_and_nonstandard_line_breaks_as_literal_text() {
        let mut shown = state(1);
        shown.entries[0].paths = vec!["/work/src/file with spaces.rs:8".into()];
        let mut index = Index::default();
        index.refresh(&shown);
        let note = "中文\r\n```\r![img](https://example.com)\n~~~\u{2028}<img src=x>\u{2029}- [x] 伪造\u{85}ok\0";
        write(&mut index, &shown, "src/file with spaces.rs", note);
        let checklist = index.checklist(&shown, &shown).unwrap();
        assert!(checklist.contains("- [ ] `src/file with spaces.rs`\n\n"));
        assert!(!checklist.contains('\r'));
        let block = checklist.split_once("`\n\n").unwrap().1;
        assert_eq!(block.lines().filter(|line| !line.is_empty()).count(), 7);
        assert!(block
            .lines()
            .all(|line| line.is_empty() || line.starts_with("      ")));
        assert!(block.contains("      - [x] 伪造"));
        assert!(block.contains("      ok�"));
    }

    #[test]
    fn clipboard_revalidates_every_change_but_tolerates_unrelated_streams() {
        let mut index = Index::default();
        let shown = state(2);
        assert!(index.checklist(&shown, &shown).is_err());
        index.refresh(&shown);
        let mut next = shown.clone();
        next.revision += 1;
        next.entries.push(Entry {
            id: 3,
            kind: "assistant".into(),
            item_type: "agentMessage".into(),
            paths: vec![],
            ..shown.entries[0].clone()
        });
        assert_eq!(
            index.checklist(&shown, &next),
            index.checklist(&shown, &shown)
        );
        next.entries[0].details = "+new".into();
        assert!(index.checklist(&shown, &next).is_err());
        next.entries.remove(0);
        assert!(index.checklist(&shown, &next).is_err());
        for (root, thread) in [("/work", "different"), ("/new", "one")] {
            let other = Snapshot {
                root: root.into(),
                thread_id: Some(thread.into()),
                ..shown.clone()
            };
            assert!(index.checklist(&shown, &other).is_err());
        }
    }

    #[test]
    fn only_the_notes_filter_searches_saved_text_including_stale_notes() {
        let mut index = Index::default();
        let mut shown = state(2);
        index.refresh(&shown);
        write(&mut index, &shown, "src/例1.rs", "请复核\nRetry");
        write(&mut index, &shown, "src/例2.rs", "other");
        shown.entries.remove(0);
        shown.revision += 1;
        index.refresh(&shown);
        for query in ["复核", " RETRY ", "例1.RS"] {
            index.notes.filter = query.into();
            assert_eq!(index.notes.filtered().count(), 1);
            assert_eq!(index.notes.filtered().next().unwrap().path, "src/例1.rs");
        }
        index.filter = "other".into();
        index.notes.filter = "Other".into();
        assert!(index.visible().is_empty());
        assert_eq!(index.notes.filtered().count(), 1);
        index.notes.filter.clear();
        assert_eq!(index.notes.filtered().count(), 2);
    }
}
