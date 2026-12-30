//! An explicit sidebar action owns one short-lived request on the current
//! local PTY. Never infer an open from output, a title, or a remembered tab.
use crate::{
    codex_preview::{
        foreground_codex, open_system, Action, Feedback, Poll, Preview, Queue, Resume, Target,
        ZoomProfile,
    },
    session::Session,
    session_manager::{ProtocolResponseSender, SessionInputBarriers},
    terminal::{Color, HistoryProjection, ProjectedViewport, ProjectionCacheKey, TerminalState},
    ui::TerminalRenderer,
    TerminalApp,
};
use egui::{Event, Key, PointerButton, Pos2};
use jterm_protocol::terminal::Attachment;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct State {
    first_click: Option<CellClick>,
    pending: Option<Pending>,
    recent: Option<RecentPanel>,
    held: Vec<Key>,
    held_view: Option<Attachment>,
}

impl State {
    fn remember_keys(&mut self, held: Vec<Key>, session: &Session) {
        self.held_view = (!held.is_empty()).then(|| session.shell.view_ticket());
        self.held = held;
    }

    pub(crate) fn tracking(&self) -> bool {
        self.pending.is_some()
            || self
                .first_click
                .as_ref()
                .is_some_and(|click| click.at.elapsed() <= CellClick::INTERVAL)
    }
}

// A recent, verified panel can keep one Clear in order across a DEC 2026
// repaint. It cannot authorize a clipboard operation or a file read.
struct RecentPanel {
    view: Attachment,
    foreground: i32,
    panel: Preview,
    verified_grid: ProjectionCacheKey,
    at: Instant,
}

// The sync marker can invalidate a published viewport even when it
// changed no cells. Never read that stale viewport. Compare only counters
// captured from the verified complete grid. This may queue a Clear, but
// executing it still requires a fresh, fully restored panel.
fn unchanged_grid(key: ProjectionCacheKey, terminal: &TerminalState) -> bool {
    key.alt_screen
        && terminal.is_alt_buffer_active()
        && key.scroll_offset == 0
        && terminal.scroll_offset == 0
        && terminal.get_dimensions() == (key.columns, key.rows)
        && terminal.total_lines_scrolled == key.total_lines_scrolled
        && terminal.scrollback.len() == key.scrollback_len
        && terminal.row_versions.len() == key.rows
        && terminal.grid_version >= key.grid_version
        && terminal.row_versions.iter().all(|v| *v <= key.grid_version)
}

fn may_wait_for_clear(
    gesture: Gesture,
    synchronized: bool,
    age: Duration,
    retained: bool,
    owner: Resume,
) -> bool {
    synchronized
        && gesture == Gesture::Key(Action::Clear)
        && (age < Duration::from_millis(500) || retained)
        && owner != Resume::Cancel
}

struct CellClick {
    view: Attachment,
    cell: (usize, usize),
    at: Instant,
}

impl CellClick {
    const INTERVAL: Duration = Duration::from_millis(450);

    fn follows(&self, first: &Self) -> bool {
        self.view == first.view
            && self.cell == first.cell
            && self.at.saturating_duration_since(first.at) <= Self::INTERVAL
    }
}

struct Pending {
    view: Attachment,
    foreground: i32,
    preview: Preview,
    request: Request,
    // Presentation only. Preview owns the action deadline across both toggles.
    native_open_since: Option<Instant>,
    queue: Queue,
    overflow: bool,
}

enum Request {
    Path,
    Restoring(Option<Target>),
    Local(Feedback),
    ContinueQueue,
    ClearAfterRedraw,
}

impl Request {
    // A fully verified Open gesture belongs to the sidebar even when the
    // PTY rejects the first toggle. Do not leak "o" to the terminal, or
    // queue a control byte for a later foreground process.
    fn after_toggle(admitted: bool, native_open: bool) -> Option<Self> {
        if admitted {
            Some(Self::Path)
        } else if native_open {
            Some(Self::Local(Feedback::Notice(
                "Codex is busy. Focus the file sidebar and press o again.",
            )))
        } else {
            None
        }
    }

    fn awaiting_path(&self, owner: Resume) -> bool {
        owner == Resume::Ready && matches!(self, Self::Path | Self::Restoring(_))
    }

    fn show_progress(&self, open_since: Option<Instant>, owner: Resume, now: Instant) -> bool {
        self.awaiting_path(owner)
            && open_since
                .is_some_and(|start| now.duration_since(start) >= Duration::from_millis(600))
    }

    fn timeout_notice(&self, native_open: bool, owner: Resume) -> Option<&'static str> {
        (native_open && self.awaiting_path(owner)).then_some(
            "Preview timed out. If File path is visible, press Esc. Focus the file and press o again.",
        )
    }
}

