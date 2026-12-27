// Window and session management module

use super::state::TerminalApp;
use crate::config;
use crate::history_persistence;
use crate::session_persistence;
// Shared with the terminal's own OSC 0/2 ingest bound, so the parser cannot
// retain more title than this function is ever willing to display.
use crate::terminal::MAX_WINDOW_TITLE_CHARS;

/// Retry bookkeeping is separate from dirty state: pausing a deterministic
/// failure must not make hot reload or Drop forget unsaved local preferences.
#[derive(Default)]
pub struct ConfigSaveRetry {
    failures: u8,
    paused: bool,
}

impl ConfigSaveRetry {
    fn failed(&mut self, error: &(dyn std::error::Error + 'static)) -> Option<std::time::Duration> {
        let retryable = error.downcast_ref::<std::io::Error>().is_some_and(|error| {
            !matches!(
                error.kind(),
                std::io::ErrorKind::AlreadyExists
                    | std::io::ErrorKind::InvalidInput
                    | std::io::ErrorKind::InvalidData
                    | std::io::ErrorKind::FileTooLarge
                    | std::io::ErrorKind::Unsupported
            )
        });
        let delay = std::time::Duration::from_millis(500u64 << self.failures.min(6))
            .min(std::time::Duration::from_secs(30));
        self.failures = self.failures.saturating_add(1);
        self.paused = !retryable;
        retryable.then_some(delay)
    }
}

/// Parser diagnostics include source lines and may be much larger than status
/// chrome, or contain untrusted display controls from the config file.
fn config_hot_reload_error_status(error: &str) -> String {
    crate::review_text::bound_toast_text(format!(
        "Config parse failed; keeping previous config: {error}"
    ))
}

fn save_resolved_session_snapshot(
    path: Result<std::path::PathBuf, Box<dyn std::error::Error>>,
    save: impl FnOnce(&std::path::Path) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = path?;
    save(&path)
}

const SESSION_SAVE_FAILURE_STATUS: &str =
    "Session layout was not saved; check the storage path and permissions.";

fn session_foreground_group(session: &crate::session::Session) -> Option<i32> {
    session
        .shell
        .foreground_pgid()
        .or_else(|| jterm_core::process::foreground_pgid_via_stat(session.get_shell_pid()))
}

pub(super) fn split_pane_has_foreground_work(session: &crate::session::Session) -> bool {
    use crate::session::SessionPurpose;
    if session.purpose == SessionPurpose::RetainedCommand {
        return false;
    }
    let child = session.get_shell_pid();
    session_foreground_group(session).is_some_and(|group| {
        group != child
            || session.purpose == SessionPurpose::EphemeralCommand
            || !session.shell.matches_interactive_shell_program()
    })
}

fn session_window_close_blocker(session: &crate::session::Session) -> Option<&'static str> {
    use crate::session::SessionPurpose;
    if session.purpose == SessionPurpose::RetainedCommand {
        return None;
    }
    let child = session.get_shell_pid();
    let foreground = session_foreground_group(session);
    match foreground {
        Some(group) if group != child => return Some("A foreground process is still running."),
        _ => {}
    }
    // Explicit argv is a live command even when it is its own PTY session
    // leader. Only an ordinary interactive shell can use that group as idle.
    // A vanished/exited child is different from an unreadable live terminal.
    #[cfg(target_os = "linux")]
    match jterm_core::process::process_stat_result(child) {
        Ok(state) if !state.is_live() => return None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        _ => {}
    }
    if foreground == Some(child) && session.purpose == SessionPurpose::Interactive {
        if !session.shell.matches_interactive_shell_program() {
            return Some("The shell was replaced by a command.");
        }
        match session.shell.session_activity() {
            companion_host::pty_session::Activity::Busy => {
                return Some("A background process is still attached.")
            }
            companion_host::pty_session::Activity::Unknown => {
                return Some("Cannot verify attached terminal work.")
            }
            companion_host::pty_session::Activity::Idle => {}
        }
        let terminal = session.terminal.lock();
        if terminal.prompt_input_is_empty() {
            return None;
        }
        return Some(if terminal.has_prompt_marks() {
            "Terminal work or unfinished input is still present."
        } else {
            "Shell activity is unavailable."
        });
    }
    Some(if session.purpose == SessionPurpose::EphemeralCommand {
        "A terminal command is still running."
    } else {
        "Cannot verify that a terminal is idle. Try closing again after checking its work."
    })
}

fn session_save_notice_slot_available(
    message: &str,
    expires_at: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    // Preserve any active notice, including our own: another failed attempt
    // must not extend its deadline. Successful saves never clear this slot.
    message.is_empty() || expires_at.is_some_and(|deadline| now >= deadline)
}

