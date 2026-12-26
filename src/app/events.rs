// Event processing module

use super::state::TerminalApp;
use eframe::egui;
use std::time::{Duration, Instant};

/// Tracks a V press until its matching release across raw-input batches.
///
/// `egui-winit` replaces a Ctrl/Cmd+V press with [`egui::Event::Paste`] when
/// it can read text from the clipboard. The matching V release is still a
/// regular key event and can arrive in a later batch. Remembering the press is
/// essential: otherwise that later release is indistinguishable from the
/// release left behind when an image-only Ctrl+V press was swallowed.
#[derive(Debug, Default)]
pub struct PasteKeyState {
    v_press_pending_release: bool,
    rejected: Option<(String, Instant)>,
}

impl PasteKeyState {
    // Software-rendered frames can exceed 80 ms under load even when the
    // compositor delivered both key events just a few milliseconds apart.
    const SUBMIT_WINDOW: Duration = Duration::from_millis(150);

    pub fn reset(&mut self) {
        if self.rejected.is_some() {
            log::debug!(target: "ember::clipboard_route", "paste rejection lost input ownership");
        }
        *self = Self::default();
    }

    fn starts_input(event: &egui::Event) -> bool {
        // Wayland can toggle composition between two physical keys without
        // producing any new input.
        if let egui::Event::Ime(ime) = event {
            return matches!(ime,
                egui::ImeEvent::Preedit { text, .. } | egui::ImeEvent::Commit(text)
                if !text.is_empty());
        }
        matches!(
            event,
            egui::Event::Key { pressed: true, .. }
                | egui::Event::Text(_)
                | egui::Event::Paste(_)
                | egui::Event::Copy
                | egui::Event::Cut
                | egui::Event::PointerButton { pressed: true, .. }
                | egui::Event::WindowFocused(_)
        )
    }

    pub(crate) fn rejected_paste(&mut self, session: &str, suffix: &[egui::Event], now: Instant) {
        // A compositor may split a single fast paste-and-submit across
        // redraws. Only arm if this batch did not already own the suffix.
        self.rejected = (!suffix.iter().any(Self::starts_input)).then(|| (session.to_owned(), now));
        log::debug!(target: "ember::clipboard_route", "paste rejected, awaiting submit={}", self.rejected.is_some());
    }

    pub(crate) fn filter_submit(
        &mut self,
        session: &str,
        events: &mut Vec<egui::Event>,
        now: Instant,
    ) {
        let Some((owner, rejected_at)) = &self.rejected else {
            return;
        };
        let elapsed = now.duration_since(*rejected_at);
        if owner != session || elapsed >= Self::SUBMIT_WINDOW {
            log::debug!(target: "ember::clipboard_route", "paste rejection expired after {elapsed:?}, same owner={}", owner == session);
            self.rejected = None;
            return;
        }
        let Some(index) = events.iter().position(Self::starts_input) else {
            return;
        };
        self.rejected = None;
        let submit = matches!(&events[index], egui::Event::Key {
            key: egui::Key::Enter, modifiers, pressed: true, ..
        } if modifiers.is_none());
        log::debug!(target: "ember::clipboard_route", "paste rejection after {elapsed:?}, withheld submit={submit}");
        if submit {
            events.remove(index);
        }
    }
}

/// 检查是否应该恢复终端快捷键事件
pub fn should_restore_terminal_shortcut_event(
    ctx: &egui::Context,
    modifiers: egui::Modifiers,
) -> bool {
    !ctx.text_edit_focused() && modifiers.command && !modifiers.alt
}

/// The modifier state in effect when egui-winit produced the batch's first
/// semantic clipboard event (Copy/Cut/Paste).
///
/// egui 0.36 no longer snapshots modifiers on `RawInput`; egui-winit emits
/// [`egui::Event::ModifiersChanged`] only when the state changes. A typed
/// chord presses Ctrl/Shift a frame or more before C/V, so that batch usually
/// carries no `ModifiersChanged` and the state has to start from the previous
/// frame (`batch_start`). A fast chord can instead land in one batch together
/// with its releases, where the *last* `ModifiersChanged` is already cleared,
/// so the replay stops at the clipboard event rather than at the batch's end.
pub fn semantic_shortcut_modifiers(
    events: &[egui::Event],
    batch_start: egui::Modifiers,
) -> egui::Modifiers {
    let mut modifiers = batch_start;
    for event in events {
        match event {
            egui::Event::ModifiersChanged(changed) => modifiers = *changed,
            // Mirrors egui's InputState, which drops modifiers on focus loss.
            egui::Event::WindowFocused(false) => modifiers = egui::Modifiers::NONE,
            egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_) => return modifiers,
            _ => {}
        }
    }
    modifiers
}

