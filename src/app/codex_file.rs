//! An explicit sidebar action owns one short-lived request on the current
//! local PTY. Never infer an open from output, a title, or a remembered tab.
use crate::{
    codex_preview::{open_system, Action, Feedback, Poll, Preview, Target},
    session::Session,
    session_manager::{ProtocolResponseSender, SessionInputBarriers},
    terminal::{Color, HistoryProjection, ProjectedViewport, TerminalState},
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
}

impl State {
    pub(crate) fn tracking(&self) -> bool {
        self.pending.is_some()
            || self
                .first_click
                .as_ref()
                .is_some_and(|click| click.at.elapsed() <= CellClick::INTERVAL)
    }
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
    request: Request,
}

enum Request {
    Path(Preview),
    Local(Feedback),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Gesture {
    Key(Action),
    Click(Pos2),
}

// Only claim an isolated physical key paired with the lowercase text. A
// paste, IME commit, modified key or type-ahead batch keeps its normal route.
fn gesture(events: &[Event]) -> Option<Gesture> {
    let mut pressed_key = None;
    let mut text = None;
    let mut click = None;
    for event in events {
        match event {
            Event::Key {
                key,
                modifiers,
                pressed: true,
                repeat: false,
                ..
            } if modifiers.is_none() && pressed_key.is_none() && click.is_none() => {
                pressed_key = Some(*key)
            }
            Event::Key {
                key,
                pressed: false,
                ..
            } if pressed_key == Some(*key) => {}
            Event::Text(s) if text.is_none() && s.len() == 1 => text = Some(s.as_str()),
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers,
            } if modifiers.is_none() && pressed_key.is_none() && click.is_none() => {
                click = Some(*pos)
            }
            Event::Key { .. }
            | Event::Text(_)
            | Event::PointerButton { pressed: true, .. }
            | Event::Ime(_)
            | Event::Paste(_)
            | Event::MouseWheel { .. }
            | Event::WindowFocused(false) => return None,
            _ => {}
        }
    }
    if let Some(position) = click {
        return text.is_none().then_some(Gesture::Click(position));
    }
    let text = text?;
    if pressed_key? != Key::from_name(text)? {
        return None;
    }
    Action::key(text.chars().next()?).map(Gesture::Key)
}

fn screen(terminal: &mut TerminalState) -> Option<(String, ProjectedViewport)> {
    if !terminal.host_window_focused()
        || !terminal.is_alt_buffer_active()
        || terminal.is_cursor_visible()
        || terminal.vt.sync_output.active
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
fn toggle(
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
                .try_write_control_byte(b'p', |group| group == foreground)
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
    if !events.iter().any(|event| {
        matches!(
            event,
            Event::Key { pressed: true, .. }
                | Event::Text(_)
                | Event::Ime(_)
                | Event::Paste(_)
                | Event::PointerButton { pressed: true, .. }
                | Event::MouseWheel { .. }
                | Event::WindowFocused(false)
        )
    }) {
        return None;
    }
    let first = state.first_click.take();
    if state.pending.take().is_some() {
        // A later gesture supersedes the earlier open. Do not send a stale
        // path toggle after an Escape, a tab change or new composer input.
        return None;
    }
    let gesture = gesture(events)?;
    let mut terminal = session.terminal.lock();
    if !terminal.is_alt_buffer_active()
        || session
            .terminal_presentation
            .holding_frame(&terminal, Instant::now())
    {
        return None;
    }
    let action = match gesture {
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
    // flattening the grid unless the first row can be a closable file tab.
    if !terminal
        .vt
        .screen
        .grid
        .row_slice(0)?
        .iter()
        .any(|c| c.character == '×')
    {
        return None;
    }
    let (text, frame) = screen(&mut terminal)?;
    drop(terminal);
    let foreground = session.shell.foreground_pgid()?;
    let mut preview = Preview::begin(&text, session.get_shell_pid(), action)?;
    if !preview.capture(|row, col| cell_style(&frame, row, col)) {
        return None;
    }
    if !session.shell.view_attached() || session.shell.output_finished() {
        return None;
    }
    let request = if let Some(feedback) = session.codex_collection.local(&preview) {
        Request::Local(feedback)
    } else if toggle(session, foreground, barriers, responses) {
        Request::Path(preview)
    } else {
        return None;
    };
    state.first_click = None;
    state.pending = Some(Pending {
        view: session.shell.view_ticket(),
        foreground,
        request,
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

    // Poll after the active PTY has been drained and the frame has finished
    // handling focus, pane changes and exits. Background output cannot open Vim.
    pub(crate) fn poll_codex_file(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.codex_file.pending.take() else {
            return;
        };
        if self.terminal_input_blocked(ctx) || self.active_terminal_is_read_only() {
            return;
        }
        let index = self.session_manager.active_index();
        let session = &self.session_manager.sessions()[index];
        if session.shell.view_ticket() != pending.view || session.shell.output_finished() {
            return;
        }
        // The same frame can close or switch panes after the key was admitted.
        // Never publish a collection to the clipboard on a replacement view.
        let preview = match pending.request {
            Request::Local(feedback) => {
                if session.shell.foreground_pgid() != Some(pending.foreground)
                    || !session.terminal.lock().host_window_focused()
                {
                    return;
                }
                match feedback {
                    // The status bar sanitizes control characters, including
                    // line breaks in the grouped sidebar shortcut guide.
                    Feedback::Notice(message) => {
                        self.set_status_for(message.replace('\n', "  |  "), Duration::from_secs(8))
                    }
                    Feedback::Copy { text, message } => self.copy_codex_text(&text, message),
                }
                ctx.request_repaint();
                return;
            }
            Request::Path(ref preview) => preview,
        };
        let result = {
            let mut terminal = session.terminal.lock();
            if session
                .terminal_presentation
                .holding_frame(&terminal, Instant::now())
            {
                Poll::Waiting
            } else if let Some((text, _)) = screen(&mut terminal) {
                drop(terminal);
                preview.poll(&text, session.get_shell_pid())
            } else {
                return;
            }
        };
        match result {
            Poll::Waiting => {}
            Poll::Cancel => return,
            Poll::Restore(target) => {
                let Some(responses) = self.session_manager.protocol_response_sender(index) else {
                    return;
                };
                if toggle(
                    session,
                    pending.foreground,
                    &self.osc_paste_input_barriers,
                    &responses,
                ) {
                    match target {
                        Some(Target::Vim(path, start)) => self.open_vim9_from_terminal(
                            jterm_core::vim9::Vim9EntryRequest::user_action(path),
                            None,
                            start,
                        ),
                        Some(Target::System(path)) => {
                            if let Err(error) = open_system(&path) {
                                self.set_status(format!("Could not open Codex preview: {error}"));
                            }
                        }
                        Some(Target::Notice(message)) => self.set_status(message),
                        Some(Target::Collect(excerpt)) => {
                            let session = self.session_manager.get_active_session_mut();
                            let message = session.codex_collection.add(excerpt);
                            self.set_status(message);
                        }
                        Some(Target::Copy { text, message }) => {
                            self.copy_codex_text(&text, message)
                        }
                        None => self.set_status("Codex did not display a complete local file path"),
                    }
                    ctx.request_repaint();
                    return;
                }
            }
        }
        self.codex_file.pending = Some(pending);
        ctx.request_repaint_after(Duration::from_millis(32));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{ImeEvent, Modifiers};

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
        for ch in "oefvtsbdyxrhawlinguz012345678".chars() {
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
    fn only_a_single_plain_action_can_claim_the_input_batch() {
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
