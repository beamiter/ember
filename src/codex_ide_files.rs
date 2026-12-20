//! On-demand index of references already visible in a Codex conversation.
//! No path probing. Only a separate, explicitly confirmed preview reads a file.
use super::{confine_workspace_target, egui, Snapshot};
use crate::codex_conversation::{links, strip_line_col};
use std::collections::HashMap;
use std::path::Path;

const CAPACITY: usize = 128;

fn local_target(root: &Path, raw: &str) -> Option<String> {
    let path = strip_line_col(raw).0;
    if !root.is_absolute()
        || root.parent().is_none()
        || raw.len() > 2048
        || raw.trim() != raw
        || path.ends_with('/')
        || path.ends_with("/.")
        || raw.contains(['\\', '?', '#', '%', '$', '|', '<', '>', '`', '\u{fffd}'])
        || raw.starts_with("//")
        || Path::new(path).components().any(|part| {
            part.as_os_str()
                .to_str()
                .is_none_or(|name| name.trim() != name)
        })
    {
        return None;
    }
    let target = confine_workspace_target(root, raw)?;
    let candidate = crate::local_reference::parse_candidate(&target)?;
    let path = candidate
        .source_location
        .as_ref()
        .map_or(target.as_str(), |s| s.path.as_str());
    if path.contains(':') || path.starts_with(['-', '~']) || path.trim() != path {
        return None;
    }
    Some(target)
}

