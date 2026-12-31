//! Hold the session's existing input barrier until the UI admits one image
//! path. A tab switch, focus loss or failed upload also cancels queued Enter.
use crate::session::Session;
use crate::session_manager::{SessionInputBarrierGuard, SessionInputBarriers};
use jterm_core::ssh_image::{read_clipboard, Target};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

pub(crate) struct Pending {
    id: String,
    ticket: jterm_protocol::terminal::Attachment,
    keyboard: (u16, u64),
    target: Target,
    result: Receiver<Result<String, String>>,
    _barrier: SessionInputBarrierGuard,
}

impl Pending {
    pub(super) fn start(
        session: &Session,
        target: Target,
        barriers: &SessionInputBarriers,
    ) -> Result<Self, crate::PasteRequestError> {
        let keyboard = {
            let terminal = session.terminal.lock();
            if !terminal.is_bracketed_paste_enabled()
                || terminal.codex_image_paste_flags().is_none()
            {
                return Err(crate::PasteRequestError::ImageTargetChanged);
            }
            terminal.keyboard_report_state()
        };
        let worker = target.clone();
        let (send, result) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("ssh-image".into())
            .spawn(move || {
                let uploaded = read_clipboard()
                    .and_then(|image| worker.upload(&image.ok_or("Clipboard image changed")?));
                let _ = send.send(uploaded);
            })
            .map_err(|_| crate::PasteRequestError::ImageTargetChanged)?;
        let id = session.metadata.session_id.clone();
        Ok(Self {
            _barrier: barriers.acquire(id.clone()),
            id,
            ticket: session.shell.view_ticket(),
            keyboard,
            target,
            result,
        })
    }

    fn poll(&self, session: &mut Session, focused: bool) -> Result<bool, String> {
        let changed = "SSH image paste target changed";
        if !focused || session.shell.view_ticket() != self.ticket {
            return Err(changed.into());
        }
        let path = match self.result.try_recv() {
            Ok(result) => result?,
            Err(TryRecvError::Empty) => return Ok(false),
            Err(TryRecvError::Disconnected) => return Err("SSH image worker stopped".into()),
        };
        if !self.target.is_current() {
            return Err(changed.into());
        }
        let mut terminal = session.terminal.lock();
        if !terminal.is_bracketed_paste_enabled()
            || terminal.keyboard_report_state() != self.keyboard
            || terminal.codex_image_paste_flags().is_none()
        {
            return Err(changed.into());
        }
        let bytes = jterm_core::pty_input::encode_paste(
            &path,
            jterm_core::pty_input::PasteModes { bracketed: true },
            crate::paste_policy(false),
        )
        .bytes;
        session
            .shell
            .write_paste(&bytes)
            .map_err(|e| e.to_string())?;
        terminal.note_user_input(&bytes);
        drop(terminal);
        session.scroll_after_input();
        Ok(true)
    }
}

impl crate::TerminalApp {
    pub(crate) fn poll_ssh_image(&mut self, ctx: &egui::Context, focused: bool) {
        let Some(paste) = self.ssh_image.take() else {
            return;
        };
        let active = self.session_manager.active_index();
        let Some((index, session)) = self
            .session_manager
            .sessions_mut()
            .iter_mut()
            .enumerate()
            .find(|(_, s)| s.metadata.session_id == paste.id)
        else {
            return;
        };
        match paste.poll(session, focused && active == index) {
            Ok(false) => {
                self.ssh_image = Some(paste);
                ctx.request_repaint_after(Duration::from_millis(30));
            }
            Ok(true) => {}
            Err(reason) => {
                session.pending_input.clear();
                self.kitty_keyboard.clear();
                self.set_status_for(reason, Duration::from_secs(4));
            }
        }
    }
}