/// Window titles originate in untrusted OSC output. Keep them single-line,
/// bounded, and free of bidi override/isolate controls that could make a
/// desktop task switcher display a deceptive title. An empty OSC title must
/// also restore the application fallback instead of leaving a stale title from
/// the previously focused session.
pub(crate) fn safe_window_title(reported: &str, fallback: &str) -> String {
    let source = if reported.trim().is_empty() {
        fallback
    } else {
        reported
    };
    let mut title = String::with_capacity(source.len().min(MAX_WINDOW_TITLE_CHARS));
    let mut pending_space = false;
    let mut truncated = false;
    let mut chars = 0;

    for ch in source.chars() {
        let bidi_control = matches!(
            ch,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        );
        if bidi_control || (ch.is_control() && !ch.is_whitespace()) {
            continue;
        }
        if ch.is_whitespace() {
            pending_space = !title.is_empty();
            continue;
        }
        if pending_space {
            if chars >= MAX_WINDOW_TITLE_CHARS {
                truncated = true;
                break;
            }
            title.push(' ');
            chars += 1;
            pending_space = false;
        }
        if chars >= MAX_WINDOW_TITLE_CHARS {
            truncated = true;
            break;
        }
        title.push(ch);
        chars += 1;
    }

    if title.is_empty() {
        title.push_str("Ember");
    } else if truncated {
        title.push('…');
    }
    title
}

/// 组装会话快照用于持久化。任务终端（Agent / 校验）等非常驻会话只存在于
/// 运行时：它们的任务元数据不进快照，重启后只会变成一个恰好落在任务
/// worktree 里的普通 shell，极易误操作——所以保存端把它们整个排除，而
/// 不是恢复原样。
fn sessions_snapshot_for_persistence(
    session_manager: &crate::session_manager::SessionManager,
    tabs: &crate::tab_manager::TabManager,
) -> session_persistence::SessionsSnapshot {
    let snapshots = session_manager.get_session_snapshots();
    // 布局树叶子存的是会话向量的全局下标，解析时必须用未过滤的全局 ID
    // 列表：用过滤后的列表会在中间夹着任务终端时把窗格映射到错误的会话
    // （或让整页转换失败被静默丢弃）。
    let session_ids: Vec<String> = session_manager
        .sessions()
        .iter()
        .map(|session| session.metadata.session_id.clone())
        .collect();
    // 每个 tab 存一棵树。转换失败的 tab（其会话缺少稳定 ID）整个跳过，
    // 恢复时它的会话会各自落到单窗格 tab 上，而不是让整份布局作废。
    let original_active_tab = tabs.active_index();
    let mut active_tab = None;
    let mut kept_tabs = Vec::new();
    for (original_index, (tab, flags, presentation)) in tabs.layouts().enumerate() {
        // Discard task leaves without orphaning their interactive siblings.
        // Orphan adoption would silently undo the tab's title privacy and mode.
        let Some(mut snapshot) = tab.restorable_snapshot(&session_ids, |index| {
            session_manager
                .sessions()
                .get(index)
                .is_some_and(|session| {
                    session.purpose == crate::session::SessionPurpose::Interactive
                })
        }) else {
            continue;
        };
        // 固定/标记是 tab 级别的状态，布局快照本身不知道它们。
        snapshot.pinned = flags.pinned;
        snapshot.marked = flags.marked;
        snapshot.private_title = flags.private_title;
        snapshot.presentation = presentation;
        if original_index == original_active_tab {
            active_tab = Some(kept_tabs.len());
        }
        kept_tabs.push(snapshot);
    }
    if active_tab.is_none() && !kept_tabs.is_empty() {
        active_tab = Some(0);
    }
    // If a task held focus, prefer a surviving shell in its own tab. The
    // legacy session index and the tab's focused leaf should name the same PTY.
    let active_index = active_tab
        .and_then(|index| kept_tabs[index].focused_session_id.as_deref())
        .and_then(|id| {
            snapshots
                .iter()
                .position(|s| s.session_id.as_deref() == Some(id))
        })
        .or_else(|| session_manager.restorable_active_index());
    session_persistence::SessionsSnapshot::from_snapshots(
        snapshots,
        active_index,
        kept_tabs,
        active_tab,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseChoice {
    Pending,
    Cancel,
    Confirm,
}

pub(super) fn confirmation_footer_layout(
    ui: &egui::Ui,
    width: f32,
    cancel: &egui::WidgetText,
    confirm: &egui::WidgetText,
) -> (bool, f32) {
    let padding = ui.spacing().button_padding * 2.0;
    let action_width = |text: &egui::WidgetText| {
        text.clone()
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                width,
                egui::TextStyle::Button,
            )
            .size()
            .x
            + padding.x
    };
    let gap = ui.spacing().item_spacing;
    let stacked = action_width(cancel) + action_width(confirm) + gap.x > width;
    let action_height = |text: &egui::WidgetText| {
        let size = text
            .clone()
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Wrap),
                (width - padding.x).max(1.0),
                egui::TextStyle::Button,
            )
            .size();
        (size.y + padding.y).max(ui.spacing().interact_size.y)
    };
    let cancel_height = action_height(cancel);
    let confirm_height = action_height(confirm);
    let height = if stacked {
        cancel_height + gap.y + confirm_height
    } else {
        cancel_height.max(confirm_height)
    };
    (stacked, height)
}