// Structured paths precede links found in prose or activity details. This is
// the same bounded selection used by the inline file chips.
pub(super) fn targets(root: &Path, paths: &[String], text: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut add = |raw: &str, structured| {
        if out.len() < 16 {
            if let Some(target) = local_target(root, raw) {
                if !out.iter().any(|(t, _)| t == &target) {
                    out.push((target, structured));
                }
            }
        }
    };
    for path in paths {
        add(path, true);
    }
    for link in links(text) {
        add(&link.target, false);
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
struct Mention {
    target: String,
    id: u64,
}

#[derive(Debug)]
struct Reference {
    path: String,
    mentions: Vec<Mention>,
    // None follows the latest mention. A manual choice, even the last one,
    // stays on the same message when the next snapshot arrives.
    selection: Option<usize>,
    change: bool,
}

impl Reference {
    fn position(&self) -> usize {
        self.selection.unwrap_or(self.mentions.len() - 1)
    }

    fn current(&self) -> &Mention {
        &self.mentions[self.position()]
    }

    fn matches_snapshot(&self, fresh: &Self) -> bool {
        self.path == fresh.path
            && self.change == fresh.change
            && if self.selection.is_some() {
                fresh.mentions.contains(self.current())
            } else {
                fresh.current() == self.current()
            }
    }

    fn navigation(&self, ui: &mut egui::Ui) -> Option<usize> {
        let total = self.mentions.len();
        if total < 2 {
            return self.selection;
        }
        let i = self.position();
        let mut selection = self.selection;
        let label = format!("{} / {total}", i + 1);
        let width = ui
            .painter()
            .layout_no_wrap(
                label.clone(),
                egui::TextStyle::Small.resolve(ui.style()),
                ui.visuals().text_color(),
            )
            .size()
            .x;
        // Keep the arrows and count together if the action row wraps.
        ui.allocate_ui_with_layout(
            egui::vec2(width + 64.0, ui.spacing().interact_size.y),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if ui
                    .add_enabled(i > 0, egui::Button::new("←").small())
                    .on_hover_text("上一处提及（较早的消息）")
                    .clicked()
                {
                    selection = i.checked_sub(1);
                }
                ui.small(label)
                    .on_hover_text("按消息时间排序，1 为最早的提及");
                if ui
                    .add_enabled(i + 1 < total, egui::Button::new("→").small())
                    .on_hover_text("下一处提及（较新的消息）")
                    .clicked()
                {
                    selection = Some(i + 1);
                }
            },
        );
        selection
    }
}

#[derive(Debug, Default)]
pub(super) struct Index {
    revision: Option<u64>,
    files: Vec<Reference>,
    truncated: bool,
    filter: String,
}

pub(super) enum Action {
    Preview(String),
    Insert(String),
    Locate(u64),
}

impl Index {
    fn refresh(&mut self, state: &Snapshot) {
        if self.revision == Some(state.revision) {
            return;
        }
        self.revision = Some(state.revision);
        let selected: HashMap<_, _> = self
            .files
            .drain(..)
            .filter_map(|file| file.selection.map(|i| (file.path, file.mentions[i].id)))
            .collect();
        self.truncated = false;
        let mut positions = HashMap::<String, usize>::new();
        let root = Path::new(&state.root);
        for entry in state.entries.iter().rev().filter(|e| e.id != 0) {
            let text = if entry.kind == "activity" {
                &entry.details
            } else {
                &entry.text
            };
            for (target, structured) in targets(root, &entry.paths, text).into_iter().rev() {
                let path = strip_line_col(&target).0;
                // A merged activityGroup does not preserve per-path provenance.
                let change = structured && entry.item_type == "fileChange";
                if let Some(&i) = positions.get(path) {
                    let file = &mut self.files[i];
                    file.change |= change;
                    // Multiple links and structured paths in one message share
                    // a destination. Prefer its last explicit line and column.
                    if let Some(last) = file.mentions.last_mut().filter(|m| m.id == entry.id) {
                        if last.target == file.path {
                            last.target = target;
                        }
                    } else {
                        file.mentions.push(Mention {
                            id: entry.id,
                            target,
                        });
                    }
                } else if self.files.len() < CAPACITY {
                    positions.insert(path.to_owned(), self.files.len());
                    self.files.push(Reference {
                        path: path.to_owned(),
                        mentions: vec![Mention {
                            id: entry.id,
                            target,
                        }],
                        selection: None,
                        change,
                    });
                } else {
                    self.truncated = true;
                }
            }
        }
        for file in &mut self.files {
            // History pages are prepended and can have larger IDs than newer turns.
            file.mentions.reverse();
            if let Some(id) = selected.get(&file.path) {
                file.selection = file.mentions.iter().position(|m| m.id == *id);
            }
        }
    }

    pub(super) fn show(
        &mut self,
        button: &egui::Response,
        popup_id: egui::Id,
        state: &Snapshot,
        editable: bool,
        latest: impl FnOnce() -> std::sync::Arc<Snapshot>,
    ) -> Result<Option<Action>, String> {
        let width = (button.ctx.content_rect().width() - 28.0).clamp(120.0, 440.0);
        let mut selected = None;
        egui::Popup::from_toggle_button_response(button)
            .id(popup_id)
            .width(width)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                self.refresh(state);
                ui.set_width(width);
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .desired_width(f32::INFINITY)
                        .char_limit(256)
                        .return_key(None)
                        .hint_text("筛选项目相对路径"),
                );
                if button.clicked() {
                    edit.request_focus();
                }
                let query = self.filter.trim().to_lowercase();
                let mut count = 0;
                let height = (ui.ctx().content_rect().height() * 0.45).min(300.0);
                let mut scroll = egui::ScrollArea::vertical().max_height(height);
                if edit.changed() {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                scroll.show(ui, |ui| {
                    for (index, file) in self.files.iter_mut().enumerate() {
                        if !query.is_empty() && !file.path.to_lowercase().contains(&query) {
                            continue;
                        }
                        count += 1;
                        let mention = file.current();
                        let mut selection = file.selection;
                        ui.push_id((mention.id, &mention.target), |ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(&mention.target).monospace())
                                    .truncate(),
                            )
                            .on_hover_text(&mention.target);
                            ui.horizontal_wrapped(|ui| {
                                if ui.small_button("预览").clicked() {
                                    selected =
                                        Some((index, Action::Preview(mention.target.clone())));
                                }
                                if ui
                                    .add_enabled(editable, egui::Button::new("插入路径").small())
                                    .on_hover_text("仅追加相对路径文字，不附加或发送文件")
                                    .clicked()
                                {
                                    selected = Some((index, Action::Insert(file.path.clone())));
                                }
                                if ui
                                    .small_button("定位原文")
                                    .on_hover_text("跳到当前选中的提及")
                                    .clicked()
                                {
                                    selected = Some((index, Action::Locate(mention.id)));
                                }
                                selection = file.navigation(ui);
                                if file.change {
                                    ui.weak("变更记录").on_hover_text(
                                        "Codex 的文件变更操作提及此路径，未核实磁盘状态",
                                    );
                                }
                            });
                            ui.separator();
                        });
                        file.selection = selection;
                    }
                    if count == 0 {
                        ui.weak(if self.files.is_empty() {
                            "已加载的消息中暂无可用的项目文件引用。"
                        } else {
                            "没有匹配的路径，请修改筛选条件。"
                        });
                    }
                });
                let limit = if self.truncated {
                    "最近 128 个路径"
                } else {
                    "仅来自已加载的消息"
                };
                ui.weak(format!("{count} / {} 个路径 · {limit}", self.files.len()));
                if selected.is_some() {
                    ui.close();
                }
            });
        let Some((index, action)) = selected else {
            return Ok(None);
        };
        let file = &self.files[index];
        let latest = latest();
        let changed = "对话或文件引用已变化，请重新选择。";
        if state.root != latest.root || state.thread_id != latest.thread_id {
            return Err(changed.into());
        }
        if state.revision != latest.revision {
            let mut fresh = Self::default();
            fresh.refresh(&latest);
            if !fresh.files.iter().any(|new| file.matches_snapshot(new)) {
                return Err(changed.into());
            }
        }
        Ok(Some(action))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jterm_core::codex_ide::Entry;

    fn reference(id: u64, raw: &str) -> Entry {
        Entry {
            id,
            item_type: "fileChange".into(),
            kind: "activity".into(),
            status: "failed".into(),
            text: String::new(),
            details: String::new(),
            paths: vec![raw.into()],
        }
    }

    #[test]
    fn index_uses_recent_message_order_and_normalizes_each_file_location() {
        let mut state = Snapshot {
            root: "/work".into(),
            entries: vec![
                reference(98, "/work/src/demo.rs:10"),
                Entry {
                    item_type: "activityGroup".into(),
                    ..reference(1, "other.rs")
                },
                Entry {
                    id: 2,
                    kind: "assistant".into(),
                    item_type: "agentMessage".into(),
                    text: "[Demo](./src/demo.rs:7:2) [outside](https://example.com/hidden.md)"
                        .into(),
                    paths: vec![],
                    ..reference(2, "")
                },
                reference(0, "pending.png"),
            ],
            ..Default::default()
        };
        let mut index = Index::default();
        index.refresh(&state);
        assert_eq!(index.files.len(), 2);
        let first = &index.files[0];
        assert_eq!(first.path, "src/demo.rs");
        assert_eq!(first.current().target, "src/demo.rs:7:2");
        assert_eq!(first.current().id, 2);
        assert!(first.change);
        assert!(!index.files[1].change);
        state.entries[2].text = "[Demo](src/demo.rs)".into();
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.files[0].current().target, "src/demo.rs");
        assert_eq!(index.files[0].current().id, 2);
        state.entries[2].text = "[Doc](docs/说明.md)".into();
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.files[0].path, "docs/说明.md");
        assert_eq!(index.files[2].current().id, 98);
    }

    #[test]
    fn mentions_use_message_order_and_keep_an_explicit_choice_until_evicted() {
        let mut state = Snapshot {
            root: "/work".into(),
            entries: vec![
                Entry {
                    details: "[a](src/demo.rs:2:1) [b](src/demo.rs:9:3)".into(),
                    ..reference(98, "/work/src/demo.rs")
                },
                reference(7, "./src/demo.rs"),
                reference(0, "src/demo.rs:50"),
            ],
            ..Default::default()
        };
        let mut index = Index::default();
        index.refresh(&state);
        let file = &index.files[0];
        assert_eq!(file.mentions.len(), 2);
        assert_eq!(file.mentions[0].target, "src/demo.rs:9:3");
        assert_eq!(file.current().target, "src/demo.rs");
        assert_eq!(file.current().id, 7);

        // Follow by default, then pin the middle mention while filtered out.
        state.entries.push(reference(9, "src/demo.rs:3"));
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.files[0].current().id, 9);
        index.files[0].selection = Some(1);
        index.filter = "other".into();
        state.entries.insert(0, reference(104, "src/demo.rs:1"));
        state.entries.push(reference(10, "src/demo.rs:6"));
        state.entries.push(reference(11, "other.rs"));
        state.revision += 1;
        index.refresh(&state);
        index.filter.clear();
        let file = &index.files[1];
        assert_eq!(file.position(), 2);
        assert_eq!(file.current().id, 7);
        assert_eq!(file.current().target, "src/demo.rs");
        state.entries.retain(|e| e.id != 7);
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.files[1].current().id, 10);
        assert_eq!(index.files[1].selection, None);
    }

    #[test]
    fn stale_click_requires_the_same_message_and_preview_location() {
        let mut state = Snapshot {
            root: "/work".into(),
            entries: vec![reference(4, "demo.rs:2"), reference(5, "demo.rs:3")],
            ..Default::default()
        };
        let mut visible = Index::default();
        visible.refresh(&state);
        let file = &mut visible.files[0];
        let mut fresh = Index::default();
        state.entries.push(reference(6, "demo.rs:4"));
        state.revision += 1;
        fresh.refresh(&state);
        assert!(!file.matches_snapshot(&fresh.files[0]));
        file.selection = Some(0);
        assert!(file.matches_snapshot(&fresh.files[0]));
        state.entries[0] = reference(4, "demo.rs:5");
        state.revision += 1;
        fresh.refresh(&state);
        assert!(!file.matches_snapshot(&fresh.files[0]));
    }

    #[test]
    fn narrow_popup_navigates_without_closing_and_routes_the_selected_message() {
        let state = Snapshot {
            root: "/work".into(),
            entries: vec![
                reference(41, "/work/src/demo.rs:18:4"),
                reference(2, "./src/demo.rs:6"),
            ],
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let id = egui::Id::new("files-test");
        let mut index = Index::default();
        let mut frame = |events| {
            let mut action = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(260.0, 480.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let button = ui.button("会话文件");
                    action = index
                        .show(&button, id, &state, true, || state.clone().into())
                        .unwrap();
                },
            );
            output.textures_delta.clear();
            (action, output)
        };
        let mut click = |label, count| {
            if !egui::Popup::is_id_open(&ctx, id) {
                egui::Popup::open_id(&ctx, id);
                frame(vec![]);
            }
            let (_, out) = frame(vec![]);
            let position = |name| {
                out.shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.text() == name => {
                            let center = t.pos + t.galley.size() * 0.5;
                            assert!(s.clip_rect.contains(center) && center.x <= 260.0);
                            Some(center)
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("missing {name}"))
            };
            position(count);
            let pos = position(label);
            let event = |pressed| {
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]
            };
            frame(event(true));
            frame(event(false)).0
        };
        assert!(click("→", "2 / 2").is_none());
        assert!(click("←", "2 / 2").is_none());
        assert!(egui::Popup::is_id_open(&ctx, id));
        assert!(click("←", "1 / 2").is_none());
        assert!(matches!(
            click("定位原文", "1 / 2"),
            Some(Action::Locate(41))
        ));
        assert!(
            matches!(click("预览", "1 / 2"), Some(Action::Preview(target)) if target == "src/demo.rs:18:4")
        );
        assert!(
            matches!(click("插入路径", "1 / 2"), Some(Action::Insert(path)) if path == "src/demo.rs")
        );
        assert!(click("→", "1 / 2").is_none());
        assert!(matches!(
            click("定位原文", "2 / 2"),
            Some(Action::Locate(2))
        ));
    }

    #[test]
    fn index_is_bounded_and_never_uses_unsafe_or_ambiguous_destinations() {
        let root = Path::new("/work");
        for raw in [
            "/other/file.rs",
            "../secret.rs",
            "dir/../secret.rs",
            ".git/config",
            "/work/.git/HEAD",
            "https://example.com/remote.rs",
            "src/%2e%2e/example.rs",
            "src/ file.rs",
            "src/.:2",
            "src/:2",
            "s\u{fffd}rc/file.rs",
            "file:///work/src/demo.rs",
            "//work/src/demo.rs",
            "./~/other.rs",
            "/work/~/other.rs",
            "bad\0name.rs",
            "x\rname.rs",
            "x\u{202e}name.rs",
            "x\u{200b}name.rs",
            "x\u{fff9}name.rs",
            "x\u{fffb}name.rs",
            "bad\\name.rs",
            " bad.rs",
            "bad.rs:0",
            "bad.rs:9999999999999",
            "bad.rs?",
            "src/a.rs:1:2:3",
        ] {
            assert!(local_target(root, raw).is_none(), "{raw:?}");
        }
        assert_eq!(
            local_target(root, "/work/docs/Read Me.md:4").as_deref(),
            Some("docs/Read Me.md:4")
        );
        let mut index = Index::default();
        let state = Snapshot {
            root: "/work".into(),
            entries: (1..=140)
                .map(|id| reference(id, &format!("src/{id}.rs")))
                .collect(),
            ..Default::default()
        };
        index.refresh(&state);
        assert_eq!(index.files.len(), CAPACITY);
        assert!(index.truncated);
        assert_eq!(index.files.first().unwrap().current().id, 140);
    }
}
