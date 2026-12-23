//! The Vim buffer's native text surface.
//!
//! Its input is the authenticated Vim buffer protocol, never ANSI cells or a
//! terminal palette. Logical screen columns are retained for Vim hit testing;
//! egui owns glyph shaping, RGB backgrounds and all text decorations.

use egui::{self, Color32, FontId, Rect, Stroke};
use jterm_core::vim9::{
    Vim9BufferPosition, Vim9Command, Vim9CursorBlink, Vim9InputSnapshot, Vim9PixelRect,
    Vim9PixelScroll, Vim9PointerPhase, Vim9RenderFrame, Vim9RenderMetrics, Vim9RenderRect,
    Vim9RenderRun, Vim9RenderStyle, Vim9RenderWindow, Vim9ScrollAnimation, Vim9Session,
    Vim9Viewport, Vim9ViewportAnchor,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

#[path = "vim9_motion.rs"]
mod motion;
#[path = "vim9_pointer.rs"]
mod pointer;
use pointer::{Hit, MenuInput};

#[cfg(all(test, unix))]
#[path = "vim9_native_input_tests.rs"]
mod native_input_tests;

/// A single source-bound transform shared by native input and paint. The
/// application owns admission; the painter only samples these bounded offsets.
#[derive(Default)]
pub struct DirectInput {
    navigation: motion::Navigation,
    completion: pointer::Completion,
    precision: pointer::Precision,
    scrolls: HashMap<i64, Vim9PixelScroll>,
    instant_wheel: bool,
    pointer: Option<NativePointer>,
    discarded_pointer: bool,
    next_gesture: u64,
    last_press: Option<(f64, egui::Pos2)>,
    presented: Option<PresentedFrame>,
    presentation_retired: bool,
}

struct PresentedFrame {
    frame: Arc<Vim9RenderFrame>,
    metrics: Vim9RenderMetrics,
    offsets: HashMap<i64, f32>,
    viewport: egui::ViewportId,
    frame_number: u64,
}

struct NativePointer {
    drag: pointer::Drag,
    gesture: u64,
    target: Vim9BufferPosition,
    metrics: Vim9RenderMetrics,
    cancelled: bool,
    request: u64,
    queued: Option<(Vim9BufferPosition, Vim9PointerPhase)>,
    released: bool,
}

impl DirectInput {
    pub fn set_smooth(&mut self, enabled: bool) {
        if self.instant_wheel == enabled {
            self.cancel();
            self.instant_wheel = !enabled;
        }
    }

    /// A cancelled press still owns its physical release. Never turn the tail
    /// of a semantic drag into an orphan legacy mouse report after Escape.
    pub fn cancel(&mut self) {
        self.scrolls.clear();
        self.precision = pointer::Precision::default();
        // Keep the visible image's ownership until its replacement is painted.
        // A key/toolbar action may cancel before this frame's pointer admission.
        self.presentation_retired = true;
        if let Some(pointer) = &mut self.pointer {
            pointer.cancelled = true;
            pointer.queued = None;
        }
    }

    pub fn keyboard_handoff(&mut self) {
        if let Some(image) = self
            .presented
            .as_ref()
            .filter(|_| !self.presentation_retired)
        {
            let id = image.frame.window;
            if self
                .scrolls
                .get(&id)
                .is_some_and(|scroll| scroll.request_id().is_none())
            {
                self.navigation.resume_keyboard(
                    &image.frame,
                    image.metrics,
                    image.offsets.get(&id).copied().unwrap_or_default(),
                    std::time::Instant::now(),
                );
            }
        }
        self.completion = pointer::Completion::default();
    }

    /// Old menu cells are never reinterpreted as a buffer target before
    /// the next paint. A failed command similarly consumes its own event.
    pub fn menu_hit(&self, point: egui::Pos2) -> bool {
        self.presented
            .as_ref()
            .is_some_and(|image| Hit::at(&image.frame, image.metrics, point.x, point.y).is_some())
    }

    /// A slow refresh may collect both clicks, or a release followed by
    /// the next click. Egui's per-frame button booleans lose that ordering.
    pub fn menu_buttons(
        &mut self,
        frame: &Vim9RenderFrame,
        geometry: Vim9RenderMetrics,
        events: &[egui::Event],
        session: &Vim9Session,
    ) -> bool {
        if self.pointer.is_some() {
            return false;
        }
        let mut held = self.discarded_pointer;
        let mut claimed = held;
        for event in events {
            let egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers,
            } = event
            else {
                continue;
            };
            if !pressed {
                held = false;
            } else if !held {
                if !modifiers.is_none() || !self.menu_input(frame, geometry, *pos, None, session) {
                    break;
                }
                claimed = true;
                held = true;
            }
        }
        if claimed {
            self.discard_press();
        }
        claimed
    }

    pub fn menu_input(
        &mut self,
        frame: &Vim9RenderFrame,
        geometry: Vim9RenderMetrics,
        point: egui::Pos2,
        wheel: Option<f64>,
        session: &Vim9Session,
    ) -> bool {
        let Some(image) = &self.presented else {
            return false;
        };
        let Some(hit) = Hit::at(&image.frame, image.metrics, point.x, point.y) else {
            self.completion = pointer::Completion::default();
            return false;
        };
        if image.metrics == geometry && hit.current(frame) {
            let now = std::time::Instant::now();
            let action = match wheel {
                Some(delta) => self.completion.wheel(&image.frame, hit, delta, now),
                None => self
                    .completion
                    .press(&image.frame, hit, point.x, point.y, now),
            };
            if let MenuInput::Send(command) = action {
                let _ = session.send(command);
            }
        }
        true
    }

    pub fn pointer_captured(&self) -> bool {
        self.pointer.is_some() || self.discarded_pointer
    }

    pub fn finish_cancelled_pointer(&mut self, down: bool) -> bool {
        let captured = self.pointer_captured();
        if !down {
            self.pointer = None;
            self.discarded_pointer = false;
        }
        captured
    }

    /// Unsupported clicks over a translated image settle it first. Their
    /// press and physical tail must never become legacy cells in a new image.
    pub fn discard_press(&mut self) {
        self.cancel();
        self.pointer = None;
        self.discarded_pointer = true;
    }

    pub fn discarding_pointer(&self) -> bool {
        self.discarded_pointer
    }

    /// The frame and completion set must be one bridge observation. A newer
    /// completion paired with an old frame would falsely retire its fraction.
    /// Painting repeats this reconciliation so a late exact ack is rebased
    /// before the acknowledged image is submitted.
    pub fn reconcile(&mut self, snapshot: &Vim9InputSnapshot, geometry: Vim9RenderMetrics) {
        let Some(frame) = &snapshot.frame else {
            self.cancel();
            return;
        };
        self.reconcile_with(frame, geometry, |id| snapshot.command_pending(id));
    }

    fn reconcile_with(
        &mut self,
        frame: &Vim9RenderFrame,
        geometry: Vim9RenderMetrics,
        pending: impl Fn(u64) -> bool,
    ) {
        let topology_changed = self
            .presented
            .as_ref()
            .is_some_and(|presented| !same_layout(presented, frame, geometry));
        if topology_changed || !frame.supported || frame.has_overlays() {
            self.cancel();
            return;
        }
        self.scrolls.retain(|window, scroll| {
            frame
                .windows
                .iter()
                .find(|view| view.window == *window)
                .is_some_and(|view| {
                    let in_flight = scroll.request_id().is_some_and(&pending);
                    scroll.reconcile(view, geometry, in_flight)
                })
        });
        if let Some(pointer) = &mut self.pointer {
            let source_current = frame.windows.iter().any(|window| {
                window.native_pointer
                    && (window.window, window.buffer, window.changedtick)
                        == (
                            pointer.target.window,
                            pointer.target.buffer,
                            pointer.target.changedtick,
                        )
            });
            pointer.cancelled |= !source_current || pointer.metrics != geometry;
        }
    }

    pub fn animating(&self) -> bool {
        self.scrolls.values().any(Vim9PixelScroll::is_animating)
    }

    /// Poll an outstanding viewport acknowledgement on the display clock,
    /// including while source margins temporarily block further movement.
    pub fn needs_frame(&self) -> bool {
        self.animating()
            || self
                .scrolls
                .values()
                .any(|scroll| scroll.request_id().is_some())
    }

    pub fn needs_wake(&self, session: &Vim9Session) -> bool {
        self.scrolls
            .values()
            .any(|scroll| scroll.request_id().is_some() || scroll.is_animating())
            || self.pointer.as_ref().is_some_and(|pointer| {
                !pointer.cancelled
                    && (pointer.queued.is_some()
                        || session.command_pending(pointer.request)
                        || (!pointer.released && pointer.drag.extending()))
            })
    }

    /// Retry only unsent motion from this gesture, after its exact semantic
    /// acknowledgement. A rejected request drops the local transform.
    pub fn flush_scroll(&mut self, session: &Vim9Session) {
        self.scrolls.retain(|_, scroll| {
            let Some(command) = scroll.command() else {
                return true;
            };
            match session.send(command) {
                Ok(id) => {
                    scroll.submitted(id);
                    true
                }
                Err(_) => false,
            }
        });
    }

    /// Plain line distances are immediate. The native event path also
    /// supplies device and gesture information for the current frame.
    pub fn wheel(
        &mut self,
        frame: &Vim9RenderFrame,
        window: i64,
        geometry: Vim9RenderMetrics,
        delta: impl Into<WheelBatch>,
        session: &Vim9Session,
    ) -> bool {
        let batch = delta.into();
        if frame.has_overlays() {
            self.cancel();
            return false;
        }
        let Some(view) = frame.windows.iter().find(|view| view.window == window) else {
            return false;
        };
        for (&id, scroll) in &mut self.scrolls {
            if id != window {
                scroll.cancel_touchpad();
            }
        }
        if batch.lines == 0.0 && !self.scrolls.contains_key(&window) {
            // A late axis stop cannot acquire a different split.
            return true;
        }
        self.navigation.reset();
        if let std::collections::hash_map::Entry::Vacant(entry) = self.scrolls.entry(window) {
            let Some(scroll) = Vim9PixelScroll::new(view, geometry) else {
                return false;
            };
            entry.insert(scroll);
        }
        let scroll = self
            .scrolls
            .get_mut(&window)
            .expect("bound window inserted above");
        let now = std::time::Instant::now();
        let ease = self.precision.eased(window, batch.discrete, now);
        batch.apply(scroll, !self.instant_wheel, ease, now);
        if let Some(command) = scroll.command() {
            match session.send(command) {
                Ok(id) => scroll.submitted(id),
                Err(_) => {
                    self.scrolls.remove(&window);
                    return false;
                }
            }
        }
        true
    }

    pub fn offset(&self, frame: &Vim9RenderFrame, window: i64, geometry: Vim9RenderMetrics) -> f32 {
        if frame.has_overlays() {
            return 0.0;
        }
        // The pointer owns the submitted image until Vim changes its first
        // row. Reconciliation may already have sampled the next display tick.
        if let Some(offset) = self
            .pointer
            .as_ref()
            .filter(|p| !p.cancelled)
            .and_then(|p| p.drag.offset(frame, window, geometry))
        {
            return offset;
        }
        self.scrolls.get(&window).map_or_else(
            || self.navigation.offset(frame, window),
            |scroll| scroll.offset(frame, geometry),
        )
    }

    pub(crate) fn sample_navigation(
        &mut self,
        frame: &Arc<Vim9RenderFrame>,
        geometry: Vim9RenderMetrics,
        enabled: bool,
        ctx: &egui::Context,
    ) {
        if ctx.input(|input| input.pointer.any_down() || input.pointer.any_pressed()) {
            self.navigation.interrupt();
        }
        let enabled = enabled && self.scrolls.is_empty() && !self.pointer_captured();
        if self
            .navigation
            .sample(frame, geometry, std::time::Instant::now(), enabled)
        {
            ctx.request_repaint();
        }
    }

    pub fn remember_presentation(
        &mut self,
        frame: Arc<Vim9RenderFrame>,
        geometry: Vim9RenderMetrics,
        ctx: &egui::Context,
    ) {
        let offsets = frame
            .windows
            .iter()
            .map(|window| (window.window, self.offset(&frame, window.window, geometry)))
            .collect();
        self.presented = Some(PresentedFrame {
            frame,
            metrics: geometry,
            offsets,
            viewport: ctx.viewport_id(),
            frame_number: ctx.cumulative_frame_nr(),
        });
        self.presentation_retired = false;
    }

    pub fn forget_presentation(&mut self) {
        self.navigation.reset();
        self.presented = None;
        self.presentation_retired = false;
    }

    /// Hidden tabs and removed panes do not paint a replacement into this
    /// editor. Their old image stops owning new input once another completed
    /// egui frame has replaced it. An already captured release still belongs
    /// to its original gesture, including across an editor switch.
    pub fn retire_unpainted(&mut self, ctx: &egui::Context) {
        let obsolete = self.presented.as_ref().is_some_and(|presented| {
            presented.viewport != ctx.viewport_id()
                || presented.frame_number.saturating_add(1) < ctx.cumulative_frame_nr()
        });
        if obsolete {
            self.cancel();
            self.forget_presentation();
        }
    }

    pub fn presented_fraction_at(&self, point: egui::Pos2) -> bool {
        self.presented.as_ref().is_some_and(|presented| {
            presented.frame.windows.iter().any(|window| {
                presented
                    .offsets
                    .get(&window.window)
                    .copied()
                    .unwrap_or(0.0)
                    != 0.0
                    && presented
                        .metrics
                        .rect(&window.view)
                        .is_some_and(|rect| rect.contains(point.x, point.y))
            })
        })
    }

    /// A wheel over an obsolete source must not fall through to PTY cells in
    /// its unseen replacement. Unsupported but unchanged sources still use
    /// Vim's normal mouse route.
    pub fn stale_presentation_at(
        &self,
        current: &Vim9RenderFrame,
        geometry: Vim9RenderMetrics,
        point: egui::Pos2,
    ) -> bool {
        let Some(presented) = &self.presented else {
            return false;
        };
        let Some(old) = presented.frame.windows.iter().find(|window| {
            presented
                .metrics
                .rect(&window.view)
                .is_some_and(|rect| rect.contains(point.x, point.y))
        }) else {
            return false;
        };
        self.presentation_retired
            || !same_layout(presented, current, geometry)
            || !current.windows.iter().any(|new| same_source(old, new))
            // A render-only replacement must be drawn before wheel input can
            // return to PTY screen cells from a previously translated image.
            || (presented.offsets.get(&old.window).copied().unwrap_or(0.0) != 0.0
                && current.windows.iter().any(|new| new.window == old.window && render_only(new)))
    }

    /// Source hits are frozen with the image submitted to egui. A newer bridge
    /// frame or scroll acknowledgement cannot move a click before repaint.
    fn presented_anchor(
        &self,
        current: &Vim9RenderFrame,
        geometry: Vim9RenderMetrics,
        point: egui::Pos2,
    ) -> Option<Vim9ViewportAnchor> {
        let presented = self.presented.as_ref()?;
        if self.presentation_retired
            || !current.supported
            || current.has_overlays()
            || !same_layout(presented, current, geometry)
        {
            return None;
        }
        presented
            .frame
            .windows
            .iter()
            .filter(|window| window.native_pointer)
            .find_map(|window| {
                let still_current = current
                    .windows
                    .iter()
                    .any(|new| new.native_pointer && same_source(window, new));
                if !still_current {
                    return None;
                }
                let offset = presented
                    .offsets
                    .get(&window.window)
                    .copied()
                    .unwrap_or(0.0);
                Vim9Viewport::new(&presented.frame, window.window, geometry, offset)?
                    .anchor_at(point.x, point.y)
            })
    }

    pub fn wheel_window_at(
        &self,
        current: &Vim9RenderFrame,
        geometry: Vim9RenderMetrics,
        point: egui::Pos2,
    ) -> Option<i64> {
        let presented = self.presented.as_ref()?;
        if self.presentation_retired
            || !current.supported
            || current.has_overlays()
            || !same_layout(presented, current, geometry)
        {
            return None;
        }
        presented.frame.windows.iter().find_map(|old| {
            let same_source = current
                .windows
                .iter()
                .any(|new| new.native_scroll && same_source(old, new));
            (old.native_scroll
                && same_source
                && geometry.rect(&old.view)?.contains(point.x, point.y))
            .then_some(old.window)
        })
    }

    pub fn freeze_wheel(&mut self) {
        for scroll in self.scrolls.values_mut() {
            scroll.stop_animation();
        }
    }

    /// A sideways swipe belongs to the horizontal input path. Its contact
    /// still breaks a vertical fling, even if no new vertical delta follows.
    pub fn observe_touchpad(&mut self, events: &[egui::Event]) {
        if cfg!(target_os = "linux")
            && events.iter().any(|event| {
                matches!(event, egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point, delta, phase, ..
                } if *phase == egui::TouchPhase::Cancel
                    || (delta.is_finite() && delta.x.abs() > delta.y.abs()))
            })
        {
            for scroll in self.scrolls.values_mut() {
                scroll.cancel_touchpad();
            }
        }
    }

    pub fn press(
        &mut self,
        frame: &Vim9RenderFrame,
        geometry: Vim9RenderMetrics,
        point: egui::Pos2,
        now: f64,
        session: &Vim9Session,
    ) -> bool {
        if frame.has_overlays() {
            self.cancel();
            return false;
        }
        let repeated = self.last_press.is_some_and(|(time, pos)| {
            now >= time && now - time <= 0.5 && pos.distance(point) <= 6.0
        });
        self.last_press = Some((now, point));
        // Static clicks keep Vim's existing mouse mappings and multi-click
        // behavior. Source bytes are needed while a fraction is actually shown.
        if !self.presented_fraction_at(point) {
            return false;
        }
        if repeated {
            self.discard_press();
            return true;
        }
        let Some(anchor) = self.presented_anchor(frame, geometry, point) else {
            self.discard_press();
            return true;
        };
        self.next_gesture = self.next_gesture.saturating_add(1).max(1);
        let gesture = self.next_gesture;
        let Ok(request) = session.send(pointer_command(
            &anchor.position,
            gesture,
            Vim9PointerPhase::Press,
        )) else {
            self.discard_press();
            return true;
        };
        self.freeze_wheel();
        let image = self.presented.as_ref().expect("presented anchor");
        let dy = image
            .offsets
            .get(&anchor.position.window)
            .copied()
            .unwrap_or_default();
        self.pointer = Some(NativePointer {
            drag: pointer::Drag::begin(&image.frame, anchor.position.window, dy),
            gesture,
            target: anchor.position,
            metrics: geometry,
            cancelled: false,
            request,
            queued: None,
            released: false,
        });
        true
    }

    pub fn pointer(
        &mut self,
        frame: &Vim9RenderFrame,
        geometry: Vim9RenderMetrics,
        point: Option<egui::Pos2>,
        released: bool,
        session: &Vim9Session,
    ) -> bool {
        let Some(mut pointer) = self.pointer.take() else {
            return false;
        };
        if !pointer.cancelled && !pointer.released {
            let target = point.and_then(|point| {
                let image = self.presented.as_ref()?;
                if self.presentation_retired || !same_layout(image, frame, geometry) {
                    return None;
                }
                let offset = image
                    .offsets
                    .get(&pointer.target.window)
                    .copied()
                    .unwrap_or_default();
                pointer.drag.target(
                    &image.frame,
                    frame,
                    geometry,
                    offset,
                    pointer.target,
                    point.x,
                    point.y,
                    released,
                    std::time::Instant::now(),
                )
            });
            if released {
                pointer.queued =
                    Some((target.unwrap_or(pointer.target), Vim9PointerPhase::Release));
                pointer.released = true;
            } else if let Some(target) = target.filter(|target| *target != pointer.target) {
                pointer.queued = Some((target, Vim9PointerPhase::Drag));
                pointer.target = target;
            }
        }
        let mut complete = pointer.cancelled && released;
        if !pointer.cancelled && !session.command_pending(pointer.request) {
            if let Some((target, phase)) = pointer.queued.take() {
                match session.send(pointer_command(&target, pointer.gesture, phase)) {
                    Ok(id) => {
                        pointer.request = id;
                        pointer.target = target;
                    }
                    Err(_) => {
                        pointer.cancelled = true;
                        complete = pointer.released;
                    }
                }
            } else if pointer.released {
                complete = true;
            }
        }
        if !complete {
            self.pointer = Some(pointer);
        }
        true
    }
}