fn terminal_close_dialog(
    ctx: &egui::Context,
    id: egui::Id,
    title: &str,
    reason: &str,
    detail: &str,
    approve_label: &str,
) -> CloseChoice {
    let mut confirm = false;
    let mut cancel = false;
    let frame = crate::theme::workspace_frame(14);
    let available = ctx.content_rect().size() - frame.total_margin().sum() - egui::vec2(16.0, 16.0);
    let modal = egui::Modal::new(id).frame(frame).show(ctx, |ui| {
        let width = available.x.clamp(1.0, 420.0);
        ui.set_width(width);
        let cancel_text = egui::WidgetText::from("Cancel");
        let close_text = egui::WidgetText::from(
            egui::RichText::new(approve_label)
                .strong()
                .color(egui::Color32::from_rgb(255, 224, 224)),
        );
        let (stacked, footer_height) =
            confirmation_footer_layout(ui, width, &cancel_text, &close_text);
        let dim = crate::glass_shell::rgba(crate::glass_shell::token::MUTED_TEXT);
        egui::ScrollArea::vertical()
            .auto_shrink([false, true])
            .min_scrolled_height(1.0)
            .max_height((available.y - footer_height - ui.spacing().item_spacing.y - 8.0).max(1.0))
            .show(ui, |ui| {
                ui.add(egui::Label::new(egui::RichText::new(title).heading()).wrap());
                ui.add_space(4.0);
                ui.add(egui::Label::new(egui::RichText::new(reason).strong()).wrap());
                ui.add(egui::Label::new(egui::RichText::new(detail).color(dim)).wrap());
            });
        ui.add_space(8.0);
        let cancel_button = egui::Button::new(cancel_text).wrap();
        let close_button = egui::Button::new(close_text)
            .wrap()
            .fill(egui::Color32::from_rgb(176, 46, 56))
            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(220, 82, 92)));
        if stacked {
            ui.with_layout(
                egui::Layout::top_down_justified(egui::Align::Center),
                |ui| {
                    cancel = ui.add(cancel_button).on_hover_text("Esc").clicked();
                    confirm = ui.add(close_button).clicked();
                },
            );
        } else {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                confirm = ui.add(close_button).clicked();
                cancel = ui.add(cancel_button).on_hover_text("Esc").clicked();
            });
        }
    });
    // Escape and backdrop clicks cancel. A repeated close chord cannot approve.
    if cancel || modal.should_close() {
        CloseChoice::Cancel
    } else if confirm {
        CloseChoice::Confirm
    } else {
        CloseChoice::Pending
    }
}

impl TerminalApp {
    /// Confirm terminal work in every pane before shared withdrawal.
    /// A pending confirmation never closes automatically when a job ends.
    pub(crate) fn guard_window_close(&mut self, ctx: &eframe::egui::Context) {
        if self.organism.eva.take_close_cancellation() {
            self.vim9_window_close_pending = false;
            self.window_close_confirmation = None;
            ctx.send_viewport_cmd(eframe::egui::ViewportCommand::CancelClose);
            return;
        }
        self.guard_vim9_window_close(ctx);
        if !self.vim9_editors.is_empty() {
            return;
        }
        if self.terminal_close_confirmation_pending() {
            ctx.send_viewport_cmd(eframe::egui::ViewportCommand::CancelClose);
            return;
        }
        let requested =
            ctx.input(|input| input.viewport().close_requested()) || self.vim9_window_close_pending;
        let retiring = self.organism.eva.close_in_progress();
        // Explicit process termination retains its existing shutdown behavior.
        // This guard handles ordinary WM/title-bar/keyboard close requests.
        if (requested || retiring)
            && self.organism.eva.terminal_close_check_required()
            && !crate::SHUTDOWN_REQUESTED.load(std::sync::atomic::Ordering::Relaxed)
        {
            if let Some(reason) = self.window_close_blocker() {
                ctx.send_viewport_cmd(eframe::egui::ViewportCommand::CancelClose);
                self.vim9_window_close_pending = false;
                self.organism.eva.pause_close_for_work();
                self.window_close_confirmation = Some(reason);
                ctx.request_repaint();
                return;
            }
        }
        // An editor's deferred close is an explicit intent even after the
        // original native CloseRequested event has left the current frame.
        self.organism.eva.guard_close(ctx, requested);
    }

    pub(crate) fn terminal_close_confirmation_pending(&self) -> bool {
        self.window_close_confirmation.is_some()
            || self.pane_close_confirmation.is_some()
            || self.tab_close_confirmation.is_some()
    }

