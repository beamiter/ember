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
struct Reference {
    target: String,
    path: String,
    id: u64,
    change: bool,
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
        self.files.clear();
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
                    // Keep the latest mention as the jump destination, but
                    // retain the latest supplied coordinates for preview.
                    if file.target == file.path && target != path {
                        file.target = target;
                    }
                } else if self.files.len() < CAPACITY {
                    positions.insert(path.to_owned(), self.files.len());
                    self.files.push(Reference {
                        path: path.to_owned(),
                        target,
                        id: entry.id,
                        change,
                    });
                } else {
                    self.truncated = true;
                }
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
                    for file in &self.files {
                        if !query.is_empty() && !file.path.to_lowercase().contains(&query) {
                            continue;
                        }
                        count += 1;
                        ui.push_id((file.id, &file.target), |ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(&file.target).monospace())
                                    .truncate(),
                            )
                            .on_hover_text(&file.target);
                            ui.horizontal_wrapped(|ui| {
                                if ui.small_button("预览").clicked() {
                                    selected = Some((file, Action::Preview(file.target.clone())));
                                }
                                if ui
                                    .add_enabled(editable, egui::Button::new("插入路径").small())
                                    .on_hover_text("仅追加相对路径文字，不附加或发送文件")
                                    .clicked()
                                {
                                    selected = Some((file, Action::Insert(file.path.clone())));
                                }
                                if ui
                                    .small_button("定位原文")
                                    .on_hover_text("跳到最近提及此路径的消息")
                                    .clicked()
                                {
                                    selected = Some((file, Action::Locate(file.id)));
                                }
                                if file.change {
                                    ui.weak("变更记录").on_hover_text(
                                        "Codex 的文件变更操作提及此路径，未核实磁盘状态",
                                    );
                                }
                            });
                            ui.separator();
                        });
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
        let Some((file, action)) = selected else {
            return Ok(None);
        };
        let latest = latest();
        let changed = "对话或文件引用已变化，请重新选择。";
        if state.root != latest.root || state.thread_id != latest.thread_id {
            return Err(changed.into());
        }
        if state.revision != latest.revision {
            let mut fresh = Self::default();
            fresh.refresh(&latest);
            if !fresh.files.contains(file) {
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
        assert_eq!(first.target, "src/demo.rs:7:2");
        assert_eq!(first.id, 2);
        assert!(first.change);
        assert!(!index.files[1].change);
        state.entries[2].text = "[Demo](src/demo.rs)".into();
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.files[0].target, "src/demo.rs:10");
        assert_eq!(index.files[0].id, 2);
        state.entries[2].text = "[Doc](docs/说明.md)".into();
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.files[0].path, "docs/说明.md");
        assert_eq!(index.files[2].id, 98);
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
        assert_eq!(index.files.first().unwrap().id, 140);
    }
}
