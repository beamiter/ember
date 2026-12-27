//! A read-only conversation surface above the native CLI composer.
use crate::codex_conversation::{Conversation, Item};
use crate::immersive_command::{codex_argv, codex_command};
use crate::terminal::TerminalState;
use eframe::egui::{self, Rect};

const NATIVE_ROWS: usize = 8;
type Scope = (u64, Option<u64>);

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
fn page_key(session: &str) -> egui::Id {
    egui::Id::new(("codex-conversation-page", session))
}

/// Keep the last live presentation while reading history, so a PageDown
/// from an arbitrary scrollbar position can approach the overlay in steps.
pub(crate) fn native_page_rows(
    ctx: &egui::Context,
    session: &str,
    scope: Option<Scope>,
) -> Option<usize> {
    let active = scope?;
    ctx.data(|data| {
        (data.get_temp::<Scope>(page_key(session)) == Some(active)
            && !data.get_temp::<bool>(raw_key(session)).unwrap_or(false))
        .then_some(NATIVE_ROWS)
    })
}
pub(crate) fn owns_pointer(ctx: &egui::Context, session: &str) -> bool {
    ctx.input(|input| input.pointer.hover_pos())
        .is_some_and(|pos| {
            ctx.data(|data| data.get_temp::<Rect>(rect_key(session)))
                .is_some_and(|rect| rect.contains(pos))
        })
}
// A directly resumed Codex can itself lead the foreground process group.
// The pane header deliberately omits that case when looking for shell children.
fn foreground_codex(shell_pid: i32) -> bool {
    use jterm_core::process::{foreground_pgid_via_stat, process_comm, read_proc_cmdline};

    let Some(pid) = foreground_pgid_via_stat(shell_pid).filter(|pid| *pid > 1) else {
        return false;
    };
    match read_proc_cmdline(pid) {
        Some(argv) => codex_argv(&argv),
        None => process_comm(pid).as_deref().is_some_and(codex_command),
    }
}

fn slash_prompt(row: &str) -> bool {
    row.trim_start()
        .strip_prefix(['›', '❯'])
        .is_some_and(|input| input.trim_start().starts_with('/'))
}

fn native_control(row: &str) -> bool {
    const INSERT_HINT: &str = "enter/tab insert · esc close";
    let row = row.trim();
    row.starts_with("reverse-i-search:")
        || row.starts_with("forward-i-search:")
        || row == "enter select · esc back"
        || row.ends_with("· enter select · esc back")
        // Esc leaves the @ query in the composer. Only the open picker
        // has this footer. A soft wrap can join the composer to its ellipsis.
        || row.starts_with(INSERT_HINT)
        || row.split_once('…').is_some_and(|(prefix, suffix)| {
            prefix.starts_with("enter/tab")
                && INSERT_HINT.starts_with(prefix)
                && (suffix.is_empty() || suffix.starts_with(['›', '❯']))
        })
}

pub(crate) struct Pane<'a> {
    pub area: Rect,
    pub renderer: &'a crate::ui::TerminalRenderer,
    pub viewport: &'a crate::terminal::ProjectedViewport,
    pub in_history: bool,
}

pub(crate) fn prepare(
    ctx: &egui::Context,
    terminal: &TerminalState,
    session: &str,
    shell_pid: i32,
    pane: Pane<'_>,
) -> Option<View> {
    prepare_at(
        ctx,
        terminal,
        session,
        shell_pid,
        pane.in_history,
        |row, keep| {
            let height = pane.renderer.line_height;
            // The extra canvas row, block chrome and padding can move the native
            // grid relative to the pane. Split at the actual first uncovered row.
            let id =
                terminal.raw_row_id_at_absolute(terminal.scrollback.len().checked_add(row)?)?;
            let (display, _) = pane.viewport.raw_row_view_bounds(id)?;
            let top = pane.renderer.projected_row_top(pane.area, display);
            if top < pane.area.top() + 4.0 * height
                || top + keep as f32 * height > pane.area.bottom() + 0.5
            {
                return None;
            }
            Some(Rect::from_min_max(
                pane.area.min,
                egui::pos2(pane.area.right(), top),
            ))
        },
    )
}