    pub(crate) fn render_terminal_close_confirmation(&mut self, ctx: &egui::Context) {
        if let Some(reason) = self.window_close_confirmation {
            match terminal_close_dialog(
                ctx,
                egui::Id::new("window-close-confirmation"),
                "Close Ember window?",
                reason,
                "Closing this window will terminate work in all tabs and panes.",
                "Close window",
            ) {
                CloseChoice::Cancel => {
                    self.window_close_confirmation = None;
                    self.vim9_window_close_pending = false;
                    self.organism.eva.keep_window_open(ctx);
                }
                CloseChoice::Confirm => {
                    self.window_close_confirmation = None;
                    self.organism.eva.confirm_terminal_close();
                    self.vim9_window_close_pending = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    ctx.request_repaint();
                }
                CloseChoice::Pending => {}
            }
            return;
        }
        if let Some(request) = self.tab_close_confirmation.as_ref() {
            let Some(targets) = self.resolve_tab_close(request) else {
                self.tab_close_confirmation = None;
                self.return_focus_to_terminal(ctx);
                return;
            };
            let single_tab = request.tab_count() == 1;
            let title = if single_tab {
                "Close this tab?".to_owned()
            } else {
                format!("Close {} tabs?", request.tab_count())
            };
            let choice = terminal_close_dialog(
                ctx,
                egui::Id::new("tab-close-confirmation"),
                &title,
                "A foreground process is still running.",
                if single_tab {
                    "Closing this tab will terminate work in all its panes."
                } else {
                    "Closing these tabs will terminate work in all their panes."
                },
                if single_tab {
                    "Close tab"
                } else {
                    "Close tabs"
                },
            );
            if choice != CloseChoice::Pending {
                if let Some(request) = self
                    .tab_close_confirmation
                    .take()
                    .filter(|_| choice == CloseChoice::Confirm)
                {
                    self.apply_tab_close(request, targets);
                }
                self.return_focus_to_terminal(ctx);
            }
            return;
        }
        let Some(session_id) = self.pane_close_confirmation.as_deref() else {
            return;
        };
        let Some(index) = self.session_manager.index_of(session_id).filter(|&index| {
            self.layout().contains_session(index) && self.layout().pane_count() > 1
        }) else {
            self.pane_close_confirmation = None;
            return;
        };
        let choice = terminal_close_dialog(
            ctx,
            egui::Id::new(("pane-close-confirmation", session_id)),
            "Close this pane?",
            "A foreground process is still running.",
            "Closing this pane will terminate work in this terminal.",
            "Close pane",
        );
        if choice != CloseChoice::Pending {
            self.pane_close_confirmation = None;
            if choice == CloseChoice::Confirm {
                self.close_split_pane(index);
            }
            self.return_focus_to_terminal(ctx);
        }
    }