/// Recover the modifiers that accompanied a semantic paste shortcut.
///
/// A command-modified fallback already describes the first semantic event's
/// press, as replayed by [`semantic_shortcut_modifiers`]. It must not inherit
/// modifiers changed before V's release or from a later paste in the batch.
/// When that press state is unavailable, use only the first paste's matching
/// release, without crossing another V press, paste, or focus boundary.
pub fn semantic_paste_modifiers(
    events: &[egui::Event],
    fallback: egui::Modifiers,
) -> egui::Modifiers {
    if fallback.command {
        return fallback;
    }
    let Some(first) = events.iter().position(|event| {
        matches!(
            event,
            egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_)
        )
    }) else {
        return fallback;
    };
    if !matches!(events[first], egui::Event::Paste(_)) {
        return fallback;
    }
    let mut release = None;
    for event in &events[first + 1..] {
        match event {
            egui::Event::Key {
                key: egui::Key::V,
                pressed: false,
                modifiers,
                ..
            } => {
                release = Some(*modifiers);
                break;
            }
            egui::Event::Key {
                key: egui::Key::V,
                pressed: true,
                ..
            }
            | egui::Event::Paste(_)
            | egui::Event::WindowFocused(_) => break,
            _ => {}
        }
    }

    let Some(release) = release else {
        return fallback;
    };

    let mut recovered = fallback;
    recovered.alt |= release.alt;
    recovered.shift |= release.shift;
    recovered.ctrl |= release.ctrl;
    recovered.mac_cmd |= release.mac_cmd;
    recovered.command = true;
    if !cfg!(target_os = "macos") {
        // A semantic Paste event proves Ctrl/Cmd was held when V was pressed.
        // On Linux and Windows `command` is the Ctrl shortcut modifier.
        recovered.ctrl = true;
    }
    recovered
}

/// 将快捷键事件转换为按键事件
pub fn shortcut_event_to_key_event(
    event: &egui::Event,
    modifiers: egui::Modifiers,
) -> Option<egui::Event> {
    let key = match event {
        egui::Event::Copy => {
            crate::debug_log!("[EVENT] converting Copy to Key::C");
            egui::Key::C
        }
        egui::Event::Cut => {
            crate::debug_log!("[EVENT] converting Cut to Key::X");
            egui::Key::X
        }
        egui::Event::Paste(_content) => {
            crate::debug_log!("[EVENT] converting Paste to Key::V (content: {} bytes, modifiers: ctrl={} shift={} alt={})",
                             _content.len(), modifiers.ctrl, modifiers.shift, modifiers.alt);
            egui::Key::V
        }
        _ => return None,
    };

    Some(egui::Event::Key {
        key,
        physical_key: Some(key),
        pressed: true,
        repeat: false,
        modifiers,
    })
}

/// 规范化终端快捷键事件
#[cfg(test)]
pub fn normalize_terminal_shortcut_events(
    events: &mut Vec<egui::Event>,
    modifiers: egui::Modifiers,
    restore_shortcuts: bool,
    preserve_paste_event: bool,
    ui_owns_clipboard: bool,
) {
    normalize_terminal_shortcut_events_with_origin(
        events,
        modifiers,
        restore_shortcuts,
        preserve_paste_event,
        ui_owns_clipboard,
        |_, _, _| {},
    );
}

