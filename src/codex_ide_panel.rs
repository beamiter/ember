//! Native local-project Codex app-server workspace.
use eframe::egui;
use jterm_core::codex_ide::{Approval, Client};
use std::path::{Component, Path, PathBuf};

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

    pub(crate) fn close_panel(&mut self) {
        self.close();
    }

    pub(crate) fn preview_owner(&self) -> Option<String> {
        if !self.open {
            return None;
        }
        self.client
            .as_ref()
            .map(|client| format!("codex-ide:{}", client.snapshot().root))
    }

    fn close(&mut self) {
        self.client = None;
        self.open = false;
    }

    fn accept(&mut self, result: Result<(), String>) {
        self.error = result.err();
    }

    fn launch(&mut self) {
        let trimmed = self.root.trim().to_owned();
        self.root = trimmed;
        match Client::launch(Path::new(&self.root)) {
            Ok(client) => {
                self.client = Some(client);
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui) -> Option<(String, String, PathBuf)> {
        let mut close = false;
        let mut reconnect = false;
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
        let mut trigger_launch = false;
        ui.horizontal(|ui| {
            ui.label("项目目录");
            let root_edit = ui.add_enabled(
                self.client.is_none(),
                egui::TextEdit::singleline(&mut self.root)
                    .desired_width(360.0)
                    .hint_text("/绝对路径/项目"),
            );
            if self.client.is_none() {
                if root_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    trigger_launch = true;
                }
                if ui.button("启动 Codex").clicked() {
                    trigger_launch = true;
                }
            } else if ui.button("断开").clicked() {
                self.client = None;
                self.error = None;
            }
        });
        if trigger_launch {
            self.launch();
        }
        let Some(client) = self.client.as_ref() else {
            ui.label("选择本地项目目录并启动 Codex。项目会话使用独立 app-server。");
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            return None;
        };
        let state = client.snapshot();
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(if state.running {
                80
            } else {
                250
            }));

        let mut request = None;
        let idle = state.ready && !state.running && state.approval.is_none();
        let disconnected = !state.ready && !state.running && state.error.is_some();

        ui.horizontal_wrapped(|ui| {
            ui.label(&state.status);
            if let Some(summary) = &state.token_summary {
                ui.weak(format!("· {summary}"));
            }
            if ui
                .add_enabled(idle, egui::Button::new("刷新"))
                .on_hover_text("刷新项目历史对话")
                .clicked()
            {
                request = Some(client.refresh_threads());
            }
            if ui.add_enabled(idle, egui::Button::new("新对话")).clicked() {
                request = Some(client.new_thread());
            }
            if ui
                .add_enabled(state.running, egui::Button::new("中断"))
                .on_hover_text("中断当前回合（Esc）")
                .clicked()
            {
                request = Some(client.interrupt());
            }
            if disconnected && ui.button("重连").clicked() {
                reconnect = true;
            }
            if state.has_more_turns
                && ui
                    .add_enabled(idle, egui::Button::new("加载更早记录"))
                    .clicked()
            {
                request = Some(client.load_older_turns());
            }
        });

        if state.running && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            request = Some(client.interrupt());
        }

        if let Some(error) = state.error.as_ref().or(self.error.as_ref()) {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if let Some(plan) = &state.active_plan {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.strong("当前计划");
                ui.add(egui::Label::new(plan).wrap().selectable(true));
            });
        }

        ui.add_enabled_ui(idle, |ui| {
            let selected = state
                .threads
                .iter()
                .find(|thread| state.thread_id.as_deref() == Some(thread.id.as_str()))
                .map_or("新对话 / 最近对话", |thread| thread.title.as_str());
            egui::ComboBox::from_id_salt("codex-native-thread-list")
                .selected_text(selected)
                .width(320.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(state.thread_id.is_none(), "新对话")
                        .clicked()
                    {
                        request = Some(client.new_thread());
                    }
                    for thread in &state.threads {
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
        let root_path = PathBuf::from(&state.root);
        let owner = format!("codex-ide:{}", state.root);
        let can_submit = idle && !self.input.trim().is_empty();

        // Bottom-up layout reserves exact space for composer & approval card, giving all
        // remaining vertical height to the scrollable conversation with zero clipping.
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            let mut trigger_send = false;
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(can_submit, egui::Button::new("发送"))
                    .clicked()
                {
                    trigger_send = true;
                }
                ui.weak("Ctrl+Enter 发送 · Esc 中断");
            });
            let editor = ui.add(
                egui::TextEdit::multiline(&mut self.input)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .hint_text("向 Codex 发送任务，支持中文和多行（Ctrl+Enter 发送）"),
            );
            if editor.has_focus()
                && can_submit
                && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Enter))
            {
                trigger_send = true;
            }
            if trigger_send {
                let result = client.send(&self.input);
                if result.is_ok() {
                    self.input.clear();
                }
                request = Some(result);
            }
            ui.separator();

            if let Some(approval) = &state.approval {
                egui::Frame::group(ui.style())
                    .stroke(egui::Stroke::new(
                        1.2,
                        egui::Color32::from_rgb(203, 155, 66),
                    ))
                    .show(ui, |ui| {
                        let pending = state.approvals_pending.max(1);
                        ui.horizontal(|ui| {
                            if ui
                                .button(
                                    egui::RichText::new("仅允许这一次")
                                        .strong()
                                        .color(egui::Color32::from_rgb(74, 222, 128)),
                                )
                                .clicked()
                            {
                                request = Some(client.decide(approval.token, true));
                            }
                            if ui
                                .button(
                                    egui::RichText::new("拒绝")
                                        .color(egui::Color32::from_rgb(248, 113, 113)),
                                )
                                .clicked()
                            {
                                request = Some(client.decide(approval.token, false));
                            }
                        });
                        egui::ScrollArea::vertical()
                            .id_salt(("codex-native-approval", approval.token))
                            .max_height(130.0)
                            .show(ui, |ui| {
                                render_diff_or_mono(ui, &format_approval(approval));
                            });
                        ui.strong(if pending > 1 {
                            format!("需要批准 · {} (1 / {pending})", approval.kind)
                        } else {
                            format!("需要批准 · {}", approval.kind)
                        });
                    });
            }

            let available = ui.available_rect_before_wrap();
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(available)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
                |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("codex-native-messages")
                        .auto_shrink([false, false])
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for entry in &state.entries {
                                ui.push_id(entry.id, |ui| {
                                    if entry.kind == "activity" {
                                        egui::CollapsingHeader::new(&entry.text)
                                            .id_salt(entry.id)
                                            .default_open(false)
                                            .show(ui, |ui| {
                                                render_diff_or_mono(ui, &entry.details);
                                                file_buttons(
                                                    ui,
                                                    &root_path,
                                                    &entry.paths,
                                                    &entry.details,
                                                    &mut preview,
                                                );
                                            });
                                    } else {
                                        ui.horizontal(|ui| {
                                            ui.strong(match entry.kind.as_str() {
                                                "user" => "你",
                                                "assistant" if entry.item_type == "plan" => {
                                                    "Codex · 计划"
                                                }
                                                "assistant" => "Codex",
                                                _ => "状态",
                                            });
                                            if entry.kind == "assistant"
                                                && ui.small_button("复制").clicked()
                                            {
                                                ui.ctx().copy_text(entry.text.clone());
                                            }
                                        });
                                        ui.add(
                                            egui::Label::new(&entry.text).selectable(true).wrap(),
                                        );
                                        file_buttons(
                                            ui,
                                            &root_path,
                                            &entry.paths,
                                            &entry.text,
                                            &mut preview,
                                        );
                                        ui.add_space(10.0);
                                    }
                                });
                            }
                        });
                },
            );
        });

        if let Some(result) = request {
            self.accept(result);
        }
        if reconnect {
            self.client = None;
            self.launch();
        }
        preview.map(|target| (owner, target, root_path))
    }
}