    fn window_close_blocker(&self) -> Option<&'static str> {
        self.session_manager
            .sessions()
            .iter()
            .find_map(session_window_close_blocker)
    }

    // 配置保存相关方法
    pub fn schedule_config_save(&mut self) {
        self.config_save_pending = true;
        self.config_save_retry = ConfigSaveRetry::default();
        self.config_save_deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(500);
    }

    /// Save once, preserving dirty state on ordinary failures. Config::save
    /// alone decides whether bytes were published or an exact-revision CAS
    /// conflicted; do not infer either from an error message.
    pub(crate) fn save_config_now(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.config_save_retry = ConfigSaveRetry::default();
        self.save_config_now_at(std::time::Instant::now())
    }

    fn save_config_now_at(
        &mut self,
        now: std::time::Instant,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let result = self.config.save();
        match &result {
            Ok(()) => {
                self.config_save_pending = false;
                self.config_save_retry = ConfigSaveRetry::default();
            }
            Err(_) if self.config.load_error.is_some() => {
                // Preserve the existing CAS/unparsable-file recovery policy:
                // stop automatic writes; a later external edit can reload.
                self.config_save_pending = false;
                self.config_save_retry = ConfigSaveRetry::default();
            }
            Err(error) => {
                self.config_save_pending = true;
                if let Some(delay) = self.config_save_retry.failed(error.as_ref()) {
                    self.config_save_deadline = now + delay;
                }
            }
        }
        result
    }

    pub fn flush_config_save(&mut self) {
        self.flush_config_save_at(std::time::Instant::now());
    }

    fn flush_config_save_at(&mut self, now: std::time::Instant) {
        if self.config_save_pending
            && !self.config_save_retry.paused
            && now >= self.config_save_deadline
        {
            let report_failure = self.config_save_retry.failures == 0;
            if let Err(e) = self.save_config_now_at(now) {
                if report_failure {
                    eprintln!("[Config] Failed to save: {}", e);
                    // A failure chain gets one notice, not one per repaint or
                    // retry. An explicit edit starts a new chain.
                    self.set_status_for(
                        format!("Config was not saved: {e}"),
                        std::time::Duration::from_secs(6),
                    );
                }
            }
        }
    }

    pub fn schedule_session_save(&mut self) {
        self.session_save_pending = true;
        self.session_save_deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    }

    pub(crate) fn current_sessions_snapshot(&self) -> session_persistence::SessionsSnapshot {
        sessions_snapshot_for_persistence(&self.session_manager, &self.tabs)
    }

    pub(super) fn reload_ui_history(&mut self) {
        let result = self.ui_history_persistence.reload(
            config::Config::ui_history_path(),
            &mut self.command_palette,
            &mut self.search_state,
        );
        match result {
            Ok(()) => self.set_status("Reloaded palette and Find history from disk"),
            Err(notice) => self.set_status_for(notice, std::time::Duration::from_secs(12)),
        }
    }

    /// Save palette/search history until the first I/O or recovery failure.
    /// Paused windows keep the original file and a visible recovery notice.
    pub fn save_ui_history(&mut self) {
        if self.ui_history_persistence.is_paused() {
            return;
        }
        let snapshot = history_persistence::HistorySnapshot {
            version: 1,
            recent_commands: self.command_palette.recent_commands_snapshot(),
            search_history: self.search_state.history.iter().cloned().collect(),
        };
        if let Some(notice) = self
            .ui_history_persistence
            .save(&snapshot)
            .map(str::to_owned)
        {
            eprintln!("[HistoryPersistence] {notice}");
            self.set_status_for(notice, std::time::Duration::from_secs(12));
        }
    }

    pub fn flush_session_save(&mut self) {
        if self.session_save_pending && std::time::Instant::now() >= self.session_save_deadline {
            self.session_save_pending = false;
            // Only the process holding the instance lock owns the shared
            // snapshot. A secondary window must not overwrite the primary
            // instance's complete session list when it exits or changes tabs.
            if self._lock_file.is_none() || self.session_persistence_blocked {
                return;
            }
            let result = save_resolved_session_snapshot(
                self.config.resolved_session_history_path(),
                |path| {
                    let snapshot = self.current_sessions_snapshot();
                    snapshot.save(path)?;
                    if self.config.restore_session
                        && jterm_core::execution_journal::output_capture_enabled()
                    {
                        self.pane_history.bind_layout(path, &snapshot);
                    }
                    Ok(())
                },
            );
            if let Err(error) = result {
                use std::io::Write;
                let diagnostic = crate::review_text::bound_toast_text(error.to_string());
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "[SessionPersistence] Failed to save: {diagnostic}"
                );
                if session_save_notice_slot_available(
                    &self.status_message,
                    self.status_expires_at,
                    std::time::Instant::now(),
                ) {
                    self.set_status_for(
                        SESSION_SAVE_FAILURE_STATUS,
                        std::time::Duration::from_secs(12),
                    );
                }
            }
        }
    }

    pub fn check_config_hot_reload(&mut self, ctx: &eframe::egui::Context) {
        let now = std::time::Instant::now();
        if now.duration_since(self.config_last_check) < std::time::Duration::from_secs(2) {
            return;
        }
        self.config_last_check = now;

        let disk_revision = match config::Config::current_revision() {
            Ok(revision) => revision,
            Err(error) => {
                eprintln!("[Config] Hot-reload read error: {error}");
                self.set_status_for(
                    format!("Config is temporarily unreadable; keeping current values: {error}"),
                    std::time::Duration::from_secs(6),
                );
                return;
            }
        };
        if self.config.observed_revision() == Some(&disk_revision) {
            return;
        }

        // A settings panel owns a stable editing surface. If the user saves
        // it after an external edit, the exact-revision CAS below rejects the
        // stale write instead of silently merging or overwriting fields.
        if self.config_panel.is_open {
            return;
        }

        if self.config_save_pending {
            self.config_save_pending = false;
            self.config.revision = Some(disk_revision);
            self.config.load_error = Some(
                "config changed outside this window while local edits were pending; reset or edit the file again before saving"
                    .to_string(),
            );
            self.set_status_for(
                "Config changed on disk while local edits were pending; automatic writes stopped",
                std::time::Duration::from_secs(8),
            );
            return;
        }

        let config_path = match config::Config::config_path() {
            Ok(path) => path,
            Err(error) => {
                self.set_status_for(
                    format!("Could not locate the config file: {error}"),
                    std::time::Duration::from_secs(6),
                );
                return;
            }
        };
        match config::Config::from_revision(&config_path, &disk_revision) {
            Ok(new_config) => {
                let notes = self.apply_hot_reload(new_config, ctx);
                eprintln!("[Config] Hot-reloaded from {}", config_path.display());
                if notes.is_empty() {
                    self.set_status("Config hot-reloaded");
                } else {
                    for note in &notes {
                        eprintln!("[Config] WARNING: {note}");
                    }
                    self.set_status_for(
                        format!("Config reloaded ({} settings adjusted)", notes.len()),
                        std::time::Duration::from_secs(5),
                    );
                }
            }
            Err(error) => {
                eprintln!("[Config] Hot-reload parse error: {error}");
                self.set_status_for(
                    config_hot_reload_error_status(&error),
                    std::time::Duration::from_secs(6),
                );
                self.config.revision = Some(disk_revision);
                self.config.load_error = Some(error);
            }
        }
    }

    fn apply_hot_reload(
        &mut self,
        mut new: config::Config,
        ctx: &eframe::egui::Context,
    ) -> Vec<String> {
        let mut notes = Vec::new();
        if self.agent_runtime.has_any_activity() && !new.experimental_task_sidebar {
            new.experimental_task_sidebar = true;
            notes.push(
                "Tasks remains enabled while native work is active; turn it off after cleanup"
                    .to_string(),
            );
        }
        let font_changed = new.font_family != self.config.font_family
            || new.font_backend != self.config.font_backend
            || (new.font_size - self.config.font_size).abs() > 0.01
            || (new.font_weight - self.config.font_weight).abs() > 0.01
            || (new.font_sharpness - self.config.font_sharpness).abs() > 0.01
            || (new.line_spacing - self.config.line_spacing).abs() > 0.01
            || new.subpixel_rendering != self.config.subpixel_rendering
            || new.font_ligatures != self.config.font_ligatures;

        if new.theme != self.config.theme {
            if let Some(theme) = crate::theme::Theme::get_theme(&new.theme) {
                self.current_theme = theme;
            } else {
                notes.push(format!(
                    "theme '{}' was not found; keeping '{}'",
                    new.theme, self.config.theme
                ));
                new.theme = self.config.theme.clone();
            }
        }

        if font_changed {
            self.renderer.invalidate_font_cache();
            for pr in &mut self.pane_renderers {
                pr.invalidate_font_cache();
            }
        }

        let configured_shell = std::env::var("EMBER_SHELL").ok().or(new.shell.clone());
        self.session_manager.set_configured_shell(configured_shell);
        // A toggled bottom bar changes the height left for the grid; re-grid
        // the PTY at once instead of waiting for the next natural resize.
        if new.bottom_bar != self.config.bottom_bar {
            self.force_resize_session = true;
        }
        self.config = new;
        self.config_panel.sync_from_config(&self.config);
        self.apply_runtime_config(ctx);
        notes
    }
}