pub(crate) fn normalize_terminal_shortcut_events_with_origin(
    events: &mut Vec<egui::Event>,
    modifiers: egui::Modifiers,
    restore_shortcuts: bool,
    preserve_paste_event: bool,
    ui_owns_clipboard: bool,
    mut restored_key: impl FnMut(usize, usize, Option<String>),
) {
    crate::debug_log!(
        "[NORMALIZE] input: {} events, restore_shortcuts={}, preserve_paste_event={}, ui_owns_clipboard={}",
        events.len(),
        restore_shortcuts,
        preserve_paste_event,
        ui_owns_clipboard
    );

    let diagnostic_clipboard_batch = events.iter().any(|event| {
        matches!(
            event,
            egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_)
        )
    });
    if diagnostic_clipboard_batch {
        // Opt-in routing diagnostics contain only state booleans, never text,
        // clipboard sizes, key history, window titles or terminal data.
        log::debug!(target: "ember::clipboard_route",
            "semantic_batch restore={} preserve={} ui={} ctrl={} shift={} alt={} command={}",
            restore_shortcuts, preserve_paste_event, ui_owns_clipboard,
            modifiers.ctrl, modifiers.shift, modifiers.alt, modifiers.command);
    }

    // Text edits consume egui's semantic Copy/Cut/Paste events directly. In
    // particular, converting Paste back into Ctrl+V (or dropping it) here
    // makes settings fields accept only individually typed characters. A UI
    // surface that blocks PTY input owns these events unchanged.
    if ui_owns_clipboard {
        crate::debug_log!("[NORMALIZE] preserving clipboard events for UI input owner");
        return;
    }

    let mut normalized_events = Vec::with_capacity(events.len());
    let mut event_modifiers = modifiers;

    for (original_index, event) in events.drain(..).enumerate() {
        // One raw batch can contain several different clipboard chords. Keep
        // their event-time states separate instead of applying the first (or
        // last V release's) modifiers to every Copy/Cut/Paste in the batch.
        match &event {
            egui::Event::ModifiersChanged(changed) => event_modifiers = *changed,
            egui::Event::WindowFocused(false) => event_modifiers = egui::Modifiers::NONE,
            _ => {}
        }
        let restore_event = restore_shortcuts && event_modifiers.command && !event_modifiers.alt;
        if diagnostic_clipboard_batch
            && matches!(
                event,
                egui::Event::ModifiersChanged(_) | egui::Event::Paste(_)
            )
        {
            log::debug!(target: "ember::clipboard_route",
                "replay paste={} modifier_change={} restore={} ctrl={} shift={} alt={} command={}",
                matches!(event, egui::Event::Paste(_)),
                matches!(event, egui::Event::ModifiersChanged(_)), restore_event,
                event_modifiers.ctrl, event_modifiers.shift, event_modifiers.alt,
                event_modifiers.command);
        }

        match &event {
            egui::Event::Paste(_) => {
                crate::debug_log!("[NORMALIZE] found Paste event");
            }
            egui::Event::Copy => {
                crate::debug_log!("[NORMALIZE] found Copy event");
            }
            egui::Event::Cut => {
                crate::debug_log!("[NORMALIZE] found Cut event");
            }
            egui::Event::Key {
                key: _key,
                modifiers: _key_mods,
                pressed: _pressed,
                ..
            } => {
                crate::debug_log!(
                    "[NORMALIZE] found Key event: {:?} pressed={} ctrl={} shift={}",
                    _key,
                    _pressed,
                    _key_mods.ctrl,
                    _key_mods.shift
                );
            }
            _ => {}
        }

        // OSC 5522 owns the application's ordinary Ctrl+V paste event, but
        // Ctrl+Shift+V is ember's explicit host-text paste shortcut. Egui
        // represents both as Event::Paste, so keeping the shifted event here
        // would incorrectly send Codex an OSC 5522 MIME notification and make
        // it try an image paste instead of inserting the clipboard text.
        let explicit_text_paste = restore_event
            && event_modifiers.ctrl
            && event_modifiers.shift
            && matches!(event, egui::Event::Paste(_));
        if preserve_paste_event && matches!(event, egui::Event::Paste(_)) && !explicit_text_paste {
            crate::debug_log!("[NORMALIZE] preserving Paste (preserve_paste_event=true)");
            normalized_events.push(event);
            continue;
        }

        if restore_event
            && matches!(
                event,
                egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_)
            )
        {
            if let Some(key_event) = shortcut_event_to_key_event(&event, event_modifiers) {
                crate::debug_log!("[NORMALIZE] converted to Key event via restore_shortcuts");
                // Carry the host text only with the restored Ctrl+Shift+V.
                // The application still owns ordinary Ctrl+V (including OSC 5522).
                let text = match event {
                    egui::Event::Paste(text) if explicit_text_paste => Some(text),
                    _ => None,
                };
                restored_key(original_index, normalized_events.len(), text);
                normalized_events.push(key_event);
            }
            continue;
        }

        // 既不恢复为按键也不保留：丢弃语义剪贴板事件，避免泄漏进终端
        if matches!(
            event,
            egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_)
        ) {
            crate::debug_log!("[NORMALIZE] dropping semantic clipboard event");
            continue;
        }

        normalized_events.push(event);
    }

    *events = normalized_events;

    crate::debug_log!("[NORMALIZE] output: {} events", events.len());
}