fn format_approval(approval: &Approval) -> String {
    let mut parts = Vec::new();
    if !approval.summary.is_empty() {
        parts.push(approval.summary.clone());
    }
    if !approval.cwd.is_empty() {
        parts.push(format!("目录：{}", approval.cwd));
    }
    if !approval.command.is_empty() {
        parts.push(format!("$ {}", approval.command));
    }
    if !approval.diff.is_empty() {
        parts.push(approval.diff.clone());
    }
    if parts.is_empty() {
        approval.text.clone()
    } else {
        parts.join("\n\n")
    }
}

fn render_diff_or_mono(ui: &mut egui::Ui, text: &str) {
    let looks_diff = text.lines().any(|l| {
        l.starts_with("--- ")
            || l.starts_with("@@")
            || (l.starts_with('+') && !l.starts_with("+++"))
    });
    if !looks_diff {
        ui.add(
            egui::Label::new(egui::RichText::new(text).monospace())
                .selectable(true)
                .wrap(),
        );
        return;
    }
    let mut job = egui::text::LayoutJob::default();
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let base_color = ui.visuals().text_color();
    for (idx, line) in text.lines().enumerate() {
        if idx > 0 {
            job.append(
                "\n",
                0.0,
                egui::TextFormat::simple(font_id.clone(), base_color),
            );
        }
        let color = if line.starts_with("+++ ") || line.starts_with("--- ") {
            ui.visuals().strong_text_color()
        } else if line.starts_with("@@") {
            egui::Color32::from_rgb(96, 165, 250)
        } else if line.starts_with('+') && !line.starts_with("+++") {
            egui::Color32::from_rgb(74, 222, 128)
        } else if line.starts_with('-') && !line.starts_with("---") {
            egui::Color32::from_rgb(248, 113, 113)
        } else {
            base_color
        };
        job.append(line, 0.0, egui::TextFormat::simple(font_id.clone(), color));
    }
    ui.add(egui::Label::new(job).selectable(true).wrap());
}