fn same_layout(
    presented: &PresentedFrame,
    current: &Vim9RenderFrame,
    geometry: Vim9RenderMetrics,
) -> bool {
    presented.metrics == geometry
        && presented.frame.rows == current.rows
        && presented.frame.columns == current.columns
        && presented.frame.windows.len() == current.windows.len()
        && presented
            .frame
            .windows
            .iter()
            .zip(&current.windows)
            .all(|(old, new)| old.window == new.window && old.view == new.view)
}

fn same_source(old: &Vim9RenderWindow, new: &Vim9RenderWindow) -> bool {
    (
        old.window,
        old.buffer,
        old.changedtick,
        &old.view,
        old.leftcol,
        old.textoff,
    ) == (
        new.window,
        new.buffer,
        new.changedtick,
        &new.view,
        new.leftcol,
        new.textoff,
    )
}

fn pointer_command(
    position: &Vim9BufferPosition,
    gesture: u64,
    phase: Vim9PointerPhase,
) -> Vim9Command {
    Vim9Command::Pointer {
        window: position.window,
        buffer: position.buffer,
        changedtick: position.changedtick,
        line: position.line,
        byte_column: position.byte_column,
        gesture,
        phase,
    }
}

/// The protocol places each window's resolved Normal below all decorations.
/// Legacy frames without explicit full-width backgrounds inherit global Normal.
fn window_normal<'a>(
    frame: &'a Vim9RenderFrame,
    window: &jterm_core::vim9::Vim9RenderWindow,
) -> &'a Vim9RenderStyle {
    frame
        .runs
        .iter()
        .find(|run| {
            run.window == window.window
                && run.line == 0
                && run.text.is_empty()
                && run.byte_start == 0
                && run.byte_end == 0
                && run.column == window.view.column
                && run.cells == window.view.columns
                && window.view.contains(run.row, run.column)
        })
        .map_or(&frame.default_style, |run| &run.style)
}

/// Protocol 3 source metadata distinguishes intentional render-only windows
/// from older render frames that still need the legacy scroll presentation.
fn render_only(window: &Vim9RenderWindow) -> bool {
    window.line_count > 0
        && !window.line_lengths.is_empty()
        && !window.native_pointer
        && !window.native_scroll
}

/// Acknowledged Vim frames are the source of truth. While a short scroll
/// settles, retain its old edge rows so no empty band flashes at the boundary.
/// State is bound to the editor's identity, never a renderer's reused pane.
#[derive(Default)]
pub(crate) struct ScrollPresentation {
    cursor_blink: std::cell::RefCell<Vim9CursorBlink>,
    identity: Option<uuid::Uuid>,
    current: Option<Arc<Vim9RenderFrame>>,
    windows: HashMap<i64, WindowScroll>,
    line_height: f32,
    suspend_until: f64,
}

struct WindowScroll {
    animation: Vim9ScrollAnimation,
    /// Covering outgoing frame followed by newer candidates for a long gesture,
    /// each with its display-row position.
    sources: VecDeque<(Arc<Vim9RenderFrame>, i64)>,
    /// Display-row position of the current viewport. It starts at the first
    /// topline and then advances by display rows, so a closed fold counts once.
    position: i64,
}

impl ScrollPresentation {
    pub(crate) fn update(
        &mut self,
        identity: Option<uuid::Uuid>,
        frame: Option<&Arc<Vim9RenderFrame>>,
        line_height: f32,
        now: f64,
        enabled: bool,
        direct_input: bool,
    ) {
        if self.identity != identity || frame.is_none() {
            self.cursor_blink.borrow_mut().reset();
        }
        if direct_input {
            self.cursor_blink.borrow_mut().reset();
            // A click must address the cells actually visible in Vim. Do not
            // animate a delayed acknowledgement of keyboard navigation either.
            self.suspend_until = now + 0.15;
        }
        self.windows.retain(|id, scroll| {
            scroll.animation.is_active(now)
                && frame.is_none_or(|frame| {
                    frame
                        .windows
                        .iter()
                        .find(|window| window.window == *id)
                        .is_none_or(|window| !render_only(window))
                })
        });
        let reset = !enabled
            || now < self.suspend_until
            || identity.is_none()
            || self.identity != identity
            || self.line_height != line_height
            || frame.is_none()
            || frame.is_some_and(|frame| frame.has_overlays());
        if reset {
            self.windows.clear();
        } else if let (Some(old), Some(new)) = (&self.current, frame) {
            if old.revision != new.revision {
                let same_layout = old.rows == new.rows
                    && old.columns == new.columns
                    && old.default_style == new.default_style
                    && old.windows.len() == new.windows.len()
                    && old.windows.iter().zip(&new.windows).all(|(a, b)| {
                        a.window == b.window
                            && a.buffer == b.buffer
                            && a.changedtick == b.changedtick
                            && a.view == b.view
                            && a.leftcol == b.leftcol
                            && a.textoff == b.textoff
                            && window_normal(old, a) == window_normal(new, b)
                    });
                if !same_layout {
                    self.windows.clear();
                } else {
                    for (a, b) in old.windows.iter().zip(&new.windows) {
                        if render_only(b) {
                            self.windows.remove(&b.window);
                            continue;
                        }
                        if a.same_first_row(b) {
                            continue;
                        }
                        // Across a closed fold Vim moves topline by many lines
                        // for one row, and 'smoothscroll' moves within a
                        // wrapped topline; an unsampled distance must snap.
                        let Some(shift) = a.topline_shift(b) else {
                            self.windows.remove(&b.window);
                            continue;
                        };
                        let delta = shift as f64;
                        // Large jumps, empty/legacy viewports and invalid
                        // geometry settle immediately instead of flying past.
                        if !delta.is_finite()
                            || delta.abs() >= b.view.rows as f64
                            || a.topline == 0
                            || !line_height.is_finite()
                            || line_height <= 0.0
                        {
                            self.windows.remove(&b.window);
                            continue;
                        }
                        let entry = self
                            .windows
                            .entry(b.window)
                            .or_insert_with(|| WindowScroll {
                                animation: Vim9ScrollAnimation::default(),
                                sources: VecDeque::new(),
                                position: a.topline as i64,
                            });
                        let pixels = delta * f64::from(line_height);
                        entry.animation.retarget(pixels, now);
                        entry.sources.push_back((Arc::clone(old), entry.position));
                        entry.position += shift;
                        let offset = entry.animation.offset(now);
                        let height = b.view.rows as f64 * f64::from(line_height);
                        let position = entry.position;
                        let covering_source = entry.sources.iter().rposition(|(_, top)| {
                            let distance = (position - *top) as f64 * f64::from(line_height);
                            if offset >= 0.0 {
                                offset <= distance && distance <= height
                            } else {
                                -height <= distance && distance <= offset
                            }
                        });
                        if let Some(source) = covering_source.filter(|_| offset.abs() < height) {
                            entry.sources.drain(..source);
                            // Preserve the covering source and recent candidates.
                            // Gesture distance is unbounded; retained frames aren't.
                            const MAX_EDGE_SOURCES: usize = 33;
                            if entry.sources.len() > MAX_EDGE_SOURCES {
                                entry
                                    .sources
                                    .drain(1..entry.sources.len() - MAX_EDGE_SOURCES + 1);
                            }
                        } else {
                            self.windows.remove(&b.window);
                        }
                    }
                }
            }
        }
        self.identity = identity;
        self.line_height = line_height;
        self.current = frame.cloned();
    }

    pub(crate) fn offset(&self, window: i64, now: f64) -> f32 {
        self.windows
            .get(&window)
            .map_or(0.0, |scroll| scroll.animation.offset(now) as f32)
    }

    pub(crate) fn active(&self, now: f64) -> bool {
        self.windows
            .values()
            .any(|scroll| scroll.animation.is_active(now))
    }
}

fn gui_rect(rect: Vim9PixelRect) -> Rect {
    Rect::from_min_size(
        egui::pos2(rect.x, rect.y),
        egui::vec2(rect.width, rect.height),
    )
}

fn paint_indent_guides(
    painter: &egui::Painter,
    window: &Vim9RenderWindow,
    geometry: Vim9RenderMetrics,
    offset_y: f32,
) {
    let scale = painter.ctx().pixels_per_point();
    for (rect, color) in window.indent_guide_rects(geometry, offset_y, scale) {
        painter.rect_filled(gui_rect(rect), 0.0, rgb(color));
    }
}

fn metrics(content: Rect, cell_width: f32, line_height: f32) -> Vim9RenderMetrics {
    Vim9RenderMetrics {
        origin_x: content.left(),
        origin_y: content.top(),
        cell_width,
        line_height,
    }
}

/// One egui refresh can contain the final movement and a separate axis stop.
/// Only the Wayland backend emits the zero-pixel End used here.
#[derive(Default, Clone, Copy)]
pub struct WheelBatch {
    lines: f64,
    discrete: bool,
    touchpad: bool,
    start: bool,
    end: bool,
}

impl From<f64> for WheelBatch {
    fn from(lines: f64) -> Self {
        Self {
            lines,
            ..Default::default()
        }
    }
}

impl WheelBatch {
    #[allow(dead_code)] // The application consumes input, the library exposes the painter.
    pub(crate) fn from_events(events: &[egui::Event], height: f32, rows: usize) -> Option<Self> {
        let mut batch = Self {
            discrete: true,
            touchpad: cfg!(target_os = "linux"),
            ..Default::default()
        };
        let mut found = false;
        for event in events {
            let Some(lines) = wheel_lines(event, height, rows) else {
                continue;
            };
            let egui::Event::MouseWheel { unit, phase, .. } = event else {
                continue;
            };
            found = true;
            batch.lines = (batch.lines + lines).clamp(-120.0, 120.0);
            batch.discrete &= wheel_is_discrete(event);
            batch.touchpad &=
                *unit == egui::MouseWheelUnit::Point && *phase != egui::TouchPhase::Cancel;
            batch.start |= batch.end || *phase == egui::TouchPhase::Start;
            batch.end = lines == 0.0 && *phase == egui::TouchPhase::End;
        }
        found.then_some(batch)
    }

    fn apply(
        self,
        scroll: &mut Vim9PixelScroll,
        smooth: bool,
        ease: bool,
        now: std::time::Instant,
    ) {
        if self.touchpad && smooth {
            if self.start {
                scroll.cancel_touchpad();
            }
            if self.lines != 0.0 {
                scroll.push_touchpad(self.lines, now);
            }
            if self.end {
                scroll.release_touchpad(now);
            }
        } else if ease && smooth {
            scroll.push_wheel(self.lines);
        } else {
            scroll.push(self.lines);
        }
    }
}

/// Egui reports movement of the content, while Vim expects positive lines
/// towards the end of the file. Precision devices keep their pixel distance.
#[allow(dead_code)] // The application binary admits events; the library exposes the painter.
pub(crate) fn wheel_lines(event: &egui::Event, line_height: f32, rows: usize) -> Option<f64> {
    let egui::Event::MouseWheel {
        unit,
        delta,
        modifiers,
        phase,
    } = event
    else {
        return None;
    };
    let release = cfg!(target_os = "linux")
        && *unit == egui::MouseWheelUnit::Point
        && *phase == egui::TouchPhase::End
        && *delta == egui::Vec2::ZERO;
    if modifiers.ctrl
        || modifiers.command
        || modifiers.shift
        || modifiers.alt
        || !delta.is_finite()
        || (delta.y == 0.0 && !release)
        || delta.x.abs() > delta.y.abs()
        || !line_height.is_finite()
        || line_height <= 0.0
    {
        return None;
    }
    Some(
        -f64::from(delta.y)
            * match unit {
                egui::MouseWheelUnit::Line => 3.0,
                egui::MouseWheelUnit::Point => f64::from(line_height).recip(),
                egui::MouseWheelUnit::Page => rows.max(1) as f64,
            },
    )
}

/// X11 precision valuators use fractional line units, even for a touchpad.
/// Preserve those distances directly instead of adding a wheel-notch curve.
#[allow(dead_code)]
pub(crate) fn wheel_is_discrete(event: &egui::Event) -> bool {
    match event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta,
            ..
        } => delta.y.fract() == 0.0,
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Page,
            ..
        } => true,
        _ => false,
    }
}

/// A long preedit may extend beyond the insertion cell, but must remain
/// inside the split that owns the GUI cursor.
pub(crate) fn preedit_clip(
    frame: &Vim9RenderFrame,
    content: Rect,
    cell_width: f32,
    line_height: f32,
) -> Option<Rect> {
    let view = frame
        .paint_views()
        .find(|view| view.contains(frame.cursor.row, frame.cursor.column))?;
    let split = gui_rect(metrics(content, cell_width, line_height).rect(view)?).intersect(content);
    split.is_positive().then_some(split)
}

/// The native caret and the OS IME candidate window share the same fractional
/// coordinates. Terminal-grid rounding must not move a GUI overlay by a cell.
pub(crate) fn cursor_rect(
    frame: &Vim9RenderFrame,
    content: Rect,
    cell_width: f32,
    line_height: f32,
    offset_y: f32,
) -> Option<Rect> {
    let rect = metrics(content, cell_width, line_height).cursor_rect(&frame.cursor)?;
    let clip = preedit_clip(frame, content, cell_width, line_height)?;
    let rect = gui_rect(rect)
        .translate(egui::vec2(0.0, offset_y))
        .intersect(clip);
    rect.is_positive().then_some(rect)
}

pub(crate) fn usable(frame: &Vim9RenderFrame, rows: usize, columns: usize) -> bool {
    frame.supported
        && frame.rows == rows
        && frame.columns == columns
        && frame.paint_views().all(|view| {
            view.rows > 0
                && view.columns > 0
                && view.row.saturating_add(view.rows) <= rows
                && view.column.saturating_add(view.columns) <= columns
        })
}

pub(crate) fn covers(frame: &Vim9RenderFrame, row: usize, column: usize) -> bool {
    frame.covers(row, column)
}

fn rgb(value: u32) -> Color32 {
    Color32::from_rgb((value >> 16) as u8, (value >> 8) as u8, value as u8)
}

fn colors(style: &Vim9RenderStyle, normal: &Vim9RenderStyle) -> (Color32, Color32, Color32) {
    // Unspecified GUI Normal colors use a neutral native-editor theme. Neither
    // terminal indexed colors nor OSC palette mutations participate here.
    let mut fg = rgb(style.foreground.or(normal.foreground).unwrap_or(0xd7dce2));
    let mut bg = rgb(style.background.or(normal.background).unwrap_or(0x15191f));
    if style.reverse {
        std::mem::swap(&mut fg, &mut bg);
    }
    (
        fg,
        bg,
        style.special.or(normal.special).map(rgb).unwrap_or(fg),
    )
}

