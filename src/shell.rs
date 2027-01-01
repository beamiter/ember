//! Product and platform launch policy for Ember's shared session actor.
use crate::pty::Pty;
use crate::terminal::clamp_terminal_dimensions;
use anyhow::Context as _;
use jterm_core::native_pty_launch::PtyLaunchError;
use jterm_core::output_batch::OutputBuffer;
use jterm_core::runtime_wake::WakeSink;
use jterm_core::session_actor::SessionHandle;

pub use jterm_core::session_actor::{OutputNotice, OutputProgress, WriteError as ShellWriteError};

// A held view-admission fence is transient and accepts zero bytes.
fn view_busy(bytes: usize) -> ShellWriteError {
    ShellWriteError::Full {
        requested_bytes: bytes,
        queued_bytes: 0,
        byte_capacity: 0,
        queued_messages: 0,
        message_capacity: 0,
    }
}

#[derive(Clone)]
pub struct ShellWriteSender {
    inner: jterm_core::session_actor::WriteSender,
    view: std::sync::Arc<parking_lot::Mutex<crate::terminal_attachment::TerminalViewAttachment>>,
    ticket: jterm_protocol::terminal::Attachment,
}
impl ShellWriteSender {
    pub fn try_send(&self, bytes: Vec<u8>) -> Result<(), ShellWriteError> {
        let Some(view) = self.view.try_lock() else {
            return Err(view_busy(bytes.len()));
        };
        if !view.attached() || !view.matches(&self.ticket) {
            return Err(ShellWriteError::Closed);
        }
        self.inner.try_send(bytes)
    }
}

pub struct ShellSession {
    view: std::sync::Arc<parking_lot::Mutex<crate::terminal_attachment::TerminalViewAttachment>>,
    actor: SessionHandle<Pty>,
    schedule: Option<crate::runtime_wake::OutputSchedule>,
    child_pid: i32,
    started_at: std::time::Instant,
    shell_program: Option<String>,
    shell_identity: companion_host::shell_identity::ShellIdentity,
}

impl ShellSession {
    /// 启动新的 shell session
    #[allow(dead_code)]
    pub fn new(
        cols: usize,
        rows: usize,
        configured_shell: Option<&str>,
        repaint_ctx: WakeSink,
    ) -> std::result::Result<Self, String> {
        Self::new_with_cwd(cols, rows, None, None, configured_shell, None, repaint_ctx)
    }