// The longer wait is allowed only for files handled by our own read-only
// panel. Use the same predicate during path verification and final dispatch.
fn native_viewer_path(path: &std::path::Path) -> bool {
    !crate::codex_document::is_html(path)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Gesture {
    Key(Action),
    Held,
    Click(Pos2),
}

// An egui frame may contain several physical key/text pairs. Claim the
// whole frame only when every pair is a compatible shortcut. Keep unrelated
// Kitty releases, modified input, unowned repeats, paste and IME on the normal route.
struct Batch {
    first: Gesture,
    tail: Queue,
    overflow: bool,
    held: Vec<Key>,
}

fn batch(events: &[Event], mut held: Vec<Key>) -> Option<Batch> {
    let mut first = None;
    let mut pressed = None;
    let mut tail = Queue::default();
    let mut overflow = false;
    for event in events {
        match event {
            Event::Key {
                key,
                modifiers,
                pressed: true,
                repeat,
                ..
            } if modifiers.is_none()
                && pressed.is_none()
                && (!repeat || held.contains(key))
                && !matches!(first, Some(Gesture::Click(_))) =>
            {
                pressed = Some((*key, *repeat));
            }
            Event::Key {
                key,
                pressed: false,
                ..
            } => {
                let index = held.iter().position(|down| down == key)?;
                held.swap_remove(index);
            }
            Event::Text(text) if text.len() == 1 => {
                let (key, repeat) = pressed.take()?;
                if Key::from_name(text) != Some(key) {
                    return None;
                }
                let action = Action::key(text.chars().next()?)?;
                if repeat {
                    // A held Undo or Clear must never advance the queue.
                    // Only consume repeats paired with our own down event.
                    if !held.contains(&key) {
                        return None;
                    }
                    first.get_or_insert(Gesture::Held);
                    continue;
                }
                match first {
                    None | Some(Gesture::Held) => first = Some(Gesture::Key(action)),
                    Some(Gesture::Key(start)) if start.queueable() && action.queueable() => {
                        overflow |= !tail.push(action);
                    }
                    _ => return None,
                }
                if !held.contains(&key) {
                    held.push(key);
                }
            }
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers,
            } if modifiers.is_none() && pressed.is_none() && first.is_none() => {
                first = Some(Gesture::Click(*pos));
            }
            Event::Key { .. }
            | Event::Text(_)
            | Event::PointerButton { pressed: true, .. }
            | Event::Ime(_)
            | Event::Paste(_)
            | Event::Copy
            | Event::Cut
            | Event::MouseWheel { .. }
            | Event::WindowFocused(false) => return None,
            _ => {}
        }
    }
    if pressed.is_some() {
        return None;
    }
    Some(Batch {
        first: first?,
        tail,
        overflow,
        held,
    })
}

// A synchronized redraw can show the cursor partway through the frame.
// Ownership survives that redraw, but only a complete frame with the cursor
// hidden can start or complete an action.
fn preview_context(terminal: &TerminalState) -> bool {
    terminal.host_window_focused()
        && terminal.is_alt_buffer_active()
        && terminal.preedit_text.is_empty()
}

fn screen(terminal: &mut TerminalState) -> Option<(String, ProjectedViewport)> {
    if !preview_context(terminal) || terminal.vt.sync_output.active || terminal.is_cursor_visible()
    {
        return None;
    }
    let frame = terminal.projected_viewport(HistoryProjection::identity(), false);
    if !frame.is_available() || frame.is_transformed() {
        return None;
    }
    let mut text = String::new();
    for (row, cells) in frame.cells().iter().enumerate() {
        for (col, cell) in cells.iter().enumerate() {
            if cell.flags.wide_continuation() {
                continue;
            }
            if cell.flags.concealed() {
                return None;
            }
            if let Some(cluster) = terminal.native_grapheme_paint_text(&frame, row, col).ok()? {
                text.push_str(cluster);
            } else {
                text.push(cell.character);
            }
        }
        text.push('\n');
    }
    Some((text, frame))
}

fn cell_style(frame: &ProjectedViewport, row: usize, col: usize) -> Option<(bool, bool, bool)> {
    let cell = frame.cells().get(row)?.get(col)?;
    Some((
        cell.flags.dim(),
        cell.background != Color::Default,
        cell.flags.inverse(),
    ))
}

// Use the same nonblocking foreground and ordering fence as Chat controls.
// In particular, never leave a delayed 'p' in a retry FIFO for another job.
fn preview_key(
    byte: u8,
    session: &Session,
    foreground: i32,
    barriers: &SessionInputBarriers,
    responses: &ProtocolResponseSender,
) -> bool {
    session.pending_input.is_empty()
        && !session.shell.output_finished()
        && barriers.try_admit_control(&session.metadata.session_id, None, responses, || {
            session
                .shell
                .try_write_control_byte(byte, |group| group == foreground)
        })
}

// The runtime probes tcgetpgrp with a try_lock. A transient miss while
// applying PTY output is not evidence of a new job. Only an existing
// transaction may wait; it must pass the native check again before acting.
fn pending_owner(native: Option<i32>, codex: Option<i32>, expected: i32) -> Resume {
    match native {
        _ if codex != Some(expected) => Resume::Cancel,
        Some(group) if group == expected => Resume::Ready,
        Some(_) => Resume::Cancel,
        None => Resume::Waiting,
    }
}

// A platform can report Copy or Cut without a corresponding Key event.
// Such an event cancels any pending clipboard write just like a fresh press.
fn needs_routing(events: &[Event]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            Event::Key { pressed: true, .. }
                | Event::Text(_)
                | Event::Ime(_)
                | Event::Paste(_)
                | Event::Copy
                | Event::Cut
                | Event::PointerButton { pressed: true, .. }
                | Event::MouseWheel { .. }
                | Event::WindowFocused(false)
        )
    })
}