fn confine_workspace_target(root: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('~') || trimmed.chars().any(char::is_control) {
        return None;
    }
    let (clean, line, col) = crate::codex_conversation::strip_line_col(trimmed);
    let candidate = Path::new(clean);
    let relative = if candidate.is_absolute() {
        candidate.strip_prefix(root).ok()?
    } else {
        candidate
    };
    let mut normalized = PathBuf::new();
    for comp in relative.components() {
        match comp {
            Component::Normal(part) if part != ".git" => normalized.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if normalized.as_os_str().is_empty() {
        return None;
    }
    let mut out = normalized.to_string_lossy().into_owned();
    if let Some(line) = line {
        out.push_str(&format!(":{line}"));
        if let Some(col) = col {
            out.push_str(&format!(":{col}"));
        }
    }
    Some(out)
}

fn is_image_path(path: &str) -> bool {
    let (clean, _, _) = crate::codex_conversation::strip_line_col(path);
    clean
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .is_some_and(|ext| {
            matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico" | "tiff"
            )
        })
}

fn file_buttons(
    ui: &mut egui::Ui,
    root: &Path,
    paths: &[String],
    text: &str,
    preview: &mut Option<String>,
) {
    let mut targets = std::collections::HashSet::new();
    let mut chips = Vec::new();
    for raw in paths {
        if let Some(safe) = confine_workspace_target(root, raw) {
            if targets.insert(safe.clone()) {
                chips.push(safe);
            }
        }
    }
    for link in crate::codex_conversation::links(text) {
        if let Some(safe) = confine_workspace_target(root, &link.target) {
            if targets.insert(safe.clone()) {
                chips.push(safe);
            }
        }
    }
    if chips.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        for safe in chips.into_iter().take(16) {
            let short = safe.rsplit('/').next().unwrap_or(&safe);
            let prefix = if is_image_path(&safe) { "▧" } else { "↗" };
            if ui
                .small_button(format!("{prefix} {short}"))
                .on_hover_text(&safe)
                .clicked()
            {
                *preview = Some(safe);
            }
        }
    });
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

    #[test]
    fn preview_targets_stay_confined_to_the_project_root() {
        let root = Path::new("/work/project");
        assert_eq!(
            confine_workspace_target(root, "src/main.rs:12:4").as_deref(),
            Some("src/main.rs:12:4")
        );
        assert_eq!(
            confine_workspace_target(root, "/work/project/images/a.png").as_deref(),
            Some("images/a.png")
        );
        for bad in [
            "../secret.txt",
            "/etc/passwd",
            "~/.ssh/id_rsa",
            ".git/config",
            "/work/other/a.rs",
        ] {
            assert!(confine_workspace_target(root, bad).is_none(), "{bad}");
        }
    }
}
