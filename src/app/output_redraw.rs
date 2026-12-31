//! On NVIDIA Vulkan under Xwayland, consecutive presents can become
//! visible in reverse order. A last PTY update may then stay hidden until
//! the next input. Keep the immediate draw and allow one later redraw if
//! two frames landed close together and no later frame superseded them.
//! Software GL only shares the immediate echo probe, never the repair timer.
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct OutputRedraw {
    previous: Option<Instant>,
    pending: Option<Instant>,
    waiting_for_output: bool,
    software_gl: bool,
}

/// The active pump must have finished its previous allowance. A new
/// foreground publication is worth checking even if another tab is busy.
/// Retain the X11 speculative probe only on an otherwise quiet pass.
pub(crate) fn can_collect_echo(
    foreground_backlogged: bool,
    background_backlogged: bool,
    processed_bytes: usize,
    foreground_pending: bool,
) -> bool {
    !foreground_backlogged
        && (foreground_pending || (processed_bytes == 0 && !background_backlogged))
}

/// A burst can arrive as one batch. Require every press to have text and
/// allow only its own optional release. Never swallow a mixed widget event.
fn plain_strokes(mut events: &[eframe::egui::Event]) -> bool {
    use eframe::egui::Event;
    if events.is_empty() {
        return false;
    }
    while !events.is_empty() {
        let [Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        }, Event::Text(text), tail @ ..] = events
        else {
            return false;
        };
        if !modifiers.is_none() || text.is_empty() {
            return false;
        }
        events = match tail {
            [Event::Key {
                key: up,
                pressed: false,
                modifiers,
                ..
            }, rest @ ..]
                if key == up && modifiers.is_none() =>
            {
                rest
            }
            _ => tail,
        };
    }
    true
}

pub(crate) fn plain_input(ctx: &eframe::egui::Context) -> bool {
    !ctx.text_edit_focused()
        && ctx.input(|input| {
            input.focused
                && !input.pointer.any_down()
                && input.raw.dropped_files.is_empty()
                && input.raw.hovered_files.is_empty()
                && plain_strokes(&input.raw.events)
        })
}

/// Only skip the layout of a pass egui has agreed to discard. A plain
/// keystroke has already reached the PTY. Other input (including focus,
/// drag-and-drop, IME and pointer transitions) still needs the widgets.
pub(crate) fn discard_before_layout(ctx: &eframe::egui::Context) -> bool {
    if ctx.current_pass_index() != 0 || ctx.will_discard() || !plain_input(ctx) {
        return false;
    }
    // The terminal itself normally holds egui focus. egui clears focus at
    // end_pass for any id not registered during that pass, even on discard.
    let focus = match ctx.memory(|memory| memory.focused()) {
        Some(id) => match ctx.read_response(id) {
            Some(response) => Some(response),
            None => return false,
        },
        None => None,
    };
    request_echo_pass(ctx, true, None, false);
    if !ctx.will_discard() {
        return false;
    }
    if let Some(response) = focus {
        ctx.check_for_id_clash(response.id, response.rect, "terminal awaiting echo");
    }
    true
}

/// If a key has been delivered but the terminal hasn't been updated yet,
/// egui can do one more pass without presenting the pre-echo image. Native
/// input is taken only on the first pass. Do not block or read the PTY here.
///
/// Elsewhere, only run again for a known pending reply. On the affected X11
/// surface, allow one speculative pass per output change: a silent program
/// cannot keep triggering it on subsequent keys.
pub(crate) fn request_echo_pass(
    ctx: &eframe::egui::Context,
    pending_data: bool,
    redraw: Option<&mut OutputRedraw>,
    cli_input: bool,
) {
    if ctx.current_pass_index() != 0 || ctx.will_discard() {
        return;
    }
    // On software GL a stale present can hold up the real echo for a
    // full frame. Give a quiet CLI text pass one last nonblocking poll.
    // Keep NVIDIA's existing probe independent of the software path.
    let probe = redraw.is_some_and(|state| {
        (!state.software_gl || (cli_input && plain_input(ctx)))
            && !std::mem::replace(&mut state.waiting_for_output, true)
    });
    if pending_data || probe {
        ctx.request_discard("Collect an immediate terminal reply before presenting");
    }
}

impl OutputRedraw {
    pub(crate) fn for_x11(
        backend: wgpu::Backend,
        vendor: u32,
        device: wgpu::DeviceType,
    ) -> Option<Self> {
        const NVIDIA: u32 = 0x10de;
        let software_gl = backend == wgpu::Backend::Gl && device == wgpu::DeviceType::Cpu;
        (software_gl || (backend == wgpu::Backend::Vulkan && vendor == NVIDIA)).then_some(Self {
            software_gl,
            ..Self::default()
        })
    }