#[cfg(test)]
mod config_hot_reload_status_tests {
    use super::config_hot_reload_error_status;

    #[test]
    fn session_save_notice_preserves_active_and_repeated_notices() {
        let now = std::time::Instant::now();
        let later = now + std::time::Duration::from_secs(12);
        assert!(super::session_save_notice_slot_available("", None, now));
        assert!(super::session_save_notice_slot_available(
            "expired",
            Some(now),
            now
        ));
        assert!(!super::session_save_notice_slot_available(
            "newer unrelated error",
            Some(later),
            now
        ));
        assert!(!super::session_save_notice_slot_available(
            "persistent unrelated error",
            None,
            now
        ));
        assert!(!super::session_save_notice_slot_available(
            super::SESSION_SAVE_FAILURE_STATUS,
            Some(later),
            now
        ));
    }

    #[test]
    fn session_save_propagates_path_and_writer_failures_without_io() {
        let missing =
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "synthetic path failure").into());
        let error = super::save_resolved_session_snapshot(missing, |_| {
            panic!("path failure must not attempt a write")
        })
        .unwrap_err();
        assert!(error.to_string().contains("synthetic path failure"));
        let path = std::path::PathBuf::from("/synthetic/session.json");
        let error = super::save_resolved_session_snapshot(Ok(path.clone()), |actual| {
            assert_eq!(actual, path.as_path());
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "synthetic write failure",
            )
            .into())
        })
        .unwrap_err();
        assert!(error.to_string().contains("synthetic write failure"));
        assert!(super::save_resolved_session_snapshot(Ok(path), |_| Ok(())).is_ok());
    }

    #[test]
    fn parse_error_toast_bounds_long_unicode_diagnostics() {
        let shown = config_hot_reload_error_status(&"界".repeat(4096));
        assert!(shown.len() <= crate::review_text::MAX_TOAST_BYTES);
        assert!(shown.starts_with("Config parse failed; keeping previous config: "));
    }

    #[test]
    fn parse_error_toast_exposes_display_controls_without_their_effect() {
        let shown = config_hot_reload_error_status("line\n\u{202e}spoof\t\x1b");
        assert!(!shown.chars().any(char::is_control));
        assert!(!shown.contains('\u{202e}'));
        assert!(shown.contains("line"));
        assert!(shown.contains("spoof"));
    }

    #[test]
    fn short_parse_error_keeps_its_explanation() {
        assert_eq!(
            config_hot_reload_error_status("expected string"),
            "Config parse failed; keeping previous config: expected string"
        );
    }

    #[test]
    fn actual_hot_reload_parse_branch_uses_the_safe_status_path() {
        let source = include_str!("window.rs");
        let branch = source
            .split_once(r#"eprintln!("[Config] Hot-reload parse error: {error}");"#)
            .expect("actual parse-error branch")
            .1
            .split_once("self.config.revision")
            .expect("parse-error revision adoption")
            .0;
        assert!(branch.contains("self.set_status_for("));
        assert!(branch.contains("config_hot_reload_error_status(&error)"));
        assert!(!branch.contains("self.status_message ="));
    }
}

#[cfg(test)]
mod tests {
    use super::{safe_window_title, sessions_snapshot_for_persistence};

