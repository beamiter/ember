//! Native local-project Codex app-server workspace.
use eframe::egui;
use jterm_core::codex_ide::Client;
use std::path::PathBuf;

#[derive(Debug, Default)]
pub(crate) struct Panel {
    pub(crate) open: bool,
    root: String,
    input: String,
    client: Option<Client>,
    error: Option<String>,
}
impl Panel {
    pub(crate) fn open(&mut self, root: Option<String>) {
        if self.root.is_empty() {
            self.root = root.unwrap_or_default();
        }
        self.open = true;
    }
    fn close(&mut self) {
        self.client = None;
        self.open = false;
    }
    fn accept(&mut self, result: Result<(), String>) {
        self.error = result.err();
    }
    pub(crate) fn show(&mut self, ui: &mut egui::Ui) -> Option<(String, String, PathBuf)> {
        let mut close = false;
        ui.horizontal(|ui| {
            ui.heading("Codex IDE");
            ui.label("本地项目");
            close = ui.button("关闭并返回终端").clicked();
        });
        if close {
            self.close();
            return None;
        }
        if self.client.is_none() {
            ui.label("启动后，Codex 可在所选本机项目中修改文件（workspace-write）；需要批准的操作将先询问（on-request）。");
        }
        ui.horizontal(|ui| {
            ui.label("项目目录");
            ui.add_enabled(
                self.client.is_none(),
                egui::TextEdit::singleline(&mut self.root)
                    .desired_width(360.0)
                    .hint_text("/绝对路径/项目"),
            );
            if self.client.is_none() {
                if ui.button("启动 Codex").clicked() {
                    match Client::launch(std::path::Path::new(&self.root)) {
                        Ok(client) => {
                            self.client = Some(client);
                            self.error = None;
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
            } else if ui.button("断开").clicked() {
                self.client = None;
            }
        });
        let Some(client) = self.client.as_ref() else {
            ui.label("选择本地项目目录并启动 Codex。项目会话使用独立 app-server。");
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            return None;
        };
        let state = client.snapshot();
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));
        let mut request = None;
        ui.horizontal(|ui| {
            ui.label(&state.status);
            if ui
                .add_enabled(state.ready && !state.running, egui::Button::new("新对话"))
                .clicked()
            {
                request = Some(client.new_thread());
            }
            if ui
                .add_enabled(state.running, egui::Button::new("中断"))
                .clicked()
            {
                request = Some(client.interrupt());
            }
        });
        if let Some(error) = state.error.as_ref().or(self.error.as_ref()) {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.add_enabled_ui(state.ready && !state.running, |ui| {
            let selected = state
                .threads
                .iter()
                .find(|thread| state.thread_id.as_deref() == Some(thread.id.as_str()))
                .map_or("最近对话", |thread| thread.title.as_str());
            egui::ComboBox::from_id_salt("codex-native-thread-list")
                .selected_text(selected)
                .width(280.0)
                .show_ui(ui, |ui| {
                    for thread in state.threads.iter().take(24) {
                        if ui
                            .selectable_label(
                                state.thread_id.as_deref() == Some(thread.id.as_str()),
                                &thread.title,
                            )
                            .on_hover_text(&thread.id)
                            .clicked()
                        {
                            request = Some(client.resume(&thread.id));
                        }
                    }
                });
        });
        ui.separator();
        let mut preview = None;
        let body_height = (ui.available_height()
            - if state.approval.is_some() {
                270.0
            } else {
                150.0
            })
        .max(80.0);
        egui::ScrollArea::vertical()
            .id_salt("codex-native-messages")
            .max_height(body_height)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for entry in &state.entries {
                    ui.push_id(entry.id, |ui| {
                        if entry.kind == "activity" {
                            egui::CollapsingHeader::new(&entry.text)
                                .id_salt(entry.id)
                                .default_open(false)
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(&entry.details).selectable(true).wrap(),
                                    );
                                    file_buttons(ui, &entry.paths, &entry.details, &mut preview);
                                });
                        } else {
                            if entry.kind == "user" {
                                ui.strong("你");
                            }
                            ui.add(egui::Label::new(&entry.text).selectable(true).wrap());
                            file_buttons(ui, &entry.paths, &entry.text, &mut preview);
                            ui.add_space(10.0);
                        }
                    });
                }
            });
        if let Some(approval) = &state.approval {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.strong(format!("需要批准 · {}", approval.kind));
                egui::ScrollArea::vertical()
                    .id_salt(("codex-native-approval", approval.token))
                    .max_height(110.0)
                    .show(ui, |ui| {
                        ui.add(egui::Label::new(&approval.text).wrap().selectable(true));
                    });
                ui.horizontal(|ui| {
                    if ui.button("仅允许这一次").clicked() {
                        request = Some(client.decide(approval.token, true));
                    }
                    if ui.button("拒绝").clicked() {
                        request = Some(client.decide(approval.token, false));
                    }
                });
            });
        }
        ui.separator();
        ui.add(
            egui::TextEdit::multiline(&mut self.input)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("向 Codex 发送任务，支持中文和多行。点击发送。"),
        );
        if ui
            .add_enabled(
                state.ready
                    && !state.running
                    && state.approval.is_none()
                    && !self.input.trim().is_empty(),
                egui::Button::new("发送"),
            )
            .clicked()
        {
            let result = client.send(&self.input);
            if result.is_ok() {
                self.input.clear();
            }
            request = Some(result);
        }
        let root = PathBuf::from(&state.root);
        let owner = format!("codex-ide:{}", state.root);
        if let Some(result) = request {
            self.accept(result);
        }
        preview.map(|target| (owner, target, root))
    }
}
fn file_buttons(ui: &mut egui::Ui, paths: &[String], text: &str, preview: &mut Option<String>) {
    let mut targets = std::collections::HashSet::new();
    for (target, label) in paths.iter().map(|p| (p.clone(), p.clone())).chain(
        crate::codex_conversation::links(text)
            .into_iter()
            .map(|link| (link.target, link.label)),
    ) {
        if targets.insert(target.clone()) && ui.link(format!("预览 · {label}")).clicked() {
            *preview = Some(target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opening_a_project_requires_an_explicit_launch_and_close_retains_the_draft() {
        let mut panel = Panel::default();
        panel.open(Some("/tmp/project".into()));
        assert!(panel.open);
        assert!(panel.client.is_none());
        assert_eq!(panel.root, "/tmp/project");
        panel.input = "中文任务\n保留第二行".into();
        panel.close();
        assert!(!panel.open);
        assert!(panel.client.is_none());
        panel.open(Some("/tmp/other".into()));
        assert_eq!(panel.root, "/tmp/project");
        assert_eq!(panel.input, "中文任务\n保留第二行");
    }
    #[test]
    fn failed_actions_remain_visible_until_a_successful_action() {
        let mut panel = Panel::default();
        panel.accept(Err("Codex unavailable".into()));
        assert_eq!(panel.error.as_deref(), Some("Codex unavailable"));
        panel.accept(Ok(()));
        assert!(panel.error.is_none());
    }
}
