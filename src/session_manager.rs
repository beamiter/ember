use crate::block_mode::CompletionProvenance;
use crate::session::{Session, SessionPurpose};
use crate::session_persistence;
use crate::shell::{OutputNotice, ShellSession, ShellWriteError};
use crate::terminal::{
    clamp_terminal_dimensions, ClipboardReadRequest, CompletedCommandEvent, CompletedCommandOutput,
    TerminalDefaultColors, TerminalState,
};
use eframe::egui;
use parking_lot::{Condvar, Mutex as ParkingMutex};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Protocol replies must survive transient PTY-writer backpressure. Keep a
/// second, per-session queue so draining `TerminalState::output_buffer` never
/// turns a temporary `Full` into a permanently missing DSR/DA/OSC reply.
///
/// The largest supported OSC 5522 reply is below the shell writer's 48 MiB
/// single-message limit. A 56 MiB pending budget leaves room for that reply and
/// several MiB of control traffic while remaining strictly bounded per PTY.
const PROTOCOL_RESPONSE_BYTE_CAP: usize = 56 * 1024 * 1024;
const PROTOCOL_RESPONSE_MESSAGE_CAP: usize = 4096;
const PROTOCOL_RESPONSE_MAX_MESSAGE_BYTES: usize = 48 * 1024 * 1024;
const PROTOCOL_CRITICAL_RESERVE_BYTES: usize = 256 * 1024;
const PROTOCOL_CRITICAL_RESERVE_MESSAGES: usize = 128;

#[derive(Clone, Copy)]
struct ProtocolResponseLimits {
    byte_capacity: usize,
    message_capacity: usize,
    max_message_bytes: usize,
    critical_reserve_bytes: usize,
    critical_reserve_messages: usize,
}

impl ProtocolResponseLimits {
    const PRODUCTION: Self = Self {
        byte_capacity: PROTOCOL_RESPONSE_BYTE_CAP,
        message_capacity: PROTOCOL_RESPONSE_MESSAGE_CAP,
        max_message_bytes: PROTOCOL_RESPONSE_MAX_MESSAGE_BYTES,
        critical_reserve_bytes: PROTOCOL_CRITICAL_RESERVE_BYTES,
        critical_reserve_messages: PROTOCOL_CRITICAL_RESERVE_MESSAGES,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolResponseQueueError {
    Full,
    TooLarge {
        requested_bytes: usize,
        max_message_bytes: usize,
    },
    Closed,
}

impl fmt::Display for ProtocolResponseQueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => f.write_str("protocol response queue is full"),
            Self::TooLarge {
                requested_bytes,
                max_message_bytes,
            } => write!(
                f,
                "protocol response is too large: {requested_bytes} bytes exceeds {max_message_bytes}"
            ),
            Self::Closed => f.write_str("protocol response queue is closed"),
        }
    }
}

#[derive(Clone, Debug)]
struct ProtocolResponse {
    destination: crate::terminal::ReplyDestination,
    bytes: Vec<u8>,
}
impl PartialEq<Vec<u8>> for ProtocolResponse {
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.bytes == *other
    }
}
impl std::ops::Deref for ProtocolResponse {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}
impl<'a> IntoIterator for &'a ProtocolResponse {
    type Item = &'a u8;
    type IntoIter = std::slice::Iter<'a, u8>;
    fn into_iter(self) -> Self::IntoIter {
        self.bytes.iter()
    }
}

struct ProtocolResponseState {
    /// One FIFO preserves request/response ordering. Capacity reservation lets
    /// small replies enter behind a bulk response without jumping ahead of it.
    pending: VecDeque<ProtocolResponse>,
    accounted_bytes: usize,
    accounted_messages: usize,
    closed: bool,
    // OSC 52 has no request IDs: busy refusals must follow the older read.
    // Persist across parser batches, scoped to this exact session route.
    osc52_read_pending: bool,
    osc52_refusals: VecDeque<(crate::terminal::ReplyDestination, &'static [u8])>,
}

struct ProtocolResponseQueue {
    state: ParkingMutex<ProtocolResponseState>,
    capacity_available: Condvar,
    limits: ProtocolResponseLimits,
    repaint_ctx: egui::Context,
}

/// Cloneable producer handle used by OSC worker threads. Producers only enter
/// this bounded queue; the UI/background pump remains the sole owner that
/// forwards queued bytes to the session's `ShellSession`.
#[derive(Clone)]
pub struct ProtocolResponseSender {
    destination: crate::terminal::ReplyDestination,
    queue: Arc<ProtocolResponseQueue>,
}

impl ProtocolResponseSender {
    pub fn new(repaint_ctx: egui::Context) -> Self {
        Self::new_with_limits(repaint_ctx, ProtocolResponseLimits::PRODUCTION)
    }

    fn new_with_limits(repaint_ctx: egui::Context, limits: ProtocolResponseLimits) -> Self {
        debug_assert!(limits.max_message_bytes <= limits.byte_capacity);
        debug_assert!(limits.critical_reserve_bytes < limits.byte_capacity);
        debug_assert!(limits.critical_reserve_messages < limits.message_capacity);
        Self {
            destination: crate::terminal::ReplyDestination::Legacy,
            queue: Arc::new(ProtocolResponseQueue {
                state: ParkingMutex::new(ProtocolResponseState {
                    pending: VecDeque::new(),
                    accounted_bytes: 0,
                    accounted_messages: 0,
                    closed: false,
                    osc52_read_pending: false,
                    osc52_refusals: VecDeque::new(),
                }),
                capacity_available: Condvar::new(),
                limits,
                repaint_ctx,
            }),
        }
    }

    pub(crate) fn with_reply_destination(
        &self,
        destination: crate::terminal::ReplyDestination,
    ) -> Self {
        Self {
            queue: self.queue.clone(),
            destination,
        }
    }
    pub(crate) fn capture_terminal_output(
        &self,
        terminal: &mut TerminalState,
    ) -> Result<(), ProtocolResponseQueueError> {
        if !terminal.reply_ownership {
            let response = terminal.get_output();
            if let Err((error, mut response)) = self.try_enqueue(response) {
                if error == ProtocolResponseQueueError::Full {
                    response.append(&mut terminal.output_buffer);
                    terminal.output_buffer = response;
                }
                return Err(error);
            }
            return Ok(());
        }
        terminal.capture_host_protocol_output();
        while let Some(reply) = terminal.owned_protocol_output.pop_front() {
            if let Err((error, bytes)) = self
                .with_reply_destination(reply.destination)
                .try_enqueue(reply.bytes)
            {
                if error == ProtocolResponseQueueError::Full {
                    terminal.owned_protocol_output.push_front(
                        crate::terminal::OwnedProtocolReply {
                            destination: reply.destination,
                            bytes,
                        },
                    );
                }
                return Err(error);
            }
        }
        Ok(())
    }

    /// Return true when an older OSC 52 read owns this route. Keep only a
    /// bounded suffix of refusals; dropping overflow is preferable to sending
    /// an uncorrelated reply ahead of that read or retaining unbounded work.
    pub fn defer_osc52_query(&self, terminator: &'static [u8]) -> bool {
        let mut state = self.queue.state.lock();
        if !state.osc52_read_pending {
            return false;
        }
        if !state.closed && state.osc52_refusals.len() < 8 {
            state
                .osc52_refusals
                .push_back((self.destination, terminator));
        }
        true
    }

    pub fn begin_osc52_read(&self) {
        self.queue.state.lock().osc52_read_pending = true;
    }