/// Restore a Ctrl+V press swallowed by egui-winit for image-only clipboards.
///
/// egui-winit emits only the release event when its text clipboard lookup has
/// no data. This also happens when Ctrl has already been released by the time
/// V's release reaches us, so the missing shortcut is identified from the
/// absent press/Paste events rather than its release modifiers.
pub fn restore_missing_image_paste_key_event(
    events: &mut Vec<egui::Event>,
    state: &mut PasteKeyState,
) -> bool {
    let mut swallowed_press_release = None;

    for event in events.iter() {
        match event {
            // A semantic paste replaces the Ctrl/Cmd+V press, but not its
            // release. Keep that press alive across frames so the release is
            // consumed instead of being turned into a second Ctrl+V.
            egui::Event::Paste(_) => state.v_press_pending_release = true,
            egui::Event::Key {
                key: egui::Key::V,
                pressed: true,
                ..
            } => state.v_press_pending_release = true,
            egui::Event::Key {
                key: egui::Key::V,
                pressed: false,
                modifiers,
                ..
            } => {
                if state.v_press_pending_release {
                    state.v_press_pending_release = false;
                } else if !modifiers.shift {
                    swallowed_press_release = Some(*modifiers);
                }
            }
            _ => {}
        }
    }

    let Some(mut modifiers) = swallowed_press_release else {
        return false;
    };

    // egui's global modifiers may be clear if Ctrl was released first. We are
    // restoring a swallowed Ctrl+V, so explicitly restore both fields used by
    // egui on Linux/Windows for the Ctrl modifier.
    modifiers.ctrl = true;
    modifiers.command = true;

    events.insert(
        0,
        egui::Event::Key {
            key: egui::Key::V,
            physical_key: Some(egui::Key::V),
            pressed: true,
            repeat: false,
            modifiers,
        },
    );
    true
}

/// 将 egui::Key 转换为字符串表示（零分配版本）
pub fn key_to_string(key: egui::Key) -> Option<&'static str> {
    match key {
        egui::Key::Enter => Some("return"),
        egui::Key::Escape => Some("escape"),
        egui::Key::Backspace => Some("backspace"),
        egui::Key::Tab => Some("tab"),
        egui::Key::Space => Some("space"),
        egui::Key::ArrowUp => Some("up"),
        egui::Key::ArrowDown => Some("down"),
        egui::Key::ArrowLeft => Some("left"),
        egui::Key::ArrowRight => Some("right"),
        egui::Key::Home => Some("home"),
        egui::Key::End => Some("end"),
        egui::Key::Insert => Some("insert"),
        egui::Key::Delete => Some("delete"),
        egui::Key::PageUp => Some("pageup"),
        egui::Key::PageDown => Some("pagedown"),
        egui::Key::F1 => Some("f1"),
        egui::Key::F2 => Some("f2"),
        egui::Key::F3 => Some("f3"),
        egui::Key::F4 => Some("f4"),
        egui::Key::F5 => Some("f5"),
        egui::Key::F6 => Some("f6"),
        egui::Key::F7 => Some("f7"),
        egui::Key::F8 => Some("f8"),
        egui::Key::F9 => Some("f9"),
        egui::Key::F10 => Some("f10"),
        egui::Key::F11 => Some("f11"),
        egui::Key::F12 => Some("f12"),
        egui::Key::A => Some("a"),
        egui::Key::B => Some("b"),
        egui::Key::C => Some("c"),
        egui::Key::D => Some("d"),
        egui::Key::E => Some("e"),
        egui::Key::F => Some("f"),
        egui::Key::G => Some("g"),
        egui::Key::H => Some("h"),
        egui::Key::I => Some("i"),
        egui::Key::J => Some("j"),
        egui::Key::K => Some("k"),
        egui::Key::L => Some("l"),
        egui::Key::M => Some("m"),
        egui::Key::N => Some("n"),
        egui::Key::O => Some("o"),
        egui::Key::P => Some("p"),
        egui::Key::Q => Some("q"),
        egui::Key::R => Some("r"),
        egui::Key::S => Some("s"),
        egui::Key::T => Some("t"),
        egui::Key::U => Some("u"),
        egui::Key::V => Some("v"),
        egui::Key::W => Some("w"),
        egui::Key::X => Some("x"),
        egui::Key::Y => Some("y"),
        egui::Key::Z => Some("z"),
        egui::Key::Num0 => Some("0"),
        egui::Key::Num1 => Some("1"),
        egui::Key::Num2 => Some("2"),
        egui::Key::Num3 => Some("3"),
        egui::Key::Num4 => Some("4"),
        egui::Key::Num5 => Some("5"),
        egui::Key::Num6 => Some("6"),
        egui::Key::Num7 => Some("7"),
        egui::Key::Num8 => Some("8"),
        egui::Key::Num9 => Some("9"),
        egui::Key::Comma => Some(","),
        egui::Key::Period => Some("."),
        egui::Key::Plus => Some("+"),
        egui::Key::Minus => Some("-"),
        egui::Key::Slash => Some("/"),
        egui::Key::Questionmark => Some("?"),
        // canonical 存储形式是单词 `backslash`（jterm_core 的家族约定，
        // 让 TOML/JSON 配置无需转义）；这里直接产出 canonical 形式，
        // 绑定表查找就不会错过。
        egui::Key::Backslash => Some("backslash"),
        egui::Key::Semicolon => Some(";"),
        egui::Key::Quote => Some("'"),
        egui::Key::OpenBracket => Some("["),
        egui::Key::CloseBracket => Some("]"),
        // egui 把 Shift+[ 报成独立的 OpenCurlyBracket,而不是带 shift 的
        // OpenBracket。不映射它,`ctrl+shift+[` 这类绑定就永远不会触发。
        egui::Key::OpenCurlyBracket => Some("{"),
        egui::Key::CloseCurlyBracket => Some("}"),
        egui::Key::Equals => Some("="),
        egui::Key::Backtick => Some("`"),
        _ => None,
    }
}