    #[test]
    fn config_save_retry_backs_off_without_forgetting_failure_chain() {
        let mut retry = super::ConfigSaveRetry::default();
        let error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        for expected_ms in [500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000] {
            assert_eq!(
                retry.failed(&error),
                Some(std::time::Duration::from_millis(expected_ms))
            );
            assert!(!retry.paused);
        }
        for _ in 0..300 {
            assert_eq!(
                retry.failed(&error),
                Some(std::time::Duration::from_secs(30))
            );
        }
        assert_eq!(retry.failures, u8::MAX);
    }

    #[test]
    fn config_save_retry_pauses_deterministic_errors_until_explicit_edit() {
        for kind in [
            std::io::ErrorKind::FileTooLarge,
            std::io::ErrorKind::InvalidInput,
            std::io::ErrorKind::InvalidData,
            std::io::ErrorKind::Unsupported,
            std::io::ErrorKind::AlreadyExists,
        ] {
            let mut retry = super::ConfigSaveRetry::default();
            assert_eq!(retry.failed(&std::io::Error::from(kind)), None);
            assert!(retry.paused);
            assert_eq!(retry.failures, 1);
        }
        let deterministic: Box<dyn std::error::Error> = "serialization failed".into();
        let mut retry = super::ConfigSaveRetry::default();
        assert_eq!(retry.failed(deterministic.as_ref()), None);
        assert!(retry.paused);
        retry = super::ConfigSaveRetry::default();
        assert!(!retry.paused);
        assert_eq!(retry.failures, 0);
    }

    #[test]
    fn empty_or_control_only_osc_title_uses_a_safe_fallback() {
        assert_eq!(safe_window_title("", "~/work — Ember"), "~/work — Ember");
        assert_eq!(safe_window_title("\u{1b}\u{202e}", ""), "Ember");
    }

    #[test]
    fn terminal_title_is_single_line_bidi_safe_and_bounded() {
        assert_eq!(
            safe_window_title(" build\n\u{202e}done\t now ", "fallback"),
            "build done now"
        );
        let long = "界".repeat(300);
        let title = safe_window_title(&long, "fallback");
        assert_eq!(title.chars().count(), 201);
        assert!(title.ends_with('…'));
    }