    /// Called only after the read response (and then each preceding refusal)
    /// entered the protocol FIFO. Release ownership atomically with observing
    /// an empty suffix so a UI query cannot overtake the worker's final reply.
    pub fn next_osc52_refusal(&self) -> Option<&'static [u8]> {
        let mut state = self.queue.state.lock();
        let next = state.osc52_refusals.pop_front();
        if next.is_none() {
            state.osc52_read_pending = false;
        }
        next.map(|(_, terminator)| terminator)
    }
    #[allow(
        dead_code,
        reason = "Native clipboard responses retain their reply destination"
    )]
    pub(crate) fn next_owned_osc52_refusal(&self) -> Option<(Self, &'static [u8])> {
        let mut state = self.queue.state.lock();
        let next = state.osc52_refusals.pop_front();
        if next.is_none() {
            state.osc52_read_pending = false;
        }
        next.map(|(destination, terminator)| (self.with_reply_destination(destination), terminator))
    }
    #[allow(
        dead_code,
        reason = "Native response pump restores output under backpressure"
    )]
    pub(crate) fn restore_terminal_output(&self, terminal: &mut TerminalState, response: Vec<u8>) {
        terminal.restore_protocol_output(self.destination, response);
    }

    fn effective_capacity(&self, critical: bool) -> (usize, usize) {
        if critical {
            (
                self.queue.limits.byte_capacity,
                self.queue.limits.message_capacity,
            )
        } else {
            (
                self.queue
                    .limits
                    .byte_capacity
                    .saturating_sub(self.queue.limits.critical_reserve_bytes),
                self.queue
                    .limits
                    .message_capacity
                    .saturating_sub(self.queue.limits.critical_reserve_messages),
            )
        }
    }

    fn has_capacity(&self, state: &ProtocolResponseState, bytes: usize, critical: bool) -> bool {
        let (byte_capacity, message_capacity) = self.effective_capacity(critical);
        state
            .accounted_bytes
            .checked_add(bytes)
            .is_some_and(|total| total <= byte_capacity)
            && state.accounted_messages < message_capacity
    }

    fn validate(&self, bytes: usize) -> Result<(), ProtocolResponseQueueError> {
        if bytes > self.queue.limits.max_message_bytes {
            Err(ProtocolResponseQueueError::TooLarge {
                requested_bytes: bytes,
                max_message_bytes: self.queue.limits.max_message_bytes,
            })
        } else {
            Ok(())
        }
    }

    fn enqueue_locked(&self, state: &mut ProtocolResponseState, response: Vec<u8>) {
        state.accounted_bytes += response.len();
        state.accounted_messages += 1;
        state.pending.push_back(ProtocolResponse {
            destination: self.destination,
            bytes: response,
        });
        self.queue.repaint_ctx.request_repaint();
    }

    /// Non-blocking UI/parser entry. On failure the exact response is returned
    /// so a caller can restore it ahead of newer terminal output.
    fn try_enqueue_with_priority(
        &self,
        response: Vec<u8>,
        critical: bool,
    ) -> Result<(), (ProtocolResponseQueueError, Vec<u8>)> {
        if response.is_empty() || self.destination == crate::terminal::ReplyDestination::Unknown {
            return Ok(());
        }
        if let Err(error) = self.validate(response.len()) {
            return Err((error, response));
        }
        let mut state = self.queue.state.lock();
        if state.closed {
            return Err((ProtocolResponseQueueError::Closed, response));
        }
        if !self.has_capacity(&state, response.len(), critical) {
            return Err((ProtocolResponseQueueError::Full, response));
        }
        self.enqueue_locked(&mut state, response);
        Ok(())
    }

    pub fn try_enqueue(
        &self,
        response: Vec<u8>,
    ) -> Result<(), (ProtocolResponseQueueError, Vec<u8>)> {
        self.try_enqueue_with_priority(response, false)
    }

    /// Critical replies (busy/denied/empty query results) may use the reserved
    /// tail of the queue, but still append to the same FIFO.
    pub fn try_enqueue_critical(
        &self,
        response: Vec<u8>,
    ) -> Result<(), (ProtocolResponseQueueError, Vec<u8>)> {
        self.try_enqueue_with_priority(response, true)
    }

    /// Bounded-memory worker entry. Waiting releases the queue lock and is
    /// woken by a successful flush or session close. Callers must themselves
    /// be single-flight or hold only a small, bounded response while waiting.
    pub fn enqueue_blocking(&self, response: Vec<u8>) -> Result<(), ProtocolResponseQueueError> {
        self.enqueue_blocking_with_permission(response, None)
    }

    /// Recheck clipboard permission on every retry, including after a full
    /// queue wakes the worker. Revocation substitutes the protocol refusal in
    /// the same FIFO position without blocking the UI thread.
    pub fn enqueue_clipboard_response(
        &self,
        response: Vec<u8>,
        refusal: Vec<u8>,
        allowed: &AtomicBool,
    ) -> Result<(), ProtocolResponseQueueError> {
        self.validate(refusal.len())?;
        self.enqueue_blocking_with_permission(response, Some((allowed, refusal)))
    }

    fn enqueue_blocking_with_permission(
        &self,
        mut response: Vec<u8>,
        mut permission: Option<(&AtomicBool, Vec<u8>)>,
    ) -> Result<(), ProtocolResponseQueueError> {
        if response.is_empty() || self.destination == crate::terminal::ReplyDestination::Unknown {
            return Ok(());
        }
        self.validate(response.len())?;
        let mut state = self.queue.state.lock();
        loop {
            if state.closed {
                return Err(ProtocolResponseQueueError::Closed);
            }
            if permission
                .as_ref()
                .is_some_and(|(allowed, _)| !allowed.load(Ordering::Acquire))
            {
                response = permission.take().expect("permission exists").1;
            }
            if self.has_capacity(&state, response.len(), true) {
                self.enqueue_locked(&mut state, response);
                return Ok(());
            }
            self.queue.capacity_available.wait(&mut state);
        }
    }

    /// Forward as much queued protocol traffic as the shell writer currently
    /// accepts. `ShellSession::write(&[u8])` clones only after capacity is
    /// secured, so a failed attempt leaves the exact queued bytes untouched.
    pub fn flush(&self, shell: &ShellSession) -> Result<usize, ShellWriteError> {
        let mut state = self.queue.state.lock();
        let mut flushed = 0;
        loop {
            let response = state.pending.front();
            let Some(response) = response else {
                return Ok(flushed);
            };

            let write = match response.destination {
                crate::terminal::ReplyDestination::Known(owner) => {
                    shell.write_protocol_owned(owner, response)
                }
                crate::terminal::ReplyDestination::Legacy => shell.write_protocol(response),
                crate::terminal::ReplyDestination::Unknown => Ok(()),
            };
            match write {
                Ok(()) => {
                    let response = state.pending.pop_front().expect("front response existed");
                    state.accounted_bytes = state.accounted_bytes.saturating_sub(response.len());
                    state.accounted_messages = state.accounted_messages.saturating_sub(1);
                    flushed += 1;
                    self.queue.capacity_available.notify_all();
                }
                Err(error) if error.is_backpressure() => {
                    // A one-shot repaint from enqueue is not enough when the
                    // shell queue remains full for several frames. Keep retrying
                    // at a bounded cadence even if the PTY is otherwise silent.
                    self.queue
                        .repaint_ctx
                        .request_repaint_after(std::time::Duration::from_millis(10));
                    return Err(error);
                }
                Err(error) => {
                    Self::close_locked(&self.queue, &mut state);
                    return Err(error);
                }
            }
        }
    }

    /// Snapshot the bounded FIFO for binary UI-service regression tests.
    #[cfg(test)]
    pub(crate) fn pending_bytes_for_test(&self) -> Vec<u8> {
        self.queue
            .state
            .lock()
            .pending
            .iter()
            .flatten()
            .copied()
            .collect()
    }

    pub fn has_pending(&self) -> bool {
        !self.queue.state.lock().pending.is_empty()
    }

    fn close_locked(queue: &ProtocolResponseQueue, state: &mut ProtocolResponseState) {
        state.closed = true;
        state.pending.clear();
        state.osc52_refusals.clear();
        state.accounted_bytes = 0;
        state.accounted_messages = 0;
        queue.capacity_available.notify_all();
    }

    fn close(&self) {
        let mut state = self.queue.state.lock();
        if !state.closed {
            Self::close_locked(&self.queue, &mut state);
        }
    }
}

/// Name of the process group currently owning the session's PTY, i.e. the
/// command the user is waiting on. `None` while the shell itself is in the
/// foreground, so a pane header can fall back to showing the shell prompt.
///
/// Read from `/proc/<shell>/stat` rather than `tcgetpgrp`: the shell's own
/// entry names its controlling terminal's foreground group, so no PTY master
/// fd has to be threaded through the UI layer.
pub fn get_foreground_command(shell_pid: i32) -> Option<String> {
    let foreground_pgid = jterm_core::process::foreground_pgid_via_stat(shell_pid)?;
    if foreground_pgid == shell_pid {
        return None;
    }
    jterm_core::process::process_comm(foreground_pgid)
}

/// Preserve both ends of the session toggle across temporary tab previews.
pub struct SessionFocusHistory {
    pub(crate) origin: String,
    previous: Option<String>,
}

impl SessionFocusHistory {
    fn previous_after(self, final_session: &str) -> Option<String> {
        if self.origin == final_session {
            self.previous
        } else {
            Some(self.origin)
        }
    }
}

/// SessionManager - 管理所有终端会话
pub struct SessionManager {
    sessions: Vec<Session>,
    /// Kept index-aligned with `sessions`; handles already given to worker
    /// threads remain attached to the same session across tab reordering.
    protocol_responses: Vec<ProtocolResponseSender>,
    active_index: usize,
    repaint_ctx: egui::Context,
    configured_shell: Option<String>,
    /// 最近一次被切走的会话的稳定 ID。用于 SessionPrevActive
    /// (类似 Vim 的 Ctrl+^) 在两个 tab 间快速来回。存 session_id 而非
    /// index,避免增删/重排后索引漂移导致跳错。
    previous_session_id: Option<String>,
    /// Starting point for background-session output processing. Rotating this
    /// cursor prevents a noisy early tab from starving later hidden tabs.
    background_pump_cursor: usize,
    /// Theme colours every terminal reports to OSC 10/11/12/4 queries and
    /// DSR 996. `None` until the app first pushes the theme.
    terminal_default_colors: Option<TerminalDefaultColors>,
}

/// The theme's terminal colours in the form `TerminalState` reports them.
pub fn terminal_default_colors(theme: &crate::theme::Theme) -> TerminalDefaultColors {
    let rgb = |c: [u8; 3]| (c[0], c[1], c[2]);
    let mut ansi = [(0, 0, 0); 16];
    for (slot, color) in ansi.iter_mut().zip(theme.terminal.ansi_colors) {
        *slot = rgb(color);
    }
    TerminalDefaultColors {
        foreground: rgb(theme.terminal.foreground),
        background: rgb(theme.terminal.background),
        cursor: rgb(theme.terminal.cursor),
        ansi,
    }
}