pub(crate) fn route(
    state: &mut State,
    events: &[Event],
    pointer: Option<&TerminalRenderer>,
    session: &mut Session,
    barriers: &SessionInputBarriers,
    responses: &ProtocolResponseSender,
) -> Option<Gesture> {
    if !needs_routing(events) {
        for event in events {
            if let Event::Key {
                key,
                pressed: false,
                ..
            } = event
            {
                state.held.retain(|down| down != key);
            }
        }
        return None;
    }
    let first = state.first_click.take();
    // An unrelated gesture, focus change or replacement PTY cancels the
    // entire transaction. Never replay unverified bytes from a later frame.
    let pending = state.pending.take();
    let recent = state.recent.take();
    if state
        .held_view
        .take()
        .is_some_and(|view| view != session.shell.view_ticket())
    {
        state.held.clear();
    }
    let Batch {
        first: gesture,
        mut tail,
        held,
        overflow,
    } = batch(events, std::mem::take(&mut state.held))?;
    if !session.shell.view_attached() || session.shell.output_finished() {
        return None;
    }
    let mut terminal = session.terminal.lock();
    if !preview_context(&terminal) {
        return None;
    }
    if gesture == Gesture::Held {
        state.remember_keys(held, session);
        state.pending = pending;
        state.recent = recent;
        return Some(gesture);
    }
    let holding = session
        .terminal_presentation
        .holding_frame(&terminal, Instant::now());
    if let Some(mut pending) = pending {
        let Gesture::Key(action) = gesture else {
            return None;
        };
        if !action.queueable() || pending.view != session.shell.view_ticket() {
            return None;
        }
        let pid = session.get_shell_pid();
        if pending_owner(
            session.shell.foreground_pgid(),
            foreground_codex(pid),
            pending.foreground,
        ) == Resume::Cancel
        {
            return None;
        }
        let valid = if holding {
            // Buffer behind an existing transaction during either a sync
            // redraw or a retained resize frame. poll_codex_file will check
            // the published panel before performing any action.
            pending.preview.queueable() && !pending.preview.action_timed_out()
        } else {
            let (text, _) = screen(&mut terminal)?;
            pending.preview.can_enqueue(&text, pid)
        };
        if !valid {
            return None;
        }
        pending.overflow |= overflow;
        pending.overflow |= !pending.queue.push(action);
        while let Some(next) = tail.pop() {
            pending.overflow |= !pending.queue.push(next);
        }
        state.remember_keys(held, session);
        state.pending = Some(pending);
        return Some(gesture);
    }
    if holding {
        let prior = recent?;
        if prior.view != session.shell.view_ticket()
            || prior.panel.action_timed_out()
            || !may_wait_for_clear(
                gesture,
                terminal.vt.sync_output.active,
                prior.at.elapsed(),
                unchanged_grid(prior.verified_grid, &terminal),
                pending_owner(
                    session.shell.foreground_pgid(),
                    foreground_codex(session.get_shell_pid()),
                    prior.foreground,
                ),
            )
        {
            return None;
        }
        drop(terminal);
        // No incomplete row is examined. Later exports wait behind Clear
        // in exactly the same FIFO as a pending path request.
        state.remember_keys(held, session);
        state.pending = Some(Pending {
            view: prior.view,
            foreground: prior.foreground,
            preview: prior.panel,
            request: Request::ClearAfterRedraw,
            native_open_since: None,
            queue: tail,
            overflow,
        });
        return Some(gesture);
    }
    let action = match gesture {
        Gesture::Held => unreachable!(),
        Gesture::Key(action) => action,
        Gesture::Click(point) => {
            let renderer = pointer?;
            let rect = renderer
                .last_content_rect
                .filter(|rect| rect.contains(point))?;
            let (cols, rows) = terminal.get_dimensions();
            let (row, col) = crate::ui::grid_position_from_content(
                renderer.canvas_pointer_position(point),
                renderer.canvas_mapping_rect(rect),
                renderer.char_width,
                renderer.line_height,
                cols,
                rows,
            );
            let current = CellClick {
                view: session.shell.view_ticket(),
                cell: (row, col),
                at: Instant::now(),
            };
            let double = first.is_some_and(|first| current.follows(&first));
            if !double {
                // Let Codex focus the tab or highlight a line on first press.
                // Only the footer may have an explicit single-click action.
                state.first_click = Some(current);
                if row == 0 || row < rows.saturating_sub(8) {
                    return None;
                }
            }
            Action::Click { row, col, double }
        }
    };
    // Most keys in Command Center belong to Codex. Avoid projecting and
    // flattening the grid without a tab or the chooser's +.
    if !terminal
        .vt
        .screen
        .grid
        .row_slice(0)?
        .iter()
        .any(|c| c.character == '×' || (action == Action::Edit && c.character == '+'))
    {
        return None;
    }
    let (text, frame) = screen(&mut terminal)?;
    drop(terminal);
    let foreground = session.shell.foreground_pgid()?;
    let native_open = crate::codex_document::native_open(action);
    let pid = session.get_shell_pid();
    let mut preview = if native_open {
        Preview::begin_with_viewer(&text, pid, action, native_viewer_path)
    } else {
        Preview::begin(&text, pid, action)
    }?;
    if !preview.matches_foreground(foreground)
        || !preview.capture(|row, col| cell_style(&frame, row, col))
    {
        return None;
    }
    let request = if let Some(feedback) = session.codex_collection.local(&preview) {
        Request::Local(feedback)
    } else {
        let admitted = preview_key(
            preview.initial_byte(),
            session,
            foreground,
            barriers,
            responses,
        );
        Request::after_toggle(admitted, native_open)?
    };
    state.first_click = None;
    state.remember_keys(held, session);
    state.pending = Some(Pending {
        view: session.shell.view_ticket(),
        foreground,
        preview,
        request,
        native_open_since: native_open.then(Instant::now),
        queue: tail,
        overflow,
    });
    Some(gesture)
}