    /// 启动新的 shell session，指定初始工作目录和 session ID
    /// `command_argv` replaces the interactive shell with an explicit argv, for
    /// one-shot helper sessions such as the jsh installer.
    pub fn new_with_cwd(
        cols: usize,
        rows: usize,
        cwd: Option<&str>,
        session_id: Option<&str>,
        configured_shell: Option<&str>,
        command_argv: Option<&[String]>,
        repaint_ctx: WakeSink,
    ) -> std::result::Result<Self, String> {
        Self::new_with_pinned_cwd(
            cols,
            rows,
            cwd,
            session_id,
            configured_shell,
            command_argv,
            None,
            None,
            repaint_ctx,
        )
        .map_err(|error| format!("{error:#}"))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_pinned_cwd(
        cols: usize,
        rows: usize,
        cwd: Option<&str>,
        session_id: Option<&str>,
        configured_shell: Option<&str>,
        command_argv: Option<&[String]>,
        pinned_cwd: Option<crate::pty::PinnedDirectory>,
        background: Option<jterm_engine::colors::Rgb>,
        repaint_ctx: impl Into<crate::runtime_wake::ShellWake>,
    ) -> anyhow::Result<Self> {
        let (cols, rows) = clamp_terminal_dimensions(cols, rows);
        let shell_program = if command_argv.is_none() {
            Some(crate::pty::resolved_shell(configured_shell)?)
        } else {
            None
        };
        let spawn_shell = shell_program.as_deref().or(configured_shell);
        let pty = Pty::new_with_pinned_cwd(
            cols,
            rows,
            cwd,
            session_id,
            spawn_shell,
            command_argv,
            pinned_cwd,
            background,
        )
        .context("Failed to create shell session")?;
        let child_pid = pty.get_child_pid();
        let shell_identity = companion_host::shell_identity::ShellIdentity::capture(
            child_pid,
            shell_program.as_deref().map(std::path::Path::new),
        );
        let started_at = std::time::Instant::now();
        let crate::runtime_wake::ShellWake { wake, schedule } = repaint_ctx.into();
        let actor = SessionHandle::start_ordered(pty, wake)
            .map_err(|error| PtyLaunchError::ExecConfirmed(std::io::Error::other(error)))?;
        let runtime_epoch = actor
            .output_source()
            .and_then(|epoch| u32::try_from(epoch).ok())
            .ok_or_else(|| {
                PtyLaunchError::ExecConfirmed(std::io::Error::other(
                    "Terminal runtime epoch unavailable",
                ))
            })?;
        Ok(Self {
            view: std::sync::Arc::new(parking_lot::Mutex::new(
                crate::terminal_attachment::TerminalViewAttachment::new(runtime_epoch),
            )),
            actor,
            schedule,
            child_pid,
            started_at,
            shell_program,
            shell_identity,
        })
    }

    pub fn output_source(&self) -> Option<u64> {
        self.actor.output_source()
    }

    pub(crate) fn failed_working_directory(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<PtyLaunchError>()
            .is_some_and(PtyLaunchError::failed_working_directory)
    }

    pub fn poll_output(
        &mut self,
        budget: usize,
        admit: impl FnOnce() -> bool,
        apply: impl FnOnce(&OutputBuffer, bool),
    ) -> OutputProgress {
        self.actor.poll_output(budget, admit, apply)
    }

    #[cfg(target_os = "linux")]
    #[allow(dead_code, reason = "The desktop binary owns the phone event pump")]
    pub(crate) fn capture_output_extent(
        &self,
    ) -> Option<jterm_core::session_actor::CapturedOutputExtent> {
        self.actor.capture_output_extent()
    }

    pub fn has_pending_output(&self) -> bool {
        self.actor.has_pending_output()
    }

    /// Foreground scheduling never changes the actor's admission or byte budget.
    pub fn begin_output_pass(
        &mut self,
        now: std::time::Instant,
        allow_batch: bool,
        input_sent: bool,
    ) {
        if let Some(output) = self.schedule.as_mut() {
            output.begin_pass(now, allow_batch, input_sent);
        }
    }

    pub fn output_repaint_delay(&self) -> std::time::Duration {
        self.schedule
            .as_ref()
            .map_or(std::time::Duration::ZERO, |output| output.delay())
    }

    pub fn buffered_output_bytes(&self) -> usize {
        self.actor.buffered_output_bytes()
    }

    pub(crate) fn output_finished(&self) -> bool {
        self.actor.output_finished()
    }

    /// 子进程启动至今的时长。用于区分"用户主动 exit"与"shell 根本没起来"。
    pub fn uptime(&self) -> std::time::Duration {
        self.started_at.elapsed()
    }

    pub fn uptime_at(&self, observed_at: std::time::Instant) -> std::time::Duration {
        observed_at.saturating_duration_since(self.started_at)
    }

    pub fn shell_program(&self) -> Option<&str> {
        self.shell_program.as_deref()
    }

    pub fn matches_interactive_shell_program(&self) -> bool {
        self.shell_identity.matches_current_program()
    }

    pub fn session_activity(&self) -> companion_host::pty_session::Activity {
        self.actor.inspect_transport(Pty::session_activity)
    }

    pub fn write(&self, data: &[u8]) -> Result<(), ShellWriteError> {
        self.write_from_view(data, false)
    }

    #[allow(dead_code, reason = "Native paste admission uses the PTY paste path")]
    pub(crate) fn write_paste(&self, data: &[u8]) -> Result<(), ShellWriteError> {
        self.write_from_view(data, true)
    }

    fn write_from_view(&self, data: &[u8], paste: bool) -> Result<(), ShellWriteError> {
        let Some(view) = self.view.try_lock() else {
            return Err(view_busy(data.len()));
        };
        if !view.attached() {
            return Err(ShellWriteError::Closed);
        }
        if paste {
            self.actor.write_paste(data.to_vec())
        } else {
            self.actor.write(data)
        }
    }

    /// Runtime protocol traffic retains the original FIFO while a GUI view is absent.
    pub(crate) fn write_protocol(&self, data: &[u8]) -> Result<(), ShellWriteError> {
        self.actor.write(data)
    }
    pub(crate) fn write_protocol_owned(
        &self,
        owner: crate::output_batch::ReplyOwner,
        data: &[u8],
    ) -> Result<(), ShellWriteError> {
        self.actor.write_response_owned(owner, data.to_vec())
    }
    pub fn view_attached(&self) -> bool {
        self.view.lock().attached()
    }
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "Native views inspect the current attachment")
    )]
    pub(crate) fn view_ticket(&self) -> jterm_protocol::terminal::Attachment {
        self.view.lock().ticket()
    }
    pub(crate) fn change_view(
        &self,
        ticket: &jterm_protocol::terminal::Attachment,
        attach: bool,
    ) -> bool {
        let mut view = self.view.lock();
        if !view.can_switch(ticket, attach) || (!attach && self.actor.input_drained() != Ok(true)) {
            return false;
        }
        view.switch(ticket, attach)
    }

    pub fn input_drained(&self) -> Result<bool, ShellWriteError> {
        self.actor.input_drained()
    }

    pub fn foreground_pgid(&self) -> Option<i32> {
        self.actor.foreground_pgid()
    }

    pub(crate) fn try_write_control_byte(
        &self,
        byte: u8,
        validate: impl FnOnce(i32) -> bool,
    ) -> bool {
        let Some(view) = self.view.try_lock() else {
            return false;
        };
        view.attached() && self.actor.try_write_control_byte(byte, validate)
    }

    pub fn write_sender(&self) -> ShellWriteSender {
        let view = self.view.lock();
        ShellWriteSender {
            inner: self.actor.write_sender(),
            view: std::sync::Arc::clone(&self.view),
            ticket: view.ticket(),
        }
    }

    #[allow(dead_code)] // Row/column resize remains available to library callers.
    pub fn resize(&self, cols: usize, rows: usize) -> Result<(), String> {
        self.resize_with_pixels(cols, rows, (0, 0))
    }

    pub(crate) fn resize_with_pixels(
        &self,
        cols: usize,
        rows: usize,
        pixels: (u16, u16),
    ) -> Result<(), String> {
        let view = self.view.lock();
        if !view.attached() {
            return Err("Terminal view is detached".into());
        }
        self.actor.resize_with_pixels(cols, rows, pixels)
    }

    pub fn get_child_pid(&self) -> i32 {
        self.child_pid
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    fn wait_for_output(
        shell: &mut ShellSession,
        deadline: Instant,
        mut apply: impl FnMut(&OutputBuffer),
    ) -> Option<OutputProgress> {
        while Instant::now() < deadline {
            let progress = shell.poll_output(4096, || true, |batch, _| apply(batch));
            if progress.bytes_applied != 0 || progress.notice.is_some() {
                return Some(progress);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    fn wait_for_ready(shell: &mut ShellSession, deadline: Instant) {
        let mut output = Vec::new();
        while !output.windows(5).any(|word| word == b"READY") {
            let progress = wait_for_output(shell, deadline, |batch| {
                output.extend_from_slice(batch.as_bytes());
            })
            .expect("timed out waiting for PTY readiness");
            assert!(progress.notice.is_none(), "{:?}", progress.notice);
        }
    }

    fn read_until_exit(shell: &mut ShellSession, deadline: Instant) -> (Vec<u8>, i32) {
        let mut output = Vec::new();
        loop {
            let progress = wait_for_output(shell, deadline, |batch| {
                output.extend_from_slice(batch.as_bytes());
            })
            .expect("timed out waiting for PTY exit");
            match progress.notice {
                Some(OutputNotice::Exited {
                    code: Some(code),
                    tail: jterm_core::exit_status::ExitTail::Complete,
                    ..
                }) => return (output, code),
                Some(notice) => panic!("unexpected PTY notice: {notice:?}"),
                None => {}
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn output_scheduling_never_admits_or_reorders_pty_data() {
        let deadline = Instant::now() + Duration::from_secs(8);
        let command = vec![
            "/bin/sh".into(),
            "-c".into(),
            "stty -echo; printf READY; read -r line; printf 'reply-%s' \"$line\"".into(),
        ];
        let wake = crate::runtime_wake::shell_wake(eframe::egui::Context::default());
        let mut shell = ShellSession::new_with_pinned_cwd(
            80,
            24,
            None,
            None,
            None,
            Some(&command),
            None,
            None,
            wake,
        )
        .unwrap();
        wait_for_ready(&mut shell, deadline);
        // Silence after a non-echoing partial line must never fabricate input.
        shell.write(b"abc").unwrap();
        shell.begin_output_pass(Instant::now(), false, true);
        assert!(!shell.has_pending_output());
        shell.write(b"def\n").unwrap();
        while !shell.has_pending_output() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        shell.begin_output_pass(Instant::now(), true, false);
        assert!(shell.has_pending_output());
        let held = shell.poll_output(4096, || false, |_, _| panic!("admission was closed"));
        assert_eq!(held.bytes_applied, 0);
        shell.begin_output_pass(Instant::now(), false, true);
        assert_eq!(
            read_until_exit(&mut shell, deadline),
            (b"reply-abcdef".to_vec(), 0)
        );
        assert!(shell.output_finished());
    }

    #[cfg(unix)]
    #[test]
    fn shell_launch_only_classifies_working_directory_errors_for_retry() {
        let missing = std::env::temp_dir().join(format!("ember-absent-{}", uuid::Uuid::new_v4()));
        let missing = missing.to_str().unwrap();
        let argv = ["/bin/sh".into(), "-c".into(), "exit 0".into()];
        let wake = || crate::runtime_wake::egui_wake(eframe::egui::Context::default());
        let launch = |cwd, argv| {
            ShellSession::new_with_pinned_cwd(
                80,
                24,
                cwd,
                None,
                None,
                Some(argv),
                None,
                None,
                wake(),
            )
            .err()
            .expect("fixture launch must fail")
        };

        let error = launch(Some(missing), &argv);
        assert!(ShellSession::failed_working_directory(&error));
        let error = launch(Some("/tmp"), &[missing.to_string()]);
        assert!(!ShellSession::failed_working_directory(&error));
    }

    #[cfg(unix)]
    #[test]
    fn view_detach_retires_cloned_input_without_retiring_protocol_or_actor() {
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "stty raw -echo; printf READY; cat".into(),
        ];
        let mut shell = ShellSession::new_with_cwd(
            80,
            24,
            None,
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(eframe::egui::Context::default()),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        wait_for_ready(&mut shell, deadline);
        let pid = shell.get_child_pid();
        let epoch = shell.output_source();
        let first = shell.view_ticket();
        let retired = shell.write_sender();
        {
            let _fence = shell.view.lock();
            assert!(retired
                .try_send(b"BUSY".to_vec())
                .unwrap_err()
                .is_backpressure());
            assert!(shell.write(b"BUSY").unwrap_err().is_backpressure());
            assert!(!shell
                .try_write_control_byte(3, |_| panic!("busy view must reject without waiting")));
        }

        assert_eq!(epoch, Some(u64::from(first.epoch)));
        assert!(shell.change_view(&first, false));
        assert!(matches!(
            shell.write(b"RETIRED"),
            Err(ShellWriteError::Closed)
        ));
        assert!(matches!(
            retired.try_send(b"STALE".to_vec()),
            Err(ShellWriteError::Closed)
        ));
        assert!(shell.resize(20, 10).is_err());
        assert!(shell.resize_with_pixels(80, 24, (800, 480)).is_err());
        let detached = shell.view_ticket();
        let absent_sender = shell.write_sender();
        shell.write_protocol(b"PROTO").unwrap();
        assert!(shell.change_view(&detached, true));
        assert!(matches!(
            retired.try_send(b"STALE".to_vec()),
            Err(ShellWriteError::Closed)
        ));
        assert!(matches!(
            absent_sender.try_send(b"ABSENT".to_vec()),
            Err(ShellWriteError::Closed)
        ));
        shell.write_sender().try_send(b"FRESH".to_vec()).unwrap();
        let mut received = Vec::new();
        while received.len() < 10 {
            let progress = wait_for_output(&mut shell, deadline, |batch| {
                received.extend_from_slice(batch.as_bytes());
            })
            .expect("timed out waiting for reattached PTY output");
            assert!(progress.notice.is_none(), "{:?}", progress.notice);
        }
        assert_eq!(received, b"PROTOFRESH");
        assert_eq!(shell.get_child_pid(), pid);
        assert_eq!(shell.output_source(), epoch);
        let current = shell.view_ticket();
        assert_eq!(
            (&current.session, current.epoch),
            (&first.session, first.epoch)
        );
        assert_eq!(current.generation, first.generation + 2);
    }

    #[cfg(unix)]
    #[test]
    fn chat_control_rejects_real_queued_inflight_and_closed_writer_without_retry() {
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "stty raw -echo; printf READY; sleep 30".into(),
        ];
        let mut shell = ShellSession::new_with_cwd(
            80,
            24,
            None,
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(eframe::egui::Context::default()),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        wait_for_ready(&mut shell, deadline);
        // A real FIFO write becomes in-flight while its PTY lock is held.
        let pty = shell.actor.test_transport();
        shell.write(b"older").unwrap();
        assert!(!shell.try_write_control_byte(3, |_| panic!("must reject before validation")));
        while shell.actor.test_input_counts().0 != 0 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(shell.actor.test_input_counts().1, 1);
        assert!(
            !shell.try_write_control_byte(3, |_| panic!("in-flight bytes still own the writer"))
        );
        drop(pty);
        while shell.actor.test_input_counts().1 != 0 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        shell.actor.test_close_input();
        let terminal = Arc::new(Mutex::new(crate::terminal::TerminalState::new(80, 24)));
        terminal
            .lock()
            .process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        let action = crate::terminal::ChatInputAction::Submit {
            sequence: terminal.lock().command_records().back().unwrap().sequence,
        };
        let mut session = crate::session::Session::new_with_session_id(
            "closed".into(),
            vec![],
            terminal,
            shell,
            "closed".into(),
        );
        let foreground = session.shell.foreground_pgid().unwrap();
        assert!(!session.try_chat_input(
            action,
            b"\r",
            foreground,
            None,
            &crate::session_manager::SessionInputBarriers::default(),
            &crate::session_manager::ProtocolResponseSender::new(eframe::egui::Context::default())
        ));
        assert!(session.pending_input.is_empty());
        assert!(
            action.is_current(&session.terminal.lock()),
            "closed writer never arms the Run latch"
        );
    }

    #[cfg(unix)]
    #[test]
    fn chat_control_requires_nonblocking_before_validation() {
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "stty raw -echo; printf READY; read line; printf DONE".into(),
        ];
        let mut shell = ShellSession::new_with_cwd(
            80,
            24,
            None,
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(eframe::egui::Context::default()),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        wait_for_ready(&mut shell, deadline);
        let terminal = Arc::new(Mutex::new(crate::terminal::TerminalState::new(80, 24)));
        terminal
            .lock()
            .process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        let action = crate::terminal::ChatInputAction::Submit {
            sequence: terminal.lock().command_records().back().unwrap().sequence,
        };
        let mut session = crate::session::Session::new_with_session_id(
            "nonblocking".into(),
            vec![],
            terminal,
            shell,
            "nonblocking".into(),
        );
        let foreground = session.shell.foreground_pgid().unwrap();
        let barriers = crate::session_manager::SessionInputBarriers::default();
        let responses =
            crate::session_manager::ProtocolResponseSender::new(eframe::egui::Context::default());
        let set_flags = |flags: libc::c_int| {
            let pty = session.shell.actor.test_transport();
            // SAFETY: the live guard pins this idle fixture's master fd.
            assert_eq!(
                unsafe { libc::fcntl(pty.master_fd(), libc::F_SETFL, flags) },
                0
            );
        };
        let flags = {
            let pty = session.shell.actor.test_transport();
            // SAFETY: the live guard pins the descriptor queried here.
            unsafe { libc::fcntl(pty.master_fd(), libc::F_GETFL) }
        };
        assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0);
        // No queued input and no output after READY: never fill this PTY or
        // intentionally attempt a blocking write. A red-test callback also
        // returns false, so a missing admission guard cannot issue a syscall.
        set_flags(flags & !libc::O_NONBLOCK);
        let called = std::cell::Cell::new(false);
        let accepted = session.shell.try_write_control_byte(b'\r', |_| {
            called.set(true);
            false
        });
        set_flags(flags);
        assert!(!accepted);
        assert!(
            !called.get(),
            "reject before lifecycle/foreground validation"
        );

        set_flags(flags & !libc::O_NONBLOCK);
        let accepted =
            session.try_chat_input(action, b"\r", foreground, None, &barriers, &responses);
        {
            let pty = session.shell.actor.test_transport();
            // SAFETY: restore before assertions; the live guard pins the fd.
            assert_eq!(
                unsafe { libc::fcntl(pty.master_fd(), libc::F_SETFL, flags) },
                0
            );
        }
        assert!(!accepted);
        assert!(session.pending_input.is_empty());
        assert!(action.is_current(&session.terminal.lock()));
        assert_eq!(session.shell.actor.test_input_counts().1, 0);
        assert_eq!(session.shell.actor.test_input_counts().0, 0);
        assert!(session.try_chat_input(action, b"\r", foreground, None, &barriers, &responses));
        assert!(!action.is_current(&session.terminal.lock()));
    }

    #[cfg(unix)]
    #[test]
    fn chat_control_kernel_backpressure_has_no_delayed_suffix_or_retry() {
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "stty raw -echo; printf READY; sleep 30".into(),
        ];
        let mut shell = ShellSession::new_with_cwd(
            80,
            24,
            None,
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(eframe::egui::Context::default()),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        wait_for_ready(&mut shell, deadline);
        // Saturate the real nonblocking kernel PTY while its child is not
        // reading. This fixture holds the same descriptor lock as production.
        for _ in 0..3 {
            let mut pty = shell.actor.test_transport();
            let mut written = 0;
            loop {
                match pty.write(b"x") {
                    Ok(crate::pty::WriteOutcome::Written(1)) => written += 1,
                    Ok(crate::pty::WriteOutcome::WouldBlock) => break,
                    result => panic!("unexpected fill outcome: {result:?}"),
                }
                assert!(written < 1_000_000);
            }
            drop(pty);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!shell.try_write_control_byte(b'\r', |_| true));
        assert_eq!(shell.actor.test_input_counts().1, 0);
        assert_eq!(shell.actor.test_input_counts().0, 0);
    }

    #[cfg(unix)]
    #[test]
    fn reader_closes_every_writer_before_the_ui_observes_exit() {
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf 'FINAL_TAIL'; exit 0".to_string(),
        ];
        let mut session = ShellSession::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(eframe::egui::Context::default()),
        )
        .unwrap();

        let cloned_writer = session.write_sender();
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.input_drained() != Err(ShellWriteError::Closed) {
            assert!(Instant::now() < deadline, "writer survived child exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            cloned_writer.try_send(b"ignored".to_vec()),
            Err(ShellWriteError::Closed)
        );
        loop {
            let parked = session.poll_output(
                64,
                || false,
                |_, _| panic!("attempted to parse PTY output through a closed reply gate"),
            );
            assert!(parked.notice.is_none());
            if parked.parked {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the final tail"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let (received, code) = read_until_exit(&mut session, deadline);
        assert_eq!(code, 0);
        assert_eq!(received, b"FINAL_TAIL");

        assert!(matches!(
            session.write(b"ignored"),
            Err(ShellWriteError::Closed)
        ));
        assert!(matches!(
            cloned_writer.try_send(b"ignored".to_vec()),
            Err(ShellWriteError::Closed)
        ));
        assert!(session.output_finished());
        assert!(!session.has_pending_output());
    }

    #[cfg(unix)]
    #[test]
    fn exited_leader_cannot_leave_same_group_descendants_running() {
        let root = std::env::temp_dir().join(format!(
            "ember-pty-descendant-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let escaped_marker = root.join("descendant-escaped");
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "(trap '' HUP TERM; sleep 0.6; printf escaped > \"$1\") & exit 0".to_string(),
            "ember-descendant-test".to_string(),
            escaped_marker.to_string_lossy().into_owned(),
        ];
        let mut session = ShellSession::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(eframe::egui::Context::default()),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        assert_eq!(read_until_exit(&mut session, deadline).1, 0);

        // The old reap-first path published Exit while the background child
        // remained alive. Give that child enough time to prove it escaped;
        // the cleaned private process group can never create this marker.
        std::thread::sleep(Duration::from_millis(850));
        assert!(!escaped_marker.exists());
        drop(session);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn transient_pty_hangup_waits_for_real_exit_and_recovers_output() {
        use std::os::unix::fs::PermissionsExt;

        let unique = format!(
            "ember-pty-hangup-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let script_path = std::env::temp_dir().join(unique);
        std::fs::write(
            &script_path,
            b"#!/bin/sh\nexec 0>&- 1>&- 2>&-\nsleep 0.25\nexec 0</dev/tty 1>/dev/tty 2>/dev/tty\nprintf recovered\nsleep 0.05\nexit 7\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script_path).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&script_path, permissions).unwrap();

        let script = script_path.to_string_lossy().into_owned();
        // Cargo runs the suite as threads of one process: a sibling test that
        // forks while this script is still open for writing hands its child a
        // writable descriptor to it, and our exec then fails with ETXTBSY
        // until that child execs. The window is a neighbour's timing, not this
        // test's subject, so retry briefly instead of failing the run.
        let spawn_deadline = Instant::now() + Duration::from_secs(5);
        let mut session = loop {
            match ShellSession::new(
                80,
                24,
                Some(&script),
                crate::runtime_wake::egui_wake(eframe::egui::Context::default()),
            ) {
                Ok(session) => break session,
                Err(error)
                    if error.contains("Text file busy") && Instant::now() < spawn_deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("could not start the hangup script: {error}"),
            }
        };

        // The old implementation emitted Exit(-1) after a 30 ms reap window,
        // causing the live child to be dropped and killed before it could reopen.
        let early = wait_for_output(
            &mut session,
            Instant::now() + Duration::from_millis(100),
            |_| panic!("output arrived before the fixture reopened the PTY"),
        );
        assert!(early.is_none(), "an early hangup must not publish exit");

        let deadline = Instant::now() + Duration::from_secs(2);
        let (output, exit_code) = read_until_exit(&mut session, deadline);
        assert_eq!(output, b"recovered");
        assert_eq!(exit_code, 7);

        drop(session);
        let _ = std::fs::remove_file(script_path);
    }
}