    fn interactive_fixture_session(name: &str) -> (crate::session::Session, String, egui::Context) {
        let repaint = egui::Context::default();
        let session_id = format!("test-{name}-{}", uuid::Uuid::new_v4());
        let shell = crate::shell::ShellSession::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            Some(&session_id),
            Some("/bin/sh"),
            None,
            crate::runtime_wake::egui_wake(repaint.clone()),
        )
        .expect("interactive fixture shell starts");
        let session = crate::session::Session::new_with_session_id(
            name.to_string(),
            Vec::new(),
            std::sync::Arc::new(parking_lot::Mutex::new(
                crate::terminal::TerminalState::new(80, 24),
            )),
            shell,
            session_id.clone(),
        );
        (session, session_id, repaint)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn window_close_distinguishes_real_command_root_from_interactive_shell() {
        use std::time::{Duration, Instant};
        let (first, _, repaint) = interactive_fixture_session("close-role");
        let mut manager =
            crate::session_manager::SessionManager::new(first, repaint, Some("/bin/sh".into()));
        let command = manager
            .new_command_session_in_cwd(
                "owned command".into(),
                vec!["/bin/sleep".into(), "30".into()],
                std::path::Path::new("/tmp"),
                80,
                24,
                100,
            )
            .unwrap();
        for session in manager.sessions() {
            let deadline = Instant::now() + Duration::from_secs(3);
            while session.shell.foreground_pgid() != Some(session.get_shell_pid()) {
                assert!(
                    Instant::now() < deadline,
                    "real PTY root never gained foreground"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let interactive = &manager.sessions()[0];
        // Exec and a single Idle observation do not prove startup helpers have
        // settled: the next process scan can legitimately see attached work.
        // Wait on the actual close predicate, not an earlier partial snapshot.
        // This is fixture synchronization only; production stays fail-closed.
        let wait_for_unblocked_interactive = || {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let blocker = super::session_window_close_blocker(interactive);
                if blocker.is_none() {
                    assert!(
                        interactive.shell.matches_interactive_shell_program(),
                        "fixture must still be a live interactive shell, not an exited child"
                    );
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "interactive fixture did not settle; last close blocker: {blocker:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        assert!(
            super::session_window_close_blocker(interactive).is_some(),
            "an uninstrumented live shell does not prove idle"
        );
        interactive
            .terminal
            .lock()
            .process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        wait_for_unblocked_interactive();
        interactive.terminal.lock().note_user_input(b"read value\r");
        assert!(
            super::session_window_close_blocker(interactive).is_some(),
            "accepted submit cannot race the C marker"
        );
        interactive
            .terminal
            .lock()
            .process_input(b"read value\r\n\x1b]133;C\x07");
        assert!(
            super::session_window_close_blocker(interactive).is_some(),
            "a builtin can execute in the shell's own foreground group"
        );
        interactive
            .terminal
            .lock()
            .process_input(b"\x1b]133;D;0\x07");
        assert!(super::session_window_close_blocker(interactive).is_some());
        interactive
            .terminal
            .lock()
            .process_input(b"\r\n\x1b]133;A\x07$ \x1b]133;B\x07");
        wait_for_unblocked_interactive();
        let owned = &manager.sessions()[command.session_index];
        assert_eq!(
            owned.purpose,
            crate::session::SessionPurpose::EphemeralCommand
        );
        assert!(super::session_window_close_blocker(owned).is_some());
        let pid = owned.get_shell_pid();
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let deadline = Instant::now() + Duration::from_secs(3);
        while jterm_core::process::process_stat_result(pid).is_ok_and(|state| state.is_live()) {
            assert!(Instant::now() < deadline, "fixture command did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(super::session_window_close_blocker(owned).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn window_close_checks_actual_exec_even_with_a_forged_empty_prompt() {
        use std::time::{Duration, Instant};
        let (session, _, _) = interactive_fixture_session("close-exec");
        session.shell.write(b"exec /bin/sleep 30\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while session.shell.matches_interactive_shell_program() {
            assert!(Instant::now() < deadline, "real exec did not replace shell");
            std::thread::sleep(Duration::from_millis(10));
        }
        session
            .terminal
            .lock()
            .process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        assert!(session.terminal.lock().prompt_input_is_empty());
        assert!(
            super::session_window_close_blocker(&session).is_some(),
            "PTY output cannot make the exec process an idle shell"
        );
    }

    #[test]
    fn task_terminal_tabs_are_pruned_from_session_snapshots() {
        let (first, first_id, repaint) = interactive_fixture_session("interactive");
        let mut manager =
            crate::session_manager::SessionManager::new(first, repaint, Some("/bin/sh".into()));

        // 任务终端：Agent CLI 走精确 argv，purpose 是 EphemeralCommand。
        let task = manager
            .new_command_session_in_cwd(
                "Agent".to_string(),
                vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "exit 0".to_string(),
                ],
                std::path::Path::new("/tmp"),
                80,
                24,
                100,
            )
            .expect("task terminal session starts");
        assert_eq!(task.session_index, 1);
        assert!(manager.switch_session(task.session_index));
        // 交互会话插到任务终端之后：全局下标 [S0, T1, S2]，过滤后 [S0, S2]。
        let second = manager
            .new_session_in_cwd(None, None, std::path::Path::new("/tmp"), 80, 24, 100)
            .expect("second interactive session starts");
        assert_eq!(second.session_index, 2);
        assert!(manager.switch_session(second.session_index));
        let second_id = manager.sessions()[second.session_index]
            .metadata
            .session_id
            .clone();

        let mut tabs = crate::tab_manager::TabManager::new(0);
        tabs.insert_tab_after_active(task.session_index);
        tabs.insert_tab_after_active(second.session_index);

        let snapshot = sessions_snapshot_for_persistence(&manager, &tabs);

        // 任务终端的会话与 tab 都不进快照……
        assert_eq!(snapshot.sessions.len(), 2);
        assert_eq!(
            snapshot.sessions[1].session_id.as_deref(),
            Some(second_id.as_str())
        );
        assert_eq!(snapshot.tabs.len(), 2);
        // ……而夹在中间的 S2 的窗格映射到它自己的稳定 ID（不会被任务终端
        // 顶掉或错配）。
        assert_eq!(
            snapshot.tabs[0].root,
            crate::session_persistence::LayoutNodeSnapshot::Pane {
                session_id: first_id
            }
        );
        assert_eq!(
            snapshot.tabs[1].root,
            crate::session_persistence::LayoutNodeSnapshot::Pane {
                session_id: second_id
            }
        );
        // 活动下标全部重映射到过滤后的幸存空间。
        assert_eq!(snapshot.active_tab, Some(1));
        assert_eq!(snapshot.active_index, Some(1));

        // A transient pane in a split must not turn the surviving live shell
        // into an unprotected orphan, even when the transient pane has focus.
        assert!(tabs.toggle_private_title(2));
        tabs.set_active_presentation(crate::config::TerminalMode::Chat);
        assert!(tabs.move_single_pane_tab_to_split(
            task.session_index,
            second.session_index,
            crate::layout::PaneDropDirection::Right,
        ));
        assert!(manager.switch_session(task.session_index));
        let mixed = sessions_snapshot_for_persistence(&manager, &tabs);
        assert_eq!(mixed.sessions.len(), 2);
        assert_eq!(mixed.tabs.len(), 2);
        assert_eq!(mixed.tabs[1].root, snapshot.tabs[1].root);
        assert_eq!(
            mixed.tabs[1].focused_session_id,
            snapshot.tabs[1].focused_session_id
        );
        assert!(mixed.tabs[1].private_title);
        assert_eq!(
            mixed.tabs[1].presentation,
            Some(crate::config::TerminalMode::Chat)
        );
        assert_eq!(mixed.active_tab, Some(1));
        assert_eq!(mixed.active_index, Some(1));
        assert_eq!(tabs.active_focused_session(), Some(task.session_index));
    }
}