pub fn build_keybinding_string(key: egui::Key, modifiers: egui::Modifiers) -> Option<String> {
    Some(binding_for_symbol(key_to_string(key)?, modifiers))
}

pub(super) fn binding_for_symbol(key_str: &str, modifiers: egui::Modifiers) -> String {
    let mut buf = String::with_capacity(32);

    if modifiers.ctrl {
        buf.push_str("ctrl+");
    }
    if modifiers.shift {
        buf.push_str("shift+");
    }
    if modifiers.alt {
        buf.push_str("alt+");
    }
    #[cfg(target_os = "macos")]
    if modifiers.mac_cmd || modifiers.command_only() {
        buf.push_str("super+");
    }

    buf.push_str(key_str);
    buf
}

impl TerminalApp {
    // Event processing methods will be moved here
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directional_shortcuts_use_the_keybinding_modifier_order() {
        let focus = egui::Modifiers {
            ctrl: true,
            alt: true,
            command: true,
            ..Default::default()
        };
        assert_eq!(
            build_keybinding_string(egui::Key::ArrowLeft, focus).as_deref(),
            Some("ctrl+alt+left")
        );

        let resize = egui::Modifiers {
            ctrl: true,
            shift: true,
            alt: true,
            command: true,
            ..Default::default()
        };
        assert_eq!(
            build_keybinding_string(egui::Key::ArrowDown, resize).as_deref(),
            Some("ctrl+shift+alt+down")
        );
    }

    #[test]
    fn sidebar_and_help_punctuation_chords_are_distinct() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        assert_eq!(
            build_keybinding_string(egui::Key::Backslash, ctrl).as_deref(),
            Some("ctrl+backslash")
        );