    /// The delay is a request for an extra frame, never a wait in the
    /// input or output path. New output replaces the pending request.
    pub(crate) fn after_frame(&mut self, now: Instant, output_changed: bool) -> Option<Duration> {
        const OVERLAP: Duration = Duration::from_millis(16);
        const QUIET: Duration = Duration::from_millis(80);

        if self.software_gl {
            // A submitted frame on this adapter needs no Xwayland repair.
            if output_changed {
                self.waiting_for_output = false;
            }
            return None;
        }
        let previous = self.previous.replace(now);
        if output_changed {
            self.waiting_for_output = false;
            let close = previous.is_some_and(|last| now.saturating_duration_since(last) < OVERLAP);
            self.pending = close.then_some(now);
        }
        let elapsed = now.saturating_duration_since(self.pending?);
        if elapsed >= OVERLAP {
            // This frame itself already carries the latest output.
            self.pending = None;
            return None;
        }
        Some(QUIET - elapsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Count passes and delivered text using the same egui loop as the
    /// application. A second pass must never replay the original key.
    fn key_passes(mut state: Option<&mut OutputRedraw>, ready: bool) -> usize {
        use eframe::egui::{Context, Event, RawInput};
        let ctx = Context::default();
        ctx.options_mut(|options| options.max_passes = 4.try_into().unwrap());
        let raw = RawInput {
            events: vec![Event::Text("x".into())],
            ..Default::default()
        };
        let mut keys = String::new();
        let mut passes = 0;
        let mut output = ctx.run_ui(raw, |ui| {
            passes += 1;
            ui.ctx().input(|input| {
                for event in &input.events {
                    if let Event::Text(text) = event {
                        keys.push_str(text);
                    }
                }
            });
            request_echo_pass(ui.ctx(), ready, state.as_deref_mut(), false);
        });
        output.textures_delta.clear();
        assert_eq!(keys, "x");
        passes
    }

    #[test]
    fn foreground_reply_is_independent_of_unrelated_output() {
        for background in [true, false] {
            for processed in [0, 8192] {
                assert!(can_collect_echo(false, background, processed, true));
                assert!(!can_collect_echo(true, background, processed, true));
                assert!(!can_collect_echo(true, background, processed, false));
                assert_eq!(
                    can_collect_echo(false, background, processed, false),
                    !background && processed == 0,
                );
            }
        }
    }

    #[test]
    fn an_extra_pass_never_replays_input_or_runs_a_third_time() {
        assert_eq!(key_passes(None, false), 1);
        assert_eq!(key_passes(None, true), 2);
    }

    #[test]
    fn only_skip_plain_text_when_another_pass_will_really_paint() {
        use eframe::egui::{Context, Event, Key, Modifiers, RawInput};
        let key = Event::Key {
            key: Key::X,
            physical_key: Some(Key::X),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        for (passes, extra, expected) in [
            (2, None, vec![true, false]),
            (1, None, vec![false]),
            (2, Some(key.clone()), vec![false]),
            (2, Some(Event::PointerGone), vec![false]),
            (2, Some(Event::WindowFocused(false)), vec![false]),
            (2, Some(Event::Paste("abc".into())), vec![false]),
            (
                2,
                Some(Event::Ime(eframe::egui::ImeEvent::Commit("中".into()))),
                vec![false],
            ),
        ] {
            let ctx = Context::default();
            ctx.options_mut(|o| o.max_passes = passes.try_into().unwrap());
            let mut events = vec![key.clone(), Event::Text("x".into())];
            let plain = extra.is_none();
            events.extend(extra);
            let mut discarded = vec![];
            let mut texts = 0;
            let mut output = ctx.run_ui(
                RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    if ui.ctx().current_pass_index() == 0 {
                        assert_eq!(plain_input(ui.ctx()), plain);
                    }
                    texts += ui.ctx().input(|i| {
                        i.events
                            .iter()
                            .filter(|e| matches!(e, Event::Text(_)))
                            .count()
                    });
                    discarded.push(discard_before_layout(ui.ctx()));
                },
            );
            output.textures_delta.clear();
            assert_eq!(discarded, expected);
            assert_eq!(texts, 1);
        }
    }

    #[test]
    fn skipping_layout_keeps_keyboard_focus_through_the_echo_pass() {
        use eframe::egui::{Context, Event, Key, Modifiers, RawInput, Sense};
        let ctx = Context::default();
        let mut id = None;
        let mut setup = ctx.run_ui(RawInput::default(), |ui| {
            let response = ui.allocate_response(ui.available_size(), Sense::click());
            id = Some(response.id);
            response.request_focus();
        });
        setup.textures_delta.clear();
        let key = |pressed| Event::Key {
            key: Key::X,
            physical_key: Some(Key::X),
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let raw = RawInput {
            events: vec![key(true), Event::Text("x".into()), key(false)],
            ..Default::default()
        };
        let mut layouts = 0;
        let mut output = ctx.run_ui(raw, |ui| {
            assert_eq!(ui.memory(|m| m.focused()), id);
            if discard_before_layout(ui.ctx()) {
                return;
            }
            assert_eq!(ui.ctx().current_pass_index(), 1);
            layouts += 1;
            let response = ui.allocate_response(ui.available_size(), Sense::click());
            assert!(response.has_focus());
        });
        output.textures_delta.clear();
        assert_eq!(layouts, 1);
        assert_eq!(ctx.memory(|m| m.focused()), id);
    }

    #[test]
    fn a_silent_terminal_gets_only_one_probe_until_real_output_arrives() {
        let mut state = OutputRedraw::default();
        assert_eq!(key_passes(Some(&mut state), false), 2);
        state.after_frame(Instant::now(), false);
        assert_eq!(key_passes(Some(&mut state), false), 1);
        assert_eq!(key_passes(Some(&mut state), true), 2);
        assert_eq!(key_passes(Some(&mut state), false), 1);
        state.after_frame(Instant::now(), true);
        assert_eq!(key_passes(Some(&mut state), false), 2);
    }

    #[test]
    fn software_gl_probes_only_plain_cli_input_and_never_arms_a_repair() {
        use eframe::egui::{Context, Event, Key, Modifiers, RawInput};
        let mut state = OutputRedraw::for_x11(wgpu::Backend::Gl, 0, wgpu::DeviceType::Cpu).unwrap();
        let ctx = Context::default();
        let key = |key, pressed| Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let burst = vec![
            key(Key::X, true),
            Event::Text("x".into()),
            key(Key::X, false),
            key(Key::Y, true),
            Event::Text("y".into()),
            key(Key::Y, false),
        ];
        let mut layouts = 0;
        let mut first = ctx.run_ui(
            RawInput {
                events: burst.clone(),
                ..Default::default()
            },
            |ui| {
                if !discard_before_layout(ui.ctx()) {
                    assert_eq!(ui.ctx().current_pass_index(), 1);
                    layouts += 1;
                }
            },
        );
        first.textures_delta.clear();
        assert_eq!(layouts, 1);
        let mut mismatch = burst.clone();
        mismatch[5] = key(Key::X, false);
        assert!(!plain_strokes(&mismatch));
        for (cli, copy, changed, expected) in [
            (false, false, false, 1),
            (true, true, false, 1),
            (true, false, false, 2),
            (true, false, true, 1),
            (true, false, true, 2),
        ] {
            let mut events = burst.clone();
            if copy {
                events.push(Event::Copy);
            }
            let mut passes = 0;
            let mut text = String::new();
            let mut out = ctx.run_ui(
                RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    passes += 1;
                    ui.ctx().input(|input| {
                        for event in &input.events {
                            if let Event::Text(t) = event {
                                text.push_str(t);
                            }
                        }
                    });
                    request_echo_pass(ui.ctx(), false, Some(&mut state), cli);
                },
            );
            out.textures_delta.clear();
            assert_eq!(text, "xy");
            assert_eq!(passes, expected);
            assert_eq!(state.after_frame(Instant::now(), changed), None);
        }
    }

    #[test]
    fn only_uses_the_affected_x11_renderer() {
        assert!(OutputRedraw::for_x11(
            wgpu::Backend::Vulkan,
            0x10de,
            wgpu::DeviceType::DiscreteGpu
        )
        .is_some());
        assert!(
            OutputRedraw::for_x11(wgpu::Backend::Gl, 0x10de, wgpu::DeviceType::DiscreteGpu)
                .is_none()
        );
        assert!(OutputRedraw::for_x11(
            wgpu::Backend::Vulkan,
            0x1002,
            wgpu::DeviceType::DiscreteGpu
        )
        .is_none());
    }

    #[test]
    fn an_isolated_frame_or_an_idle_window_never_arms_a_redraw() {
        let start = Instant::now();
        let mut state = OutputRedraw::default();
        assert_eq!(state.after_frame(start, true), None);
        for n in 1..16 {
            assert_eq!(
                state.after_frame(start + Duration::from_millis(n), false),
                None
            );
        }
        assert_eq!(
            state.after_frame(start + Duration::from_millis(31), true),
            None
        );
    }

    #[test]
    fn immediate_passes_keep_one_deadline_and_a_later_frame_consumes_it() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut state = OutputRedraw::default();
        assert_eq!(state.after_frame(start, false), None);
        assert_eq!(state.after_frame(start + ms(3), true), Some(ms(80)));
        assert_eq!(state.after_frame(start + ms(8), false), Some(ms(75)));
        assert_eq!(state.after_frame(start + ms(17), true), Some(ms(80)));
        assert_eq!(state.after_frame(start + ms(97), false), None);
        assert_eq!(state.after_frame(start + ms(98), false), None);
    }

    #[test]
    fn an_intervening_normal_frame_already_carries_the_update() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        for changed in [false, true] {
            let mut state = OutputRedraw::default();
            state.after_frame(start, false);
            assert!(state.after_frame(start + ms(2), true).is_some());
            assert_eq!(state.after_frame(start + ms(26), changed), None);
            assert_eq!(state.after_frame(start + ms(32), false), None);
        }
    }
}