/// Paint each buffer rectangle independently. Vim's command/status rows and
/// split separators remain in the compatibility renderer between rectangles.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint(
    painter: &egui::Painter,
    frame: &Vim9RenderFrame,
    content: Rect,
    cell_width: f32,
    line_height: f32,
    font_size: f32,
    focused: bool,
    cursor_on: bool,
    scroll: &ScrollPresentation,
    now: f64,
    direct: Option<&DirectInput>,
) {
    if !metrics(content, cell_width, line_height).is_valid()
        || !content.is_positive()
        || !font_size.is_finite()
        || font_size <= 0.0
    {
        return;
    }
    if frame.completion.is_some()
        && painter.ctx().input(|i| {
            i.pointer.hover_pos().is_some_and(|p| {
                Hit::at(frame, metrics(content, cell_width, line_height), p.x, p.y)
                    .is_some_and(|hit| hit.selectable())
            })
        })
    {
        painter
            .ctx()
            .set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let cursor_on = if frame.cursor.appearance.is_some() {
        let mut blink = scroll.cursor_blink.borrow_mut();
        let (on, next) = blink.sample(frame, focused, std::time::Instant::now());
        if let Some(delay) = next {
            painter.ctx().request_repaint_after(delay);
        }
        on
    } else {
        cursor_on
    };
    if let Some(direct) = direct.filter(|_| !frame.windows.is_empty()) {
        paint_direct(
            painter,
            frame,
            content,
            cell_width,
            line_height,
            font_size,
            focused,
            cursor_on,
            direct,
        );
        paint_active_window(painter, frame, content, cell_width, line_height, focused);
        paint_overlays(painter, frame, content, cell_width, line_height, font_size);
        return;
    }
    for view in frame.paint_views() {
        let window = frame
            .windows
            .iter()
            .find(|window| &window.view == view)
            .map_or(frame.window, |window| window.window);
        let offset = if frame.has_overlays() {
            0.0
        } else {
            scroll.offset(window, now)
        };
        if let Some(scroll) = scroll.windows.get(&window).filter(|_| offset != 0.0) {
            if let Some((previous, source_top)) = scroll.sources.front() {
                if let Some(old_view) = previous.windows.iter().find(|old| old.window == window) {
                    let distance = (scroll.position - *source_top) as f64 * f64::from(line_height);
                    paint_view(
                        painter,
                        previous,
                        &old_view.view,
                        content,
                        cell_width,
                        line_height,
                        font_size,
                        focused,
                        false,
                        offset - distance as f32,
                        false,
                    );
                }
            }
        }
        paint_view(
            painter,
            frame,
            view,
            content,
            cell_width,
            line_height,
            font_size,
            focused,
            cursor_on,
            offset,
            true,
        );
    }
    paint_active_window(painter, frame, content, cell_width, line_height, focused);
    paint_overlays(painter, frame, content, cell_width, line_height, font_size);
}

/// A stationary focus cue belongs to the Vim window, not to its translated
/// text. Its inner stroke never reaches Vim's separator or status cells.
fn paint_active_window(
    painter: &egui::Painter,
    frame: &Vim9RenderFrame,
    content: Rect,
    cell_width: f32,
    line_height: f32,
    focused: bool,
) {
    if frame.windows.len() < 2 {
        return;
    }
    let Some(window) = frame
        .windows
        .iter()
        .find(|window| window.window == frame.window)
    else {
        return;
    };
    let Some(view) = metrics(content, cell_width, line_height).rect(&window.view) else {
        return;
    };
    let view = gui_rect(view).intersect(content);
    if !view.is_positive() {
        return;
    }
    let normal = window_normal(frame, window);
    let (_, background, _) = colors(normal, normal);
    let accent = frame
        .cursor
        .appearance
        .as_ref()
        .map(|appearance| rgb(appearance.colors(normal, normal).1))
        .filter(|color| *color != background)
        .unwrap_or_else(|| painter.ctx().global_style().visuals.selection.bg_fill);
    let pixel = painter.ctx().pixels_per_point().max(0.1).recip();
    painter.with_clip_rect(view).rect_stroke(
        view,
        0.0,
        Stroke::new(
            pixel,
            accent.gamma_multiply(if focused { 0.6 } else { 0.25 }),
        ),
        egui::StrokeKind::Inside,
    );
}

/// Vim popup zindex 100 is the completion menu's layer. Popup content owns
/// screen geometry across split/status cells, independently of source paint.
fn paint_overlays(
    painter: &egui::Painter,
    frame: &Vim9RenderFrame,
    content: Rect,
    cell_width: f32,
    line_height: f32,
    font_size: f32,
) {
    let geometry = metrics(content, cell_width, line_height);
    let paint_popup = |popup: &jterm_core::vim9::Vim9RenderPopup| {
        paint_overlay(
            painter,
            &frame.default_style,
            &popup.view,
            &popup.default_style,
            &popup.runs,
            content,
            geometry,
            font_size,
            false,
            popup.is_documentation_card(),
        );
    };
    for popup in frame.popups.iter().filter(|popup| popup.zindex < 100) {
        paint_popup(popup);
    }
    paint_completion(painter, frame, content, cell_width, line_height, font_size);
    for popup in frame.popups.iter().filter(|popup| popup.zindex >= 100) {
        paint_popup(popup);
    }
}

/// Completion owns a screen rectangle above every split, including Vim's
/// status and separator rows. It never inherits a buffer's scrolling offset.
fn paint_completion(
    painter: &egui::Painter,
    frame: &Vim9RenderFrame,
    content: Rect,
    cell_width: f32,
    line_height: f32,
    font_size: f32,
) {
    let Some(completion) = &frame.completion else {
        return;
    };
    paint_overlay(
        painter,
        &frame.default_style,
        &completion.view,
        &completion.default_style,
        &completion.runs,
        content,
        metrics(content, cell_width, line_height),
        font_size,
        true,
        false,
    );
}

// The bridge appends one background cell per visible row for a scrolling
// completion. Recognize only the complete right-hand strip. An ordinary
// label ending in a blank must never be mistaken for the scrollbar.
fn completion_layers<'a>(
    bounds: &Vim9RenderRect,
    runs: &'a [Vim9RenderRun],
    completion: bool,
) -> (&'a [Vim9RenderRun], &'a [Vim9RenderRun]) {
    if !completion || bounds.rows == 0 || bounds.columns < 2 || runs.len() <= bounds.rows {
        return (runs, &[]);
    }
    let (body, strip) = runs.split_at(runs.len() - bounds.rows);
    if strip.iter().enumerate().all(|(i, run)| {
        run.column == bounds.column + bounds.columns - 1
            && run.row == bounds.row + i
            && run.cells == 1
            && run.text == " "
    }) {
        (body, strip)
    } else {
        (runs, &[])
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_overlay(
    painter: &egui::Painter,
    frame_style: &Vim9RenderStyle,
    bounds: &Vim9RenderRect,
    normal: &Vim9RenderStyle,
    runs: &[Vim9RenderRun],
    content: Rect,
    geometry: Vim9RenderMetrics,
    font_size: f32,
    outline: bool,
    card: bool,
) {
    let Some(view) = geometry.rect(bounds).map(gui_rect) else {
        return;
    };
    let clip = view.intersect(content);
    if !clip.is_positive() {
        return;
    }
    // Elevation belongs to the editor overlay, not to any scrolling split.
    // Keep Vim's menu rectangle unchanged; its opaque fill masks the shadow's
    // interior while the editor clip contains the four-point outer falloff.
    let overlay = painter.with_clip_rect(content);
    let rounded = card || outline;
    let (runs, strip) = completion_layers(bounds, runs, outline);
    for (spread, alpha) in [(4.0, 4), (3.0, 5), (2.0, 7), (1.0, 10)] {
        overlay.rect_filled(
            view.expand(spread),
            if rounded { 6.0 + spread } else { 0.0 },
            Color32::from_black_alpha(alpha),
        );
    }
    let painter = overlay.with_clip_rect(clip);
    let (foreground, background, _) = colors(normal, frame_style);
    // Tagged providers reserve at least one padding cell on every edge.
    // Keep that space transparent to the shell so row fills cannot square it.
    painter.rect_filled(view, if rounded { 6.0 } else { 0.0 }, background);
    let mut row_fill = None;
    for run in runs {
        if let Some(rect) = geometry.cell_rect(run.row, run.column, run.cells) {
            let (_, run_background, _) = colors(&run.style, normal);
            if outline
                && run.column == bounds.column
                && run.cells == bounds.columns
                && run.text.bytes().all(|b| b == b' ')
            {
                // Keep the selection within Vim's row. Label runs repeat the
                // same fill and would otherwise flatten the rounded corners.
                row_fill = Some((run.row, run_background));
                if run_background != background {
                    let mut band = gui_rect(rect);
                    if !strip.is_empty() {
                        band.max.x -= geometry.cell_width;
                    }
                    painter.rect_filled(band.shrink2(egui::vec2(1.5, 0.75)), 4.0, run_background);
                }
            } else if !(rounded && run_background == background
                || row_fill == Some((run.row, run_background)))
            {
                painter.rect_filled(gui_rect(rect), 0.0, run_background);
            }
        }
    }
    for run in runs {
        if let Some(rect) = geometry.cell_rect(run.row, run.column, run.cells) {
            paint_run(
                &painter,
                run,
                normal,
                gui_rect(rect),
                clip,
                geometry.cell_width,
                geometry.line_height,
                font_size,
            );
        }
    }
    for segment in strip.chunk_by(|a, b| a.style == b.style) {
        let (_, color, _) = colors(&segment[0].style, normal);
        let width = (geometry.cell_width * 0.45)
            .clamp(2.0, 5.0)
            .min(geometry.cell_width);
        let y = view.top() + (segment[0].row - bounds.row) as f32 * geometry.line_height;
        let height = geometry.line_height * segment.len() as f32;
        let bar = Rect::from_min_size(
            egui::pos2(view.right() - (geometry.cell_width + width) * 0.5, y + 1.0),
            egui::vec2(width, (height - 2.0).max(0.0)),
        );
        painter.rect_filled(bar, width * 0.5, color);
    }
    // Generic popup borders retain Vim's GUI glyphs and colors. Tagged
    // documentation cards and completion use a native outline at the same view.
    if outline || card {
        let pixel = painter.ctx().pixels_per_point().max(0.1).recip();
        painter.rect_stroke(
            view,
            6.0,
            Stroke::new(pixel, foreground.gamma_multiply(0.20)),
            egui::StrokeKind::Inside,
        );
    }
}

/// The direct fractional transform owns both sampled edge rows and the caret.
pub(crate) fn direct_cursor_rect(
    frame: &Vim9RenderFrame,
    content: Rect,
    cell_width: f32,
    line_height: f32,
    direct: &DirectInput,
) -> Option<Rect> {
    let geometry = metrics(content, cell_width, line_height);
    if let Some(cell) = direct.navigation.caret(frame) {
        let clip = gui_rect(geometry.rect(&frame.view)?).intersect(content);
        let caret = gui_rect(cell).intersect(clip);
        return caret.is_positive().then_some(caret);
    }
    Vim9Viewport::new(
        frame,
        frame.window,
        geometry,
        direct.offset(frame, frame.window, geometry),
    )?
    .cursor_rect()
    .map(gui_rect)
    .map(|rect| rect.intersect(content))
    .filter(Rect::is_positive)
}

/// Elide fills already supplied by the window backdrop. Once a row contains
/// another color, preserve all later fills: a Normal run may erase a guide or
/// selection beneath it. Empty sets allocate nothing for ordinary source text.
struct BackgroundRows<C> {
    normal: C,
    changed: HashSet<usize>,
}

impl<C: Copy + PartialEq> BackgroundRows<C> {
    fn new(normal: C) -> Self {
        Self {
            normal,
            changed: HashSet::new(),
        }
    }

    fn needs_fill(&mut self, row: usize, background: C) -> bool {
        if background != self.normal {
            self.changed.insert(row);
            true
        } else {
            self.changed.contains(&row)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_direct(
    painter: &egui::Painter,
    frame: &Vim9RenderFrame,
    content: Rect,
    cell_width: f32,
    line_height: f32,
    font_size: f32,
    focused: bool,
    cursor_on: bool,
    direct: &DirectInput,
) {
    let geometry = metrics(content, cell_width, line_height);
    for window in &frame.windows {
        let normal = window_normal(frame, window);
        let (normal_fg, normal_bg, _) = colors(normal, normal);
        let offset_y = direct.offset(frame, window.window, geometry);
        let Some(viewport) = Vim9Viewport::new(frame, window.window, geometry, offset_y) else {
            continue;
        };
        let view = gui_rect(viewport.clip()).intersect(content);
        if !view.is_positive() {
            continue;
        }
        let painter = painter.with_clip_rect(view);
        // Fill the stationary split once, including empty sampled margin rows.
        // Glyph rectangles retain their full height while only clipping changes.
        painter.rect_filled(view, 0.0, normal_bg);
        let mut backgrounds = BackgroundRows::new(normal_bg);
        for projected in viewport.runs() {
            let (_, bg, _) = colors(&projected.run.style, normal);
            // Pixel Y also identifies sampled rows outside the viewport.
            if backgrounds.needs_fill(projected.rect.y.to_bits() as usize, bg) {
                painter.rect_filled(gui_rect(projected.rect), 0.0, bg);
            }
        }
        paint_indent_guides(&painter, window, geometry, offset_y);
        for projected in viewport.runs() {
            paint_run(
                &painter,
                projected.run,
                normal,
                gui_rect(projected.rect),
                view,
                cell_width,
                line_height,
                font_size,
            );
        }
        if window.window == frame.window && (!focused || cursor_on) {
            // Visibility is clipped, but caret geometry must retain the full
            // cell. Rebuilding a bar from a partial cell moves it at the edge.
            let cursor = direct.navigation.caret(frame).map(gui_rect).or_else(|| {
                viewport.cursor_rect().and_then(|_| {
                    geometry
                        .cursor_rect(&window.cursor)
                        .map(|rect| gui_rect(rect).translate(egui::vec2(0.0, offset_y)))
                })
            });
            if let Some(cursor) = cursor {
                if !paint_native_cursor(
                    &painter,
                    frame,
                    normal,
                    cursor,
                    geometry,
                    font_size,
                    focused,
                    viewport.runs().map(|p| (p.run, gui_rect(p.rect))),
                ) {
                    paint_caret(&painter, cursor, &frame.mode, focused, normal_fg);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_native_cursor<'a>(
    painter: &egui::Painter,
    frame: &Vim9RenderFrame,
    normal: &Vim9RenderStyle,
    cell: Rect,
    geometry: Vim9RenderMetrics,
    font_size: f32,
    focused: bool,
    runs: impl Iterator<Item = (&'a jterm_core::vim9::Vim9RenderRun, Rect)>,
) -> bool {
    let Some(appearance) = &frame.cursor.appearance else {
        return false;
    };
    let runs: Vec<_> = runs.filter(|(_, rect)| rect.intersects(cell)).collect();
    // Background-only row/column runs precede the final glyph/selection ink.
    // Resolve cursor inversion from the last painted style at its source cell.
    let under = runs
        .iter()
        .rev()
        .find(|(_, rect)| rect.contains(cell.center()))
        .map_or(normal, |(run, _)| &run.style);
    let (fg, bg) = appearance.colors(under, normal);
    if !focused {
        painter.rect_stroke(
            cell.shrink(0.5),
            0.0,
            Stroke::new(1.0, rgb(bg)),
            egui::StrokeKind::Inside,
        );
        return true;
    }
    let caret = gui_rect(appearance.paint_rect(
        Vim9PixelRect {
            x: cell.left(),
            y: cell.top(),
            width: cell.width(),
            height: cell.height(),
        },
        geometry.cell_width,
        painter.ctx().pixels_per_point(),
    ));
    painter.rect_filled(caret, 0.0, rgb(bg));
    for (run, rect) in runs {
        // Reuse the buffer's shaped text; cursor inversion changes ink only.
        paint_run_ink(
            painter,
            run,
            (rgb(fg), rgb(fg)),
            rect,
            caret,
            geometry.cell_width,
            geometry.line_height,
            font_size,
        );
    }
    true
}

fn paint_caret(painter: &egui::Painter, cursor: Rect, mode: &str, focused: bool, color: Color32) {
    if focused && mode.starts_with('i') {
        let pixel = painter.ctx().pixels_per_point().max(0.1).recip();
        let width = (2.0 / pixel).round().max(1.0) * pixel;
        painter.rect_filled(
            Rect::from_min_size(
                cursor.min,
                egui::vec2(width.min(cursor.width()), cursor.height()),
            ),
            0.0,
            color,
        );
    } else if focused && mode.starts_with('R') {
        let height = (cursor.height() * 0.2).max(2.0).min(cursor.height());
        painter.rect_filled(
            Rect::from_min_max(
                egui::pos2(cursor.left(), cursor.bottom() - height),
                cursor.max,
            ),
            0.0,
            color,
        );
    } else {
        if focused {
            painter.rect_filled(cursor, 1.0, color.gamma_multiply(0.22));
        }
        painter.rect_stroke(
            cursor.shrink(0.5),
            1.0,
            Stroke::new(1.0, color),
            egui::StrokeKind::Inside,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_view(
    painter: &egui::Painter,
    frame: &Vim9RenderFrame,
    logical_view: &Vim9RenderRect,
    content: Rect,
    cell_width: f32,
    line_height: f32,
    font_size: f32,
    focused: bool,
    cursor_on: bool,
    offset_y: f32,
    draw_cursor: bool,
) {
    let base = metrics(content, cell_width, line_height);
    let Some(split) = base.rect(logical_view).map(gui_rect) else {
        return;
    };
    let view = split.intersect(content);
    if !view.is_positive() {
        return;
    }
    let painter = painter.with_clip_rect(view);
    let mut geometry = base;
    geometry.origin_y += offset_y;
    let window = frame
        .windows
        .iter()
        .find(|window| &window.view == logical_view);
    let normal = window.map_or(&frame.default_style, |window| window_normal(frame, window));
    let (normal_fg, normal_bg, _) = colors(normal, normal);
    let surface = split.translate(egui::vec2(0.0, offset_y));
    painter.rect_filled(surface, 0.0, normal_bg);
    // Backgrounds precede every glyph so a later style run cannot erase the
    // preceding italic glyph's natural overhang.
    let mut backgrounds = BackgroundRows::new(normal_bg);
    for run in &frame.runs {
        if logical_view.contains(run.row, run.column) && run.cells > 0 {
            let (_, bg, _) = colors(&run.style, normal);
            if backgrounds.needs_fill(run.row, bg) {
                if let Some(rect) = geometry.cell_rect(run.row, run.column, run.cells) {
                    painter.rect_filled(gui_rect(rect), 0.0, bg);
                }
            }
        }
    }
    if let Some(window) = window {
        // Legacy animation paints the outgoing and incoming images separately.
        // Never draw overscan guides over the other image's exposed strip.
        paint_indent_guides(&painter.with_clip_rect(surface), window, base, offset_y);
    }
    for run in &frame.runs {
        if !logical_view.contains(run.row, run.column) || run.cells == 0 {
            continue;
        }
        let Some(run_rect) = geometry
            .cell_rect(run.row, run.column, run.cells)
            .map(gui_rect)
        else {
            continue;
        };
        paint_run(
            &painter,
            run,
            normal,
            run_rect,
            view,
            cell_width,
            line_height,
            font_size,
        );
    }
    if draw_cursor
        && frame.cursor.visible
        && logical_view.contains(frame.cursor.row, frame.cursor.column)
        && (!focused || cursor_on)
    {
        let Some(cursor) = geometry.cursor_rect(&frame.cursor).map(gui_rect) else {
            return;
        };
        if paint_native_cursor(
            &painter,
            frame,
            normal,
            cursor,
            geometry,
            font_size,
            focused,
            frame
                .runs
                .iter()
                .filter(|r| logical_view.contains(r.row, r.column))
                .filter_map(|r| {
                    geometry
                        .cell_rect(r.row, r.column, r.cells)
                        .map(|rect| (r, gui_rect(rect)))
                }),
        ) {
            return;
        }
        paint_caret(&painter, cursor, &frame.mode, focused, normal_fg);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_run(
    painter: &egui::Painter,
    run: &jterm_core::vim9::Vim9RenderRun,
    normal: &Vim9RenderStyle,
    run_rect: Rect,
    view: Rect,
    cell_width: f32,
    line_height: f32,
    font_size: f32,
) {
    let (fg, _, special) = colors(&run.style, normal);
    paint_run_ink(
        painter,
        run,
        (fg, special),
        run_rect,
        view,
        cell_width,
        line_height,
        font_size,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_run_ink(
    painter: &egui::Painter,
    run: &jterm_core::vim9::Vim9RenderRun,
    (fg, special): (Color32, Color32),
    run_rect: Rect,
    view: Rect,
    cell_width: f32,
    line_height: f32,
    font_size: f32,
) {
    let clip = run_rect
        .expand2(egui::vec2(font_size * 0.25, 0.0))
        .intersect(view)
        .intersect(painter.clip_rect());
    if !clip.is_positive() {
        return;
    }
    let run_painter = painter.with_clip_rect(clip);
    // Backgrounds are already painted separately. Empty and ASCII-space
    // runs have no glyph ink, but their decorations must still be drawn.
    if run.text.bytes().any(|byte| byte != b' ') {
        let font = if run.style.bold {
            FontId::new(font_size, egui::FontFamily::Name("vim9-buffer-bold".into()))
        } else {
            FontId::monospace(font_size)
        };
        let format = egui::TextFormat {
            font_id: font,
            // Egui already caches galleys and invalidates them for font/DPI
            // changes. Keep paint-only ink out of that cache key so cursor
            // inversion and syntax color changes reuse the exact same shaping.
            color: Color32::PLACEHOLDER,
            italics: run.style.italic,
            ..Default::default()
        };
        if let Some(glyph) = run.repeated_glyph().filter(|glyph| !glyph.is_ascii()) {
            // Closed-fold filler: shape the glyph once and place it at every
            // visible Vim cell, whatever advance its (fallback) font reports.
            let mut job = egui::text::LayoutJob::default();
            let mut utf8 = [0; 4];
            job.append(glyph.encode_utf8(&mut utf8), 0.0, format.clone());
            let shaped = run_painter.layout_job(job);
            let y = run_rect.top() + (line_height - shaped.size().y) * 0.5;
            for column in visible_ascii_columns(run_rect, clip, cell_width, run.cells) {
                run_painter.galley(
                    egui::pos2(run_rect.left() + column as f32 * cell_width, y),
                    shaped.clone(),
                    fg,
                );
            }
        } else {
            let mut job = egui::text::LayoutJob::default();
            job.append(&run.text, 0.0, format.clone());
            let galley = run_painter.layout_job(job);
            // A configured or bold fallback face can be proportional even though
            // the family is named Monospace. Keep Vim's cursor/hit testing aligned
            // instead of letting the shaped advances accumulate across that run.
            let place_ascii_cells = run.text.is_ascii()
                && run.text.len() == run.cells
                && !ascii_columns_match_for_paint(painter.ctx(), &galley, run.cells, cell_width);
            if place_ascii_cells {
                // A cursor repaint or clipped split may expose only a few cells
                // from this run. Keep the full-run measurement, but submit glyphs
                // only for columns whose ink can reach the effective clip.
                let columns = visible_ascii_columns(
                    run_rect,
                    clip.expand2(egui::vec2(font_size * 0.25, 0.0)),
                    cell_width,
                    run.cells,
                );
                for (offset, ch) in run.text[columns.clone()].chars().enumerate() {
                    let column = columns.start + offset;
                    let mut job = egui::text::LayoutJob::default();
                    let mut utf8 = [0; 4];
                    job.append(ch.encode_utf8(&mut utf8), 0.0, format.clone());
                    let glyph = run_painter.layout_job(job);
                    let y = run_rect.top() + (line_height - glyph.size().y) * 0.5;
                    run_painter.galley(
                        egui::pos2(run_rect.left() + column as f32 * cell_width, y),
                        glyph,
                        fg,
                    );
                }
            } else {
                let text_y = run_rect.top() + (line_height - galley.size().y) * 0.5;
                run_painter.galley(egui::pos2(run_rect.left(), text_y), galley, fg);
            }
        }
    }
    let pixel = painter.ctx().pixels_per_point().max(0.1).recip();
    let thickness = ((font_size / 14.0).clamp(1.0, 2.0) / pixel).round() * pixel;
    let underline_y = run_rect.bottom() - thickness * 1.5;
    if run.style.undercurl {
        let visible = run_rect.intersect(clip);
        if visible.is_positive() {
            let points = undercurl_points(visible, underline_y, thickness, pixel);
            run_painter.add(egui::Shape::line(points, Stroke::new(thickness, special)));
        }
    } else if run.style.underline {
        run_painter.line_segment(
            [
                egui::pos2(run_rect.left(), underline_y),
                egui::pos2(run_rect.right(), underline_y),
            ],
            Stroke::new(thickness, special),
        );
    }
    if run.style.strikethrough {
        run_painter.line_segment(
            [
                egui::pos2(run_rect.left(), run_rect.center().y),
                egui::pos2(run_rect.right(), run_rect.center().y),
            ],
            Stroke::new(thickness, special),
        );
    }
}

/// ASCII fallback has one source byte per Vim cell. Include every cell
/// touched by the ink clip, including the caller's italic-overhang allowance.
fn visible_ascii_columns(
    rect: Rect,
    clip: Rect,
    cell_width: f32,
    cells: usize,
) -> std::ops::Range<usize> {
    let start = ((clip.left() - rect.left()) / cell_width).floor().max(0.0) as usize;
    let end = ((clip.right() - rect.left()) / cell_width).ceil().max(0.0) as usize;
    start.min(cells)..end.min(cells)
}

/// Continuous screen-space phase keeps adjoining syntax runs on the same
/// smooth wave; sampling follows physical pixels instead of a jagged zigzag.
fn undercurl_points(rect: Rect, baseline: f32, thickness: f32, pixel: f32) -> Vec<egui::Pos2> {
    let wavelength = (thickness * 6.0).max(4.0 * pixel);
    let count = (rect.width() / pixel.max(0.5)).ceil().clamp(1.0, 16_384.0) as usize;
    (0..=count)
        .map(|index| {
            let x = rect.left() + rect.width() * index as f32 / count as f32;
            let phase = x / wavelength * std::f32::consts::TAU;
            egui::pos2(x, baseline - thickness * (0.75 + phase.sin() * 0.75))
        })
        .collect()
}

/// Short syntax fragments are cheaper to inspect than a context/cache
/// lookup. A distant endpoint also rejects most proportional-font mismatches
/// immediately; only long, potentially aligned shapes use the warm cache.
fn ascii_columns_match_for_paint(
    ctx: &egui::Context,
    galley: &Arc<egui::Galley>,
    cells: usize,
    cell_width: f32,
) -> bool {
    if cells < 64 {
        return ascii_columns_match(galley, cells, cell_width);
    }
    if galley.rows.len() != 1 || galley.rows[0].glyphs.len() != cells {
        return false;
    }
    let last = &galley.rows[0].glyphs[cells - 1];
    let error = (last.pos.x - (cells - 1) as f32 * cell_width).abs();
    if error.is_nan() || error > 0.75 {
        return false;
    }
    ctx.memory_mut(|memory| {
        memory
            .caches
            .cache::<AsciiColumnCache>()
            .matches(galley, cells, cell_width)
    })
}

/// A galley is immutable and already belongs to egui's font/DPI cache. Keep
/// it alive while its pointer is a key: address reuse must never certify a
/// different shape. Only cell geometry participates, never paint-only colors.
struct AsciiColumnEntry {
    galley: Arc<egui::Galley>,
    matches: bool,
    generation: u64,
}

#[derive(Default)]
struct AsciiColumnCache {
    entries: HashMap<(usize, usize, u32), AsciiColumnEntry>,
    generation: u64,
    #[cfg(test)]
    checks: usize,
}

impl AsciiColumnCache {
    fn matches(&mut self, galley: &Arc<egui::Galley>, cells: usize, cell_width: f32) -> bool {
        let key = (Arc::as_ptr(galley) as usize, cells, cell_width.to_bits());
        if let Some(entry) = self.entries.get_mut(&key) {
            debug_assert!(Arc::ptr_eq(&entry.galley, galley));
            entry.generation = self.generation;
            return entry.matches;
        }
        let matches = ascii_columns_match(galley, cells, cell_width);
        #[cfg(test)]
        {
            self.checks += 1;
        }
        // Multiple editor panes share a context; bound the combined live set
        // even when a producer emits an unusually fragmented frame.
        if self.entries.len() < 4096 {
            self.entries.insert(
                key,
                AsciiColumnEntry {
                    galley: galley.clone(),
                    matches,
                    generation: self.generation,
                },
            );
        }
        matches
    }
}

impl egui::cache::CacheTrait for AsciiColumnCache {
    fn update(&mut self) {
        let generation = self.generation;
        self.entries
            .retain(|_, entry| entry.generation == generation);
        self.generation = generation.wrapping_add(1);
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

fn ascii_columns_match(galley: &egui::Galley, cells: usize, cell_width: f32) -> bool {
    galley.rows.len() == 1
        && galley.rows[0].glyphs.len() == cells
        && galley.rows[0]
            .glyphs
            .iter()
            .enumerate()
            .all(|(column, glyph)| (glyph.pos.x - column as f32 * cell_width).abs() <= 0.75)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_grid_checks_reuse_immutable_galleys_and_retire_unused_entries() {
        use egui::cache::CacheTrait;
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.0);
        let mut shaped = Vec::new();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            for size in [14.0, 20.0] {
                shaped.push(ui.painter().layout_no_wrap(
                    "x".repeat(128),
                    FontId::monospace(size),
                    Color32::PLACEHOLDER,
                ));
            }
        });
        output.textures_delta.clear();
        let mut cache = AsciiColumnCache::default();
        let cells = shaped[0].text().len();
        let width = shaped[0].rows[0].glyphs[0].advance_width;
        let expected = ascii_columns_match(&shaped[0], cells, width);
        assert!(expected);
        for _ in 0..100 {
            assert_eq!(cache.matches(&shaped[0], cells, width), expected);
        }
        assert_eq!(
            cache.checks, 1,
            "warm cursor paints must not rescan glyph advances"
        );
        assert!(cache.matches(&shaped[0], cells, width));
        assert!(!cache.matches(&shaped[0], cells, width + 1.0));
        assert!(!cache.matches(&shaped[0], cells + 1, width));
        assert_eq!(
            cache.matches(&shaped[1], cells, width),
            ascii_columns_match(&shaped[1], cells, width)
        );
        assert_eq!(
            cache.checks, 4,
            "cell width, glyph count and new font/DPI shapes have distinct decisions"
        );
        assert!(cache
            .entries
            .values()
            .any(|entry| Arc::ptr_eq(&entry.galley, &shaped[0])));
        cache.update();
        assert_eq!(cache.len(), 4);
        cache.update();
        assert_eq!(
            cache.len(),
            0,
            "entries unused for one pass release their galley references"
        );
        for cells in 1..4200 {
            let expected = ascii_columns_match(&shaped[0], cells, width);
            assert_eq!(cache.matches(&shaped[0], cells, width), expected);
        }
        assert_eq!(
            cache.len(),
            4096,
            "fragmented frames must respect the shared context budget"
        );
    }

    #[test]
    fn ascii_render_validation_bypasses_cache_for_short_and_misaligned_runs() {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.0);
        let mut shapes = Vec::new();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            for cells in [8, 128] {
                shapes.push(ui.painter().layout_no_wrap(
                    "x".repeat(cells),
                    FontId::monospace(14.0),
                    Color32::PLACEHOLDER,
                ));
            }
        });
        output.textures_delta.clear();
        let width = shapes[0].rows[0].glyphs[0].advance_width;
        for _ in 0..100 {
            assert_eq!(
                ascii_columns_match_for_paint(&ctx, &shapes[0], 8, width),
                ascii_columns_match(&shapes[0], 8, width)
            );
        }
        assert_eq!(
            ctx.memory_mut(|m| m.caches.cache::<AsciiColumnCache>().checks),
            0
        );
        for _ in 0..100 {
            assert_eq!(
                ascii_columns_match_for_paint(&ctx, &shapes[1], 128, width),
                ascii_columns_match(&shapes[1], 128, width)
            );
            assert!(!ascii_columns_match_for_paint(
                &ctx,
                &shapes[1],
                128,
                width + 1.0
            ));
            assert!(!ascii_columns_match_for_paint(&ctx, &shapes[1], 129, width));
            assert!(!ascii_columns_match_for_paint(
                &ctx,
                &shapes[1],
                128,
                f32::NAN
            ));
        }
        assert_eq!(
            ctx.memory_mut(|m| m.caches.cache::<AsciiColumnCache>().checks),
            1,
            "only the long aligned shape should scan, once"
        );
    }

    #[test]
    fn background_elision_preserves_overlapping_layers_and_row_isolation() {
        let normal = 0x102030;
        let mut backgrounds = BackgroundRows::new(normal);
        let mut full = [[normal; 12]; 4];
        let mut reduced = full;
        let mut state = 41_u32;
        // Normal text, overlapping guides/selection, and a subsequent Normal
        // layer exercise restoration as well as the no-fill common case.
        for i in 0..300 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let row = (state as usize >> 8) % 4;
            let start = (state as usize >> 16) % 10;
            let end = (start + 1 + i % 4).min(12);
            let color = if i % 7 < 5 { normal } else { state & 0xffffff };
            full[row][start..end].fill(color);
            if backgrounds.needs_fill(row, color) {
                reduced[row][start..end].fill(color);
            }
            assert_eq!(full, reduced, "paint order changed at run {i}");
        }
        let mut backgrounds = BackgroundRows::new(normal);
        assert!(!backgrounds.needs_fill(0, normal));
        assert!(backgrounds.needs_fill(0, 0xabcdef));
        assert!(backgrounds.needs_fill(0, normal));
        assert!(!backgrounds.needs_fill(1, normal));
    }

    #[test]
    fn background_elision_removes_plain_syntax_fills_without_allocating() {
        let mut backgrounds = BackgroundRows::new(0x102030);
        let fills = (0..10000)
            .filter(|index| backgrounds.needs_fill(index / 100, 0x102030))
            .count();
        assert_eq!(fills, 0);
        assert_eq!(backgrounds.changed.capacity(), 0);
    }

    #[test]
    fn space_only_runs_skip_glyphs_but_keep_backgrounds_and_decorations() {
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(80.0, 20.0));
        for text in ["", "        ", "   x   ", "·", "\u{a0}", "界", "e\u{301}"] {
            for decoration in 0..4 {
                let run = Vim9RenderRun {
                    text: text.into(),
                    cells: 8,
                    style: Vim9RenderStyle {
                        background: Some(0x123456),
                        underline: decoration == 1,
                        undercurl: decoration == 2,
                        strikethrough: decoration == 3,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut output = ctx.run_ui(Default::default(), |ui| {
                    let painter = ui.ctx().layer_painter(egui::LayerId::background());
                    painter.rect_filled(rect, 0.0, rgb(0x123456));
                    paint_run(
                        &painter,
                        &run,
                        &Vim9RenderStyle::default(),
                        rect,
                        rect,
                        10.0,
                        20.0,
                        14.0,
                    );
                });
                output.textures_delta.clear();
                assert_eq!(
                    output
                        .shapes
                        .iter()
                        .any(|shape| matches!(shape.shape, egui::Shape::Text(_))),
                    !text.is_empty() && text != "        ",
                    "glyph submission for {text:?} with decoration {decoration}",
                );
                assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
                    egui::Shape::Rect(shape) if shape.fill == rgb(0x123456))));
                let decorations = output
                    .shapes
                    .iter()
                    .filter(|shape| {
                        matches!(
                            shape.shape,
                            egui::Shape::LineSegment { .. } | egui::Shape::Path(_)
                        )
                    })
                    .count();
                assert_eq!(decorations, usize::from(decoration != 0));
            }
        }
    }

    #[test]
    fn clipped_runs_skip_hidden_ink_and_bound_long_line_decoration_work() {
        let ctx = egui::Context::default();
        let run = Vim9RenderRun {
            text: "界e\u{301}".into(),
            cells: 3,
            style: Vim9RenderStyle {
                italic: true,
                undercurl: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(30.0, 20.0));
        let view = Rect::from_min_size(egui::pos2(40.0, 0.0), egui::vec2(80.0, 20.0));
        let mut output = ctx.run_ui(Default::default(), |ui| {
            paint_run_ink(
                ui.painter(),
                &run,
                (Color32::WHITE, Color32::WHITE),
                rect,
                view,
                10.0,
                20.0,
                14.0,
            );
        });
        output.textures_delta.clear();
        assert!(output
            .shapes
            .iter()
            .all(|s| !matches!(s.shape, egui::Shape::Text(_) | egui::Shape::Path(_))));
        let rect = Rect::from_min_size(egui::pos2(-100000.25, -7.5), egui::vec2(200000.0, 20.0));
        let view = Rect::from_min_size(egui::pos2(10.25, 0.0), egui::vec2(80.0, 10.0));
        let columns = visible_ascii_columns(rect, view, 10.0, 20000);
        assert_eq!(columns, 10001..10010);
        let cell = Rect::from_min_size(egui::pos2(20.0, 0.0), egui::vec2(10.0, 20.0));
        let whole = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 20.0));
        assert_eq!(
            visible_ascii_columns(whole, cell.expand2(egui::vec2(3.5, 0.0)), 10.0, 10),
            1..4,
            "adjacent italic glyphs may overhang into a boundary-aligned clip"
        );
        let visible = rect.intersect(view);
        let points = undercurl_points(visible, rect.bottom() - 1.5, 1.0, 0.5);
        assert_eq!(points.len(), 161);
        assert!(points
            .iter()
            .all(|p| p.x >= view.left() && p.x <= view.right()));
        assert_eq!(
            points.first().unwrap().y,
            undercurl_points(
                Rect::from_min_size(visible.min, egui::vec2(1.0, 1.0)),
                rect.bottom() - 1.5,
                1.0,
                0.5
            )[0]
            .y
        );
    }

    #[test]
    fn ascii_fallback_keeps_italic_neighbors_at_cell_aligned_clips() {
        let ctx = egui::Context::default();
        let run = Vim9RenderRun {
            text: "abcdefghij".into(),
            cells: 10,
            style: Vim9RenderStyle {
                italic: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 20.0));
        let clip = Rect::from_min_size(egui::pos2(60.0, 0.0), egui::vec2(30.0, 20.0));
        let mut output = ctx.run_ui(Default::default(), |ui| {
            paint_run_ink(
                &ui.ctx().layer_painter(egui::LayerId::background()),
                &run,
                (Color32::WHITE, Color32::WHITE),
                rect,
                clip,
                30.0,
                20.0,
                14.0,
            );
        });
        output.textures_delta.clear();
        let glyphs: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(
            glyphs.iter().map(|g| g.galley.text()).collect::<String>(),
            "bcd",
            "both neighboring glyphs can overhang into the visible c cell"
        );
        assert_eq!(
            glyphs.iter().map(|g| g.pos.x).collect::<Vec<_>>(),
            vec![30.0, 60.0, 90.0]
        );
        assert!(glyphs
            .iter()
            .all(|g| g.galley.job.sections[0].format.italics));
    }

    #[test]
    fn ink_changes_reuse_the_same_shaped_galley_across_frames() {
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(200.0, 20.0));
        let mut run = jterm_core::vim9::Vim9RenderRun {
            text: "缓存字形".into(),
            cells: 8,
            ..Default::default()
        };
        let draw = |run: &jterm_core::vim9::Vim9RenderRun, ink, font_size| {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                let painter = ui.ctx().layer_painter(egui::LayerId::background());
                if let Some(ink) = ink {
                    paint_run_ink(&painter, run, (ink, ink), rect, rect, 10.0, 20.0, font_size);
                } else {
                    paint_run(
                        &painter,
                        run,
                        &Vim9RenderStyle::default(),
                        rect,
                        rect,
                        10.0,
                        20.0,
                        font_size,
                    );
                }
            });
            output.textures_delta.clear();
            output
                .shapes
                .into_iter()
                .find_map(|shape| match shape.shape {
                    egui::Shape::Text(text) => Some(text),
                    _ => None,
                })
                .unwrap()
        };
        run.style.foreground = Some(0x123456);
        let original = draw(&run, None, 14.0);
        run.style.foreground = Some(0xabcdef);
        let recolored = draw(&run, None, 14.0);
        let cursor = draw(&run, Some(rgb(0xfedcba)), 14.0);
        assert!(Arc::ptr_eq(&original.galley, &recolored.galley));
        assert!(Arc::ptr_eq(&original.galley, &cursor.galley));
        assert_eq!(original.fallback_color, rgb(0x123456));
        assert_eq!(recolored.fallback_color, rgb(0xabcdef));
        assert_eq!(cursor.fallback_color, rgb(0xfedcba));
        let resized = draw(&run, None, 18.0);
        assert!(!Arc::ptr_eq(&cursor.galley, &resized.galley));
    }

    #[test]
    fn partial_top_cell_keeps_full_horizontal_caret_thickness_and_text_baseline() {
        let mut frame = (*direct_frame(10)).clone();
        frame.cursor.row = 0;
        frame.cursor.appearance = Some(jterm_core::vim9::Vim9CursorAppearance {
            shape: jterm_core::vim9::Vim9CursorShape::Horizontal,
            percentage: 25,
            style: Vim9RenderStyle {
                foreground: Some(0xfaceab),
                background: Some(0x112233),
                ..Default::default()
            },
            ..Default::default()
        });
        frame.windows[0].cursor = frame.cursor.clone();
        let frame = Arc::new(frame);
        let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(220.0, 120.0));
        let geometry = metrics(content, 10.0, 20.0);
        let direct = direct_fixture(&frame, geometry, 0.3125);
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            paint_direct(
                &ui.ctx().layer_painter(egui::LayerId::background()),
                &frame,
                content,
                10.0,
                20.0,
                14.0,
                true,
                true,
                &direct,
            );
        });
        output.textures_delta.clear();
        let caret = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.fill == rgb(0x112233) => Some(rect.rect),
                _ => None,
            })
            .expect("horizontal caret must paint");
        assert_eq!(
            caret.height(),
            5.0,
            "25% of the full 20px cell, not its clipped 13.75px"
        );
        assert_eq!(caret.bottom(), content.top() + 13.75);
        let text: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text),
                _ => None,
            })
            .collect();
        let cursor_ink = text
            .iter()
            .find(|text| text.fallback_color == rgb(0xfaceab))
            .expect("cursor inversion must repaint its underlying glyph");
        assert!(
            text.iter().any(|text| text.fallback_color == rgb(0xddeeff)
                && text.pos == cursor_ink.pos
                && Arc::ptr_eq(&text.galley, &cursor_ink.galley)),
            "cursor ink must reuse both the baseline and shaped glyph of the source text"
        );
    }

    #[test]
    fn cursor_inverts_topmost_glyph_style_above_background_runs() {
        let mut frame = (*direct_frame(10)).clone();
        frame.cursor.appearance = Some(Default::default());
        frame.runs[1].style.foreground = Some(0xaabbcc);
        frame.runs[1].style.background = Some(0x223344);
        let mut background = frame.runs[1].clone();
        background.text.clear();
        background.line = 0;
        background.byte_start = 0;
        background.byte_end = 0;
        background.style.foreground = Some(0x556677);
        background.style.background = Some(0x112233);
        frame.runs.insert(0, background);
        frame.windows[0].cursor = frame.cursor.clone();
        let ctx = egui::Context::default();
        let content = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(220.0, 120.0));
        let mut output = ctx.run_ui(Default::default(), |ui| {
            paint_direct(
                &ui.ctx().layer_painter(egui::LayerId::background()),
                &frame,
                content,
                10.0,
                20.0,
                14.0,
                true,
                true,
                &DirectInput::default(),
            );
        });
        output.textures_delta.clear();
        assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Rect(rect) if rect.rect == Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(10.0, 20.0))
                && rect.fill == rgb(0xaabbcc))),
            "the default reversed cursor must use the topmost glyph foreground, not the row background's foreground");
        assert!(
            output.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Text(text) if text.fallback_color == rgb(0x223344))),
            "cursor ink must use the same glyph's background"
        );
    }

    #[test]
    fn window_backgrounds_own_scrolled_clear_cursor_and_focus_colors() {
        let mut frame = (*direct_frame(10)).clone();
        frame.cursor.appearance = Some(Default::default());
        frame.windows[0].cursor = frame.cursor.clone();
        let palette = [(0xaabbcc, 0x102030), (0xddaabb, 0x304050)];
        for (window, (fg, bg)) in frame.windows.iter().zip(palette) {
            frame.runs.insert(
                0,
                jterm_core::vim9::Vim9RenderRun {
                    window: window.window,
                    row: window.view.row,
                    column: window.view.column,
                    cells: window.view.columns,
                    text: String::new(),
                    style: Vim9RenderStyle {
                        foreground: Some(fg),
                        background: Some(bg),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
        }
        let frame = Arc::new(frame);
        let content = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(220.0, 120.0));
        let geometry = metrics(content, 10.0, 20.0);
        let direct = direct_fixture(&frame, geometry, 0.3125);
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let painter = ui.ctx().layer_painter(egui::LayerId::background());
            paint_direct(
                &painter, &frame, content, 10.0, 20.0, 14.0, true, true, &direct,
            );
            paint_active_window(&painter, &frame, content, 10.0, 20.0, true);
        });
        output.textures_delta.clear();
        for (window, (_, bg)) in frame.windows.iter().zip(palette) {
            let view = gui_rect(geometry.rect(&window.view).unwrap());
            assert!(
                output.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Rect(rect) if rect.rect == view && rect.fill == rgb(bg))),
                "the stationary clear must use each split's Normal even while its first row scrolls"
            );
        }
        assert!(
            output.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Rect(rect) if rect.stroke.color == rgb(0xaabbcc).gamma_multiply(0.6))),
            "focus outline must resolve the active split's Normal"
        );
        assert!(
            output.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Text(text) if text.fallback_color == rgb(0x102030))),
            "cursor inversion of a glyph with unspecified style inherits the same split Normal"
        );
    }

    #[test]
    fn source_row_highlight_is_not_a_window_normal_marker() {
        let mut frame = (*direct_frame(10)).clone();
        let window = &frame.windows[0];
        frame.runs.insert(
            0,
            jterm_core::vim9::Vim9RenderRun {
                window: window.window,
                row: window.view.row,
                column: window.view.column,
                cells: window.view.columns,
                line: window.topline,
                style: Vim9RenderStyle {
                    background: Some(0xaa2266),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert_eq!(
            window_normal(&frame, &frame.windows[0]),
            &frame.default_style,
            "a QuickFixLine full-width source-row background must not become pane Normal"
        );
        let content = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(220.0, 120.0));
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            paint_direct(
                &ui.ctx().layer_painter(egui::LayerId::background()),
                &frame,
                content,
                10.0,
                20.0,
                14.0,
                true,
                false,
                &DirectInput::default(),
            );
        });
        output.textures_delta.clear();
        let view = gui_rect(
            metrics(content, 10.0, 20.0)
                .rect(&frame.windows[0].view)
                .unwrap(),
        );
        assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Rect(rect) if rect.rect == view && rect.fill == rgb(0x101820))));
        assert!(!output.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Rect(rect) if rect.rect == view && rect.fill == rgb(0xaa2266))));
    }

    #[test]
    fn changing_window_normal_retires_old_scroll_edge_frames() {
        let recolor = |revision, top, background| {
            let mut frame = (*scroll_frame(revision, top)).clone();
            let view = &frame.windows[0].view;
            frame.runs.insert(
                0,
                jterm_core::vim9::Vim9RenderRun {
                    window: 1,
                    row: view.row,
                    column: view.column,
                    cells: view.columns,
                    style: Vim9RenderStyle {
                        background: Some(background),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
            Arc::new(frame)
        };
        let identity = Some(uuid::Uuid::new_v4());
        let mut scroll = ScrollPresentation::default();
        scroll.update(
            identity,
            Some(&recolor(1, 1, 0x102030)),
            20.0,
            1.0,
            true,
            false,
        );
        scroll.update(
            identity,
            Some(&recolor(2, 4, 0x102030)),
            20.0,
            1.02,
            true,
            false,
        );
        assert!(scroll.active(1.02));
        scroll.update(
            identity,
            Some(&recolor(3, 5, 0x304050)),
            20.0,
            1.03,
            true,
            false,
        );
        assert!(!scroll.active(1.03));
    }

    fn direct_frame(top: u64) -> Arc<Vim9RenderFrame> {
        use jterm_core::vim9::{
            Vim9RenderCursor, Vim9RenderMarginRow, Vim9RenderRun, Vim9RenderWindow,
        };
        let view = Vim9RenderRect {
            row: 0,
            column: 0,
            rows: 4,
            columns: 10,
        };
        let cursor = Vim9RenderCursor {
            appearance: None,
            row: 1,
            column: 1,
            width: 1,
            visible: true,
            line: top + 1,
            byte_column: 1,
        };
        let primary = Vim9RenderWindow {
            window: 1,
            buffer: 1,
            changedtick: 3,
            view: view.clone(),
            native_pointer: true,
            native_scroll: true,
            topline: top,
            botline: top + 3,
            line_count: 100,
            line_lengths: vec![4; 4],
            cursor: cursor.clone(),
            overscan: vec![
                Vim9RenderMarginRow {
                    row: 4,
                    line: top + 4,
                    byte_length: 4,
                    fold_end: 0,
                    part: 0,
                    parts: 1,
                    runs: vec![Vim9RenderRun {
                        window: 1,
                        column: 0,
                        text: "edge".into(),
                        cells: 4,
                        line: top + 4,
                        byte_start: 0,
                        byte_end: 4,
                        style: Vim9RenderStyle {
                            foreground: Some(0x19c3a7),
                            background: Some(0x123456),
                            ..Default::default()
                        },
                        ..Default::default()
                    }],
                },
                Vim9RenderMarginRow {
                    row: 5,
                    line: top + 5,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let secondary = Vim9RenderWindow {
            window: 2,
            buffer: 2,
            changedtick: 1,
            view: Vim9RenderRect {
                column: 11,
                ..view.clone()
            },
            topline: 1,
            botline: 4,
            line_count: 20,
            line_lengths: vec![4; 4],
            native_pointer: true,
            native_scroll: true,
            ..Default::default()
        };
        Arc::new(Vim9RenderFrame {
            revision: top,
            supported: true,
            rows: 6,
            columns: 22,
            mode: "i".into(),
            window: 1,
            buffer: 1,
            changedtick: 3,
            default_style: Vim9RenderStyle {
                foreground: Some(0xddeeff),
                background: Some(0x101820),
                ..Default::default()
            },
            view,
            cursor,
            windows: vec![primary, secondary],
            runs: (0..4)
                .map(|row| Vim9RenderRun {
                    window: 1,
                    row,
                    column: 0,
                    text: "ABCD".into(),
                    cells: 4,
                    line: top + row as u64,
                    byte_start: 0,
                    byte_end: 4,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }

    fn direct_fixture(
        frame: &Arc<Vim9RenderFrame>,
        geometry: Vim9RenderMetrics,
        lines: f64,
    ) -> DirectInput {
        let mut direct = DirectInput::default();
        let mut scroll = Vim9PixelScroll::new(&frame.windows[0], geometry).unwrap();
        scroll.push(lines);
        direct.scrolls.insert(1, scroll);
        direct.remember_presentation(Arc::clone(frame), geometry, &egui::Context::default());
        direct
    }

    #[test]
    fn render_only_split_releases_wheel_admission_without_disabling_its_peer() {
        let frame = direct_frame(10);
        let geometry = metrics(
            Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(220.0, 120.0)),
            10.0,
            20.0,
        );
        let mut input = direct_fixture(&frame, geometry, 0.3125);
        let mut next = (*frame).clone();
        next.windows[0].native_pointer = false;
        next.windows[0].native_scroll = false;
        input.reconcile_with(&next, geometry, |_| false);
        assert!(
            input.presented_fraction_at(egui::pos2(15.0, 15.0)),
            "old image retains input ownership before repaint"
        );
        assert!(
            input.stale_presentation_at(&next, geometry, egui::pos2(15.0, 15.0)),
            "old fractional wheel input must not fall through to PTY before replacement paint"
        );
        input.remember_presentation(Arc::new(next.clone()), geometry, &egui::Context::default());
        assert!(!input.presented_fraction_at(egui::pos2(15.0, 15.0)));
        assert!(!input.stale_presentation_at(&next, geometry, egui::pos2(15.0, 15.0)));
        assert_eq!(
            input.wheel_window_at(&next, geometry, egui::pos2(15.0, 15.0)),
            None
        );
        assert_eq!(
            input.wheel_window_at(&next, geometry, egui::pos2(125.0, 15.0)),
            Some(2)
        );
        assert!(input
            .presented_anchor(&next, geometry, egui::pos2(15.0, 15.0))
            .is_none());
        assert!(!input.needs_frame());
    }

    #[test]
    fn active_split_outline_tracks_vim_window_and_stays_inside_at_high_dpi() {
        let mut frame = direct_frame(10);
        Arc::make_mut(&mut frame).cursor.appearance = Some(Default::default());
        let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(220.0, 120.0));
        let geometry = metrics(content, 10.0, 20.0);
        let direct = direct_fixture(&frame, geometry, 0.3125);
        let draw = |frame: &Arc<Vim9RenderFrame>, focused: bool, scale: f32| {
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(scale);
            let mut output = ctx.run_ui(Default::default(), |ui| {
                paint(
                    ui.painter(),
                    frame,
                    content,
                    10.0,
                    20.0,
                    14.0,
                    focused,
                    true,
                    &ScrollPresentation::default(),
                    0.0,
                    Some(&direct),
                );
            });
            output.textures_delta.clear();
            output.shapes
        };
        for active in [1, 2] {
            Arc::make_mut(&mut frame).window = active;
            let view = gui_rect(
                geometry
                    .rect(&frame.windows[(active - 1) as usize].view)
                    .unwrap(),
            );
            for scale in [1.0, 2.0] {
                let mut colors = Vec::new();
                for focused in [true, false] {
                    let output = draw(&frame, focused, scale);
                    let outlines = output
                        .iter()
                        .filter_map(|clipped| match &clipped.shape {
                            egui::Shape::Rect(shape)
                                if shape.rect == view && shape.stroke.width > 0.0 =>
                            {
                                assert_eq!(clipped.clip_rect, view);
                                assert_eq!(shape.stroke.width, 1.0 / scale);
                                assert_eq!(
                                    shape.stroke.color,
                                    rgb(frame.default_style.foreground.unwrap())
                                        .gamma_multiply(if focused { 0.6 } else { 0.25 }),
                                    "a reverse caret uses the resolved foreground as its accent"
                                );
                                Some(shape.stroke.color)
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        outlines.len(),
                        1,
                        "only the active Vim split gets its boundary"
                    );
                    colors.push(outlines[0]);
                }
                assert_ne!(colors[0], colors[1], "unfocused editor boundaries must dim");
            }
        }
        assert_eq!(
            direct.offset(&frame, 1, geometry),
            -6.25,
            "focus cues must not change the shared pixel transform"
        );
        Arc::make_mut(&mut frame).windows.truncate(1);
        Arc::make_mut(&mut frame).window = 1;
        let view = gui_rect(geometry.rect(&frame.windows[0].view).unwrap());
        assert!(!draw(&frame, true, 1.0)
            .iter()
            .any(|clipped| matches!(&clipped.shape,
            egui::Shape::Rect(shape) if shape.rect == view && shape.stroke.width > 0.0)));
    }

    #[test]
    fn completion_cancels_buffer_motion_and_paints_above_every_split() {
        let mut frame = direct_frame(10);
        let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(220.0, 120.0));
        let geometry = metrics(content, 10.0, 20.0);
        let mut direct = direct_fixture(&frame, geometry, 0.3125);
        assert_ne!(direct.offset(&frame, 1, geometry), 0.0);
        Arc::make_mut(&mut frame).completion = Some(
            serde_json::from_value(serde_json::json!({
                "view": {"row":1,"column":8,"rows":2,"columns":10},
                "default_style": {"foreground":0x19c3a7,"background":0x294761},
                "runs": [
                    {"row":1,"column":8,"cells":10,"text":"          ",
                     "style":{"background":0x8351a7}},
                    {"row":1,"column":8,"cells":4,"text":"menu"},
                    {"row":2,"column":8,"cells":4,"text":"中文"}
                ]
            }))
            .unwrap(),
        );
        direct.reconcile_with(&frame, geometry, |_| false);
        assert_eq!(direct.offset(&frame, 1, geometry), 0.0);
        assert!(direct
            .wheel_window_at(&frame, geometry, content.center())
            .is_none());
        let popup = Rect::from_min_size(
            content.min + egui::vec2(80.0, 20.0),
            egui::vec2(100.0, 40.0),
        );
        for direct_path in [false, true] {
            let ctx = egui::Context::default();
            let mut output = ctx.run_ui(Default::default(), |ui| {
                paint(
                    &ui.ctx().layer_painter(egui::LayerId::background()),
                    &frame,
                    content,
                    10.0,
                    20.0,
                    14.0,
                    true,
                    true,
                    &ScrollPresentation::default(),
                    0.0,
                    direct_path.then_some(&direct),
                );
            });
            output.textures_delta.clear();
            let popup_index = output
                .shapes
                .iter()
                .position(|clipped| {
                    clipped.clip_rect == popup
                        && matches!(&clipped.shape, egui::Shape::Rect(shape)
                        if shape.rect == popup && shape.fill == rgb(0x294761))
                })
                .expect("completion must span both splits and their separator");
            let buffer_indices = output
                .shapes
                .iter()
                .enumerate()
                .filter_map(|(index, clipped)| {
                    matches!(&clipped.shape, egui::Shape::Rect(shape)
                    if shape.fill == rgb(0x101820))
                    .then_some(index)
                })
                .collect::<Vec<_>>();
            assert!(!buffer_indices.is_empty());
            assert!(buffer_indices.into_iter().all(|index| index < popup_index));
            assert!(
                output.shapes.iter().any(|clipped| {
                    clipped.clip_rect == popup
                        && matches!(&clipped.shape, egui::Shape::Rect(shape)
                        if shape.fill == rgb(0x8351a7))
                }),
                "selected menu row must retain its GUI background"
            );
            let shadow_index = output
                .shapes
                .iter()
                .position(|clipped| {
                    clipped.clip_rect == content
                        && matches!(&clipped.shape, egui::Shape::Rect(shape)
                        if shape.rect == popup.expand(4.0)
                            && shape.fill == Color32::from_black_alpha(4))
                })
                .expect("popup elevation must use the full editor clip");
            assert!(shadow_index < popup_index);
            assert!(output.shapes[..shadow_index].iter().any(|clipped| {
                matches!(&clipped.shape, egui::Shape::Rect(shape)
                    if shape.fill == rgb(0x101820))
            }));
            let border_index = output
                .shapes
                .iter()
                .position(|clipped| {
                    matches!(&clipped.shape, egui::Shape::Rect(shape)
                    if shape.rect == popup && shape.stroke.color == rgb(0x19c3a7).gamma_multiply(0.20))
                })
                .expect("the menu has a restrained outline");
            assert!(output.shapes[popup_index..border_index]
                .iter()
                .any(|clipped| matches!(&clipped.shape, egui::Shape::Text(_))));
        }
    }

    #[test]
    fn virtual_text_repaints_without_a_source_edit_in_both_paint_paths() {
        let mut frame = (*direct_frame(10)).clone();
        frame.cursor.visible = false;
        frame.windows[0].cursor.visible = false;
        let source = frame.runs.clone();
        let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(220.0, 120.0));
        for (column, text, cells) in [(5, "参", 2), (7, "e\u{301}", 1)] {
            frame.runs.push(jterm_core::vim9::Vim9RenderRun {
                window: 1,
                column,
                text: text.into(),
                cells,
                style: Vim9RenderStyle {
                    foreground: Some(0x19c3a7),
                    background: Some(0x563412),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        let labeled = frame.clone();
        for direct_path in [false, true] {
            frame = labeled.clone();
            let ctx = egui::Context::default();
            let direct = DirectInput::default();
            let draw = |frame: &Vim9RenderFrame| {
                let mut output = ctx.run_ui(Default::default(), |ui| {
                    paint(
                        &ui.ctx().layer_painter(egui::LayerId::background()),
                        frame,
                        content,
                        10.0,
                        20.0,
                        14.0,
                        true,
                        false,
                        &ScrollPresentation::default(),
                        0.0,
                        direct_path.then_some(&direct),
                    );
                });
                output.textures_delta.clear();
                output.shapes
            };
            let rendered = draw(&frame);
            let label = rendered
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(shape) if shape.galley.text() == "参" => {
                        assert_eq!(shape.fallback_color, rgb(0x19c3a7));
                        assert_eq!(shape.pos.x, content.left() + 50.0);
                        assert!(clipped.clip_rect.right() <= content.left() + 100.0);
                        Some(shape.galley.clone())
                    }
                    _ => None,
                })
                .expect("source-free virtual label must reach the native text painter");
            assert!(rendered.iter().any(|clipped| matches!(&clipped.shape,
                egui::Shape::Text(shape) if shape.galley.text() == "e\u{301}")));
            assert!(rendered.iter().any(|clipped| matches!(&clipped.shape,
                egui::Shape::Rect(shape) if shape.fill == rgb(0x563412)
                    && shape.rect.width() == 20.0)));
            assert!(frame.anchor_at_cell(0, 5).is_none());

            frame.runs[source.len()].style.foreground = Some(0x0abcde);
            frame.revision += 1;
            let recolored = draw(&frame);
            assert!(recolored.iter().any(|clipped| matches!(&clipped.shape,
                egui::Shape::Text(shape) if shape.galley.text() == "参"
                    && shape.fallback_color == rgb(0x0abcde)
                    && Arc::ptr_eq(&shape.galley, &label))));
            frame.runs.truncate(source.len());
            frame.revision += 1;
            assert_eq!(frame.changedtick, labeled.changedtick);
            assert_eq!(frame.runs, source);
            let cleared = draw(&frame);
            assert!(!cleared.iter().any(|clipped| match &clipped.shape {
                egui::Shape::Text(shape) => ["参", "e\u{301}"].contains(&shape.galley.text()),
                egui::Shape::Rect(shape) => shape.fill == rgb(0x563412),
                _ => false,
            }));
        }
    }

    #[test]
    fn inline_hints_shift_source_and_ime_then_clear_in_both_paint_paths() {
        let mut frame = (*direct_frame(10)).clone();
        frame.windows[0].native_pointer = false;
        frame.runs.retain(|run| run.row != 0);
        for (column, text, cells, line, byte_start, byte_end) in [
            (0, "ab", 2, 10, 0, 2),
            (2, "参", 2, 0, 0, 0),
            (4, "e\u{301}", 1, 0, 0, 0),
            (5, "cd", 2, 10, 2, 4),
        ] {
            frame.runs.push(Vim9RenderRun {
                window: 1,
                row: 0,
                column,
                text: text.into(),
                cells,
                line,
                byte_start,
                byte_end,
                style: Vim9RenderStyle {
                    foreground: Some(if line == 0 { 0x19c3a7 } else { 0xddeeff }),
                    background: (line == 0).then_some(0x563412),
                    ..Default::default()
                },
            });
        }
        frame.cursor.row = 0;
        frame.cursor.column = 5;
        frame.cursor.line = 10;
        frame.cursor.byte_column = 2;
        frame.windows[0].cursor = frame.cursor.clone();
        let source_bytes: Vec<_> = frame
            .runs
            .iter()
            .filter(|r| r.line > 0)
            .map(|r| (r.line, r.byte_start, r.byte_end, r.text.clone()))
            .collect();
        assert!(frame.anchor_at_cell(0, 2).is_none());
        assert_eq!(frame.anchor_at_cell(0, 5).unwrap().byte_start, 2);
        let labeled = frame;
        let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(300.0, 140.0));
        for direct_path in [false, true] {
            for (cell_width, line_height) in [(8.0, 18.0), (10.5, 23.0)] {
                let ctx = egui::Context::default();
                let direct = DirectInput::default();
                let draw = |frame: &Vim9RenderFrame| {
                    let mut output = ctx.run_ui(Default::default(), |ui| {
                        paint(
                            &ui.ctx().layer_painter(egui::LayerId::background()),
                            frame,
                            content,
                            cell_width,
                            line_height,
                            14.0,
                            true,
                            true,
                            &ScrollPresentation::default(),
                            0.0,
                            direct_path.then_some(&direct),
                        );
                    });
                    output.textures_delta.clear();
                    output.shapes
                };
                let rendered = draw(&labeled);
                // ASCII may be one shaped run or fixed-cell glyphs when the
                // fallback font's natural advance differs from Vim's grid.
                for (text, column) in [("a", 0), ("参", 2), ("e\u{301}", 4), ("c", 5)] {
                    assert!(
                        rendered.iter().any(|clipped| matches!(&clipped.shape,
                        egui::Shape::Text(shape) if shape.galley.text().starts_with(text)
                            && shape.pos.x == content.left() + column as f32 * cell_width)),
                        "missing {text} at its Vim column, direct={direct_path}"
                    );
                }
                let ime = if direct_path {
                    direct_cursor_rect(&labeled, content, cell_width, line_height, &direct)
                } else {
                    cursor_rect(&labeled, content, cell_width, line_height, 0.0)
                }
                .unwrap();
                assert_eq!(ime.left(), content.left() + 5.0 * cell_width);
                assert!(
                    rendered.iter().any(|clipped| matches!(&clipped.shape,
                    egui::Shape::Rect(shape) if shape.rect.min == ime.min
                        && shape.fill == rgb(0xddeeff))),
                    "caret and IME must agree"
                );

                let mut cleared = labeled.clone();
                cleared.runs.retain(|run| run.line != 0);
                cleared
                    .runs
                    .iter_mut()
                    .find(|run| run.row == 0 && run.text == "cd")
                    .unwrap()
                    .column = 2;
                cleared.cursor.column = 2;
                cleared.windows[0].cursor = cleared.cursor.clone();
                cleared.revision += 1;
                assert_eq!(cleared.changedtick, labeled.changedtick);
                assert_eq!(
                    cleared
                        .runs
                        .iter()
                        .filter(|r| r.line > 0)
                        .map(|r| (r.line, r.byte_start, r.byte_end, r.text.clone()))
                        .collect::<Vec<_>>(),
                    source_bytes
                );
                let rendered = draw(&cleared);
                assert!(!rendered.iter().any(|clipped| match &clipped.shape {
                    egui::Shape::Text(shape) => ["参", "e\u{301}"].contains(&shape.galley.text()),
                    egui::Shape::Rect(shape) => shape.fill == rgb(0x563412),
                    _ => false,
                }));
                assert!(rendered.iter().any(|clipped| matches!(&clipped.shape,
                    egui::Shape::Text(shape) if shape.galley.text().starts_with('c')
                        && shape.pos.x == content.left() + 2.0 * cell_width)));
            }
        }
    }

    #[test]
    fn documentation_card_preserves_grid_and_only_changes_shell() {
        let context = egui::Context::default();
        let content = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(220.0, 120.0));
        let geometry = metrics(content, 10.0, 20.0);
        let bounds = Vim9RenderRect {
            row: 1,
            column: 2,
            rows: 3,
            columns: 8,
        };
        let normal = Vim9RenderStyle {
            foreground: Some(0xddeeff),
            background: Some(0x123456),
            ..Default::default()
        };
        let runs: Vec<jterm_core::vim9::Vim9RenderRun> =
            serde_json::from_value(serde_json::json!([
                {"row":1,"column":2,"cells":8,"text":""},
                {"row":2,"column":3,"cells":3,"text":"文档"}
            ]))
            .unwrap();
        let draw = |card| {
            let mut output = context.run_ui(egui::RawInput::default(), |ui| {
                let painter = ui.ctx().layer_painter(egui::LayerId::background());
                paint_overlay(
                    &painter, &normal, &bounds, &normal, &runs, content, geometry, 14.0, false,
                    card,
                );
            });
            output.textures_delta.clear();
            output.shapes
        };
        let plain = draw(false);
        let card = draw(true);
        let text_positions = |shapes: &[egui::epaint::ClippedShape]| {
            shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some((text.pos, text.galley.text().to_owned())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(text_positions(&plain), text_positions(&card));
        let view = gui_rect(geometry.rect(&bounds).unwrap());
        assert!(card.iter().any(|shape| matches!(&shape.shape, egui::Shape::Rect(rect) if rect.rect == view && rect.fill == rgb(0x123456) && rect.corner_radius.nw == 6)));
        assert!(!plain.iter().any(
            |shape| matches!(&shape.shape, egui::Shape::Rect(rect) if rect.corner_radius.nw != 0)
        ));
        assert_eq!(card.iter().filter(|shape| matches!(&shape.shape, egui::Shape::Rect(rect) if rect.fill == rgb(0x123456))).count(), 1, "padding and default row fills must not square the card corners");
        assert!(card
            .iter()
            .all(|shape| content.contains_rect(shape.clip_rect)));
    }

    #[test]
    fn vim_popups_cancel_motion_and_keep_zorder_around_completion() {
        let mut frame = direct_frame(10);
        let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(220.0, 120.0));
        let geometry = metrics(content, 10.0, 20.0);
        let mut direct = direct_fixture(&frame, geometry, 0.3125);
        assert_ne!(direct.offset(&frame, 1, geometry), 0.0);
        Arc::make_mut(&mut frame).popups = serde_json::from_value(serde_json::json!([
            {"id":1003,"zindex":50,
             "view":{"row":1,"column":8,"rows":2,"columns":10},
             "default_style":{"background":0x352413},"runs":[]},
            {"id":1001,"zindex":50,
             "view":{"row":1,"column":8,"rows":2,"columns":10},
             "default_style":{"foreground":0xeeddaa,"background":0x294761},
             "runs":[{"row":1,"column":8,"cells":2,"text":"界",
                      "style":{"foreground":0x19c3a7,"background":0x8351a7}}]},
            {"id":1002,"zindex":150,
             "view":{"row":1,"column":8,"rows":2,"columns":10},
             "default_style":{"background":0x135724},
             "runs":[{"row":2,"column":8,"cells":1,"text":"e\u{301}"}]}
        ]))
        .unwrap();
        // Admission and paint must stop the old transform even before the
        // next reconciliation, and popup glyphs never become source targets.
        assert_eq!(direct.offset(&frame, 1, geometry), 0.0);
        assert!(direct
            .wheel_window_at(&frame, geometry, content.center())
            .is_none());
        assert!(direct
            .presented_anchor(&frame, geometry, content.center())
            .is_none());
        direct.reconcile_with(&frame, geometry, |_| false);
        assert!(!direct.needs_frame());
        Arc::make_mut(&mut frame).mode = "i".into();
        Arc::make_mut(&mut frame).completion = Some(
            serde_json::from_value(serde_json::json!({
                "view":{"row":1,"column":8,"rows":2,"columns":10},
                "default_style":{"background":0x246813},"runs":[]
            }))
            .unwrap(),
        );
        let popup = gui_rect(geometry.rect(&frame.popups[0].view).unwrap());
        for direct_path in [false, true] {
            let ctx = egui::Context::default();
            let mut output = ctx.run_ui(Default::default(), |ui| {
                paint(
                    &ui.ctx().layer_painter(egui::LayerId::background()),
                    &frame,
                    content,
                    10.0,
                    20.0,
                    14.0,
                    true,
                    true,
                    &ScrollPresentation::default(),
                    0.0,
                    direct_path.then_some(&direct),
                );
            });
            output.textures_delta.clear();
            let surfaces: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Rect(shape)
                        if shape.rect == popup
                            && [rgb(0x352413), rgb(0x294761), rgb(0x246813), rgb(0x135724)]
                                .contains(&shape.fill) =>
                    {
                        assert_eq!(clipped.clip_rect, popup);
                        Some(shape.fill)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                surfaces,
                vec![rgb(0x352413), rgb(0x294761), rgb(0x246813), rgb(0x135724)],
                "equal-zindex older popups stay above newer popups, before completion"
            );
            assert!(
                output.shapes.iter().any(|clipped| matches!(&clipped.shape,
                egui::Shape::Rect(shape) if shape.fill == rgb(0x8351a7)
                    && shape.rect.width() == 20.0)),
                "wide popup text retains two Vim cells"
            );
            assert!(output.shapes.iter().any(|clipped| matches!(&clipped.shape,
                egui::Shape::Text(shape) if shape.galley.text() == "界")));
        }
        Arc::make_mut(&mut frame).completion = None;
        Arc::make_mut(&mut frame).popups.clear();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            paint_overlays(
                &ui.ctx().layer_painter(egui::LayerId::background()),
                &frame,
                content,
                10.0,
                20.0,
                14.0,
            );
        });
        output.textures_delta.clear();
        assert!(
            output.shapes.is_empty(),
            "closed popups must not retain native paint"
        );
    }

    #[test]
    fn completion_selection_and_scrollbar_preserve_label_grid() {
        let menu: jterm_core::vim9::Vim9RenderCompletion =
            serde_json::from_value(serde_json::json!({
                "view":{"row":1,"column":2,"rows":3,"columns":8},
                "default_style":{"foreground":0xfefefe,"background":0x101112},
                "runs":[
                    {"row":1,"column":2,"cells":8,"text":"        ","style":{"background":0x314159}},
                    {"row":1,"column":3,"cells":2,"text":"界","style":{"background":0x314159}},
                    {"row":2,"column":2,"cells":8,"text":"        "},
                    {"row":3,"column":2,"cells":8,"text":"        "},
                    {"row":1,"column":9,"cells":1,"text":" ","style":{"background":0x512334}},
                    {"row":2,"column":9,"cells":1,"text":" ","style":{"background":0x512334}},
                    {"row":3,"column":9,"cells":1,"text":" ","style":{"background":0x654321}}
                ]
            })).unwrap();
        assert_eq!(completion_layers(&menu.view, &menu.runs, true).1.len(), 3);
        assert!(completion_layers(&menu.view, &menu.runs[..6], true)
            .1
            .is_empty());
        assert!(completion_layers(&menu.view, &menu.runs, false)
            .1
            .is_empty());

        let mut frame = direct_frame(10);
        Arc::make_mut(&mut frame).completion = Some(menu);
        let clip = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(180., 120.));
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            paint_completion(
                &ui.ctx().layer_painter(egui::LayerId::background()),
                &frame,
                clip,
                8.,
                20.,
                14.,
            );
        });
        output.textures_delta.clear();
        let rectangles = |color| {
            output
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Rect(r) if r.fill == rgb(color) => Some(r),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let bands = rectangles(0x314159);
        assert_eq!(bands.len(), 1);
        assert_eq!(bands[0].corner_radius.nw, 4);
        let thumb = rectangles(0x512334);
        assert_eq!(thumb.len(), 1);
        assert!(thumb[0].rect.width() < 8.0);
        assert_eq!(thumb[0].rect.height(), 38.);
        assert!(bands[0].rect.right() < thumb[0].rect.left());
        assert!(output.shapes.iter().any(
            |c| matches!(&c.shape, egui::Shape::Text(t) if t.galley.text()=="界" && t.pos.x==24.0)
        ));
    }

    #[test]
    fn completion_elevation_preserves_clipped_menu_geometry_at_high_dpi() {
        for scale in [1.0, 1.25, 2.0] {
            let mut frame = (*direct_frame(10)).clone();
            frame.completion = Some(
                serde_json::from_value(serde_json::json!({
                    "view": {"row":5,"column":20,"rows":2,"columns":4},
                    "default_style": {"foreground":0x19c3a7,"background":0x294761},
                    "runs": [{"row":5,"column":20,"cells":4,"text":"menu"}]
                }))
                .unwrap(),
            );
            // Model an editor clipped midway through a menu's right/bottom
            // edge, as can happen while its container is being resized.
            let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(220.0, 120.0));
            let popup = Rect::from_min_size(
                content.min + egui::vec2(200.0, 100.0),
                egui::vec2(40.0, 40.0),
            );
            let clip = popup.intersect(content);
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(scale);
            let mut output = ctx.run_ui(Default::default(), |ui| {
                assert_eq!(ui.ctx().pixels_per_point(), scale);
                paint_completion(
                    &ui.ctx().layer_painter(egui::LayerId::background()),
                    &frame,
                    content,
                    10.0,
                    20.0,
                    14.0,
                );
            });
            output.textures_delta.clear();
            assert!(output.shapes.iter().any(|clipped| {
                clipped.clip_rect == clip
                    && matches!(&clipped.shape, egui::Shape::Rect(shape)
                    if shape.rect == popup && shape.fill == rgb(0x294761))
            }));
            for (spread, alpha) in [(4.0, 4), (3.0, 5), (2.0, 7), (1.0, 10)] {
                assert!(output.shapes.iter().any(|clipped| {
                    clipped.clip_rect == content
                        && matches!(&clipped.shape, egui::Shape::Rect(shape)
                        if shape.rect == popup.expand(spread)
                            && shape.fill == Color32::from_black_alpha(alpha))
                }));
            }
            assert!(
                output.shapes.iter().any(|clipped| {
                    clipped.clip_rect == clip
                        && matches!(&clipped.shape, egui::Shape::Rect(shape)
                    if shape.rect == popup
                        && shape.stroke_kind == egui::StrokeKind::Inside
                        && shape.stroke.width == 1.0 / scale
                        && shape.stroke.color == rgb(0x19c3a7).gamma_multiply(0.20))
                }),
                "clipping must not move the outline to a false menu edge"
            );
            let text: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(shape) => Some(shape),
                    _ => None,
                })
                .collect();
            assert_eq!(text[0].pos.x, popup.left());
            let submitted = text
                .iter()
                .map(|shape| shape.galley.job.text.as_str())
                .collect::<String>();
            // The whole-run path submits the complete menu. ASCII fallback
            // submits visible cells and their adjacent overhang candidates.
            assert!(submitted == "men" || submitted == "menu", "{submitted}");
            assert!(text
                .iter()
                .all(|shape| shape.fallback_color == rgb(0x19c3a7)));
        }
    }

    #[test]
    fn indent_guides_follow_fractional_rows_without_overpainting_other_frames() {
        let mut frame = direct_frame(10);
        let window = &mut Arc::make_mut(&mut frame).windows[0];
        window
            .indent_guides
            .push(jterm_core::vim9::Vim9IndentGuide {
                row: 2,
                rows: 3,
                column: 6,
                color: 0x5097ab,
                active: false,
            });
        let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(220.0, 120.0));
        let geometry = metrics(content, 10.0, 20.0);
        let split = gui_rect(geometry.rect(&window.view).unwrap());
        let direct = direct_fixture(&frame, geometry, 0.3125);
        for legacy in [false, true] {
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(2.0);
            let mut output = ctx.run_ui(Default::default(), |ui| {
                let painter = ui.ctx().layer_painter(egui::LayerId::background());
                if legacy {
                    paint_view(
                        &painter,
                        &frame,
                        &frame.view,
                        content,
                        10.0,
                        20.0,
                        14.0,
                        true,
                        false,
                        -6.25,
                        false,
                    );
                } else {
                    paint_direct(
                        &painter, &frame, content, 10.0, 20.0, 14.0, true, false, &direct,
                    );
                }
            });
            output.textures_delta.clear();
            let (index, rect, clip) = output
                .shapes
                .iter()
                .enumerate()
                .find_map(|(i, s)| match &s.shape {
                    egui::Shape::Rect(r) if r.fill == rgb(0x5097ab) => {
                        Some((i, r.rect, s.clip_rect))
                    }
                    _ => None,
                })
                .expect("guide missing");
            assert_eq!(rect.width(), 0.5);
            assert_eq!(rect.top(), split.top() + 40.0 - 6.25);
            assert_eq!(
                clip.bottom(),
                split.bottom() - if legacy { 6.25 } else { 0.0 }
            );
            assert!(split.contains_rect(clip));
            assert!(output.shapes[..index].iter().any(|s| matches!(&s.shape,
                egui::Shape::Rect(r) if r.fill == rgb(0x101820))));
            assert!(!output.shapes[..index]
                .iter()
                .any(|s| matches!(&s.shape, egui::Shape::Text(_))));
        }
    }

    #[test]
    fn drag_tracks_original_split_including_edges_and_never_retargets_an_edit() {
        let frame = direct_frame(10);
        let m = Vim9RenderMetrics {
            origin_x: 0.0,
            origin_y: 0.0,
            cell_width: 8.0,
            line_height: 20.0,
        };
        let id = 1;
        let now = std::time::Instant::now();
        let mut drag = pointer::Drag::begin(&frame, id, -5.0);
        let view = Vim9Viewport::new(&frame, id, m, -5.0).unwrap();
        let x = view.clip().x + 10.0;
        let y = view.clip().y + 4.0;
        let from = view.anchor_at(x, y).unwrap().position;
        assert_eq!(drag.offset(&frame, id, m), Some(-5.0));
        let left = drag
            .target(&frame, &frame, m, -5.0, from, -30.0, y, false, now)
            .unwrap();
        assert_eq!(
            (left.window, left.line, left.byte_column),
            (id, from.line, 0)
        );
        let right = drag
            .target(&frame, &frame, m, -5.0, left, 900.0, y, false, now)
            .unwrap();
        assert_eq!(
            (right.window, right.line, right.byte_column),
            (id, from.line, 4)
        );
        let beyond = view.clip().y + view.clip().height + 10.0;
        let edge = drag
            .target(&frame, &frame, m, 0.0, right, x, beyond, false, now)
            .unwrap();
        assert_eq!(edge.line, from.line + view.clip().height as u64 / 20);
        assert!(drag.extending());
        assert!(drag
            .target(&frame, &frame, m, 0.0, edge, x, beyond, false, now)
            .is_none());
        let delayed = now + std::time::Duration::from_millis(100);
        assert!(drag
            .target(&frame, &frame, m, 0.0, edge, x, beyond, false, delayed)
            .is_none());
        assert!(
            drag.extending(),
            "wait for the new margin without a second drag"
        );
        assert_eq!(
            drag.target(&frame, &frame, m, 0.0, edge, x, beyond, true, delayed),
            Some(edge)
        );
        assert!(!drag.extending());
        let mut replacement: Vim9RenderFrame = (*frame).clone();
        replacement
            .windows
            .iter_mut()
            .find(|w| w.window == id)
            .unwrap()
            .changedtick += 1;
        assert!(drag
            .target(&frame, &replacement, m, 0.0, edge, x, y, false, now)
            .is_none());
    }

    #[test]
    fn keyboard_caret_and_ime_use_the_same_display_sample() {
        let mut source = direct_frame(10);
        Arc::make_mut(&mut source).mode = "n".into();
        let mut target = (*source).clone();
        target.revision += 1;
        target.cursor.column += 2;
        target.windows[0].cursor = target.cursor.clone();
        let target = Arc::new(target);
        let mut direct = DirectInput::default();
        let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(220.0, 120.0));
        let m = metrics(content, 10.0, 20.0);
        let start = std::time::Instant::now();
        direct.navigation.sample(&source, m, start, true);
        direct.navigation.sample(&target, m, start, true);
        let half = start + std::time::Duration::from_millis(30);
        assert!(direct.navigation.sample(&target, m, half, true));
        let ime = direct_cursor_rect(&target, content, 10., 20., &direct).unwrap();
        assert_eq!(ime.min, content.min + egui::vec2(27.5, 20.0));
        assert_eq!(ime, gui_rect(direct.navigation.caret(&target).unwrap()));
        direct.navigation.reset();
        let ime = direct_cursor_rect(&target, content, 10., 20., &direct).unwrap();
        assert_eq!(ime.min, content.min + egui::vec2(30.0, 20.0));
    }

    #[test]
    fn direct_projection_paints_margin_and_ime_at_the_same_fraction() {
        let frame = direct_frame(10);
        let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(220.0, 120.0));
        let geometry = metrics(content, 10.0, 20.0);
        let direct = direct_fixture(&frame, geometry, 0.3125);
        assert_eq!(direct.offset(&frame, 1, geometry), -6.25);
        assert_eq!(direct.offset(&frame, 2, geometry), 0.0);
        let ime = direct_cursor_rect(&frame, content, 10.0, 20.0, &direct).unwrap();
        assert_eq!(ime.min, content.min + egui::vec2(10.0, 13.75));
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            paint(
                &ui.ctx().layer_painter(egui::LayerId::background()),
                &frame,
                content,
                10.0,
                20.0,
                14.0,
                true,
                true,
                &ScrollPresentation::default(),
                0.0,
                Some(&direct),
            );
        });
        output.textures_delta.clear();
        let view = gui_rect(geometry.rect(&frame.windows[0].view).unwrap());
        assert!(
            output.shapes.iter().any(|clipped| matches!(&clipped.shape,
            egui::Shape::Rect(shape) if shape.fill == rgb(0x123456)
                && shape.rect.top() == view.bottom() - 6.25 && clipped.clip_rect == view)),
            "the sampled bottom edge must paint inside the owning split"
        );
        assert!(
            output.shapes.iter().any(|clipped| matches!(&clipped.shape,
            egui::Shape::Text(shape) if shape.fallback_color == rgb(0x19c3a7)
                && clipped.clip_rect.bottom() == view.bottom())),
            "fractional input must show real margin glyphs before a whole-line command"
        );
        assert!(
            output.shapes.iter().any(|clipped| matches!(&clipped.shape,
            egui::Shape::Rect(shape) if shape.fill == rgb(0xddeeff) && shape.rect.min == ime.min)),
            "the candidate anchor and painted caret must agree exactly"
        );
    }

    #[test]
    fn successive_pixel_events_move_native_text_caret_and_ime_without_line_steps() {
        let frame_at = |top| {
            let mut frame = direct_frame(top);
            let frame_mut = Arc::make_mut(&mut frame);
            frame_mut.mode = "n".into();
            frame_mut.cursor.row = (12 - top) as usize;
            frame_mut.cursor.line = 12;
            frame_mut.windows[0].cursor = frame_mut.cursor.clone();
            let run = frame_mut
                .runs
                .iter_mut()
                .find(|run| run.line == 12)
                .unwrap();
            run.style.foreground = Some(0x0abcde);
            frame
        };
        let frame = frame_at(10);
        let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(220.0, 120.0));
        let geometry = metrics(content, 10.0, 20.0);
        let mut direct = direct_fixture(&frame, geometry, 0.0);
        let sample = |frame: &Arc<Vim9RenderFrame>, direct: &DirectInput| {
            let ime = direct_cursor_rect(frame, content, 10.0, 20.0, direct).unwrap();
            let ctx = egui::Context::default();
            let mut output = ctx.run_ui(Default::default(), |ui| {
                paint(
                    &ui.ctx().layer_painter(egui::LayerId::background()),
                    frame,
                    content,
                    10.0,
                    20.0,
                    14.0,
                    true,
                    true,
                    &ScrollPresentation::default(),
                    0.0,
                    Some(direct),
                );
            });
            output.textures_delta.clear();
            let glyph_y = output
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(shape) if shape.fallback_color == rgb(0x0abcde) => {
                        Some(shape.pos.y)
                    }
                    _ => None,
                })
                .expect("the tracked source line must be painted");
            assert!(output.shapes.iter().any(|clipped| matches!(&clipped.shape,
                egui::Shape::Rect(shape) if shape.fill == rgb(0xddeeff).gamma_multiply(0.22) && shape.rect.min == ime.min)),
                "the painted caret and native IME anchor must share fractional pixels");
            (glyph_y, ime.top())
        };
        let start = sample(&frame, &direct);
        let mut pixels = 0.0;
        let mut submitted = false;
        for delta in [1.0, 0.25].into_iter().cycle().take(34) {
            let event = egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -delta),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
            };
            let lines = wheel_lines(&event, geometry.line_height, frame.rows).unwrap();
            direct.scrolls.get_mut(&1).unwrap().push(lines);
            pixels += delta;
            let position = sample(&frame, &direct);
            assert!(
                (position.0 - (start.0 - pixels)).abs() < 0.001,
                "glyphs quantized after {pixels}px"
            );
            assert!(
                (position.1 - (start.1 - pixels)).abs() < 0.001,
                "caret quantized after {pixels}px"
            );
            assert_eq!(direct.offset(&frame, 2, geometry), 0.0);
            if !submitted && direct.scrolls[&1].command().is_some() {
                direct.scrolls.get_mut(&1).unwrap().submitted(71);
                submitted = true;
            }
        }
        assert!(submitted);
        let before_ack = sample(&frame, &direct);
        let mut acknowledged = frame_at(11);
        Arc::make_mut(&mut acknowledged).windows[0].scroll_ack = 71;
        direct.reconcile_with(&acknowledged, geometry, |_| false);
        let after_ack = sample(&acknowledged, &direct);
        assert!((after_ack.0 - before_ack.0).abs() < 0.001);
        assert!((after_ack.1 - before_ack.1).abs() < 0.001);
        assert_eq!(direct.scrolls[&1].request_id(), None);
        assert!(
            !direct.animating(),
            "direct pixels inside coverage must not acquire a second momentum curve"
        );
    }

    #[test]
    fn saturated_pixel_ack_keeps_source_stationary_and_requests_frame_catchup() {
        let old = direct_frame(10);
        let geometry = Vim9RenderMetrics {
            origin_x: 0.0,
            origin_y: 0.0,
            cell_width: 8.0,
            line_height: 20.0,
        };
        let mut direct = direct_fixture(&old, geometry, 1.25);
        direct.scrolls.get_mut(&1).unwrap().submitted(72);
        direct.scrolls.get_mut(&1).unwrap().push(2.0);
        let before = direct.offset(&old, 1, geometry);
        assert_eq!(before, -40.0);
        let mut acknowledged = (*direct_frame(11)).clone();
        acknowledged.windows[0].scroll_ack = 72;
        direct.reconcile_with(&acknowledged, geometry, |_| false);
        let after = direct.offset(&acknowledged, 1, geometry);
        assert_eq!(
            after, -20.0,
            "ack must rebase only already displayed pixels"
        );
        assert_eq!(
            40.0 + before,
            20.0 + after,
            "the same source line must stay at the same screen y"
        );
        assert!(
            direct.animating(),
            "new margin coverage must wake the host frame loop for bounded catchup"
        );
    }

    #[test]
    fn pending_precision_ack_uses_frame_clock_and_stops_when_settled_or_cancelled() {
        let frame = direct_frame(10);
        let geometry = Vim9RenderMetrics {
            origin_x: 0.0,
            origin_y: 0.0,
            cell_width: 8.0,
            line_height: 20.0,
        };
        let mut direct = direct_fixture(&frame, geometry, 2.0);
        direct.scrolls.get_mut(&1).unwrap().submitted(74);
        assert!(
            !direct.animating(),
            "all available rows are already presented"
        );
        assert!(
            direct.needs_frame(),
            "pending ack must be sampled at display refresh, not a 16ms poll"
        );
        let mut acknowledged = (*direct_frame(12)).clone();
        acknowledged.windows[0].scroll_ack = 74;
        direct.reconcile_with(&acknowledged, geometry, |_| false);
        assert!(
            !direct.needs_frame(),
            "an idle fractional view must not run a high-frequency loop"
        );
        let mut cancelled = direct_fixture(&frame, geometry, 2.0);
        cancelled.scrolls.get_mut(&1).unwrap().submitted(75);
        assert!(cancelled.needs_frame());
        cancelled.cancel();
        assert!(!cancelled.needs_frame());
    }

    #[test]
    fn source_hit_keeps_the_presented_image_across_a_newer_acknowledgement() {
        let old = direct_frame(10);
        let content = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(220.0, 120.0));
        let geometry = metrics(content, 10.0, 20.0);
        let mut direct = direct_fixture(&old, geometry, 1.5);
        // The live scroll transaction can settle before egui paints again.
        direct.scrolls.clear();
        let newer = direct_frame(11);
        let anchor = direct
            .presented_anchor(&newer, geometry, egui::pos2(15.0, 15.0))
            .unwrap();
        assert_eq!((anchor.position.line, anchor.position.byte_column), (12, 1));
        assert_eq!(
            direct.wheel_window_at(&newer, geometry, egui::pos2(15.0, 15.0)),
            Some(1)
        );
        assert!(
            direct
                .presented_anchor(&newer, geometry, egui::pos2(105.0, 15.0))
                .is_none(),
            "split gutter is not text"
        );
        let mut changed = (*newer).clone();
        changed.windows[0].changedtick += 1;
        assert!(
            direct
                .wheel_window_at(&changed, geometry, egui::pos2(15.0, 15.0))
                .is_none(),
            "old-image wheel events cannot target an unseen buffer generation"
        );
        assert!(direct
            .presented_anchor(&changed, geometry, egui::pos2(15.0, 15.0))
            .is_none());
        assert!(direct.stale_presentation_at(&changed, geometry, egui::pos2(15.0, 15.0)));
        changed.windows[0].changedtick -= 1;
        changed.windows[0].native_pointer = false;
        assert!(
            !direct.stale_presentation_at(&changed, geometry, egui::pos2(15.0, 15.0)),
            "click mappings do not invalidate an unchanged scroll source"
        );
        assert_eq!(
            direct.wheel_window_at(&changed, geometry, egui::pos2(15.0, 15.0)),
            Some(1),
            "scroll capability is independent of source-pointer capability"
        );
        assert!(direct
            .presented_anchor(&changed, geometry, egui::pos2(15.0, 15.0))
            .is_none());
        changed.windows[0].native_scroll = false;
        assert!(direct
            .wheel_window_at(&changed, geometry, egui::pos2(15.0, 15.0))
            .is_none());
        assert!(direct
            .presented_anchor(
                &newer,
                Vim9RenderMetrics {
                    cell_width: 11.0,
                    ..geometry
                },
                egui::pos2(15.0, 15.0)
            )
            .is_none());
    }

    #[test]
    fn acknowledgement_between_input_and_paint_rebases_without_a_one_frame_jump() {
        let old = direct_frame(10);
        let geometry = Vim9RenderMetrics {
            origin_x: 0.0,
            origin_y: 0.0,
            cell_width: 8.0,
            line_height: 20.0,
        };
        let mut direct = direct_fixture(&old, geometry, 1.5);
        direct.scrolls.get_mut(&1).unwrap().submitted(7);
        let mut acknowledged = (*direct_frame(11)).clone();
        acknowledged.windows[0].scroll_ack = 7;
        direct.reconcile_with(&acknowledged, geometry, |_| true);
        assert_eq!(
            direct.offset(&acknowledged, 1, geometry),
            -10.0,
            "the renderer must apply the remaining half line in the first acknowledged frame"
        );
        assert_eq!(direct.scrolls[&1].request_id(), None);
        assert_eq!(
            direct
                .presented_anchor(&acknowledged, geometry, egui::pos2(9.0, 15.0))
                .unwrap()
                .position
                .line,
            12,
            "input still addresses the old submitted image until it is replaced"
        );
    }

    #[test]
    fn cancelled_native_drag_owns_its_release_without_replaying_a_target() {
        let mut direct = DirectInput {
            pointer: Some(NativePointer {
                drag: pointer::Drag::default(),
                gesture: 1,
                request: 7,
                target: Vim9BufferPosition {
                    window: 1,
                    buffer: 1,
                    changedtick: 3,
                    line: 10,
                    byte_column: 1,
                },
                metrics: Vim9RenderMetrics {
                    origin_x: 0.0,
                    origin_y: 0.0,
                    cell_width: 8.0,
                    line_height: 20.0,
                },
                cancelled: false,
                queued: None,
                released: false,
            }),
            ..Default::default()
        };
        direct.cancel();
        assert!(direct.finish_cancelled_pointer(true));
        assert!(direct.pointer.as_ref().unwrap().cancelled);
        assert!(direct.finish_cancelled_pointer(false));
        assert!(!direct.pointer_captured());
    }

    #[test]
    fn settling_an_unsupported_fractional_press_owns_its_physical_tail() {
        let frame = direct_frame(10);
        let geometry = Vim9RenderMetrics {
            origin_x: 0.0,
            origin_y: 0.0,
            cell_width: 8.0,
            line_height: 20.0,
        };
        let mut direct = direct_fixture(&frame, geometry, 0.3125);
        assert!(direct.presented_fraction_at(egui::pos2(9.0, 15.0)));
        assert!(!direct.presented_fraction_at(egui::pos2(105.0, 15.0)));
        direct.discard_press();
        assert!(direct.discarding_pointer());
        assert!(direct.finish_cancelled_pointer(true));
        assert!(direct.finish_cancelled_pointer(false));
        assert!(!direct.pointer_captured());
        assert!(direct.scrolls.is_empty());
        assert!(direct.presentation_retired);
        assert!(direct.presented_fraction_at(egui::pos2(9.0, 15.0)));
        direct.remember_presentation(frame, geometry, &egui::Context::default());
        assert!(!direct.presented_fraction_at(egui::pos2(9.0, 15.0)));
        assert!(!direct.presentation_retired);
    }

    #[test]
    fn replacing_a_fractional_editor_drops_new_press_ownership_but_keeps_captured_release() {
        let frame = direct_frame(10);
        let content = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(220.0, 120.0));
        let geometry = metrics(content, 10.0, 20.0);
        let point = egui::pos2(15.0, 15.0);
        let ctx = egui::Context::default();
        let draw = |input: &mut DirectInput| {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                paint(
                    &ui.ctx().layer_painter(egui::LayerId::background()),
                    &frame,
                    content,
                    10.0,
                    20.0,
                    14.0,
                    true,
                    true,
                    &ScrollPresentation::default(),
                    0.0,
                    Some(input),
                );
                input.remember_presentation(Arc::clone(&frame), geometry, ui.ctx());
            });
            output.textures_delta.clear();
        };
        let mut previous = direct_fixture(&frame, geometry, 0.3125);
        let mut replacement = DirectInput::default();
        draw(&mut previous);
        previous.cancel();
        previous.retire_unpainted(&ctx);
        assert!(
            previous.presented_fraction_at(point),
            "switching owners cannot forget the old image before replacement paint"
        );
        draw(&mut replacement);
        previous.retire_unpainted(&ctx);
        replacement.retire_unpainted(&ctx);
        assert!(previous.presented.is_none());
        assert!(!previous.presented_fraction_at(point));
        assert!(!replacement.presented_fraction_at(point));
        assert!(
            !previous.finish_cancelled_pointer(true),
            "a hidden fractional editor must not swallow the new editor's ordinary press"
        );

        // A removed pane has the same expiration rule, but a press it already
        // captured must still consume its eventual physical release.
        let mut captured = direct_fixture(&frame, geometry, 0.3125);
        draw(&mut captured);
        captured.discard_press();
        draw(&mut replacement);
        captured.retire_unpainted(&ctx);
        assert!(captured.presented.is_none());
        assert!(captured.finish_cancelled_pointer(true));
        assert!(captured.finish_cancelled_pointer(false));
        assert!(!captured.pointer_captured());
    }

    #[test]
    fn disabling_notch_easing_retires_old_motion_and_keeps_precision_pixels() {
        let frame = direct_frame(10);
        let geometry = Vim9RenderMetrics {
            origin_x: 0.0,
            origin_y: 0.0,
            cell_width: 8.0,
            line_height: 20.0,
        };
        let mut direct = direct_fixture(&frame, geometry, 0.5);
        direct.set_smooth(false);
        assert_eq!(direct.offset(&frame, 1, geometry), 0.0);
        assert!(direct.presentation_retired);
        assert!(direct.presented.is_some());
        assert!(direct.scrolls.is_empty());
        let mut scroll = Vim9PixelScroll::new(&frame.windows[0], geometry).unwrap();
        scroll.push(0.3125);
        direct.scrolls.insert(1, scroll);
        assert_eq!(
            direct.offset(&frame, 1, geometry),
            -6.25,
            "the animation preference must not quantize precision device pixels"
        );
    }

    fn scroll_frame(revision: u64, top: u64) -> Arc<Vim9RenderFrame> {
        Arc::new(
            serde_json::from_value(serde_json::json!({
                "revision": revision, "supported": true, "rows": 10, "columns": 40,
                "window": 1, "buffer": 1, "mode": "n",
                "view": {"row": 0, "column": 0, "rows": 9, "columns": 19},
                "windows": [
                    {"window": 1, "buffer": 1, "topline": top,
                     "view": {"row": 0, "column": 0, "rows": 9, "columns": 19}},
                    {"window": 2, "buffer": 2, "topline": 1,
                     "view": {"row": 0, "column": 20, "rows": 9, "columns": 20}}
                ],
                "runs": [{"window": 1, "row": 0, "column": 0, "text": "text", "cells": 4}]
            }))
            .unwrap(),
        )
    }

    #[test]
    fn transitions_across_a_closed_fold_move_display_rows() {
        let identity = Some(uuid::Uuid::new_v4());
        let folded = |revision, top, lines: Vec<u64>, ends: Vec<u64>| {
            let mut frame = (*scroll_frame(revision, top)).clone();
            frame.windows[0].botline = lines.last().copied().unwrap_or(top);
            frame.windows[0].display_lines = lines;
            frame.windows[0].fold_ends = ends;
            Arc::new(frame)
        };
        let mut scroll = ScrollPresentation::default();
        // Rows 1, a closed fold 2..=40, then 41.. : two rows move topline to 41.
        let rows = vec![1, 2, 41, 42, 43, 44, 45, 46, 47];
        let ends = vec![0, 40, 0, 0, 0, 0, 0, 0, 0];
        scroll.update(
            identity,
            Some(&folded(1, 1, rows, ends)),
            20.0,
            1.0,
            true,
            false,
        );
        scroll.update(identity, Some(&scroll_frame(2, 41)), 20.0, 1.0, true, false);
        assert_eq!(
            scroll.offset(1, 1.0),
            40.0,
            "two display rows, not forty source lines"
        );
        assert_eq!(scroll.windows[&1].sources.back().unwrap().1, 1);
        assert_eq!(scroll.windows[&1].position, 3);
        // A jump that neither sample covers snaps instead of animating a guess.
        let far = folded(3, 300, vec![300, 301], vec![0, 0]);
        scroll.update(identity, Some(&far), 20.0, 1.01, true, false);
        assert_eq!(scroll.offset(1, 1.01), 0.0);
    }

    #[test]
    fn render_only_windows_skip_legacy_animation_without_disabling_other_splits() {
        let frame = |revision, top, modern| {
            let mut frame = (*scroll_frame(revision, top)).clone();
            frame.windows[1].topline = top;
            if modern {
                frame.windows[0].line_count = 100;
                frame.windows[0].line_lengths = vec![0; frame.windows[0].view.rows];
            }
            Arc::new(frame)
        };
        let identity = Some(uuid::Uuid::new_v4());
        let mut scroll = ScrollPresentation::default();
        scroll.update(identity, Some(&frame(1, 1, false)), 20.0, 1.0, true, false);
        scroll.update(identity, Some(&frame(2, 3, false)), 20.0, 1.02, true, false);
        assert!(
            scroll.offset(1, 1.02) > 0.0,
            "protocol 1/2 retains legacy presentation"
        );
        assert!(scroll.offset(2, 1.02) > 0.0);
        scroll.update(identity, Some(&frame(3, 4, true)), 20.0, 1.03, true, false);
        assert_eq!(
            scroll.offset(1, 1.03),
            0.0,
            "render-only input must match the stationary PTY"
        );
        assert!(
            scroll.offset(2, 1.03) > 0.0,
            "a peer split keeps its legacy animation"
        );
    }

    #[test]
    fn same_cell_pointer_input_restarts_native_cursor_wait() {
        let mut frame = (*direct_frame(10)).clone();
        frame.cursor.appearance = Some(jterm_core::vim9::Vim9CursorAppearance {
            blinkwait: 100,
            blinkoff: 50,
            blinkon: 50,
            ..Default::default()
        });
        let frame = Arc::new(frame);
        let identity = Some(uuid::Uuid::new_v4());
        let mut presentation = ScrollPresentation::default();
        presentation.update(identity, Some(&frame), 20.0, 1.0, true, false);
        let now = std::time::Instant::now();
        assert!(
            presentation
                .cursor_blink
                .borrow_mut()
                .sample(&frame, true, now)
                .0
        );
        let off = now + std::time::Duration::from_millis(101);
        assert!(
            !presentation
                .cursor_blink
                .borrow_mut()
                .sample(&frame, true, off)
                .0
        );
        presentation.update(identity, Some(&frame), 20.0, 1.1, true, true);
        let (visible, wait) = presentation
            .cursor_blink
            .borrow_mut()
            .sample(&frame, true, off);
        assert!(visible);
        assert_eq!(wait, Some(std::time::Duration::from_millis(100)));
    }

    #[test]
    fn acknowledged_scroll_eases_only_owning_split_and_resets_on_direct_input() {
        let identity = Some(uuid::Uuid::new_v4());
        let mut presentation = ScrollPresentation::default();
        presentation.update(identity, Some(&scroll_frame(1, 1)), 20.0, 1.0, true, false);
        assert!(!presentation.active(1.0));
        presentation.update(identity, Some(&scroll_frame(2, 4)), 20.0, 1.02, true, false);
        assert_eq!(presentation.offset(1, 1.02), 60.0);
        assert_eq!(presentation.offset(2, 1.02), 0.0);
        assert!(
            presentation.windows.contains_key(&1),
            "old edge rows remain until settling"
        );
        assert!(presentation.offset(1, 1.06) > 0.0);
        assert!(presentation.offset(1, 1.06) < 60.0);
        assert_eq!(presentation.offset(1, 1.13), 0.0);

        presentation.update(identity, Some(&scroll_frame(3, 7)), 20.0, 1.14, true, false);
        assert!(presentation.active(1.14));
        presentation.update(identity, Some(&scroll_frame(3, 7)), 20.0, 1.15, true, true);
        assert!(
            !presentation.active(1.15),
            "clicks and keys use settled Vim cells"
        );
        presentation.update(identity, Some(&scroll_frame(4, 8)), 20.0, 1.16, true, false);
        assert!(
            !presentation.active(1.16),
            "delayed keyboard acknowledgement must not reanimate"
        );
    }

    #[test]
    fn scroll_never_crosses_editor_identity_resize_fallback_or_disabled_motion() {
        for action in 0..5 {
            let identity = Some(uuid::Uuid::new_v4());
            let mut presentation = ScrollPresentation::default();
            let next = scroll_frame(2, 4);
            presentation.update(identity, Some(&scroll_frame(1, 1)), 20.0, 1.0, true, false);
            presentation.update(identity, Some(&next), 20.0, 1.01, true, false);
            assert!(presentation.active(1.01));
            match action {
                0 => presentation.update(
                    Some(uuid::Uuid::new_v4()),
                    Some(&next),
                    20.0,
                    1.02,
                    true,
                    false,
                ),
                1 => presentation.update(identity, Some(&next), 21.0, 1.02, true, false),
                2 => presentation.update(identity, None, 20.0, 1.02, true, false),
                3 => presentation.update(identity, Some(&next), 20.0, 1.02, false, false),
                _ => {
                    let mut edited = (*next).clone();
                    edited.revision = 3;
                    edited.windows[0].changedtick += 1;
                    presentation.update(identity, Some(&Arc::new(edited)), 20.0, 1.02, true, false);
                }
            }
            assert!(!presentation.active(1.02), "reset case {action}");
        }
    }

    #[test]
    fn staggered_split_scrolls_keep_their_own_recent_edge_rows() {
        let identity = Some(uuid::Uuid::new_v4());
        let frame = |revision, left, right| {
            let mut frame = (*scroll_frame(revision, left)).clone();
            frame.windows[1].topline = right;
            Arc::new(frame)
        };
        let mut presentation = ScrollPresentation::default();
        presentation.update(identity, Some(&frame(1, 1, 1)), 20.0, 1.0, true, false);
        presentation.update(identity, Some(&frame(2, 1, 2)), 20.0, 1.01, true, false);
        presentation.update(identity, Some(&frame(3, 2, 2)), 20.0, 1.08, true, false);
        // The right animation finishes while the left is still settling.
        // Restarting the right split must retain its current top line, not
        // the global frame from before its already completed first scroll.
        presentation.update(identity, Some(&frame(4, 2, 3)), 20.0, 1.12, true, false);
        assert_eq!(presentation.windows[&2].sources.front().unwrap().1, 2);
        assert!(presentation.offset(1, 1.12) > 0.0);
        assert_eq!(presentation.offset(2, 1.12), 20.0);
    }

    #[test]
    fn sustained_scroll_rebases_edge_without_a_periodic_viewport_snap() {
        let identity = Some(uuid::Uuid::new_v4());
        let mut presentation = ScrollPresentation::default();
        presentation.update(identity, Some(&scroll_frame(1, 1)), 20.0, 1.0, true, false);
        for step in 1..=30 {
            let now = 1.0 + step as f64 * 0.016;
            let before = presentation.offset(1, now);
            let frame = scroll_frame(step + 1, step * 3 + 1);
            presentation.update(identity, Some(&frame), 20.0, now, true, false);
            assert!(presentation.active(now), "gesture reset at step {step}");
            let after = presentation.offset(1, now);
            assert!(
                (after - before - 60.0).abs() < 0.001,
                "step {step}: {before} -> {after}"
            );
            assert!(after < 180.0, "visible displacement fits the viewport");
            assert!(presentation.windows[&1].sources.len() <= 33);
        }
        assert!(
            presentation.windows[&1].sources.front().unwrap().1 > 1,
            "outgoing source follows a long gesture instead of keeping its first frame"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn wayland_finger_release_is_required_for_kinetic_frames() {
        use egui::TouchPhase::{Cancel, End, Move, Start};
        let event = |phase, y| egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, y),
            modifiers: egui::Modifiers::NONE,
            phase,
        };
        let frame = direct_frame(10);
        let geometry = metrics(
            Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(220., 120.)),
            8.5,
            20.25,
        );
        let batch = |events: &[egui::Event]| {
            WheelBatch::from_events(events, geometry.line_height, frame.rows)
        };
        assert!(batch(&[event(Move, 0.0)]).is_none());
        assert!(batch(&[event(Cancel, 0.0)]).is_none());
        for smooth in [true, false] {
            let mut scroll = Vim9PixelScroll::new(&frame.windows[0], geometry).unwrap();
            let start = std::time::Instant::now();
            let at = |ms| start + std::time::Duration::from_millis(ms);
            for (time, phase) in [(0, Start), (10, Move), (20, Move)] {
                batch(&[event(phase, -3.0)])
                    .unwrap()
                    .apply(&mut scroll, smooth, false, at(time));
                assert!(!scroll.is_animating());
            }
            assert_eq!(scroll.offset(&frame, geometry), -9.0);
            batch(&[event(Move, -3.0), event(End, 0.0)]).unwrap().apply(
                &mut scroll,
                smooth,
                false,
                at(30),
            );
            assert_eq!(scroll.is_animating(), smooth);
            let mut direct = DirectInput::default();
            direct
                .scrolls
                .insert(frame.windows[0].window, scroll.clone());
            let horizontal = egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(3.0, -0.5),
                modifiers: egui::Modifiers::NONE,
                phase: Start,
            };
            assert!(batch(std::slice::from_ref(&horizontal)).is_none());
            direct.observe_touchpad(&[horizontal]);
            assert!(!direct.animating());
            assert_eq!(
                direct.offset(&frame, frame.windows[0].window, geometry),
                -12.0
            );
            batch(&[event(Start, 1.0)])
                .unwrap()
                .apply(&mut scroll, smooth, false, at(31));
            assert!(!scroll.is_animating());
            assert!((scroll.offset(&frame, geometry) + 11.0).abs() < 0.001);
        }
    }

    #[test]
    fn preedit_stays_inside_the_active_fractional_split() {
        let frame = direct_frame(10);
        let content = Rect::from_min_size(egui::pos2(2.25, 7.5), egui::vec2(320., 180.));
        let geometry = metrics(content, 8.25, 20.5);
        let clip = preedit_clip(&frame, content, 8.25, 20.5).unwrap();
        assert_eq!(
            clip,
            gui_rect(geometry.rect(&frame.windows[0].view).unwrap())
        );
        assert!(clip.right() < content.right());
        assert!(clip.bottom() < content.bottom());
    }

    #[test]
    fn precision_wheel_preserves_sub_line_motion_and_shortcuts() {
        let event = |unit, dy, modifiers| egui::Event::MouseWheel {
            unit,
            delta: egui::vec2(0.0, dy),
            modifiers,
            phase: egui::TouchPhase::Move,
        };
        let pixel = event(egui::MouseWheelUnit::Point, -8.0, egui::Modifiers::NONE);
        let mut accumulator = jterm_core::vim9::Vim9ScrollAccumulator::default();
        assert_eq!(
            accumulator.add(1, wheel_lines(&pixel, 20.0, 30).unwrap()),
            0
        );
        assert_eq!(
            accumulator.add(1, wheel_lines(&pixel, 20.0, 30).unwrap()),
            0
        );
        assert_eq!(
            accumulator.add(1, wheel_lines(&pixel, 20.0, 30).unwrap()),
            1
        );
        assert_eq!(
            wheel_lines(
                &event(egui::MouseWheelUnit::Line, -1.0, egui::Modifiers::NONE),
                20.0,
                30
            ),
            Some(3.0)
        );
        assert_eq!(
            wheel_lines(
                &event(egui::MouseWheelUnit::Page, 1.0, egui::Modifiers::NONE),
                20.0,
                30
            ),
            Some(-30.0)
        );
        assert!(wheel_lines(
            &event(egui::MouseWheelUnit::Line, -1.0, egui::Modifiers::CTRL),
            20.0,
            30
        )
        .is_none());
        assert!(wheel_lines(&pixel, f32::NAN, 30).is_none());
        assert!(!wheel_is_discrete(&pixel));
        let fractional_line = event(egui::MouseWheelUnit::Line, -0.125, egui::Modifiers::NONE);
        assert_eq!(wheel_lines(&fractional_line, 20.0, 30), Some(0.375));
        assert!(
            !wheel_is_discrete(&fractional_line),
            "X11 touchpad distances must not be eased as wheel notches"
        );
        assert!(wheel_is_discrete(&event(
            egui::MouseWheelUnit::Line,
            -1.0,
            egui::Modifiers::NONE
        )));
        assert!(wheel_is_discrete(&event(
            egui::MouseWheelUnit::Page,
            -1.0,
            egui::Modifiers::NONE
        )));
    }

    #[test]
    fn animated_paint_keeps_edge_background_clipped_and_ime_follows_caret() {
        let identity = Some(uuid::Uuid::new_v4());
        let previous = scroll_frame(1, 1);
        let mut current = (*scroll_frame(2, 4)).clone();
        current.cursor = jterm_core::vim9::Vim9RenderCursor {
            row: 1,
            column: 1,
            width: 1,
            visible: true,
            ..Default::default()
        };
        let current = Arc::new(current);
        let mut presentation = ScrollPresentation::default();
        presentation.update(identity, Some(&previous), 20.0, 1.0, true, false);
        presentation.update(identity, Some(&current), 20.0, 1.01, true, false);
        let now = 1.06;
        let offset = presentation.offset(1, now);
        let content = Rect::from_min_size(egui::pos2(10.0, 15.0), egui::vec2(400.0, 200.0));
        let caret = cursor_rect(&current, content, 10.0, 20.0, offset).unwrap();
        assert_eq!(caret.top(), content.top() + 20.0 + offset);
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            paint(
                ui.painter(),
                &current,
                content,
                10.0,
                20.0,
                14.0,
                true,
                true,
                &presentation,
                now,
                None,
            );
        });
        output.textures_delta.clear();
        let left = Rect::from_min_size(content.min, egui::vec2(190.0, 180.0));
        assert!(
            output
                .shapes
                .iter()
                .filter(|shape| shape.clip_rect == left)
                .count()
                >= 4
        );
        assert!(output.shapes.iter().any(|clipped| matches!(&clipped.shape,
            egui::Shape::Rect(shape) if shape.rect.top() < left.top() && clipped.clip_rect == left)),
            "retained old rows fill the exposed top edge");
    }

    #[test]
    fn undercurl_phase_is_continuous_at_high_dpi_style_boundaries() {
        let left = Rect::from_min_max(egui::pos2(10.0, 0.0), egui::pos2(23.25, 20.0));
        let right = Rect::from_min_max(egui::pos2(23.25, 0.0), egui::pos2(50.0, 20.0));
        let a = undercurl_points(left, 18.0, 1.0, 0.5);
        let b = undercurl_points(right, 18.0, 1.0, 0.5);
        assert_eq!(a.last(), b.first());
        assert!(a.windows(2).all(|pair| (pair[1].y - pair[0].y).abs() < 0.5));
        assert!(a.iter().all(|point| point.y >= 16.5 && point.y <= 18.0));
    }

    #[test]
    fn gui_rgb_is_exact_and_reverse_swaps_resolved_colors() {
        let normal = Vim9RenderStyle {
            foreground: Some(0x142536),
            background: Some(0x102030),
            special: Some(0x8a9bac),
            ..Default::default()
        };
        let mut style = Vim9RenderStyle {
            foreground: Some(0x19c3a7),
            special: Some(0xe83967),
            ..Default::default()
        };
        assert_eq!(
            colors(&style, &normal),
            (rgb(0x19c3a7), rgb(0x102030), rgb(0xe83967))
        );
        style.reverse = true;
        assert_eq!(
            colors(&style, &normal),
            (rgb(0x102030), rgb(0x19c3a7), rgb(0xe83967))
        );
        style.special = None;
        assert_eq!(
            colors(&style, &normal),
            (rgb(0x102030), rgb(0x19c3a7), rgb(0x8a9bac)),
            "unset underline/undercurl color inherits GUI Normal's special color"
        );
        assert_eq!(
            colors(
                &style,
                &Vim9RenderStyle {
                    special: None,
                    ..normal
                }
            )
            .2,
            rgb(0x102030),
            "without a special color, decoration follows the resolved foreground"
        );
    }

    #[test]
    fn legacy_and_direct_replace_modes_paint_the_same_underline_caret() {
        let mut frame = direct_frame(10);
        Arc::make_mut(&mut frame).mode = "R".into();
        let content = Rect::from_min_size(egui::pos2(7.25, 12.5), egui::vec2(220.0, 120.0));
        let cursor = cursor_rect(&frame, content, 10.0, 20.0, 0.0).unwrap();
        let expected =
            Rect::from_min_max(egui::pos2(cursor.left(), cursor.bottom() - 4.0), cursor.max);
        let direct = DirectInput::default();
        for direct_path in [false, true] {
            let ctx = egui::Context::default();
            let mut output = ctx.run_ui(Default::default(), |ui| {
                paint(
                    ui.painter(),
                    &frame,
                    content,
                    10.0,
                    20.0,
                    14.0,
                    true,
                    true,
                    &ScrollPresentation::default(),
                    0.0,
                    direct_path.then_some(&direct),
                );
            });
            output.textures_delta.clear();
            let carets: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Rect(shape) if shape.fill == rgb(0xddeeff) => Some(shape.rect),
                    _ => None,
                })
                .collect();
            assert_eq!(carets, vec![expected], "direct path: {direct_path}");
        }
    }

    #[test]
    fn buffer_ownership_excludes_gutters_and_command_line() {
        let frame: Vim9RenderFrame = serde_json::from_value(serde_json::json!({
            "supported": true, "rows": 25, "columns": 80,
            "view": {"row": 1, "column": 4, "rows": 22, "columns": 76}
        }))
        .unwrap();
        assert!(usable(&frame, 25, 80));
        assert!(!usable(&frame, 24, 80));
        assert!(covers(&frame, 1, 4));
        assert!(covers(&frame, 22, 79));
        assert!(!covers(&frame, 1, 3));
        assert!(!covers(&frame, 23, 4));
    }

    #[test]
    fn mixed_splits_paint_all_buffers_without_covering_separator_or_status_cells() {
        let frame: Vim9RenderFrame = serde_json::from_value(serde_json::json!({
            "supported": true, "rows": 10, "columns": 40,
            "default_style": {"foreground": 0xabcdef, "background": 0x102030},
            "view": {"row": 0, "column": 0, "rows": 5, "columns": 20},
            "windows": [
                {"window": 1, "view": {"row": 0, "column": 0, "rows": 5, "columns": 20}},
                {"window": 2, "view": {"row": 0, "column": 21, "rows": 5, "columns": 19}},
                {"window": 3, "view": {"row": 6, "column": 0, "rows": 3, "columns": 40}}
            ],
            "runs": [
                {"row": 1, "column": 1, "text": "first", "cells": 5},
                {"row": 1, "column": 22, "text": "second", "cells": 6},
                {"row": 7, "column": 1, "text": "third", "cells": 5}
            ]
        }))
        .unwrap();
        assert!(usable(&frame, 10, 40));
        assert!(covers(&frame, 1, 22), "inactive right split is native");
        assert!(covers(&frame, 7, 1), "bottom split is native");
        assert!(!covers(&frame, 1, 20), "vertical separator stays in Vim");
        assert!(!covers(&frame, 5, 1), "split status row stays in Vim");
        assert!(!covers(&frame, 9, 1), "command row stays in Vim");

        // Check the actual egui paint list, not merely the geometry helper.
        // Fractional metrics model a font size / HiDPI rounding boundary.
        let content = Rect::from_min_size(egui::pos2(13.25, 7.75), egui::vec2(400.0, 200.0));
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let painter = ui.ctx().layer_painter(egui::LayerId::background());
            paint(
                &painter,
                &frame,
                content,
                8.25,
                17.5,
                14.0,
                true,
                true,
                &ScrollPresentation::default(),
                0.0,
                None,
            );
        });
        output.textures_delta.clear();
        let expected: Vec<_> = frame
            .paint_views()
            .map(|v| {
                Rect::from_min_size(
                    content.min + egui::vec2(v.column as f32 * 8.25, v.row as f32 * 17.5),
                    egui::vec2(v.columns as f32 * 8.25, v.rows as f32 * 17.5),
                )
            })
            .collect();
        for view in expected {
            assert!(
                output.shapes.iter().any(|clipped| {
                    matches!(&clipped.shape, egui::Shape::Rect(shape)
                    if shape.rect == view && shape.fill == rgb(0x102030))
                }),
                "missing native background for {view:?}"
            );
        }
    }

    #[test]
    fn native_caret_and_ime_rect_share_fractional_split_geometry() {
        let frame: Vim9RenderFrame = serde_json::from_value(serde_json::json!({
            "supported": true, "rows": 8, "columns": 40, "mode": "i",
            "default_style": {"foreground": 0xa1b2c3},
            "view": {"row": 1, "column": 21, "rows": 5, "columns": 19},
            "windows": [
                {"window": 1, "view": {"row": 0, "column": 0, "rows": 6, "columns": 20}},
                {"window": 2, "view": {"row": 1, "column": 21, "rows": 5, "columns": 19}}
            ],
            "cursor": {"row": 2, "column": 25, "width": 2, "visible": true}
        }))
        .unwrap();
        let content = Rect::from_min_size(egui::pos2(11.5, 23.25), egui::vec2(400.0, 200.0));
        let ime = cursor_rect(&frame, content, 8.25, 17.5, 0.0).unwrap();
        assert_eq!(ime.min, content.min + egui::vec2(25.0 * 8.25, 2.0 * 17.5));
        assert_eq!(ime.size(), egui::vec2(16.5, 17.5));
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            paint(
                ui.painter(),
                &frame,
                content,
                8.25,
                17.5,
                14.0,
                true,
                true,
                &ScrollPresentation::default(),
                0.0,
                None,
            );
        });
        output.textures_delta.clear();
        assert!(
            output.shapes.iter().any(|clipped| {
                matches!(&clipped.shape, egui::Shape::Rect(shape)
                if shape.rect.min == ime.min
                    && shape.rect.size() == egui::vec2(2.0, ime.height())
                    && shape.fill == rgb(0xa1b2c3))
            }),
            "the native caret must use the same origin as the IME candidate anchor"
        );
        assert!(cursor_rect(&frame, content, f32::NAN, 17.5, 0.0).is_none());
        assert!(cursor_rect(&frame, content, 8.25, 0.0, 0.0).is_none());
    }
}