        let ctrl_shift = egui::Modifiers {
            shift: true,
            ..ctrl
        };
        assert_eq!(
            build_keybinding_string(egui::Key::Slash, ctrl_shift).as_deref(),
            Some("ctrl+shift+/")
        );
    }

    /// 运行时构造的查找键必须已经是 jterm_core 的 canonical 形式：
    /// `get_command` 虽会再规范化一次，但这里锁死"构造即 canonical"，
    /// 使查找永远不可能因拼写差异而错过绑定表键。
    #[test]
    fn build_keybinding_string_always_emits_core_canonical_chords() {
        let mod_sets = [
            egui::Modifiers::NONE,
            egui::Modifiers {
                ctrl: true,
                command: true,
                ..Default::default()
            },
            egui::Modifiers {
                ctrl: true,
                shift: true,
                command: true,
                ..Default::default()
            },
            egui::Modifiers {
                ctrl: true,
                shift: true,
                alt: true,
                command: true,
                ..Default::default()
            },
        ];
        for key in egui::Key::ALL {
            for modifiers in mod_sets {
                let Some(chord) = build_keybinding_string(*key, modifiers) else {
                    continue;
                };
                let parsed = jterm_core::keybindings::parse(&chord)
                    .unwrap_or_else(|e| panic!("chord {chord:?} must parse in core: {e}"));
                assert_eq!(
                    parsed.canonical(),
                    chord,
                    "build_keybinding_string output must be a canonical fixed point"
                );
            }
        }
    }

    /// egui 把 Shift+[ 报成独立的 `OpenCurlyBracket`,不是带 shift 的
    /// `OpenBracket`。漏掉这个映射会让 `ctrl+shift+[` 这类默认绑定变成
    /// 永远不触发的死键位,而且编译和绑定表测试都发现不了。
    #[test]
    fn shifted_bracket_chords_reach_their_default_block_commands() {
        let bindings = crate::keybindings::KeyBindings::default_bindings();
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        for (key, expected) in [
            (
                egui::Key::OpenBracket,
                crate::keybindings::Command::BlockSelectPrev,
            ),
            (
                egui::Key::OpenCurlyBracket,
                crate::keybindings::Command::BlockSelectPrev,
            ),
            (
                egui::Key::CloseBracket,
                crate::keybindings::Command::BlockSelectNext,
            ),
            (
                egui::Key::CloseCurlyBracket,
                crate::keybindings::Command::BlockSelectNext,
            ),
        ] {
            let chord = build_keybinding_string(key, ctrl_shift)
                .unwrap_or_else(|| panic!("{key:?} must produce a chord"));
            assert_eq!(
                bindings.get_command(&chord),
                Some(expected),
                "chord {chord:?} from {key:?}"
            );
        }
        // Both spellings are printable, so the paired text event must also be
        // consumed — otherwise the shortcut would additionally type a brace.
        for key in [egui::Key::OpenCurlyBracket, egui::Key::CloseCurlyBracket] {
            assert!(crate::app::input::is_printable_key_for_test(key));
        }
    }

    #[test]
    fn quick_select_resolves_the_native_space_key_without_consuming_ctrl_space() {
        let map = crate::keybindings::KeyBindings::default_bindings();
        let launch = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        let chord = build_keybinding_string(egui::Key::Space, launch).unwrap();
        assert_eq!(
            map.get_command(&chord),
            Some(crate::keybindings::Command::QuickSelect)
        );
        assert!(crate::app::input::is_printable_key_for_test(
            egui::Key::Space
        ));
        let ordinary = egui::Modifiers {
            shift: false,
            ..launch
        };
        let chord = build_keybinding_string(egui::Key::Space, ordinary).unwrap();
        assert_eq!(map.get_command(&chord), None);
    }

    #[test]
    fn font_shortcuts_round_trip_from_egui_events_to_default_commands() {
        let bindings = crate::keybindings::KeyBindings::default_bindings();
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let ctrl_shift = egui::Modifiers {
            shift: true,
            ..ctrl
        };

        for (key, modifiers, expected) in [
            (
                egui::Key::Equals,
                ctrl,
                crate::keybindings::Command::FontIncrease,
            ),
            (
                egui::Key::Plus,
                ctrl,
                crate::keybindings::Command::FontIncrease,
            ),
            (
                egui::Key::Plus,
                ctrl_shift,
                crate::keybindings::Command::FontIncrease,
            ),
            (
                egui::Key::Minus,
                ctrl,
                crate::keybindings::Command::FontDecrease,
            ),
            (
                egui::Key::Num0,
                ctrl,
                crate::keybindings::Command::FontReset,
            ),
        ] {
            let chord = build_keybinding_string(key, modifiers).unwrap();
            assert_eq!(bindings.get_command(&chord), Some(expected), "{chord}");
        }
    }
}

