//! A read-only conversation surface above the native CLI composer.
use crate::codex_conversation::{Conversation, Item};
use crate::terminal::TerminalState;
use eframe::egui::{self, Rect};

pub(crate) struct View {
    conversation: Conversation,
    rect: Rect,
    session: String,
    cwd: Option<std::path::PathBuf>,
    raw: bool,
}
fn rect_key(session: &str) -> egui::Id {
    egui::Id::new(("codex-conversation-rect", session))
}
fn raw_key(session: &str) -> egui::Id {
    egui::Id::new(("codex-conversation-raw", session))
}
pub(crate) fn owns_pointer(ctx: &egui::Context, session: &str) -> bool {
    ctx.input(|input| input.pointer.hover_pos())
        .is_some_and(|pos| {
            ctx.data(|data| data.get_temp::<Rect>(rect_key(session)))
                .is_some_and(|rect| rect.contains(pos))
        })
}
fn is_codex(command: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    let mut idx = 0;
    while idx < words.len() {
        let w = words[idx];
        if w == "env" || w.contains('=') {
            idx += 1;
            continue;
        }
        break;
    }
    let Some(&first) = words.get(idx) else {
        return false;
    };
    let base = first.rsplit('/').next().unwrap_or(first);
    let rest = &words[idx + 1..];
    let matched_idx = if base == "codex" {
        Some(0usize)
    } else if matches!(base, "npx" | "pnpm" | "bun") {
        rest.iter()
            .position(|s| *s == "codex" || *s == "@openai/codex")
            .map(|p| p + 1)
    } else {
        None
    };
    let Some(arg_start) = matched_idx else {
        return false;
    };
    let args = &rest[arg_start..];
    !args.iter().any(|arg| {
        matches!(
            *arg,
            "exec"
                | "app-server"
                | "mcp"
                | "login"
                | "logout"
                | "completion"
                | "--help"
                | "-h"
                | "--version"
                | "-V"
        )
    })
}
pub(crate) fn prepare(
    ctx: &egui::Context,
    terminal: &TerminalState,
    session: &str,
    area: Rect,
    line_height: f32,
    shell_pid: i32,
) -> Option<View> {
    ctx.data_mut(|data| data.remove::<Rect>(rect_key(session)));
    let floor = terminal.inline_cli_scope_floor()?;
    let detected = if let Some(command) = terminal.running_command() {
        is_codex(command)
    } else {
        let key = egui::Id::new(("codex-foreground", session, shell_pid));
        let now = std::time::Instant::now();
        let prior = ctx.data(|data| data.get_temp::<(std::time::Instant, bool)>(key));
        let value = prior
            .filter(|(at, _)| now.saturating_duration_since(*at).as_millis() < 500)
            .map(|(_, value)| value)
            .unwrap_or_else(|| {
                let found = crate::session_manager::get_foreground_command(shell_pid)
                    .as_deref()
                    .is_some_and(is_codex);
                ctx.data_mut(|data| data.insert_temp(key, (now, found)));
                found
            });
        value
    };
    if terminal.is_alt_buffer_active() || terminal.scroll_offset > 0 || !detected {
        return None;
    }
    let rows = terminal.vt.screen.grid.rows();
    // Leave input, status and permission prompts in the original terminal, and
    // never cover the active cursor row on short sessions.
    let keep = 8usize.min(rows.saturating_sub(1));
    let cursor_row = terminal.vt.screen.cursor_row;
    let max_overlay_rows = rows.saturating_sub(keep);
    let overlay_rows = max_overlay_rows.min(cursor_row.saturating_sub(1));
    if overlay_rows < 4 {
        return None;
    }
    let end = terminal.total_lines_scrolled + overlay_rows.saturating_sub(1) as u64;
    let retained = terminal
        .total_lines_scrolled
        .saturating_sub(terminal.scrollback.len() as u64);
    let start = floor.max(retained).max(end.saturating_sub(255));
    let extracted = terminal.extract_text_by_line_ids(start, end, 96 * 1024)?;
    let lines: Vec<String> = extracted.text.lines().map(str::to_owned).collect();
    let conversation = crate::codex_conversation::project(&lines);
    // Scan the whole visible grid as well, so an approval at the native
    // bottom cannot be obscured by an older projected activity group.
    let live_start = terminal.total_lines_scrolled;
    if let Some(text) = terminal.extract_text_by_line_ids(
        live_start,
        live_start + rows.saturating_sub(1) as u64,
        32 * 1024,
    ) {
        let visible: Vec<_> = text.text.lines().map(str::to_owned).collect();
        if crate::codex_conversation::project(&visible).blocked {
            return None;
        }
    }
    let file_links = lines
        .iter()
        .any(|line| !crate::codex_conversation::links(line).is_empty());
    if conversation.blocked
        || (conversation.groups == 0 && !file_links)
        || area.height() < line_height * 12.0
    {
        return None;
    }
    let rect = Rect::from_min_max(
        area.min,
        egui::pos2(area.right(), area.top() + overlay_rows as f32 * line_height),
    );
    let raw = ctx
        .data(|data| data.get_temp::<bool>(raw_key(session)))
        .unwrap_or(false);
    let hit_rect = if raw {
        Rect::from_min_size(rect.min, egui::vec2(rect.width(), 26.0))
    } else {
        rect
    };
    ctx.data_mut(|data| data.insert_temp(rect_key(session), hit_rect));
    Some(View {
        conversation,
        rect,
        session: session.to_owned(),
        cwd: terminal
            .current_working_dir
            .as_ref()
            .map(std::path::PathBuf::from),
        raw,
    })
}
impl View {
    pub(crate) fn pointer_inside(&self, ctx: &egui::Context) -> bool {
        let area = if self.raw {
            Rect::from_min_size(self.rect.min, egui::vec2(self.rect.width(), 26.0))
        } else {
            self.rect
        };
        ctx.input(|input| input.pointer.hover_pos())
            .is_some_and(|pos| area.contains(pos))
    }
    pub(crate) fn native_clip(&self, area: Rect) -> Rect {
        if self.raw {
            area
        } else {
            Rect::from_min_max(egui::pos2(area.left(), self.rect.bottom()), area.max)
        }
    }
    pub(crate) fn show(self, ui: &mut egui::Ui) -> Option<(String, String, std::path::PathBuf)> {
        let mut target = None;
        let mut raw = self.raw;
        let rect = if raw {
            Rect::from_min_size(self.rect.min, egui::vec2(self.rect.width(), 26.0))
        } else {
            self.rect
        };
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .id_salt(("codex-conversation", &self.session)),
        );
        child.set_clip_rect(rect.intersect(ui.clip_rect()));
        child
            .painter()
            .rect_filled(rect, 0.0, child.visuals().panel_fill);
        child.horizontal(|ui| {
            ui.strong("Codex");
            ui.label("对话");
            if ui.selectable_label(!raw, "收起活动").clicked() {
                raw = false;
            }
            if ui.selectable_label(raw, "原始终端").clicked() {
                raw = true;
            }
        });
        ui.ctx()
            .data_mut(|data| data.insert_temp(raw_key(&self.session), raw));
        if self.raw {
            return None;
        }
        child.separator();
        egui::ScrollArea::vertical()
            .id_salt(("codex-conversation-scroll", &self.session))
            .stick_to_bottom(true)
            .show(&mut child, |ui| {
                for item in self.conversation.items {
                    match item {
                        Item::User(text) => {
                            ui.label(egui::RichText::new("你").strong());
                            body(ui, &text, &mut target);
                            ui.add_space(10.0);
                        }
                        Item::Assistant(text) => {
                            body(ui, &text, &mut target);
                            ui.add_space(10.0);
                        }
                        Item::Activity {
                            id,
                            summary,
                            details,
                        } => {
                            egui::CollapsingHeader::new(summary)
                                .id_salt((&self.session, id))
                                .default_open(false)
                                .show(ui, |ui| {
                                    for line in details {
                                        body(ui, &line, &mut target);
                                    }
                                });
                        }
                    }
                }
            });
        target.and_then(|path| self.cwd.map(|cwd| (self.session, path, cwd)))
    }
}
fn body(ui: &mut egui::Ui, text: &str, target: &mut Option<String>) {
    ui.add(egui::Label::new(text).wrap().selectable(true));
    for link in crate::codex_conversation::links(text) {
        if ui
            .link(if link.image {
                format!("查看图片 · {}", link.label)
            } else {
                format!("预览 · {}", link.label)
            })
            .clicked()
        {
            *target = Some(link.target);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codex_command_scope_does_not_enable_for_unrelated_tools() {
        for command in [
            "codex --no-alt-screen",
            "/usr/bin/codex",
            "npx @openai/codex",
            "pnpm dlx codex",
        ] {
            assert!(is_codex(command));
        }
        for command in [
            "echo codex",
            "claude",
            "vim codex.rs",
            "mycodex",
            "codex exec --json",
            "codex app-server --listen stdio://",
            "codex --help",
        ] {
            assert!(!is_codex(command), "{command}");
        }
    }
    fn fixture(approval: bool) -> TerminalState {
        let mut terminal = TerminalState::new(90, 30);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;B\x07codex\r\n\x1b]133;C;cmdline_url=codex\x07",
        );
        for line in [
            "› Fix the output",
            "• Ran cargo check",
            "  └ finished successfully",
            "• The fix is ready.",
        ] {
            terminal.process_input(format!("{line}\r\n").as_bytes());
        }
        for _ in 0..32 {
            terminal.process_input(b"\r\n");
        }
        if approval {
            terminal.process_input(b"Would you like to run the following command?\r\n");
        }
        terminal
    }

    #[test]
    fn real_cli_projection_keeps_native_composer_and_exposes_raw_toggle() {
        let ctx = egui::Context::default();
        let terminal = fixture(false);
        let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let view = prepare(&ctx, &terminal, "owner", area, 20.0, 0).expect("Codex tool group");
        assert!(!view.raw);
        assert!(view.conversation.groups > 0);
        assert_eq!(view.native_clip(area).height(), 160.0);
        ctx.data_mut(|data| data.insert_temp(raw_key("owner"), true));
        let raw = prepare(&ctx, &terminal, "owner", area, 20.0, 0).unwrap();
        assert!(raw.raw);
        assert_eq!(raw.native_clip(area), area);
        assert_eq!(
            ctx.data(|data| data.get_temp::<Rect>(rect_key("owner")))
                .unwrap()
                .height(),
            26.0
        );
    }

    #[test]
    fn approval_in_native_bottom_and_alternate_screen_restore_the_original_view() {
        let ctx = egui::Context::default();
        let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        assert!(prepare(&ctx, &fixture(true), "owner", area, 20.0, 0).is_none());
        let mut terminal = fixture(false);
        terminal.process_input(b"\x1b[?1049h");
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0).is_none());
    }
}