fn prepare_at(
    ctx: &egui::Context,
    terminal: &TerminalState,
    session: &str,
    shell_pid: i32,
    in_history: bool,
    bounds: impl FnOnce(usize, usize) -> Option<Rect>,
) -> Option<View> {
    let scope = terminal.inline_text_scope();
    let in_history = in_history || terminal.scroll_offset > 0;
    ctx.data_mut(|data| {
        data.remove::<Rect>(rect_key(session));
        if !in_history || scope.is_none() {
            data.remove::<Scope>(page_key(session));
        }
    });
    let (floor, epoch) = scope?;
    if in_history {
        return None;
    }
    let detected = if let Some(command) = terminal.running_command() {
        codex_command(command)
    } else {
        let key = egui::Id::new(("codex-foreground", session, shell_pid));
        let now = std::time::Instant::now();
        let prior = ctx.data(|data| data.get_temp::<(std::time::Instant, bool)>(key));
        prior
            .filter(|(at, _)| now.saturating_duration_since(*at).as_millis() < 500)
            .map(|(_, value)| value)
            .unwrap_or_else(|| {
                let found = foreground_codex(shell_pid);
                ctx.data_mut(|data| data.insert_temp(key, (now, found)));
                found
            })
    };
    if terminal.is_alt_buffer_active() || !detected {
        return None;
    }
    let rows = terminal.vt.screen.grid.rows();
    // Leave input, status and permission prompts in the original terminal, and
    // never cover the active cursor row on short sessions.
    let keep = NATIVE_ROWS.min(rows.saturating_sub(1));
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
    if extracted.truncated {
        return None;
    }
    let lines: Vec<String> = extracted.text.lines().map(str::to_owned).collect();
    let conversation = crate::codex_conversation::project_reader(&lines);
    if conversation.blocked || conversation.items.is_empty() {
        return None;
    }
    // project() checks only its last 18 logical lines for modals. Check
    // every visible line, including the start of a long command or diff.
    // The extractor keeps a head and tail at its cap, so a truncated scan
    // cannot establish that the middle is safe to cover.
    let live_start = terminal.total_lines_scrolled;
    let visible = terminal.extract_text_by_line_ids(
        live_start,
        live_start + rows.saturating_sub(1) as u64,
        32 * 1024,
    )?;
    if visible.truncated {
        return None;
    }
    // A redraw can also join the last completion to the start of the
    // footer. Inspect its physical row just above the composer in that case.
    if visible.text.contains("enter/tab") {
        let cursor = live_start + cursor_row as u64;
        for row in cursor.saturating_sub(2).max(live_start)..cursor {
            let line = terminal.extract_text_by_line_ids(row, row, 4096)?;
            if line.truncated || native_control(&line.text) {
                return None;
            }
        }
    }
    // A long slash menu starts above the native input area. Its highlighted
    // option and the live composer both have prompt markers. Esc dismisses
    // the options but keeps the slash in the draft, so require both.
    if visible
        .text
        .lines()
        .filter(|line| slash_prompt(line))
        .nth(1)
        .is_some()
    {
        let cursor = live_start + cursor_row as u64;
        let input = terminal.extract_text_by_line_ids(cursor, cursor, 4096)?;
        if input.truncated || slash_prompt(&input.text) {
            return None;
        }
    }
    let screen: Vec<_> = visible.text.lines().map(str::to_owned).collect();
    if screen.iter().any(|row| native_control(row))
        || screen
            .chunks(18)
            .any(|chunk| crate::codex_conversation::project(chunk).blocked)
    {
        return None;
    }
    let rect = bounds(overlay_rows, keep)?;
    let raw = ctx
        .data(|data| data.get_temp::<bool>(raw_key(session)))
        .unwrap_or(false);
    let hit_rect = if raw {
        Rect::from_min_size(rect.min, egui::vec2(rect.width(), 26.0))
    } else {
        rect
    };
    ctx.data_mut(|data| {
        data.insert_temp(rect_key(session), hit_rect);
        if !raw {
            data.insert_temp(page_key(session), (floor, epoch));
        }
    });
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

    fn prepare(
        ctx: &egui::Context,
        terminal: &TerminalState,
        session: &str,
        area: Rect,
        line_height: f32,
        shell_pid: i32,
        in_history: bool,
    ) -> Option<View> {
        prepare_at(
            ctx,
            terminal,
            session,
            shell_pid,
            in_history,
            |row, keep| {
                let top = area.top() + row as f32 * line_height;
                (top + keep as f32 * line_height <= area.bottom() + 0.5)
                    .then(|| Rect::from_min_max(area.min, egui::pos2(area.right(), top)))
            },
        )
    }
    #[test]
    fn codex_command_scope_does_not_enable_for_unrelated_tools() {
        for command in [
            "codex --no-alt-screen",
            "/usr/bin/codex",
            "npx @openai/codex",
            "pnpm dlx codex",
            "npm exec -- @openai/codex@latest resume abc",
            "npx -y @openai/codex@0.121.0 resume abc",
            "'/opt/my apps/codex' resume abc",
            "codex '解释 exec 命令'",
        ] {
            assert!(codex_command(command));
        }
        for command in [
            "echo codex",
            "claude",
            "vim codex.rs",
            "mycodex",
            "codex exec --json",
            "codex app-server --listen stdio://",
            "codex --help",
            "codex review",
            "npm exec -- @openai/codex exec task",
            "npx @other/codex",
            "codex --version",
        ] {
            assert!(!codex_command(command), "{command}");
        }
    }
    fn start_cli(cols: usize, rows: usize) -> TerminalState {
        let mut terminal = TerminalState::new(cols, rows);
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
        terminal
    }

    fn fixture(approval: bool) -> TerminalState {
        let mut terminal = start_cli(90, 30);
        for _ in 0..32 {
            terminal.process_input(b"\r\n");
        }
        if approval {
            terminal.process_input(b"Would you like to run the following command?\r\n");
        }
        terminal
    }

    #[test]
    fn reader_clip_starts_the_footer_on_the_exact_projected_row() {
        let ctx = egui::Context::default();
        let mut terminal = fixture(false);
        let viewport =
            terminal.projected_viewport(crate::terminal::HistoryProjection::identity(), false);
        let mut renderer = crate::ui::TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        renderer.line_height = 20.0;
        renderer.padding = 8.0;
        let area = Rect::from_min_size(egui::pos2(40.0, 60.0), egui::vec2(800.0, 616.0));
        for translation in [0.0, 3.5] {
            renderer.canvas_geometry.translation = translation;
            renderer.canvas_geometry.margin = translation > 0.0;
            let pane = Pane {
                area,
                renderer: &renderer,
                viewport: &viewport,
                in_history: false,
            };
            let view = super::prepare(&ctx, &terminal, "owner", 0, pane).unwrap();
            let expected = 60.0 + 8.0 + 22.0 * 20.0 - translation;
            assert_eq!(view.rect.bottom(), expected);
            assert_eq!(view.native_clip(area).top(), expected);
        }
    }

    #[test]
    fn cli_path_logs_keep_all_native_rows_and_real_replies_restore_the_reader() {
        let ctx = egui::Context::default();
        let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut terminal = start_cli(90, 30);
        for i in 0..300 {
            terminal.process_input(
                format!("ROW {i} 编译 ./src/路径/测试.rs:42:11 👩🏽‍💻tail e\u{301}\r\n").as_bytes(),
            );
        }
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_none());
        assert!(native_page_rows(&ctx, "owner", terminal.inline_text_scope()).is_none());
        terminal.process_input("• See src/main.rs\r\n".as_bytes());
        terminal.process_input(b"\r\n".repeat(NATIVE_ROWS).as_slice());
        let view = prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).unwrap();
        assert_eq!(view.conversation.groups, 0);
        assert_eq!(view.native_clip(area).height(), 160.0);
    }

    #[test]
    fn projected_history_releases_the_pointer_and_remembers_only_the_owning_reader() {
        let ctx = egui::Context::default();
        let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let terminal = fixture(false);
        let scope = terminal.inline_text_scope();
        let rows = || native_page_rows(&ctx, "owner", scope);
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_some());
        assert_eq!(rows(), Some(NATIVE_ROWS));
        assert_eq!(terminal.scroll_offset, 0);
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, true).is_none());
        assert!(ctx
            .data(|data| data.get_temp::<Rect>(rect_key("owner")))
            .is_none());
        assert_eq!(rows(), Some(NATIVE_ROWS));
        assert_eq!(native_page_rows(&ctx, "other", scope), None);
        assert_eq!(native_page_rows(&ctx, "owner", Some((0, Some(99)))), None);
        assert_eq!(native_page_rows(&ctx, "owner", None), None);
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_some());
        ctx.data_mut(|data| data.insert_temp(raw_key("owner"), true));
        assert_eq!(rows(), None);
        assert!(
            prepare(&ctx, &terminal, "owner", area, 20.0, 0, false)
                .unwrap()
                .raw
        );
        assert_eq!(rows(), None);
    }

    #[test]
    fn real_cli_projection_keeps_native_composer_and_exposes_raw_toggle() {
        let ctx = egui::Context::default();
        let terminal = fixture(false);
        let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let view =
            prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).expect("Codex tool group");
        assert!(!view.raw);
        assert!(view.conversation.groups > 0);
        assert_eq!(view.native_clip(area).height(), 160.0);
        ctx.data_mut(|data| data.insert_temp(raw_key("owner"), true));
        let raw = prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).unwrap();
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
        assert!(prepare(&ctx, &fixture(true), "owner", area, 20.0, 0, false).is_none());
        let mut terminal = fixture(false);
        terminal.process_input(b"\x1b[?1049h");
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_none());
    }

    #[test]
    fn approval_above_a_long_command_releases_the_entire_screen_and_pointer() {
        let ctx = egui::Context::default();
        let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 800.0));
        let mut terminal = start_cli(90, 40);
        terminal.process_input("• 如果需要，请问是否允许继续重构？\r\n".as_bytes());
        for _ in 0..32 {
            terminal.process_input("  命令详情\r\n".as_bytes());
        }
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_some());
        // Replace a prose line with a live approval above both 18-line tails.
        terminal.process_input("\x1b7\x1b[6;1H\x1b[2K是否允许执行以下命令？\x1b8".as_bytes());
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_none());
        assert!(ctx
            .data(|data| data.get_temp::<Rect>(rect_key("owner")))
            .is_none());
    }

    #[test]
    fn slash_completions_release_the_grid_until_escape_leaves_only_the_draft() {
        let ctx = egui::Context::default();
        let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut terminal = fixture(false);
        for line in [
            "› /model         选择模型",
            "  /presets       预设",
            "  /ide           添加上下文",
            "  /permissions   设置权限",
            "  /keymap        自定义按键",
            "  /vim           切换 Vim",
            "  /experimental  实验功能",
            "  /approve       批准重试",
        ] {
            terminal.process_input(format!("{line}\r\n").as_bytes());
        }
        terminal.process_input("› /".as_bytes());
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_none());
        terminal.process_input("\x1b[8A\r\x1b[J› /".as_bytes());
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_some());
    }

    #[test]
    fn model_picker_and_history_search_keep_native_focus_until_closed() {
        let ctx = egui::Context::default();
        let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut terminal = fixture(false);
        terminal.process_input(
            "• 按键说明中有 reverse-i-search: 和 enter select · esc back。".as_bytes(),
        );
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_some());
        for control in [
            "  Select Model and Effort\r\n› 1. Model\r\n  2. Other\r\n\r\n\r\n\r\n\r\n\r\n  enter select · esc back",
            "  reverse-i-search:",
            "  forward-i-search: 修复",
        ] {
            terminal.process_input(format!("\x1b[20;1H\x1b[J{control}").as_bytes());
            assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_none());
            terminal.process_input("\x1b[20;1H\x1b[J› ".as_bytes());
            assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_some());
        }
    }

    #[test]
    fn mention_picker_yields_at_narrow_widths_and_restores_with_the_query_intact() {
        let ctx = egui::Context::default();
        for (cols, hint, draft) in [
            (
                112,
                "enter/tab insert · esc close · ↑/↓ select · ←/→ filter",
                "@",
            ),
            (30, "enter/tab insert · esc cl…", "@exam"),
            (20, "enter/tab inser…", "@"),
            (17, "enter/tab in…", "@exam"),
        ] {
            let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(cols as f32 * 9., 600.));
            let mut terminal = start_cli(cols, 30);
            terminal.process_input(
                format!("\x1b[14;1H› example.rs\x1b[27;1H  {hint}\r\n› {draft}").as_bytes(),
            );
            assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_none());
            terminal.process_input(format!("\x1b[14;1H\x1b[J› {draft}").as_bytes());
            assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_some());
        }
        assert!(native_control("  enter/tab in…› @exam  gpt-5.4 default"));
        assert!(native_control("  enter/tab inser…❯ @"));
        assert!(!native_control("enter/tab in… 是窄窗显示的内容"));
        assert!(!native_control("• enter/tab insert · esc close"));
        assert!(!native_control("enter/tab other…"));
    }

    #[test]
    fn mention_footer_survives_a_wrapped_result_above_it() {
        let ctx = egui::Context::default();
        let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(153., 600.));
        let mut terminal = start_cli(17, 30);
        terminal.process_input("\x1b[24;1H12345678901234567  enter/tab in…\r\n› @exam".as_bytes());
        let rows = terminal.extract_text_by_line_ids(23, 25, 1024).unwrap();
        assert!(rows.text.contains("12345678901234567  enter/tab in…"));
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_none());
    }

    #[test]
    fn incomplete_approval_scan_and_resize_never_cover_native_rows() {
        let ctx = egui::Context::default();
        let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let short = Rect::from_min_size(area.min, egui::vec2(800.0, 300.0));
        assert!(prepare(&ctx, &fixture(false), "owner", short, 20.0, 0, false).is_none());
        let mut terminal = start_cli(1024, 30);
        for _ in 0..23 {
            terminal.process_input(format!("{}\r\n", "界".repeat(500)).as_bytes());
        }
        assert!(
            terminal
                .extract_text_by_line_ids(0, 29, 32 * 1024)
                .unwrap()
                .truncated
        );
        assert!(prepare(&ctx, &terminal, "owner", area, 20.0, 0, false).is_none());
    }
}