#[cfg(test)]
mod semantic_batch_tests {
    use super::*;
    fn ctrl(shift: bool) -> egui::Modifiers {
        egui::Modifiers {
            ctrl: true,
            command: true,
            shift,
            ..Default::default()
        }
    }
    fn key(key: egui::Key, pressed: bool, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        }
    }
    #[test]
    fn refused_paste_catches_one_split_submit_and_keeps_releases() {
        let mut state = PasteKeyState::default();
        let now = Instant::now();
        let release = key(egui::Key::V, false, ctrl(true));
        let submit = key(egui::Key::Enter, true, egui::Modifiers::NONE);
        state.rejected_paste("origin", &[], now);
        let empty_commit = egui::Event::Ime(egui::ImeEvent::Commit(String::new()));
        let mut events = vec![release.clone(), empty_commit.clone()];
        state.filter_submit("origin", &mut events, now);
        assert_eq!(events, [release, empty_commit]);
        let mut events = vec![submit.clone(), submit.clone()];
        state.filter_submit("origin", &mut events, now + Duration::from_millis(95));
        state.filter_submit("origin", &mut events, now + Duration::from_millis(96));
        assert_eq!(events, [submit]);
    }

    #[test]
    fn refused_paste_never_claims_an_independent_submit() {
        let mut state = PasteKeyState::default();
        let now = Instant::now();
        let submit = key(egui::Key::Enter, true, egui::Modifiers::NONE);
        for (session, elapsed, suffix, preceding) in [
            ("other", 1, vec![], vec![]),
            ("origin", 150, vec![], vec![]),
            ("origin", 1, vec![submit.clone()], vec![]),
            ("origin", 1, vec![], vec![egui::Event::WindowFocused(false)]),
            ("origin", 1, vec![], vec![egui::Event::Text("x".into())]),
            ("origin", 1, vec![], vec![egui::Event::Paste("ok".into())]),
            (
                "origin",
                1,
                vec![],
                vec![key(egui::Key::Enter, true, ctrl(false))],
            ),
        ] {
            state.rejected_paste("origin", &suffix, now);
            let mut events = preceding.clone();
            state.filter_submit(session, &mut events, now + Duration::from_millis(elapsed));
            assert_eq!(events, preceding);
            let mut events = vec![submit.clone()];
            state.filter_submit("origin", &mut events, now + Duration::from_millis(elapsed));
            assert_eq!(events, std::slice::from_ref(&submit));
        }
    }

    fn route(events: &mut Vec<egui::Event>, start: egui::Modifiers, preserve: bool) {
        let at_first = semantic_shortcut_modifiers(events, start);
        let recovered = semantic_paste_modifiers(events, at_first);
        normalize_terminal_shortcut_events(
            events,
            recovered,
            recovered.command && !recovered.alt,
            preserve,
            false,
        );
    }
    fn presses(events: &[egui::Event]) -> Vec<(egui::Key, egui::Modifiers)> {
        events
            .iter()
            .filter_map(|e| match e {
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => Some((*key, *modifiers)),
                _ => None,
            })
            .collect()
    }
    #[test]
    fn paste_then_interrupt_uses_each_event_time_modifier() {
        let mut events = vec![
            egui::Event::Paste("first".into()),
            egui::Event::ModifiersChanged(ctrl(false)),
            egui::Event::Copy,
        ];
        route(&mut events, ctrl(true), false);
        assert_eq!(
            presses(&events),
            vec![(egui::Key::V, ctrl(true)), (egui::Key::C, ctrl(false))]
        );
    }
    #[test]
    fn interrupt_before_shifted_paste_is_not_rewritten_by_later_v_release() {
        let mut events = vec![
            egui::Event::Copy,
            egui::Event::ModifiersChanged(ctrl(true)),
            egui::Event::Paste("later".into()),
            key(egui::Key::V, false, ctrl(true)),
        ];
        route(&mut events, ctrl(false), true);
        assert_eq!(
            presses(&events),
            vec![(egui::Key::C, ctrl(false)), (egui::Key::V, ctrl(true))]
        );
    }
    #[test]
    fn two_pastes_with_different_chords_keep_their_individual_paste_route() {
        let mut events = vec![
            egui::Event::Paste("plain".into()),
            key(egui::Key::V, false, ctrl(false)),
            egui::Event::ModifiersChanged(ctrl(true)),
            egui::Event::Paste("text".into()),
            key(egui::Key::V, false, ctrl(true)),
        ];
        route(&mut events, ctrl(false), true);
        assert!(matches!(&events[0],egui::Event::Paste(s) if s=="plain"));
        assert_eq!(presses(&events), vec![(egui::Key::V, ctrl(true))]);
    }
    #[test]
    fn known_press_modifiers_win_over_shift_pressed_before_v_release() {
        let events = vec![
            egui::Event::Paste("plain".into()),
            egui::Event::ModifiersChanged(ctrl(true)),
            key(egui::Key::V, false, ctrl(true)),
        ];
        assert_eq!(semantic_paste_modifiers(&events, ctrl(false)), ctrl(false));
    }
    #[test]
    fn recovery_does_not_cross_a_new_v_press_or_another_paste() {
        for boundary in [
            key(egui::Key::V, true, ctrl(true)),
            egui::Event::Paste("later".into()),
            egui::Event::WindowFocused(false),
        ] {
            let events = vec![
                egui::Event::Paste("first".into()),
                boundary,
                key(egui::Key::V, false, ctrl(true)),
            ];
            assert_eq!(
                semantic_paste_modifiers(&events, egui::Modifiers::NONE),
                egui::Modifiers::NONE
            );
        }
    }
    #[test]
    fn recovery_does_not_claim_a_copy_or_cut_before_paste() {
        for first in [egui::Event::Copy, egui::Event::Cut] {
            let events = vec![
                first,
                egui::Event::Paste("later".into()),
                key(egui::Key::V, false, ctrl(true)),
            ];
            assert_eq!(
                semantic_paste_modifiers(&events, egui::Modifiers::NONE),
                egui::Modifiers::NONE
            );
        }
    }
    #[test]
    fn missing_press_fallback_can_use_only_its_own_matching_release() {
        let events = vec![
            egui::Event::Paste("plain".into()),
            key(egui::Key::V, false, ctrl(false)),
            egui::Event::Paste("later".into()),
            key(egui::Key::V, false, ctrl(true)),
        ];
        assert_eq!(
            semantic_paste_modifiers(&events, egui::Modifiers::NONE),
            ctrl(false)
        );
        let shifted = vec![
            egui::Event::Paste("text".into()),
            key(egui::Key::V, false, ctrl(true)),
        ];
        assert_eq!(
            semantic_paste_modifiers(&shifted, egui::Modifiers::NONE),
            ctrl(true)
        );
    }
    #[test]
    fn no_release_or_no_paste_preserves_the_supplied_fallback() {
        for events in [
            vec![],
            vec![egui::Event::Copy],
            vec![egui::Event::Paste("text".into())],
            vec![key(egui::Key::V, false, ctrl(true))],
        ] {
            assert_eq!(semantic_paste_modifiers(&events, ctrl(false)), ctrl(false));
            assert_eq!(
                semantic_paste_modifiers(&events, egui::Modifiers::NONE),
                egui::Modifiers::NONE
            );
        }
    }
    #[test]
    fn ui_clipboard_owner_preserves_the_entire_batch() {
        let original = vec![
            egui::Event::Copy,
            egui::Event::ModifiersChanged(ctrl(true)),
            egui::Event::Paste("text".into()),
            egui::Event::Cut,
        ];
        let mut events = original.clone();
        normalize_terminal_shortcut_events(&mut events, ctrl(false), true, true, true);
        assert_eq!(events, original);
    }
    #[test]
    fn explicit_restore_gate_remains_authoritative() {
        let mut events = vec![
            egui::Event::Copy,
            egui::Event::ModifiersChanged(ctrl(true)),
            egui::Event::Paste("text".into()),
            egui::Event::Cut,
        ];
        normalize_terminal_shortcut_events(&mut events, ctrl(false), false, false, false);
        assert_eq!(events, vec![egui::Event::ModifiersChanged(ctrl(true))]);
    }
    #[test]
    fn batch_replay_resets_modifiers_on_focus_loss() {
        let mut events = vec![
            egui::Event::Copy,
            egui::Event::WindowFocused(false),
            egui::Event::Cut,
        ];
        normalize_terminal_shortcut_events(&mut events, ctrl(false), true, false, false);
        assert_eq!(presses(&events), vec![(egui::Key::C, ctrl(false))]);
    }
    #[test]
    fn every_copy_cut_paste_pair_preserves_modifier_order_and_protocol_routing() {
        fn semantic(n: usize) -> egui::Event {
            match n {
                0 => egui::Event::Copy,
                1 => egui::Event::Cut,
                _ => egui::Event::Paste("payload".into()),
            }
        }
        fn k(n: usize) -> egui::Key {
            [egui::Key::C, egui::Key::X, egui::Key::V][n]
        }
        for shift_a in [false, true] {
            for shift_b in [false, true] {
                for a in 0..3 {
                    for b in 0..3 {
                        for preserve in [false, true] {
                            let ma = ctrl(shift_a);
                            let mb = ctrl(shift_b);
                            let mut events = vec![
                                egui::Event::Text("sentinel".into()),
                                semantic(a),
                                key(k(a), false, ma),
                                egui::Event::ModifiersChanged(mb),
                                semantic(b),
                                key(k(b), false, mb),
                                egui::Event::ModifiersChanged(egui::Modifiers::NONE),
                            ];
                            let expected_semantic = |n, mods: egui::Modifiers| {
                                if n == 2 && preserve && !mods.shift {
                                    semantic(n)
                                } else {
                                    key(k(n), true, mods)
                                }
                            };
                            let expected = vec![
                                egui::Event::Text("sentinel".into()),
                                expected_semantic(a, ma),
                                key(k(a), false, ma),
                                egui::Event::ModifiersChanged(mb),
                                expected_semantic(b, mb),
                                key(k(b), false, mb),
                                egui::Event::ModifiersChanged(egui::Modifiers::NONE),
                            ];
                            route(&mut events, ma, preserve);
                            assert_eq!(events,expected,"a={a}, b={b}, shift_a={shift_a}, shift_b={shift_b}, preserve={preserve}");
                        }
                    }
                }
            }
        }
    }
}