#[derive(Debug, Default)]
pub struct BackgroundPumpResult {
    pub bytes_processed: usize,
    pub had_output: bool,
    pub has_more: bool,
    /// Child exits retain the real wait status when the PTY worker observed
    /// one. `None` means the event channel disconnected without a status.
    pub exited_sessions: Vec<ExitedSession>,
    pub errors: Vec<(usize, String)>,
    pub(crate) clipboard_requests: Vec<(
        usize,
        Vec<ClipboardReadRequest>,
        crate::terminal::ReplyDestination,
    )>,
    pub osc52_writes: Vec<(usize, String)>,
    pub(crate) osc52_queries: Vec<(usize, &'static [u8], crate::terminal::ReplyDestination)>,
    pub notifications: Vec<(usize, String, String)>,
    /// Sessions that rang BEL during this pump. One entry per session even
    /// if the PTY emitted many bells in the batch.
    #[allow(dead_code)] // binary app drains this beside OSC 9/777
    pub bells: Vec<usize>,
    /// Shell-reported OSC 133 output snapshots returned by the public
    /// session pump methods for compatibility.
    pub completed_command_outputs: Vec<(usize, CompletedCommandOutput)>,
    /// Provenance-aware additive completion stream. Boundary-inferred Agent
    /// termination appears only here; the compatibility field above retains
    /// its historical shell-reported-only behavior.
    pub completed_command_events: Vec<(usize, CompletedCommandEvent)>,
}

impl BackgroundPumpResult {
    fn with_legacy_completed_outputs(mut self) -> Self {
        self.completed_command_outputs = self
            .completed_command_events
            .iter()
            .filter(|(_, event)| event.completion_provenance == CompletionProvenance::ShellReported)
            .map(|(index, event)| (*index, event.completed.clone()))
            .collect();
        self
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SessionPumpScope<'a> {
    All,
    #[cfg(target_os = "linux")]
    #[allow(dead_code, reason = "The desktop binary owns the phone event pump")]
    PhoneOutput(u64),
    Inactive {
        visible_session_indices: &'a [usize],
        window_focused: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitedSession {
    pub session_id: String,
    pub exit_code: Option<i32>,
    pub exit_output_notice: Option<String>,
}

/// Successful result from creating a session. Callers that keep a long-lived
/// association must store `session_id`; `session_index` is only the current UI
/// insertion point and will drift when another tab closes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedSession {
    pub session_index: usize,
    pub session_id: String,
}

/// Retry one session's UI-accepted input as a single shell-writer message.
/// Success clears the exact FIFO, transient pressure preserves every byte, and
/// permanent failure clears bytes that can never be delivered again.
fn retry_pending_input(
    pending_input: &mut Vec<u8>,
    write: impl FnOnce(&[u8]) -> Result<(), ShellWriteError>,
) -> Result<bool, ShellWriteError> {
    if pending_input.is_empty() {
        return Ok(false);
    }
    match write(pending_input) {
        Ok(()) => {
            pending_input.clear();
            Ok(true)
        }
        Err(error) => {
            if !error.is_backpressure() {
                pending_input.clear();
            }
            Err(error)
        }
    }
}

/// Session-scoped barriers held by asynchronous protocol producers. Counts,
/// rather than a set, make overlapping guards for one session composable.
#[derive(Clone, Default)]
pub struct SessionInputBarriers {
    counts: Arc<ParkingMutex<HashMap<String, usize>>>,
}

impl SessionInputBarriers {
    pub fn acquire(&self, session_id: String) -> SessionInputBarrierGuard {
        *self.counts.lock().entry(session_id.clone()).or_default() += 1;
        SessionInputBarrierGuard {
            barriers: self.clone(),
            session_id,
        }
    }

    /// Keep both producer and protocol ordering gates held through an optional
    /// immediate control write. A later barrier cannot be overtaken by a
    /// check-then-queue race. Contention rejects the control without retry.
    pub(crate) fn try_admit_control(
        &self,
        session_id: &str,
        mouse_barrier_session_id: Option<&str>,
        responses: &ProtocolResponseSender,
        admit: impl FnOnce() -> bool,
    ) -> bool {
        if mouse_barrier_session_id == Some(session_id) {
            return false;
        }
        let Some(counts) = self.counts.try_lock() else {
            return false;
        };
        if counts.contains_key(session_id) {
            return false;
        }
        let Some(responses) = responses.queue.state.try_lock() else {
            return false;
        };
        if responses.closed
            || responses.accounted_messages != 0
            || responses.osc52_read_pending
            || !responses.osc52_refusals.is_empty()
        {
            return false;
        }
        admit()
    }

    pub fn blocks(&self, session_id: &str) -> bool {
        self.counts.lock().contains_key(session_id)
    }
}

#[must_use = "dropping the guard releases its session's input barrier"]
pub struct SessionInputBarrierGuard {
    barriers: SessionInputBarriers,
    session_id: String,
}

impl Drop for SessionInputBarrierGuard {
    fn drop(&mut self) {
        let mut counts = self.barriers.counts.lock();
        let Some(count) = counts.get_mut(&self.session_id) else {
            return;
        };
        *count = count.saturating_sub(1);
        if *count == 0 {
            counts.remove(&self.session_id);
        }
    }
}

pub(crate) fn user_input_is_blocked(
    session_id: &str,
    mouse_barrier_session_id: Option<&str>,
    protocol_barriers: &SessionInputBarriers,
) -> bool {
    mouse_barrier_session_id == Some(session_id) || protocol_barriers.blocks(session_id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UserInputFlushBlock {
    ProducerBarrier,
    ProtocolResponse,
}

/// Shared active/background ordering gate. Producer barriers are checked
/// first because a worker publishes its response and only then drops the
/// barrier; once the barrier is absent, the following FIFO read must observe
/// that response before user input may flush.
pub(crate) fn user_input_flush_block(
    session_id: &str,
    mouse_barrier_session_id: Option<&str>,
    protocol_barriers: &SessionInputBarriers,
    protocol_responses: &ProtocolResponseSender,
) -> Option<UserInputFlushBlock> {
    if user_input_is_blocked(session_id, mouse_barrier_session_id, protocol_barriers) {
        Some(UserInputFlushBlock::ProducerBarrier)
    } else if protocol_responses.has_pending() {
        Some(UserInputFlushBlock::ProtocolResponse)
    } else {
        None
    }
}

fn restored_or_fresh_session_id(
    candidate: Option<String>,
    used_session_ids: &HashSet<String>,
) -> String {
    restored_or_fresh_session_id_with(
        candidate,
        used_session_ids,
        crate::session::generate_session_id,
    )
}

fn restored_or_fresh_session_id_with(
    candidate: Option<String>,
    used_session_ids: &HashSet<String>,
    mut generate: impl FnMut() -> String,
) -> String {
    if let Some(id) = candidate
        .filter(|id| crate::session::is_valid_jsh_session_id(id) && !used_session_ids.contains(id))
    {
        return id;
    }
    loop {
        let id = generate();
        if !used_session_ids.contains(&id) {
            return id;
        }
    }
}

/// Local spawn/restore authority comes from the process, never from terminal
/// output. Missing observations use the existing default-directory fallback.
fn local_session_cwd(shell_pid: i32) -> Option<String> {
    jterm_core::process::process_cwd(shell_pid)
}

impl SessionManager {
    /// 创建新的会话管理器，初始化一个默认会话
    pub fn new(
        first_session: Session,
        repaint_ctx: egui::Context,
        configured_shell: Option<String>,
    ) -> Self {
        // The first session is constructed by the app before this manager;
        // arm configured direct CLIs here just as later tabs are armed in
        // new_terminal_state, before any queued PTY output is ingested.
        let mut terminal = first_session.terminal.lock();
        terminal.enable_pixel_mouse();
        if configured_shell
            .as_deref()
            .is_some_and(|program| crate::agent_cli::is_inline_launch(&[program.to_owned()]))
        {
            terminal.set_inline_cli_launch(true);
        }
        drop(terminal);
        let protocol_responses = vec![ProtocolResponseSender::new(repaint_ctx.clone())];
        SessionManager {
            sessions: vec![first_session],
            protocol_responses,
            active_index: 0,
            repaint_ctx,
            configured_shell,
            previous_session_id: None,
            background_pump_cursor: 0,
            terminal_default_colors: None,
        }
    }

    /// Push the theme's colours into every terminal, and remember them for
    /// sessions created later. Cheap when unchanged, so the app calls it every
    /// frame instead of hooking each of its theme-switch paths.
    pub fn set_terminal_default_colors(&mut self, colors: TerminalDefaultColors) {
        if self.terminal_default_colors == Some(colors) {
            return;
        }
        self.terminal_default_colors = Some(colors);
        for session in &self.sessions {
            session.terminal.lock().set_default_colors(colors);
        }
    }

    fn new_terminal_state(&self, cols: usize, rows: usize) -> TerminalState {
        let mut terminal = TerminalState::new_native_session(cols, rows);
        terminal.enable_pixel_mouse();
        terminal.set_inline_cli_launch(
            self.configured_shell
                .as_deref()
                .is_some_and(|program| crate::agent_cli::is_inline_launch(&[program.to_owned()])),
        );
        if let Some(colors) = self.terminal_default_colors {
            terminal.set_default_colors(colors);
        }
        terminal
    }

    /// Fairly parse PTY output for every non-active session within one shared
    /// byte budget. Visible split panes are considered first, then hidden tabs
    /// are rotated between frames. This keeps every visible pane live and
    /// prevents bounded PTY channels from permanently back-pressuring jobs.
    #[allow(dead_code)] // The binary uses the event-only pump.
    pub fn pump_inactive_sessions(
        &mut self,
        total_budget: usize,
        visible_session_indices: &[usize],
        mouse_barrier_session_id: Option<&str>,
        protocol_input_barriers: &SessionInputBarriers,
        window_focused: bool,
    ) -> BackgroundPumpResult {
        self.pump_session_events(
            total_budget,
            mouse_barrier_session_id,
            protocol_input_barriers,
            SessionPumpScope::Inactive {
                visible_session_indices,
                window_focused,
            },
        )
        .with_legacy_completed_outputs()
    }

    /// Advance every owner while no root UI pass runs. Uses the same bounded
    /// response queues and fair parse budget as visible/background processing.
    #[allow(dead_code)] // The binary uses the event-only pump.
    pub fn pump_all_sessions(
        &mut self,
        total_budget: usize,
        mouse_barrier_session_id: Option<&str>,
        protocol_input_barriers: &SessionInputBarriers,
    ) -> BackgroundPumpResult {
        self.pump_session_events(
            total_budget,
            mouse_barrier_session_id,
            protocol_input_barriers,
            SessionPumpScope::All,
        )
        .with_legacy_completed_outputs()
    }

    pub(crate) fn pump_session_events(
        &mut self,
        total_budget: usize,
        mouse_barrier_session_id: Option<&str>,
        protocol_input_barriers: &SessionInputBarriers,
        scope: SessionPumpScope<'_>,
    ) -> BackgroundPumpResult {
        let (active_index, visible_session_indices, window_focused) = match scope {
            SessionPumpScope::All => (usize::MAX, &[][..], false),
            #[cfg(target_os = "linux")]
            SessionPumpScope::PhoneOutput(_) => (usize::MAX, &[][..], false),
            SessionPumpScope::Inactive {
                visible_session_indices,
                window_focused,
            } => (self.active_index, visible_session_indices, window_focused),
        };
        let order = background_pump_order(
            active_index,
            self.sessions.len(),
            visible_session_indices,
            self.background_pump_cursor,
        );
        // Take a readiness snapshot so idle tabs do not reserve bytes from
        // the busy panes that run before them. Visit every live PTY below.
        let order: Vec<_> = order
            .into_iter()
            .filter(|&index| {
                let session = &self.sessions[index];
                #[cfg(target_os = "linux")]
                if let SessionPumpScope::PhoneOutput(connection) = scope {
                    return session.phone_output_ready(connection);
                }
                session.purpose != SessionPurpose::RetainedCommand
            })
            .map(|index| (index, self.sessions[index].shell.has_pending_output()))
            .collect();
        if self.sessions.len() > 1 {
            self.background_pump_cursor = (self.background_pump_cursor + 1) % self.sessions.len();
        }

        let mut result = BackgroundPumpResult::default();
        let mut remaining_budget = total_budget;
        let mut remaining_ready = order.iter().filter(|(_, ready)| *ready).count();

        for (session_idx, output_ready) in order {
            // Probe for disconnects or output that raced the snapshot without
            // reserving a full share for each quiet PTY.
            let mut share = if remaining_budget == 0 {
                0
            } else if output_ready {
                (remaining_budget / remaining_ready.max(1)).max(1)
            } else {
                1
            };
            remaining_ready -= usize::from(output_ready);
            let session = &mut self.sessions[session_idx];
            let protocol_responses = self.protocol_responses[session_idx].clone();
            if let Err(error) = protocol_responses.flush(&session.shell) {
                if !error.is_backpressure() {
                    result.errors.push((session_idx, error.to_string()));
                }
            }
            match user_input_flush_block(
                &session.metadata.session_id,
                mouse_barrier_session_id,
                protocol_input_barriers,
                &protocol_responses,
            ) {
                Some(UserInputFlushBlock::ProducerBarrier) => {
                    // An asynchronous protocol producer or a stateful mouse
                    // edge still owns this session's ordering boundary. Keep
                    // draining PTY output, but hold newer user bytes; unrelated
                    // sessions continue independently.
                    result.has_more |= !session.pending_input.is_empty();
                }
                // Do not accept more PTY protocol requests while an older
                // reply is waiting for shell-writer capacity. This propagates
                // bounded backpressure and protects the critical reserve.
                Some(UserInputFlushBlock::ProtocolResponse) => {
                    share = 0;
                    result.has_more = true;
                }
                None => {
                    let shell = &session.shell;
                    match retry_pending_input(&mut session.pending_input, |bytes| {
                        shell.write(bytes)
                    }) {
                        Ok(_) => {}
                        Err(error) if error.is_backpressure() => result.has_more = true,
                        Err(error) => result.errors.push((session_idx, error.to_string())),
                    }
                }
            }
            if visible_session_indices.contains(&session_idx) && window_focused {
                session.metadata.unseen_output = false;
            }
            let mut terminal = session.terminal.lock();
            let progress = session.shell.poll_output(
                share,
                || !protocol_responses.has_pending(),
                |data, _| {
                    terminal.process_output_buffer(data, |_| {});
                    session
                        .terminal_presentation
                        .note_output(std::time::Instant::now());
                },
            );
            if progress.bytes_applied != 0 {
                result.had_output = true;
                result.bytes_processed += progress.bytes_applied;
                remaining_budget = remaining_budget.saturating_sub(progress.bytes_applied);
                // Visible split panes already display their output.
                if !visible_session_indices.contains(&session_idx) {
                    coalesce_unpainted_rows(&mut terminal);
                    session.metadata.unseen_output = true;
                }
            }

            // Timers and terminal side effects also progress when a PTY is silent.
            terminal.check_sync_output_timeout();
            if let Err(error) = protocol_responses.capture_terminal_output(&mut terminal) {
                if error == ProtocolResponseQueueError::Full {
                    result.has_more = true;
                } else {
                    result.errors.push((session_idx, error.to_string()));
                }
            }
            let clipboard_destination = terminal.take_clipboard_reply_destination();
            let clipboard_requests = terminal.take_clipboard_read_requests();
            if !clipboard_requests.is_empty() {
                result.clipboard_requests.push((
                    session_idx,
                    clipboard_requests,
                    clipboard_destination,
                ));
            }
            if let Some(text) = terminal.take_osc52_clipboard_set() {
                result.osc52_writes.push((session_idx, text));
            }
            while let Some(terminator) = terminal.take_osc52_clipboard_query() {
                result
                    .osc52_queries
                    .push((session_idx, terminator, clipboard_destination));
            }
            for (title, body) in terminal.pending_notifications.drain(..) {
                result.notifications.push((session_idx, title, body));
            }
            if terminal.take_pending_bell() {
                // Inactive sessions are never the focused pane. An unfocused
                // window also badges a visible split, matching anvil.
                if bell_sets_unseen(window_focused, false) {
                    session.metadata.unseen_output = true;
                }
                result.bells.push(session_idx);
            }
            result.completed_command_events.extend(
                terminal
                    .take_completed_command_events()
                    .into_iter()
                    .map(|event| (session_idx, event)),
            );
            drop(terminal);
            if let Err(error) = protocol_responses.flush(&session.shell) {
                if !error.is_backpressure() {
                    result.errors.push((session_idx, error.to_string()));
                }
            }

            match progress.notice {
                Some(OutputNotice::Exited { code, tail, .. }) => {
                    session.exit_tail = tail;
                    result.exited_sessions.push(ExitedSession {
                        session_id: session.metadata.session_id.clone(),
                        exit_code: code,
                        exit_output_notice: session.exit_output_notice(code),
                    });
                }
                Some(OutputNotice::Error(error)) => result.errors.push((session_idx, error)),
                None => {}
            }
            result.has_more |= progress.has_more || protocol_responses.has_pending();
        }

        result
    }

    /// 创建新会话并添加到当前活跃会话的右侧，继承当前工作目录
    pub fn new_session(
        &mut self,
        name: Option<String>,
        tags: Option<Vec<String>>,
        cols: usize,
        rows: usize,
        scrollback_lines: usize,
    ) -> usize {
        self.insert_session(name, tags, cols, rows, scrollback_lines, None)
    }

    /// Start an interactive shell in an explicit local directory. Unlike the
    /// legacy index-returning helper this reports spawn/cwd failures instead of
    /// silently returning the previously active session.
    pub fn new_session_in_cwd(
        &mut self,
        name: Option<String>,
        tags: Option<Vec<String>>,
        cwd: &Path,
        cols: usize,
        rows: usize,
        scrollback_lines: usize,
    ) -> Result<CreatedSession, String> {
        if !cwd.is_absolute() {
            return Err("session working directory must be absolute".to_string());
        }
        let cwd = cwd
            .to_str()
            .ok_or_else(|| "session working directory is not valid UTF-8".to_string())?;
        self.try_insert_session(
            name,
            tags,
            cols,
            rows,
            scrollback_lines,
            None,
            Some(cwd),
            None,
        )
    }

    /// 以显式 argv 打开一次性辅助会话(例如 jsh 安装脚本)，而不是交互 shell。
    /// 脚本自己打印进度，会话本身就是进度界面。
    pub fn new_command_session(
        &mut self,
        name: String,
        argv: Vec<String>,
        cols: usize,
        rows: usize,
        scrollback_lines: usize,
    ) -> usize {
        self.insert_session(Some(name), None, cols, rows, scrollback_lines, Some(argv))
    }

    /// Start a one-shot command in an explicit working directory and return
    /// its stable identity. Unlike the legacy UI helpers this never falls back
    /// to the active session on spawn failure, which prevents a task from being
    /// silently bound to the wrong PTY.
    pub fn new_command_session_in_cwd(
        &mut self,
        name: String,
        argv: Vec<String>,
        cwd: &Path,
        cols: usize,
        rows: usize,
        scrollback_lines: usize,
    ) -> Result<CreatedSession, String> {
        if !cwd.is_absolute() {
            return Err("command working directory must be absolute".to_string());
        }
        let cwd = cwd
            .to_str()
            .ok_or_else(|| "command working directory is not valid UTF-8".to_string())?;
        self.try_insert_session(
            Some(name),
            None,
            cols,
            rows,
            scrollback_lines,
            Some(argv),
            Some(cwd),
            None,
        )
    }

    /// Validation-only spawn path. The directory descriptor was opened and
    /// Git-verified during preflight, then moved intact to the child for
    /// `fchdir`; no mutable pathname is re-resolved at process start.
    #[allow(clippy::too_many_arguments)]
    #[allow(dead_code)]
    pub(crate) fn new_validation_session_in_cwd(
        &mut self,
        name: String,
        argv: Vec<String>,
        cwd: &Path,
        pinned_cwd: crate::pty::PinnedDirectory,
        cols: usize,
        rows: usize,
        scrollback_lines: usize,
    ) -> Result<CreatedSession, String> {
        if !cwd.is_absolute() {
            return Err("validation working directory must be absolute".to_string());
        }
        let cwd = cwd
            .to_str()
            .ok_or_else(|| "validation working directory is not valid UTF-8".to_string())?;
        self.try_insert_session(
            Some(name),
            None,
            cols,
            rows,
            scrollback_lines,
            Some(argv),
            Some(cwd),
            Some(pinned_cwd),
        )
    }

    /// Resolve an argv for re-running a task's exact validation command with
    /// the absolute shell identity captured from its source session.
    /// Resolution happens before a session is inserted, so a missing or
    /// invalid shell cannot leave behind a misleading empty validation tab.
    pub fn validation_command_argv(
        &self,
        source_shell: &str,
        command: &str,
    ) -> Result<Vec<String>, String> {
        crate::pty::validation_command_argv(Some(source_shell), command)
            .map_err(|error| error.to_string())
    }

    /// Freeze an exited one-shot command in place so its terminal transcript
    /// remains reviewable. Only an already-ephemeral session may transition;
    /// ordinary shells can never be converted by a stale task binding.
    pub fn retain_exited_command(&mut self, session_id: &str) -> bool {
        let Some(index) = self
            .sessions
            .iter()
            .position(|session| session.metadata.session_id == session_id)
        else {
            return false;
        };
        let session = &self.sessions[index];
        if session.purpose == SessionPurpose::Interactive || !session.shell.output_finished() {
            return false;
        }
        self.freeze_exited_terminal(index);
        true
    }

    /// A last shell with an incomplete tail stays available for review after
    /// its exit is observed, so the window can show the notice and transcript.
    #[allow(dead_code)] // Called by the binary app.
    pub(crate) fn retain_incomplete_exit(&mut self, session_id: &str) -> bool {
        let Some(index) = self.index_of(session_id) else {
            return false;
        };
        if self.sessions[index].exit_tail.notice().is_none() {
            return false;
        }
        self.freeze_exited_terminal(index);
        true
    }

    /// Preserve the last startup failure without retrying its retired actor.
    #[allow(dead_code)] // Called by the binary app.
    pub(crate) fn retain_failed_startup(&mut self, session_id: &str) {
        if let Some(index) = self.index_of(session_id) {
            self.freeze_exited_terminal(index);
        }
    }

    fn freeze_exited_terminal(&mut self, index: usize) {
        let session = &mut self.sessions[index];
        session.purpose = SessionPurpose::RetainedCommand;
        session.pending_input.clear();
        self.protocol_responses[index].close();
    }

    fn insert_session(
        &mut self,
        name: Option<String>,
        tags: Option<Vec<String>>,
        cols: usize,
        rows: usize,
        scrollback_lines: usize,
        command_argv: Option<Vec<String>>,
    ) -> usize {
        // This launches a local shell (or local helper), even when the source
        // pane is showing SSH/container output. OSC 133 and OSC 7 share the
        // terminal's display cwd, so that field has no reliable local-host
        // provenance. An unreadable/exited process keeps the default-cwd path.
        let cwd = self
            .sessions
            .get(self.active_index)
            .and_then(|session| local_session_cwd(session.get_shell_pid()));

        match self.try_insert_session(
            name,
            tags,
            cols,
            rows,
            scrollback_lines,
            command_argv,
            cwd.as_deref(),
            None,
        ) {
            Ok(created) => created.session_index,
            Err(error) => {
                eprintln!("Failed to create new session: {error}");
                self.active_index
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_insert_session(
        &mut self,
        name: Option<String>,
        tags: Option<Vec<String>>,
        cols: usize,
        rows: usize,
        scrollback_lines: usize,
        command_argv: Option<Vec<String>>,
        cwd: Option<&str>,
        pinned_cwd: Option<crate::pty::PinnedDirectory>,
    ) -> Result<CreatedSession, String> {
        let (cols, rows) = clamp_terminal_dimensions(cols, rows);
        let insert_index = self.active_index + 1;
        let name = name.unwrap_or_else(|| format!("Session {}", self.sessions.len() + 1));
        let tags = tags.unwrap_or_default();

        // 在启动 shell 前分配稳定 ID；jsh 的 --session、tab 路由和执行
        // journal 必须从第一条输出起使用同一个值。
        let used_session_ids = self
            .sessions
            .iter()
            .map(|session| session.metadata.session_id.clone())
            .collect();
        let session_id = restored_or_fresh_session_id(None, &used_session_ids);
        let shell = ShellSession::new_with_pinned_cwd(
            cols,
            rows,
            cwd,
            Some(&session_id),
            self.configured_shell.as_deref(),
            command_argv.as_deref(),
            pinned_cwd,
            self.terminal_default_colors.map(|colors| colors.background),
            crate::runtime_wake::shell_wake(self.repaint_ctx.clone()),
        )
        .map_err(|error| format!("{error:#}"))?;
        let mut terminal = self.new_terminal_state(cols, rows);
        if let Some(argv) = command_argv.as_deref() {
            terminal.set_inline_cli_launch(crate::agent_cli::is_inline_launch(argv));
        }
        terminal.set_max_scrollback(scrollback_lines);
        let terminal = Arc::new(ParkingMutex::new(terminal));
        let mut session =
            Session::new_with_session_id(name, tags, terminal, shell, session_id.clone());
        if command_argv.is_some() {
            session.purpose = SessionPurpose::EphemeralCommand;
        }
        self.sessions.insert(insert_index, session);
        self.protocol_responses.insert(
            insert_index,
            ProtocolResponseSender::new(self.repaint_ctx.clone()),
        );
        Ok(CreatedSession {
            session_index: insert_index,
            session_id,
        })
    }

    /// 关闭指定会话
    pub fn close_session(&mut self, index: usize) -> bool {
        if index >= self.sessions.len() {
            return false;
        }

        if self.sessions.len() == 1 {
            // 不允许关闭最后一个会话
            return false;
        }

        self.sessions.remove(index);
        let responses = self.protocol_responses.remove(index);
        responses.close();

        // 调整活跃会话索引:
        // - 关闭的是活跃会话之前的会话:活跃会话整体左移一位,索引需 -1 才能继续指向同一会话。
        // - 关闭的就是活跃会话:索引保持不变,自然指向原先的下一个会话(下方再做越界钳制)。
        if index < self.active_index {
            self.active_index -= 1;
        }
        if self.active_index >= self.sessions.len() {
            self.active_index = self.sessions.len() - 1;
        }

        true
    }

    /// 切换到指定会话
    pub fn switch_session(&mut self, index: usize) -> bool {
        if index < self.sessions.len() {
            // 仅在真正切走时记录前一个会话的稳定 ID,供 SessionPrevActive 反跳。
            // 跳同一个 tab 不算切换,否则 Ctrl+` 反跳会失去意义。
            if index != self.active_index {
                if let Some(prev) = self.sessions.get(self.active_index) {
                    self.previous_session_id = Some(prev.metadata.session_id.clone());
                }
            }
            self.active_index = index;
            if let Some(session) = self.sessions.get_mut(index) {
                session.metadata.update_last_active();
                // 切到该会话即视为"已查看",清掉活动指示点。
                session.metadata.unseen_output = false;
            }
            true
        } else {
            false
        }
    }

    /// Snapshot the active and previous sessions before previewing other tabs.
    pub fn capture_focus_history(&self) -> Option<SessionFocusHistory> {
        Some(SessionFocusHistory {
            origin: self
                .sessions
                .get(self.active_index)?
                .metadata
                .session_id
                .clone(),
            previous: self.previous_session_id.clone(),
        })
    }

    /// Commit only the final focus change, ignoring intermediate previews.
    pub fn finish_focus_preview(&mut self, before: Option<SessionFocusHistory>) {
        if let (Some(before), Some(active)) = (before, self.sessions.get(self.active_index)) {
            self.previous_session_id = before.previous_after(&active.metadata.session_id);
        }
    }

    /// Resolve the most recently left session without mutating activation.
    /// Callers must route the returned index through TerminalApp's single
    /// activation path so focus authority epochs cannot miss the switch.
    pub fn previous_active_index(&self) -> Option<usize> {
        let prev_id = self.previous_session_id.as_deref()?;
        self.sessions
            .iter()
            .position(|session| session.metadata.session_id == prev_id)
            .filter(|index| *index != self.active_index)
    }

    /// Mark background output that is queued or awaiting the parser.
    pub fn refresh_unseen_flags(&mut self, visible_session_indices: &[usize]) {
        let active = self.active_index;
        for (i, s) in self.sessions.iter_mut().enumerate() {
            s.metadata.unseen_output = refreshed_unseen_output(
                s.metadata.unseen_output,
                i == active,
                visible_session_indices.contains(&i),
                s.shell.has_pending_output(),
            );
        }
    }

    /// 获取当前活跃会话的索引
    pub fn active_index(&self) -> usize {
        self.active_index
    }

    /// Update the shell override used for subsequently-created sessions.
    /// Existing PTYs keep running unchanged.
    pub fn set_configured_shell(&mut self, shell: Option<String>) {
        self.configured_shell = shell;
    }

    /// 获取当前活跃会话（可变引用）
    pub fn get_active_session_mut(&mut self) -> &mut Session {
        &mut self.sessions[self.active_index]
    }

    /// 获取指定索引的会话（可变引用）
    pub fn get_session_mut(&mut self, index: usize) -> Option<&mut Session> {
        self.sessions.get_mut(index)
    }

    pub fn protocol_response_sender(&self, index: usize) -> Option<ProtocolResponseSender> {
        self.protocol_responses.get(index).cloned()
    }

    pub fn flush_protocol_responses(&self, index: usize) -> Option<Result<usize, ShellWriteError>> {
        let sender = self.protocol_responses.get(index)?;
        let session = self.sessions.get(index)?;
        if session.purpose == SessionPurpose::RetainedCommand {
            return Some(Ok(0));
        }
        let _ = sender.capture_terminal_output(&mut session.terminal.lock());
        Some(sender.flush(&session.shell))
    }

    /// 获取所有会话的不可变引用
    pub fn sessions(&self) -> &[Session] {
        &self.sessions
    }

    /// 获取所有会话的可变引用
    pub fn sessions_mut(&mut self) -> &mut [Session] {
        &mut self.sessions
    }

    /// 会话总数（始终 ≥ 1，不存在空状态，故无 is_empty）
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    /// 用稳定 session ID 反查当前索引。跨帧保存的引用（拖拽、待确认粘贴）
    /// 必须走这里：索引会因关闭/重排而漂移。
    pub fn index_of(&self, session_id: &str) -> Option<usize> {
        self.sessions
            .iter()
            .position(|session| session.metadata.session_id == session_id)
    }

    /// 获取会话列表的快照用于持久化（包含 cwd）
    pub fn get_session_snapshots(&self) -> Vec<session_persistence::SessionSnapshot> {
        self.sessions
            .iter()
            .filter(|session| session.purpose == SessionPurpose::Interactive)
            .map(|s| {
                // Restore always starts a local shell. A displayed remote cwd
                // must not become a same-spelled directory on this computer.
                let cwd = local_session_cwd(s.get_shell_pid());
                session_persistence::SessionSnapshot {
                    name: s.metadata.name.clone(),
                    tags: s.metadata.tags.clone(),
                    cwd,
                    session_id: Some(s.metadata.session_id.clone()),
                    custom_name: s.metadata.custom_name.clone(),
                }
            })
            .collect()
    }

    /// Active index in the filtered, restorable snapshot. When an ephemeral
    /// command owns focus, fall back to the first interactive shell rather
    /// than persisting an index that would select a different restored tab.
    pub fn restorable_active_index(&self) -> Option<usize> {
        let active_id = self
            .sessions
            .get(self.active_index)
            .filter(|session| session.purpose == SessionPurpose::Interactive)
            .map(|session| session.metadata.session_id.as_str());
        active_id
            .and_then(|active_id| {
                self.sessions
                    .iter()
                    .filter(|session| session.purpose == SessionPurpose::Interactive)
                    .position(|session| session.metadata.session_id == active_id)
            })
            .or_else(|| {
                self.sessions
                    .iter()
                    .any(|session| session.purpose == SessionPurpose::Interactive)
                    .then_some(0)
            })
    }

    /// 从快照恢复额外的会话（第一个已经在外部创建好）
    pub fn restore_from_snapshots(
        &mut self,
        snapshots: Vec<session_persistence::SessionSnapshot>,
        active_index: Option<usize>,
    ) {
        let mut restored_indices = vec![None; snapshots.len()];
        // 第一个 shell 的 ID 已在 spawn 前从同一快照规范化并固定；这里
        // 只恢复展示元数据，绝不能再用损坏的磁盘值改写跨进程路由键。
        if let Some(first) = snapshots.first() {
            if let Some(session) = self.sessions.get_mut(0) {
                session.metadata.name = first.name.clone();
                session.metadata.tags = first.tags.clone();
                session.metadata.custom_name = first.custom_name.clone();
                restored_indices[0] = Some(0);
            }
        }

        let mut used_session_ids = self
            .sessions
            .iter()
            .map(|session| session.metadata.session_id.clone())
            .collect::<HashSet<_>>();
        // 为剩余快照创建新会话
        for (snapshot_idx, snap) in snapshots.into_iter().enumerate().skip(1) {
            let session_persistence::SessionSnapshot {
                name,
                tags,
                cwd,
                session_id,
                custom_name,
            } = snap;
            let session_id = restored_or_fresh_session_id(session_id, &used_session_ids);
            used_session_ids.insert(session_id.clone());
            let cwd_ref = cwd.as_deref();
            let mut shell_result = ShellSession::new_with_pinned_cwd(
                80,
                24,
                cwd_ref,
                Some(&session_id),
                self.configured_shell.as_deref(),
                None,
                None,
                self.terminal_default_colors.map(|colors| colors.background),
                crate::runtime_wake::shell_wake(self.repaint_ctx.clone()),
            );
            if let Err(error) = &shell_result {
                if cwd_ref.is_some() && ShellSession::failed_working_directory(error) {
                    eprintln!(
                        "Failed to restore session in saved cwd ({error:#}); retrying in default cwd"
                    );
                    shell_result = ShellSession::new_with_pinned_cwd(
                        80,
                        24,
                        None,
                        Some(&session_id),
                        self.configured_shell.as_deref(),
                        None,
                        None,
                        self.terminal_default_colors.map(|colors| colors.background),
                        crate::runtime_wake::shell_wake(self.repaint_ctx.clone()),
                    );
                }
            }
            match shell_result {
                Ok(shell) => {
                    let terminal = Arc::new(ParkingMutex::new(self.new_terminal_state(80, 24)));
                    let mut session =
                        Session::new_with_session_id(name, tags, terminal, shell, session_id);
                    session.metadata.custom_name = custom_name;
                    self.sessions.push(session);
                    self.protocol_responses
                        .push(ProtocolResponseSender::new(self.repaint_ctx.clone()));
                    restored_indices[snapshot_idx] = Some(self.sessions.len() - 1);
                }
                Err(e) => {
                    eprintln!("Failed to restore session: {e:#}");
                }
            }
        }

        // 恢复活跃标签页
        if let Some(idx) = active_index.and_then(|idx| {
            restored_indices
                .get(idx)
                .and_then(|restored_idx| *restored_idx)
        }) {
            self.active_index = idx;
        }
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        for sender in &self.protocol_responses {
            sender.close();
        }
    }
}

/// The renderer normally clears dirty spans after a live paint. A hidden
/// window can consume an unbounded stream before its next paint. Keep sparse
/// damage, but once spans outnumber rows, invalidate the whole grid instead.
fn coalesce_unpainted_rows(terminal: &mut TerminalState) {
    let rows = terminal.vt.screen.grid.rows();
    if terminal.dirty_region.rows.len() > rows {
        terminal.dirty_region.mark_all(rows);
    }
}

fn background_pump_order(
    active_index: usize,
    session_count: usize,
    visible_session_indices: &[usize],
    cursor: usize,
) -> Vec<usize> {
    let mut order = Vec::with_capacity(session_count.saturating_sub(1));

    for &idx in visible_session_indices {
        if idx < session_count && idx != active_index && !order.contains(&idx) {
            order.push(idx);
        }
    }

    if session_count > 0 {
        let start = cursor % session_count;
        for offset in 0..session_count {
            let idx = (start + offset) % session_count;
            if idx != active_index && !order.contains(&idx) {
                order.push(idx);
            }
        }
    }

    order
}

/// Whether a BEL should light the tab unread dot. Same rule as anvil:
/// badge unless this pane is current *and* the window is focused.
pub fn bell_sets_unseen(window_focused: bool, pane_is_current: bool) -> bool {
    !window_focused || !pane_is_current
}

fn refreshed_unseen_output(
    current: bool,
    is_active: bool,
    is_visible: bool,
    has_pending_events: bool,
) -> bool {
    if is_active || is_visible {
        false
    } else {
        current || has_pending_events
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn recent_tab_hover_only_commits_the_final_session_transition() {
        let before = || super::SessionFocusHistory {
            origin: "B".into(),
            previous: Some("A".into()),
        };
        // Cancelling a preview of C or moving B into a split in C leaves
        // B focused. Moving a background source D instead really leaves B.
        assert_eq!(before().previous_after("B").as_deref(), Some("A"));
        assert_eq!(before().previous_after("D").as_deref(), Some("B"));
        assert_eq!(before().previous_after("C").as_deref(), Some("B"));
    }

    use super::{
        background_pump_order, bell_sets_unseen, refreshed_unseen_output,
        restored_or_fresh_session_id, retry_pending_input, user_input_flush_block,
        user_input_is_blocked, ProtocolResponseLimits, ProtocolResponseQueueError,
        ProtocolResponseSender, SessionInputBarriers, SessionManager, SessionPumpScope,
        UserInputFlushBlock,
    };
    use crate::block_mode::CompletionProvenance;
    use crate::session::{Session, SessionPurpose};
    use crate::shell::{ShellSession, ShellWriteError};
    use crate::terminal::TerminalState;
    use parking_lot::Mutex as ParkingMutex;
    use std::collections::HashSet;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    fn tiny_protocol_limits() -> ProtocolResponseLimits {
        ProtocolResponseLimits {
            byte_capacity: 10,
            message_capacity: 4,
            max_message_bytes: 8,
            critical_reserve_bytes: 2,
            critical_reserve_messages: 1,
        }
    }

    #[cfg(unix)]
    fn wait_for_exit(manager: &mut SessionManager, session_id: &str) -> super::ExitedSession {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let barriers = SessionInputBarriers::default();
        loop {
            let status = manager.pump_all_sessions(4096, None, &barriers);
            if let Some(exit) = status
                .exited_sessions
                .into_iter()
                .find(|exit| exit.session_id == session_id)
            {
                return exit;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fixture shell did not exit"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn incomplete_exit_keeps_the_last_shell_available_for_review() {
        let repaint = egui::Context::default();
        let argv = vec!["/bin/sh".into(), "-c".into(), "exit 17".into()];
        let shell = ShellSession::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(repaint.clone()),
        )
        .unwrap();
        let session = Session::new(
            "Fixture shell".to_string(),
            Vec::new(),
            Arc::new(ParkingMutex::new(TerminalState::new(80, 24))),
            shell,
        );
        let id = session.metadata.session_id.clone();
        let mut manager = SessionManager::new(session, repaint, None);
        let code = wait_for_exit(&mut manager, &id).exit_code;
        assert_eq!(code, Some(17));
        assert!(!manager.retain_incomplete_exit(&id));
        let session = manager.get_active_session_mut();
        session.exit_tail = jterm_core::exit_status::ExitTail::ReadFailed;
        let status = session.exit_output_notice(code).unwrap();
        assert!(status.starts_with("Fixture shell exited with code 17."));
        assert!(status.contains("Some final output may have been omitted."));
        assert!(manager.retain_incomplete_exit(&id));
        let session = manager.get_active_session_mut();
        assert_eq!(session.purpose, SessionPurpose::RetainedCommand);
        assert!(!session.queue_input(b"ignored"));
    }

    #[test]
    fn exact_argv_sessions_are_not_restored_as_interactive_shells() {
        let repaint = egui::Context::default();
        let first_id = format!("test-root-{}", uuid::Uuid::new_v4());
        let first_shell = ShellSession::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            Some(&first_id),
            Some("/bin/sh"),
            None,
            crate::runtime_wake::egui_wake(repaint.clone()),
        )
        .expect("interactive fixture shell starts");
        assert_eq!(
            std::fs::canonicalize(first_shell.shell_program().unwrap()).unwrap(),
            std::fs::canonicalize("/bin/sh").unwrap()
        );
        let first = Session::new_with_session_id(
            "interactive".to_string(),
            Vec::new(),
            Arc::new(ParkingMutex::new(TerminalState::new(80, 24))),
            first_shell,
            first_id.clone(),
        );
        let mut manager = SessionManager::new(first, repaint, Some("/bad/configured/shell".into()));
        let source_shell = manager.sessions()[0]
            .shell
            .shell_program()
            .unwrap()
            .to_string();
        let validation_argv = manager
            .validation_command_argv(&source_shell, "exit 0")
            .expect("validation uses the captured source shell, not the hot configuration");
        assert_eq!(
            std::fs::canonicalize(&validation_argv[0]).unwrap(),
            std::fs::canonicalize("/bin/sh").unwrap()
        );

        let created = manager
            .new_command_session_in_cwd(
                "Agent".to_string(),
                vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "exit 0".to_string(),
                ],
                Path::new("/tmp"),
                80,
                24,
                100,
            )
            .expect("explicit argv bypasses configured interactive shell");
        assert_eq!(
            manager.sessions()[created.session_index].purpose,
            SessionPurpose::EphemeralCommand
        );
        assert!(!manager.retain_exited_command(&created.session_id));
        assert_eq!(
            wait_for_exit(&mut manager, &created.session_id).exit_code,
            Some(0)
        );
        assert!(manager.retain_exited_command(&created.session_id));
        assert_eq!(
            manager.sessions()[created.session_index].purpose,
            SessionPurpose::RetainedCommand
        );
        assert!(!manager.sessions_mut()[created.session_index].queue_input(b"ignored"));
        assert!(manager.sessions()[created.session_index]
            .pending_input
            .is_empty());
        assert!(!manager.retain_exited_command(&first_id));

        manager.switch_session(created.session_index);
        let active_before_resolution = manager.active_index();
        assert_eq!(manager.previous_active_index(), Some(0));
        assert_eq!(
            manager.active_index(),
            active_before_resolution,
            "previous-session lookup must not pre-switch around TerminalApp's focus epoch gate"
        );
        let previous = manager.previous_active_index().unwrap();
        assert!(manager.switch_session(previous));
        assert_eq!(manager.active_index(), 0);
        assert_eq!(manager.previous_active_index(), Some(created.session_index));
        assert_eq!(manager.restorable_active_index(), Some(0));
        let snapshots = manager.get_session_snapshots();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].session_id.as_deref(), Some(first_id.as_str()));
    }

    #[test]
    fn explicit_interactive_session_uses_the_requested_absolute_cwd() {
        let repaint = egui::Context::default();
        let first_id = format!("test-root-{}", uuid::Uuid::new_v4());
        let first_shell = ShellSession::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            Some(&first_id),
            Some("/bin/sh"),
            None,
            crate::runtime_wake::egui_wake(repaint.clone()),
        )
        .expect("interactive fixture shell starts");
        let first = Session::new_with_session_id(
            "interactive".to_string(),
            Vec::new(),
            Arc::new(ParkingMutex::new(TerminalState::new(80, 24))),
            first_shell,
            first_id,
        );
        let mut manager = SessionManager::new(first, repaint, Some("/bin/sh".into()));

        let before = manager.len();
        assert!(manager
            .new_session_in_cwd(None, None, Path::new("relative/path"), 80, 24, 100)
            .is_err());
        assert_eq!(manager.len(), before, "a rejected cwd must not add a tab");

        let requested = std::env::temp_dir();
        let created = manager
            .new_session_in_cwd(None, None, &requested, 80, 24, 100)
            .expect("absolute local cwd starts an interactive session");
        assert_eq!(
            manager.sessions()[created.session_index].purpose,
            SessionPurpose::Interactive
        );
        let actual = jterm_core::process::process_cwd(
            manager.sessions()[created.session_index].get_shell_pid(),
        )
        .expect("spawned shell exposes its cwd");
        assert_eq!(
            std::fs::canonicalize(actual).unwrap(),
            std::fs::canonicalize(requested).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn logic_only_pump_services_real_active_pty_protocol_and_exit() {
        let repaint = egui::Context::default();
        let argv = vec!["/usr/bin/python3".into(), "-c".into(),
            "import os,tty; tty.setraw(0); os.write(1,b'\x1b[5n'); reply=os.read(0,4); os.write(1,b'REPLY='+reply.hex().encode()); raise SystemExit(0 if reply==b'\x1b[0n' else 9)".into()];
        let shell = ShellSession::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(repaint.clone()),
        )
        .unwrap();
        let session = Session::new(
            "logic-only".into(),
            Vec::new(),
            Arc::new(ParkingMutex::new(TerminalState::new(80, 24))),
            shell,
        );
        let id = session.metadata.session_id.clone();
        let mut manager = SessionManager::new(session, repaint, None);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let barriers = SessionInputBarriers::default();
        let mut bytes = 0;
        loop {
            let pump = manager.pump_all_sessions(7, None, &barriers);
            assert!(pump.bytes_processed <= 7);
            assert!(pump.errors.is_empty(), "{:?}", pump.errors);
            bytes += pump.bytes_processed;
            if let Some(exit) = pump.exited_sessions.first() {
                assert_eq!(exit.session_id, id);
                assert_eq!(exit.exit_code, Some(0));
                assert!(
                    exit.exit_output_notice.is_none(),
                    "{:?}",
                    exit.exit_output_notice
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "active PTY protocol stalled"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(bytes, 18, "query and full exit tail must both be parsed");
    }

    #[test]
    fn logic_only_pump_includes_single_owner_and_rotates_all_owners() {
        assert_eq!(
            background_pump_order(usize::MAX, 0, &[], 0),
            Vec::<usize>::new()
        );
        assert_eq!(background_pump_order(usize::MAX, 1, &[], 0), vec![0]);
        assert_eq!(background_pump_order(usize::MAX, 3, &[], 1), vec![1, 2, 0]);
        assert_eq!(background_pump_order(usize::MAX, 3, &[], 2), vec![2, 0, 1]);
    }

    #[cfg(unix)]
    #[test]
    fn runtime_pumps_move_command_events_and_public_pumps_keep_legacy_outputs() {
        let repaint = egui::Context::default();
        let argv = vec!["/bin/sh".into(), "-c".into(), "exit 0".into()];
        let shell = ShellSession::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(repaint.clone()),
        )
        .unwrap();
        let active = Session::new(
            "Active".into(),
            Vec::new(),
            Arc::new(ParkingMutex::new(TerminalState::new(80, 24))),
            shell,
        );
        let mut manager = SessionManager::new(active, repaint, None);
        let background = manager
            .new_command_session_in_cwd("Background".into(), argv, Path::new("/tmp"), 80, 24, 1500)
            .unwrap();
        assert!(manager.switch_session(0));
        let index = background.session_index;
        let visible = [index];
        let barriers = SessionInputBarriers::default();
        let payload = "completed command output\n".repeat(1024);
        let pty_output = payload.replace('\n', "\r\n");
        let scopes = [
            SessionPumpScope::All,
            SessionPumpScope::Inactive {
                visible_session_indices: &visible,
                window_focused: true,
            },
        ];
        for (attempt, (scope, legacy)) in scopes
            .into_iter()
            .flat_map(|scope| [(scope, false), (scope, true)])
            .enumerate()
        {
            let id = format!("cmd-{attempt}");
            {
                let mut terminal = manager.sessions()[index].terminal.lock();
                terminal.process_input(
                    format!("\x1b]133;A;id={id}\x07$ \x1b]133;B;id={id}\x07").as_bytes(),
                );
                terminal.arm_agent_execution(41, "echo approved").unwrap();
                terminal.process_input(
                    format!("echo other\r\n\x1b]133;C;id={id};cmdline_url=echo%20other\x07")
                        .as_bytes(),
                );
                terminal.process_input(pty_output.as_bytes());
                terminal.process_input(format!("\x1b]133;D;0;id={id}\x07").as_bytes());
            }
            let result = match (scope, legacy) {
                (SessionPumpScope::All, true) => manager.pump_all_sessions(4096, None, &barriers),
                (SessionPumpScope::Inactive { .. }, true) => {
                    manager.pump_inactive_sessions(4096, &visible, None, &barriers, true)
                }
                _ => manager.pump_session_events(4096, None, &barriers, scope),
            };
            let [(inferred_index, inferred), (reported_index, reported)] =
                result.completed_command_events.as_slice()
            else {
                panic!("expected inferred Agent termination followed by shell completion");
            };
            assert_eq!((*inferred_index, *reported_index), (index, index));
            assert_eq!(
                inferred.completion_provenance,
                CompletionProvenance::BoundaryInferred
            );
            assert_eq!(inferred.agent_generation, Some(41));
            assert_eq!(
                reported.completion_provenance,
                CompletionProvenance::ShellReported
            );
            assert_eq!(reported.id, id);
            assert_eq!(reported.output, payload);
            assert!(reported.output_available);
            assert_eq!(
                manager.sessions()[index]
                    .terminal
                    .lock()
                    .command_output_text(&id, payload.len())
                    .unwrap()
                    .text,
                payload
            );
            if legacy {
                let [(legacy_index, snapshot)] = result.completed_command_outputs.as_slice() else {
                    panic!("legacy pumps must return only the shell-reported output");
                };
                assert_eq!(*legacy_index, index);
                assert_eq!(snapshot, &reported.completed);
                assert_ne!(snapshot.output.as_ptr(), reported.output.as_ptr());
            } else {
                assert_eq!(result.completed_command_outputs.capacity(), 0);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn retained_command_leaves_the_full_pump_budget_for_the_running_pty() {
        let repaint = egui::Context::default();
        let argv = vec!["/bin/sh".into(), "-c".into(), "exit 0".into()];
        let shell = ShellSession::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(repaint.clone()),
        )
        .unwrap();
        let mut first = Session::new(
            "Finished command".into(),
            Vec::new(),
            Arc::new(ParkingMutex::new(TerminalState::new(80, 24))),
            shell,
        );
        first.purpose = SessionPurpose::EphemeralCommand;
        let first_id = first.metadata.session_id.clone();
        let mut manager = SessionManager::new(first, repaint, None);
        assert_eq!(wait_for_exit(&mut manager, &first_id).exit_code, Some(0));
        assert!(manager.retain_exited_command(&first_id));

        let running = manager
            .new_command_session_in_cwd(
                "Output fixture".into(),
                vec!["/bin/sh".into(), "-c".into(), "printf '%0256d' 0".into()],
                Path::new("/tmp"),
                80,
                24,
                100,
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !manager.sessions()[running.session_index]
            .shell
            .has_pending_output()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "PTY produced no output"
            );
            std::thread::sleep(Duration::from_millis(2));
        }

        // The rotation can visit a running PTY before a retained tab.
        manager.background_pump_cursor = running.session_index;
        let result = manager.pump_all_sessions(64, None, &SessionInputBarriers::default());
        assert_eq!(result.bytes_processed, 64);
        assert!(result.has_more);
        assert_eq!(
            wait_for_exit(&mut manager, &running.session_id).exit_code,
            Some(0)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn phone_output_only_advances_a_view_read_on_this_connection() {
        let repaint = egui::Context::default();
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf '%0256d' 0; read line".into(),
        ];
        let shell = ShellSession::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(repaint.clone()),
        )
        .unwrap();
        let first = Session::new(
            "Read fixture".into(),
            Vec::new(),
            Arc::new(ParkingMutex::new(TerminalState::new(80, 24))),
            shell,
        );
        let mut manager = SessionManager::new(first, repaint, None);
        let second = manager
            .new_command_session_in_cwd(
                "Other fixture".into(),
                argv,
                Path::new("/tmp"),
                80,
                24,
                100,
            )
            .unwrap()
            .session_index;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let remaining = |s: &Session| s.shell.capture_output_extent().unwrap().remaining();
        while !manager.sessions().iter().all(|s| remaining(s) == Some(256)) {
            assert!(
                std::time::Instant::now() < deadline,
                "fixture PTYs not ready"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let pump = |m: &mut SessionManager| {
            m.pump_session_events(
                64,
                None,
                &SessionInputBarriers::default(),
                SessionPumpScope::PhoneOutput(5),
            )
            .bytes_processed
        };
        assert_eq!(pump(&mut manager), 0);
        let first = manager.sessions()[0].shell.view_ticket();
        let other = manager.sessions()[second].shell.view_ticket();
        manager.sessions_mut()[0].phone_read = Some((3, first.generation));
        manager.sessions_mut()[second].phone_read = Some((5, other.generation + 1));
        assert_eq!(pump(&mut manager), 0);
        manager.sessions_mut()[0].phone_read = Some((5, first.generation));
        assert_eq!(pump(&mut manager), 64);
        assert_eq!(remaining(&manager.sessions()[0]), Some(192));
        assert_eq!(remaining(&manager.sessions()[second]), Some(256));
        assert!(manager.sessions()[0].shell.change_view(&first, false));
        assert_eq!(pump(&mut manager), 0);
        manager.sessions_mut()[second].phone_read = Some((5, other.generation));
        assert_eq!(pump(&mut manager), 64);
        assert_eq!(remaining(&manager.sessions()[0]), Some(192));
        assert_eq!(remaining(&manager.sessions()[second]), Some(192));
    }

    #[test]
    fn unpainted_stream_bounds_damage_and_keeps_the_next_live_frame() {
        let mut hidden = TerminalState::new(80, 24);
        let mut visible = TerminalState::new(80, 24);
        let held = hidden.get_visible_cells();
        for i in 0..256 {
            let line = format!("\x1b[31m{i:04} 中文 e\u{301}👩‍💻\x1b[0m\r\n");
            hidden.process_input(line.as_bytes());
            super::coalesce_unpainted_rows(&mut hidden);
            assert!(hidden.dirty_region.rows.len() <= 24);
            visible.process_input(line.as_bytes());
            let _ = visible.get_visible_cells();
            visible.dirty_region.clear();
        }
        assert!(hidden.dirty_region.rows.contains(&(0, 23)));
        assert_ne!(hidden.get_visible_cells(), held);
        assert_eq!(hidden.get_visible_cells(), visible.get_visible_cells());
        assert_eq!(hidden.row_versions, visible.row_versions);
        hidden.dirty_region.clear();
        hidden.process_input(b"\x1b[5;1HX");
        super::coalesce_unpainted_rows(&mut hidden);
        assert_eq!(hidden.dirty_region.rows, [(4, 4)]);
    }

    #[cfg(unix)]
    #[test]
    fn idle_tab_leaves_the_full_pump_budget_for_the_visible_pty() {
        let repaint = egui::Context::default();
        let argv = vec!["/bin/sh".into(), "-c".into(), "read line".into()];
        let shell = ShellSession::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            None,
            None,
            Some(&argv),
            crate::runtime_wake::egui_wake(repaint.clone()),
        )
        .unwrap();
        let first = Session::new(
            "Focused fixture".into(),
            Vec::new(),
            Arc::new(ParkingMutex::new(TerminalState::new(80, 24))),
            shell,
        );
        let mut manager = SessionManager::new(first, repaint, None);
        let idle = manager
            .new_command_session_in_cwd("Idle fixture".into(), argv, Path::new("/tmp"), 80, 24, 100)
            .unwrap();
        let running = manager
            .new_command_session_in_cwd(
                "Output fixture".into(),
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf '%0256d' 0; read line".into(),
                ],
                Path::new("/tmp"),
                80,
                24,
                100,
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !manager.sessions()[running.session_index]
            .shell
            .has_pending_output()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "PTY produced no output"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let idle_index = manager.index_of(&idle.session_id).unwrap();
        assert!(!manager.sessions()[idle_index].shell.has_pending_output());
        let result = manager.pump_session_events(
            64,
            None,
            &SessionInputBarriers::default(),
            SessionPumpScope::Inactive {
                visible_session_indices: &[0, running.session_index],
                window_focused: true,
            },
        );
        assert_eq!(result.bytes_processed, 64);
        assert!(result.has_more);
    }

    #[test]
    fn visible_background_panes_are_pumped_first_without_duplicates() {
        assert_eq!(background_pump_order(0, 4, &[2, 2, 0], 1), vec![2, 1, 3]);
    }

    #[test]
    fn hidden_background_order_rotates_between_frames() {
        assert_eq!(background_pump_order(1, 4, &[], 0), vec![0, 2, 3]);
        assert_eq!(background_pump_order(1, 4, &[], 2), vec![2, 3, 0]);
    }

    #[test]
    fn visible_split_panes_never_show_an_unread_indicator() {
        assert!(!refreshed_unseen_output(true, false, true, true));
        assert!(!refreshed_unseen_output(false, false, true, true));
        assert!(refreshed_unseen_output(false, false, false, true));
        assert!(refreshed_unseen_output(true, false, false, false));
    }

    #[test]
    fn bell_badges_unfocused_windows_and_non_current_panes() {
        assert!(!bell_sets_unseen(true, true));
        assert!(bell_sets_unseen(true, false));
        assert!(bell_sets_unseen(false, true));
        assert!(bell_sets_unseen(false, false));
    }

    #[test]
    fn pending_input_retry_is_atomic_across_success_and_failure() {
        let original = b"\x1b[200~hello\x1b[201~".to_vec();
        let mut pending = original.clone();
        let full = ShellWriteError::Full {
            requested_bytes: pending.len(),
            queued_bytes: 10,
            byte_capacity: 10,
            queued_messages: 1,
            message_capacity: 1,
        };
        assert!(matches!(
            retry_pending_input(&mut pending, |_| Err(full.clone())),
            Err(ShellWriteError::Full { .. })
        ));
        assert_eq!(pending, original);

        let mut accepted = Vec::new();
        assert_eq!(
            retry_pending_input(&mut pending, |bytes| {
                accepted.extend_from_slice(bytes);
                Ok(())
            }),
            Ok(true)
        );
        assert_eq!(accepted, original);
        assert!(pending.is_empty());

        pending.extend_from_slice(b"cannot-deliver");
        assert_eq!(
            retry_pending_input(&mut pending, |_| Err(ShellWriteError::Closed)),
            Err(ShellWriteError::Closed)
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn mouse_and_protocol_barriers_can_block_different_sessions() {
        let protocol_barriers = SessionInputBarriers::default();
        let protocol_guard = protocol_barriers.acquire("paste-session".to_owned());

        assert!(user_input_is_blocked(
            "mouse-session",
            Some("mouse-session"),
            &protocol_barriers
        ));
        assert!(user_input_is_blocked(
            "paste-session",
            Some("mouse-session"),
            &protocol_barriers
        ));
        assert!(!user_input_is_blocked(
            "independent-session",
            Some("mouse-session"),
            &protocol_barriers
        ));

        drop(protocol_guard);
        assert!(!user_input_is_blocked(
            "paste-session",
            Some("mouse-session"),
            &protocol_barriers
        ));
        assert!(user_input_is_blocked(
            "mouse-session",
            Some("mouse-session"),
            &protocol_barriers
        ));
    }

    #[test]
    fn osc52_deferred_refusals_stay_bounded_and_closed_routes_discard_them() {
        let responses = ProtocolResponseSender::new(egui::Context::default());
        responses.begin_osc52_read();
        for _ in 0..100 {
            assert!(responses.defer_osc52_query(b"\x07"));
        }
        assert_eq!(responses.queue.state.lock().osc52_refusals.len(), 8);
        for _ in 0..8 {
            assert_eq!(responses.next_osc52_refusal(), Some(b"\x07".as_slice()));
        }
        assert_eq!(responses.next_osc52_refusal(), None);
        assert!(!responses.defer_osc52_query(b"\x07"));

        responses.begin_osc52_read();
        assert!(responses.defer_osc52_query(b"\x07"));
        responses.close();
        assert_eq!(
            responses.enqueue_blocking(b"secret".to_vec()),
            Err(ProtocolResponseQueueError::Closed)
        );
        assert!(responses.pending_bytes_for_test().is_empty());
        assert!(responses.queue.state.lock().osc52_refusals.is_empty());
    }

    #[test]
    fn overlapping_protocol_guards_release_only_after_the_last_drop() {
        let barriers = SessionInputBarriers::default();
        let first = barriers.acquire("same-session".to_owned());
        let second = barriers.acquire("same-session".to_owned());

        assert!(barriers.blocks("same-session"));
        drop(first);
        assert!(
            barriers.blocks("same-session"),
            "one drop must not release an overlapping producer's guard"
        );
        drop(second);
        assert!(!barriers.blocks("same-session"));
    }

    #[test]
    fn published_protocol_response_remains_a_fifo_gate_after_guard_drop() {
        let barriers = SessionInputBarriers::default();
        let responses = ProtocolResponseSender::new_with_limits(
            egui::Context::default(),
            tiny_protocol_limits(),
        );
        let guard = barriers.acquire("paste-session".to_owned());

        assert_eq!(
            user_input_flush_block("paste-session", None, &barriers, &responses),
            Some(UserInputFlushBlock::ProducerBarrier)
        );
        responses
            .try_enqueue_critical(b"paste-notification"[..8].to_vec())
            .unwrap();
        drop(guard);
        assert_eq!(
            user_input_flush_block("paste-session", None, &barriers, &responses),
            Some(UserInputFlushBlock::ProtocolResponse),
            "the response FIFO must remain ahead of newer user input"
        );
    }

    #[test]
    fn protocol_barrier_holds_pending_input_across_frames_until_worker_finishes() {
        let barriers = SessionInputBarriers::default();
        let responses = ProtocolResponseSender::new_with_limits(
            egui::Context::default(),
            tiny_protocol_limits(),
        );
        let guard = barriers.acquire("slow-paste".to_owned());
        let mut pending = b"later-enter\r".to_vec();
        let mut writes = Vec::new();

        // Two UI/background pump passes while the worker is slow: neither may
        // admit the newer input to the shell writer.
        for _ in 0..2 {
            if user_input_flush_block("slow-paste", None, &barriers, &responses).is_none() {
                retry_pending_input(&mut pending, |bytes| {
                    writes.extend_from_slice(bytes);
                    Ok(())
                })
                .unwrap();
            }
        }
        assert!(writes.is_empty());
        assert_eq!(pending, b"later-enter\r");

        responses
            .try_enqueue_critical(b"paste-ok".to_vec())
            .unwrap();
        drop(guard);
        assert_eq!(
            user_input_flush_block("slow-paste", None, &barriers, &responses),
            Some(UserInputFlushBlock::ProtocolResponse)
        );
        assert!(writes.is_empty());

        // Model the pump admitting the protocol FIFO head, then verify the
        // already-buffered Enter follows it rather than overtaking it.
        let response = responses
            .queue
            .state
            .lock()
            .pending
            .pop_front()
            .expect("published paste response");
        writes.extend_from_slice(&response);
        assert!(user_input_flush_block("slow-paste", None, &barriers, &responses).is_none());
        retry_pending_input(&mut pending, |bytes| {
            writes.extend_from_slice(bytes);
            Ok(())
        })
        .unwrap();
        assert_eq!(writes, b"paste-oklater-enter\r");
        assert!(pending.is_empty());
    }

    /// Auxiliary wiring guard: the actual /proc resolver is tested below;
    /// neither consumer may reintroduce terminal-output cwd as authority.
    #[test]
    fn implicit_spawn_and_snapshot_cwd_use_only_the_local_resolver() {
        let source = include_str!("session_manager.rs");
        let insert = source
            .split("    fn insert_session(")
            .nth(1)
            .unwrap()
            .split("    fn try_insert_session(")
            .next()
            .unwrap();
        let snapshot = source
            .split("    pub fn get_session_snapshots(")
            .nth(1)
            .unwrap()
            .split("    pub fn restorable_active_index(")
            .next()
            .unwrap();
        for consumer in [insert, snapshot] {
            assert!(consumer.contains("local_session_cwd("));
            assert!(!consumer.contains("current_working_dir"));
            assert!(!consumer.contains(".terminal"));
        }
    }

    #[test]
    fn local_cwd_observation_matches_the_process_or_is_absent() {
        let expected = std::env::current_dir()
            .unwrap()
            .to_str()
            .map(str::to_string);
        assert_eq!(
            super::local_session_cwd(std::process::id() as i32),
            expected
        );
        assert_eq!(super::local_session_cwd(-1), None);
        assert_eq!(super::local_session_cwd(0), None);
    }

    #[test]
    fn fresh_session_admission_skips_live_or_restored_identity_collisions() {
        let used = HashSet::from(["123-900-0".to_string()]);
        let mut candidates = ["123-900-0", "123-900-1"].into_iter();
        let fresh = super::restored_or_fresh_session_id_with(None, &used, || {
            candidates.next().unwrap().to_string()
        });
        assert_eq!(fresh, "123-900-1");
        assert_eq!(
            super::restored_or_fresh_session_id_with(
                Some("legacy-session".to_string()),
                &used,
                || panic!("valid existing IDs must not be regenerated"),
            ),
            "legacy-session"
        );
    }

    #[test]
    fn restored_session_ids_are_valid_and_unique() {
        let used = HashSet::from(["already-used".to_owned()]);
        assert_eq!(
            restored_or_fresh_session_id(Some("saved-session".to_owned()), &used),
            "saved-session"
        );
        for candidate in [
            Some("already-used".to_owned()),
            Some("../bad".to_owned()),
            None,
        ] {
            let generated = restored_or_fresh_session_id(candidate, &used);
            assert!(crate::session::is_valid_jsh_session_id(&generated));
            assert!(!used.contains(&generated));
        }
    }

    #[test]
    fn protocol_queue_reserves_control_capacity_without_reordering_replies() {
        let sender = ProtocolResponseSender::new_with_limits(
            egui::Context::default(),
            tiny_protocol_limits(),
        );

        sender.try_enqueue(vec![1; 8]).unwrap();
        let (error, rejected) = sender.try_enqueue(vec![3; 2]).unwrap_err();
        assert_eq!(error, ProtocolResponseQueueError::Full);
        assert_eq!(rejected, vec![3; 2]);
        sender.try_enqueue_critical(vec![2; 2]).unwrap();

        let state = sender.queue.state.lock();
        assert_eq!(state.accounted_bytes, 10);
        assert_eq!(state.accounted_messages, 2);
        assert_eq!(
            state
                .pending
                .front()
                .map(|response| response.bytes.as_slice()),
            Some(&[1; 8][..])
        );
        assert_eq!(
            state
                .pending
                .get(1)
                .map(|response| response.bytes.as_slice()),
            Some(&[2, 2][..])
        );
    }

    #[test]
    fn closing_protocol_queue_wakes_a_bounded_worker_waiter() {
        let sender = ProtocolResponseSender::new_with_limits(
            egui::Context::default(),
            tiny_protocol_limits(),
        );
        sender.try_enqueue(vec![1; 8]).unwrap();
        sender.try_enqueue_critical(vec![2; 2]).unwrap();

        let waiting_sender = sender.clone();
        let waiter = std::thread::spawn(move || waiting_sender.enqueue_blocking(vec![3]));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!waiter.is_finished());

        sender.close();
        assert_eq!(
            waiter.join().unwrap(),
            Err(ProtocolResponseQueueError::Closed)
        );
    }

    #[test]
    fn clipboard_enqueue_rechecks_revocation_after_capacity_wait() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let sender = ProtocolResponseSender::new_with_limits(
            egui::Context::default(),
            tiny_protocol_limits(),
        );
        sender.try_enqueue(vec![1; 8]).unwrap();
        sender.try_enqueue_critical(vec![2; 2]).unwrap();
        let allowed = Arc::new(AtomicBool::new(true));
        let waiting_sender = sender.clone();
        let waiting_allowed = Arc::clone(&allowed);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let result = waiting_sender.enqueue_clipboard_response(
                b"secret".to_vec(),
                b"no".to_vec(),
                &waiting_allowed,
            );
            done_tx.send(result).unwrap();
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(20)).is_err());
        allowed.store(false, Ordering::Release);
        {
            let mut state = sender.queue.state.lock();
            let flushed = state.pending.pop_front().unwrap();
            state.accounted_bytes -= flushed.len();
            state.accounted_messages -= 1;
            sender.queue.capacity_available.notify_all();
        }
        let result = done_rx.recv_timeout(Duration::from_secs(2));
        if result.is_err() {
            sender.close();
        }
        waiter.join().unwrap();
        result.unwrap().unwrap();
        let state = sender.queue.state.lock();
        assert_eq!(
            state
                .pending
                .iter()
                .map(|response| response.bytes.clone())
                .collect::<Vec<_>>(),
            vec![vec![2; 2], b"no".to_vec()]
        );
        assert_eq!(state.accounted_bytes, 4);
    }

    #[test]
    fn blocking_protocol_enqueue_retries_exact_bytes_without_reordering() {
        let sender = ProtocolResponseSender::new_with_limits(
            egui::Context::default(),
            tiny_protocol_limits(),
        );
        sender.try_enqueue(vec![1; 8]).unwrap();
        sender.try_enqueue_critical(vec![2; 2]).unwrap();

        let waiting_sender = sender.clone();
        let waiter = std::thread::spawn(move || waiting_sender.enqueue_blocking(vec![3]));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!waiter.is_finished());

        {
            let mut state = sender.queue.state.lock();
            let flushed = state.pending.pop_front().unwrap();
            state.accounted_bytes -= flushed.len();
            state.accounted_messages -= 1;
            sender.queue.capacity_available.notify_all();
        }
        waiter.join().unwrap().unwrap();

        let state = sender.queue.state.lock();
        assert_eq!(state.pending.len(), 2);
        assert_eq!(
            state
                .pending
                .front()
                .map(|response| response.bytes.as_slice()),
            Some(&[2, 2][..])
        );
        assert_eq!(
            state
                .pending
                .get(1)
                .map(|response| response.bytes.as_slice()),
            Some(&[3][..])
        );
    }
}