impl TerminalApp {
    fn copy_codex_text(&mut self, text: &str, message: &'static str) {
        match self
            .clipboard
            .as_ref()
            .map(|clipboard| clipboard.copy(text))
        {
            Some(Ok(())) => self.set_status(message),
            Some(Err(error)) => self.set_status(format!("Copy failed: {error}")),
            None => self.set_status("Clipboard is unavailable"),
        }
    }

    fn wait_for_preview(&mut self, ctx: &egui::Context, pending: Pending, owner: Resume) {
        // Paint only on frames that still own this request. Never replace a
        // status message or leave a timer behind on cancellation or tab change.
        if pending
            .request
            .show_progress(pending.native_open_since, owner, Instant::now())
            && !pending.preview.expired()
            && self.current_status_for_display().is_none()
        {
            egui::Area::new(egui::Id::new("codex_path_progress"))
                .order(egui::Order::Tooltip)
                .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -16.0))
                .interactable(false)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.label("Waiting for Codex to confirm the file path…");
                    });
                });
        }
        self.codex_file.pending = Some(pending);
        ctx.request_repaint_after(Duration::from_millis(32));
    }

    fn report_preview_timeout(&mut self, ctx: &egui::Context, pending: &Pending, owner: Resume) {
        if let Some(message) = pending
            .request
            .timeout_notice(pending.native_open_since.is_some(), owner)
        {
            self.set_status_for(message, Duration::from_secs(6));
            ctx.request_repaint();
        }
    }

    // Poll after PTY output and focus transitions. Keep the attachment
    // until the second p has actually restored the focused source panel.
    pub(crate) fn poll_codex_file(&mut self, ctx: &egui::Context) {
        if self
            .codex_file
            .recent
            .as_ref()
            .is_some_and(|prior| prior.panel.action_timed_out())
        {
            self.codex_file.recent = None;
        }
        let Some(mut pending) = self.codex_file.pending.take() else {
            return;
        };
        if self.terminal_input_blocked(ctx)
            || self.active_terminal_is_read_only()
            // The native sync watchdog can hold a frame for a full second.
            // Use the same original action deadline as route() and restored().
            // A later export cannot extend it or outlive the pending Clear.
            || (matches!(pending.request, Request::ClearAfterRedraw)
                && pending.preview.action_timed_out())
        {
            return;
        }
        let index = self.session_manager.active_index();
        let session = &self.session_manager.sessions()[index];
        if !session.shell.view_attached()
            || session.shell.view_ticket() != pending.view
            || session.shell.output_finished()
        {
            return;
        }
        let pid = session.get_shell_pid();
        let owner = pending_owner(
            session.shell.foreground_pgid(),
            foreground_codex(pid),
            pending.foreground,
        );
        if owner == Resume::Cancel {
            return;
        }
        let (text, frame) = {
            let mut terminal = session.terminal.lock();
            if !preview_context(&terminal) {
                return;
            }
            // Report timeouts only on the same live, focused attachment.
            // Never resume a request or toggle Codex after its deadline.
            if pending.preview.expired() {
                drop(terminal);
                return self.report_preview_timeout(ctx, &pending, owner);
            }
            if owner == Resume::Waiting
                || session
                    .terminal_presentation
                    .holding_frame(&terminal, Instant::now())
            {
                drop(terminal);
                return self.wait_for_preview(ctx, pending, owner);
            }
            let Some(frame) = screen(&mut terminal) else {
                // The cursor or projection can change during the first
                // toggle. Only wait for the matching path acknowledgement.
                if matches!(pending.request, Request::Path) && pending.preview.queueable() {
                    drop(terminal);
                    return self.wait_for_preview(ctx, pending, owner);
                }
                return;
            };
            frame
        };
        if matches!(pending.request, Request::Path) {
            let Some(responses) = self.session_manager.protocol_response_sender(index) else {
                return;
            };
            let result = pending
                .preview
                .poll(&text, pid, |row, col| cell_style(&frame, row, col));
            // Resolving an HTML path can shorten the deadline inside poll().
            // Do not send a late toggle, even to restore the reader.
            if pending.preview.expired() {
                return self.report_preview_timeout(ctx, &pending, owner);
            }
            match result {
                Poll::Waiting => return self.wait_for_preview(ctx, pending, owner),
                Poll::Cancel => return,
                Poll::ShowPath | Poll::Restore(_) => {}
            }
            if !preview_key(
                b'p',
                session,
                pending.foreground,
                &self.osc_paste_input_barriers,
                &responses,
            ) {
                if matches!(result, Poll::ShowPath) {
                    self.set_status("Codex is busy. Press e to edit the file.");
                    return;
                }
                return self.wait_for_preview(ctx, pending, owner);
            }
            let Poll::Restore(target) = result else {
                return self.wait_for_preview(ctx, pending, owner);
            };
            // Opening Vim or a viewer also changes focus. Only do so after
            // observing the original reader again on this attachment.
            pending.request = Request::Restoring(target);
            return self.wait_for_preview(ctx, pending, owner);
        }
        match pending.preview.restored(&text, pid) {
            Resume::Waiting => return self.wait_for_preview(ctx, pending, owner),
            Resume::Cancel => return,
            Resume::Ready => {}
        }

        ctx.request_repaint();
        let mut collected = false;
        let tick = Instant::now();
        let mut completed = usize::from(matches!(
            pending.request,
            Request::ClearAfterRedraw | Request::Local(_)
        ));
        let mut feedback = match pending.request {
            Request::Path => unreachable!(),
            Request::ContinueQueue => None,
            Request::ClearAfterRedraw => {
                // restored() just verified the same panel and foreground
                // on the current complete frame. Capture Clear afresh.
                let Some(mut clear) = Preview::begin(&text, pid, Action::Clear) else {
                    return;
                };
                if !clear.matches_foreground(pending.foreground)
                    || !clear.capture(|row, col| cell_style(&frame, row, col))
                {
                    return;
                }
                let session = self.session_manager.get_active_session_mut();
                let Some(feedback) = session.codex_collection.local(&clear) else {
                    return;
                };
                Some(feedback)
            }
            Request::Local(feedback) => Some(feedback),
            Request::Restoring(target) => Some(match target {
                // The pinned reader classifies some previewable files as Vim
                // targets. Only explicit open gestures use the inspector. Keep
                // editing, gutter jumps, folder actions and HTML unchanged.
                Some(Target::Vim(path, _) | Target::System(path))
                    if pending.native_open_since.is_some() && native_viewer_path(&path) =>
                {
                    self.local_preview_panel
                        .open_codex_file(session.metadata.session_id.clone(), path);
                    return;
                }
                Some(Target::Vim(path, start)) => {
                    return self.open_vim9_from_terminal(
                        jterm_core::vim9::Vim9EntryRequest::user_action(path),
                        None,
                        start,
                    );
                }
                Some(Target::System(path)) => {
                    if let Err(error) = open_system(&path, ZoomProfile::Percent) {
                        self.set_status(format!("Could not open Codex preview: {error}"));
                    }
                    return;
                }
                Some(Target::Notice(message)) => Feedback::Notice(message),
                Some(Target::Collect(excerpt)) => {
                    let session = self.session_manager.get_active_session_mut();
                    collected = true;
                    Feedback::Notice(session.codex_collection.add(excerpt))
                }
                Some(Target::Copy { text, message }) => Feedback::Copy { text, message },
                None => Feedback::Notice("Codex did not display a complete local file path"),
            }),
        };

        // A local-only preview stores the panel identity without retaining
        // the selected rows, resolved path or clipboard payload.
        if pending.preview.queueable() {
            self.codex_file.recent =
                Preview::begin(&text, pid, Action::Clear).map(|panel| RecentPanel {
                    view: pending.view.clone(),
                    foreground: pending.foreground,
                    verified_grid: frame.key(),
                    at: Instant::now(),
                    panel,
                });
        }
        // Re-capture each selection on the restored grid. A later notice
        // (for example Clear) must not discard the previous clipboard write.
        let mut copy = None;
        let mut message = None;
        let overflow = pending.overflow;
        loop {
            if let Some(result) = feedback.take() {
                match result {
                    Feedback::Notice(status) => message = Some(status),
                    Feedback::Copy {
                        text,
                        message: status,
                    } => {
                        copy = Some((text, status));
                        message = None;
                    }
                }
            }
            // Publish this frame's feedback before yielding. New keys join
            // the same FIFO and the next repaint must verify ownership again.
            if completed > 0
                && !pending.queue.is_empty()
                && Queue::yield_frame(completed, tick.elapsed())
            {
                pending.request = Request::ContinueQueue;
                pending.overflow = false;
                self.codex_file.pending = Some(pending);
                break;
            }
            let Some(action) = pending
                .queue
                .pop_after_capture(std::mem::take(&mut collected))
            else {
                break;
            };
            let Some(mut preview) = Preview::begin(&text, pid, action) else {
                break;
            };
            if !preview.matches_foreground(pending.foreground)
                || !preview.capture(|row, col| cell_style(&frame, row, col))
            {
                break;
            }
            let session = self.session_manager.get_active_session_mut();
            if let Some(local) = session.codex_collection.local(&preview) {
                completed += 1;
                feedback = Some(local);
                continue;
            }
            let Some(responses) = self.session_manager.protocol_response_sender(index) else {
                break;
            };
            let session = &self.session_manager.sessions()[index];
            if preview_key(
                preview.initial_byte(),
                session,
                pending.foreground,
                &self.osc_paste_input_barriers,
                &responses,
            ) {
                pending.request = Request::Path;
                pending.preview = preview;
                pending.overflow = false;
                self.codex_file.recent = None;
                self.wait_for_preview(ctx, pending, owner);
            } else {
                message = Some("Codex is busy. Try again.");
            }
            break;
        }
        if let Some((text, status)) = copy {
            self.copy_codex_text(&text, status);
        }
        if overflow {
            self.set_status("Codex preview queue full. Try again.");
        } else if let Some(status) = message {
            self.set_status_for(status.replace('\n', "  |  "), Duration::from_secs(8));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{ImeEvent, Modifiers};

    #[test]
    fn a_busy_verified_open_returns_only_feedback_without_replaying_input() {
        assert!(matches!(
            Request::after_toggle(false, true),
            Some(Request::Local(Feedback::Notice(message))) if message.contains("press o")
        ));
        assert!(Request::after_toggle(false, false).is_none());
        for native in [false, true] {
            assert!(matches!(
                Request::after_toggle(true, native),
                Some(Request::Path)
            ));
        }
    }

    #[test]
    fn native_wait_excludes_external_html_for_both_editor_and_desktop_targets() {
        use std::path::Path;
        for path in ["index.html", "page.HtM", "report.XHTML"] {
            assert!(!native_viewer_path(Path::new(path)));
        }
        for path in ["main.rs", "book.cbz", "photo.png", "report.html.txt"] {
            assert!(native_viewer_path(Path::new(path)));
        }
    }

    #[test]
    fn path_progress_is_delayed_and_requires_a_verified_native_open() {
        let start = Instant::now();
        let due = start + Duration::from_millis(600);
        for request in [Request::Path, Request::Restoring(None)] {
            assert!(!request.show_progress(
                Some(start),
                Resume::Ready,
                due - Duration::from_millis(1)
            ));
            assert!(request.show_progress(Some(start), Resume::Ready, due));
            assert!(!request.show_progress(None, Resume::Ready, due));
            for owner in [Resume::Cancel, Resume::Waiting] {
                assert!(!request.show_progress(Some(start), owner, due));
            }
        }
        for request in [
            Request::ContinueQueue,
            Request::ClearAfterRedraw,
            Request::Local(Feedback::Notice("Busy")),
        ] {
            assert!(!request.show_progress(Some(start), Resume::Ready, due));
        }
    }

    #[test]
    fn only_an_open_waiting_on_its_verified_owner_reports_a_timeout() {
        for request in [Request::Path, Request::Restoring(None)] {
            let message = request.timeout_notice(true, Resume::Ready).unwrap();
            assert!(message.contains("Esc") && message.contains("press o"));
            assert!(request.timeout_notice(false, Resume::Ready).is_none());
            for owner in [Resume::Cancel, Resume::Waiting] {
                assert!(request.timeout_notice(true, owner).is_none());
            }
        }
        assert!(Request::ContinueQueue
            .timeout_notice(true, Resume::Ready)
            .is_none());
        assert!(Request::ClearAfterRedraw
            .timeout_notice(true, Resume::Ready)
            .is_none());
    }

    #[test]
    fn only_clear_can_wait_on_a_recent_panel_during_synchronized_output() {
        let clear = Gesture::Key(Action::Clear);
        let current = Duration::from_millis(42);
        for owner in [Resume::Ready, Resume::Waiting] {
            assert!(may_wait_for_clear(clear, true, current, false, owner));
            assert!(!may_wait_for_clear(clear, false, current, true, owner));
            assert!(!may_wait_for_clear(
                clear,
                true,
                Duration::from_millis(500),
                false,
                owner
            ));
            assert!(may_wait_for_clear(
                clear,
                true,
                Duration::from_millis(650),
                true,
                owner
            ));
            for action in [Action::Add, Action::Links, Action::Bundle, Action::Undo] {
                assert!(!may_wait_for_clear(
                    Gesture::Key(action),
                    true,
                    current,
                    true,
                    owner
                ));
            }
        }
        assert!(!may_wait_for_clear(
            clear,
            true,
            current,
            true,
            Resume::Cancel
        ));
    }

    #[test]
    fn older_clear_accepts_a_sync_marker_but_never_an_intervening_edit() {
        let mut t = TerminalState::new(12, 4);
        t.set_host_window_focused(true);
        t.process_batch(b"\x1b[?1049h\x1b[?25lpreview");
        let key = screen(&mut t).unwrap().1.key();
        t.process_batch(b"\x1b[?2026h");
        assert!(unchanged_grid(key, &t));
        let mut different = key;
        different.columns += 1;
        assert!(!unchanged_grid(different, &t));
        different = key;
        different.alt_screen = false;
        assert!(!unchanged_grid(different, &t));
        t.process_batch(b"\rchanged");
        assert!(!unchanged_grid(key, &t));
    }

    fn gesture(events: &[Event]) -> Option<Gesture> {
        batch(events, Vec::new()).map(|batch| batch.first)
    }

    #[test]
    fn busy_pty_may_wait_but_can_never_authorize_a_pending_action() {
        assert_eq!(pending_owner(None, Some(42), 42), Resume::Waiting);
        assert_eq!(pending_owner(Some(42), Some(42), 42), Resume::Ready);
        for (native, procfs) in [
            (None, None),
            (None, Some(41)),
            (Some(41), Some(42)),
            (Some(42), None),
            (Some(42), Some(41)),
        ] {
            assert_eq!(pending_owner(native, procfs, 42), Resume::Cancel);
        }
    }

    #[test]
    fn only_adjacent_adds_after_a_restored_collection_share_the_capture() {
        let mut queue = Queue::default();
        for ch in "aawzaauaa".chars() {
            assert!(queue.push(Action::key(ch).unwrap()));
        }
        assert_eq!(queue.pop_after_capture(true), Some(Action::Bundle));
        assert_eq!(queue.pop_after_capture(false), Some(Action::Clear));
        assert_eq!(queue.pop_after_capture(false), Some(Action::Add));
        assert_eq!(queue.pop_after_capture(true), Some(Action::Undo));
        assert_eq!(queue.pop_after_capture(false), Some(Action::Add));
        // A failed capture must leave the following Add eligible for retry.
        assert_eq!(queue.pop_after_capture(false), Some(Action::Add));
        assert!(queue.is_empty());
    }

    #[test]
    fn paired_shortcuts_keep_order_across_frames_and_reject_mixed_batches() {
        let key = |key, pressed| Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let sequence = |keys: &str| {
            keys.chars()
                .flat_map(|ch| {
                    let text = ch.to_string();
                    let k = Key::from_name(&text).unwrap();
                    [key(k, true), Event::Text(text), key(k, false)]
                })
                .collect::<Vec<_>>()
        };
        let first = batch(&sequence("a")[..2], Vec::new()).unwrap();
        let mut next = vec![key(Key::A, false)];
        next.extend(sequence("azl0a9uwaa"));
        let mut parsed = batch(&next, first.held).unwrap();
        assert_eq!(parsed.first, Gesture::Key(Action::Add));
        for ch in "zl0a9uwaa".chars() {
            assert_eq!(parsed.tail.pop(), Action::key(ch));
        }
        assert!(parsed.tail.is_empty() && !parsed.overflow && parsed.held.is_empty());
        for mixed in ["ao", "ea", "ap", "azm"] {
            assert!(batch(&sequence(mixed), Vec::new()).is_none());
        }
        assert!(batch(&next, Vec::new()).is_none());
        let full = batch(&sequence(&"a".repeat(Queue::LIMIT + 2)), Vec::new()).unwrap();
        assert!(full.overflow);
        assert_eq!(full.tail.len(), Queue::LIMIT);
    }

    #[test]
    fn held_preview_key_cannot_repeat_undo_or_cancel_the_following_copy() {
        let key = |key, pressed, repeat| Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat,
            modifiers: Modifiers::NONE,
        };
        let repeated = [key(Key::U, true, true), Event::Text("u".into())];
        assert!(batch(&repeated, Vec::new()).is_none());
        let hold = batch(&repeated, vec![Key::U]).unwrap();
        assert_eq!(hold.first, Gesture::Held);
        assert!(hold.tail.is_empty());
        let mut events = repeated.to_vec();
        events.extend([
            key(Key::U, false, false),
            key(Key::W, true, false),
            Event::Text("w".into()),
            key(Key::W, false, false),
        ]);
        let copy = batch(&events, hold.held).unwrap();
        assert_eq!(copy.first, Gesture::Key(Action::Bundle));
        assert!(copy.held.is_empty() && copy.tail.is_empty());
        let mut same = vec![key(Key::U, true, false), Event::Text("u".into())];
        same.extend(events);
        let mut undo = batch(&same, Vec::new()).unwrap();
        assert_eq!(undo.first, Gesture::Key(Action::Undo));
        assert_eq!(undo.tail.pop(), Some(Action::Bundle));
        assert!(undo.tail.is_empty());
    }

    #[test]
    fn double_click_requires_same_cell_and_live_view() {
        let now = Instant::now();
        let click = |row, col, generation, delay| CellClick {
            view: Attachment {
                session: "codex".into(),
                epoch: 3,
                generation,
            },
            cell: (row, col),
            at: now + Duration::from_millis(delay),
        };
        for row in [0, 9] {
            let first = click(row, 73, 1, 0);
            assert!(click(row, 73, 1, 190).follows(&first));
            assert!(!click(row, 73, 1, 451).follows(&first));
            assert!(!click(row, 74, 1, 190).follows(&first));
            assert!(!click(row + 1, 73, 1, 190).follows(&first));
            assert!(!click(row, 73, 2, 190).follows(&first));
        }
    }

    #[test]
    fn key_actions_require_matching_plain_text() {
        for ch in "oefvtsbdyxrhawlinguz0123456789".chars() {
            let action = Action::key(ch).expect("known preview shortcut");
            let text = ch.to_string();
            let key = Key::from_name(&text).unwrap();
            let press = Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            };
            assert_eq!(
                gesture(&[press.clone(), Event::Text(text.clone())]),
                Some(Gesture::Key(action))
            );
            if ch.is_ascii_alphabetic() {
                assert_eq!(
                    gesture(&[press.clone(), Event::Text(text.to_uppercase())]),
                    None
                );
            }
            assert_eq!(gesture(&[press.clone(), Event::Text(text.repeat(2))]), None);
            let mismatch = if key == Key::E { "f" } else { "e" };
            assert_eq!(gesture(&[press, Event::Text(mismatch.into())]), None);
        }
    }

    #[test]
    fn standalone_clipboard_gestures_interrupt_pending_preview_input() {
        assert!(!needs_routing(&[]));
        for event in [Event::Copy, Event::Cut, Event::Paste("a".into())] {
            let events = [event];
            assert!(needs_routing(&events));
            assert_eq!(gesture(&events), None);
        }
    }

    #[test]
    fn only_complete_plain_actions_can_claim_the_input_batch() {
        let key = |modifiers, pressed, repeat| Event::Key {
            key: Key::O,
            physical_key: Some(Key::O),
            pressed,
            repeat,
            modifiers,
        };
        let press = key(Modifiers::NONE, true, false);
        let text = Event::Text("o".into());
        let release = key(Modifiers::NONE, false, false);
        let click = |modifiers| Event::PointerButton {
            pos: Pos2::ZERO,
            button: PointerButton::Primary,
            pressed: true,
            modifiers,
        };
        assert_eq!(
            gesture(&[press.clone(), text.clone(), release]),
            Some(Gesture::Key(Action::Open))
        );
        assert_eq!(
            gesture(&[click(Modifiers::NONE)]),
            Some(Gesture::Click(Pos2::ZERO))
        );
        for events in [
            vec![press.clone()],
            vec![text.clone()],
            vec![key(Modifiers::SHIFT, true, false), text.clone()],
            vec![key(Modifiers::NONE, true, true), text.clone()],
            vec![press.clone(), Event::Text("O".into())],
            vec![press.clone(), text.clone(), Event::WindowFocused(false)],
            vec![press.clone(), text.clone(), Event::Paste("o".into())],
            vec![press.clone(), text.clone(), Event::Copy],
            vec![press.clone(), text.clone(), Event::Cut],
            vec![press.clone(), text.clone(), Event::Text("k".into())],
            vec![press, text, click(Modifiers::NONE)],
            vec![Event::Ime(ImeEvent::Commit("o".into()))],
            vec![click(Modifiers::CTRL)],
            vec![click(Modifiers::NONE), Event::Text("e".into())],
        ] {
            assert_eq!(gesture(&events), None, "{events:?}");
        }
    }

    #[test]
    fn synchronized_cursor_changes_keep_ownership_but_never_authorize_an_action() {
        let mut t = TerminalState::new(12, 4);
        t.set_host_window_focused(true);
        t.process_input(b"\x1b[?1049h\x1b[?25h\x1b[?2026h");
        assert!(crate::session::TerminalPresentation::default().holding_frame(&t, Instant::now()));
        assert!(preview_context(&t));
        assert!(screen(&mut t).is_none());
        t.set_host_window_focused(false);
        assert!(!preview_context(&t));
        t.set_host_window_focused(true);
        t.process_input(b"\x1b[?2026l");
        assert!(screen(&mut t).is_none());
        t.process_input(b"\x1b[?25l");
        assert!(screen(&mut t).is_some());
    }

    #[test]
    fn captures_only_focused_complete_alternate_rows_with_physical_spacing() {
        let mut t = TerminalState::new(12, 4);
        t.set_host_window_focused(true);
        t.process_input(b"\x1b[?25l");
        assert!(screen(&mut t).is_none());
        t.process_input("\x1b[?1049h\x1b[?25l\x1b[1;3H中│ 文\x1b[3;5H│ x".as_bytes());
        let (text, _) = screen(&mut t).unwrap();
        let rows: Vec<_> = text.lines().map(str::trim_end).collect();
        assert_eq!(rows, ["  中│ 文", "", "    │ x", ""]);
        t.set_host_window_focused(false);
        assert!(screen(&mut t).is_none());
        t.set_host_window_focused(true);
        t.process_input(b"\x1b[?2026h");
        assert!(screen(&mut t).is_none());
        t.process_input(b"\x1b[?2026l\x1b[?25h");
        assert!(screen(&mut t).is_none());
        t.process_input(b"\x1b[?25l\x1b[8m!");
        assert!(screen(&mut t).is_none());
    }

    #[test]
    fn line_number_styles_come_from_the_same_frame_as_the_preview() {
        let mut t = TerminalState::new(12, 4);
        t.set_host_window_focused(true);
        t.process_input(b"\x1b[?1049h\x1b[?25l\x1b[2;4H\x1b[2m1\x1b[44m2\x1b[7;22m3\x1b[0m4");
        let (text, frame) = screen(&mut t).unwrap();
        assert!(text.contains("   1234"));
        t.process_input(b"\x1b[2J");
        assert_eq!(cell_style(&frame, 1, 3), Some((true, false, false)));
        assert_eq!(cell_style(&frame, 1, 4), Some((true, true, false)));
        assert_eq!(cell_style(&frame, 1, 5), Some((false, true, true)));
        assert_eq!(cell_style(&frame, 1, 6), Some((false, false, false)));
        assert_eq!(cell_style(&frame, 4, 3), None);
        assert_eq!(cell_style(&frame, 1, 12), None);
    }
}
