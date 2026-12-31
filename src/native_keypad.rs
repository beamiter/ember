//! Match native key presses to the input that survives terminal ownership filters.
use crate::ui::{
    is_modifier_only_key, normalized_key, normalized_modifiers, pty_text_payload, HeldKittyKeys,
    KittyRoutedEvent, NativeKeyEncoding, RoutedKeyPress, EXTENDED_FUNCTION_KEYS,
};
use eframe::{NativeKeyEvent, NativeKeyKind, NativeKeyPhase, NativeKeyboardAnnotations};
use egui::Event;
use jterm_engine::input::{
    kitty_extended_function_report, kitty_keypad_report, kitty_modifier_report,
    kitty_named_report_with_locks, kitty_system_report, kitty_text_release_report,
    kitty_text_report_with_locks, Key, KeyboardLocks, KeypadKey, KittyEventType, KittyKeyReport,
    KittyModifierKey, KittySystemKey, KittyTextKey, Modifiers as WireModifiers,
    KITTY_REPORT_ALL_KEYS, KITTY_REPORT_ASSOCIATED_TEXT, KITTY_REPORT_EVENT_TYPES,
};
use smallvec::SmallVec;
use winit::keyboard::{Key as NativeKey, KeyCode, NamedKey, PhysicalKey};

#[derive(Default)]
pub(crate) struct FrameKeyboard {
    presses: SmallVec<[NativePress; 4]>,
    // Scoped to one batch, including backends without native key annotations.
    host_pastes: Vec<(EventPosition, String)>,
    // Original native event index and bounded text for a possible palette handoff.
    palette_paste: Option<(usize, String)>,
}

#[derive(Default)]
pub(crate) struct KittyKeyboardState {
    owner: Option<(String, u64)>,
    held: HeldKittyKeys,
}

impl KittyKeyboardState {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn has_held_keys(&self) -> bool {
        !self.held.is_empty()
    }

    pub fn begin_batch(
        &mut self,
        terminal: &str,
        flags: u16,
        generation: u64,
        focused: bool,
    ) -> HeldKittyKeys {
        if !focused || flags & KITTY_REPORT_EVENT_TYPES == 0 {
            self.clear();
        } else if !self.targets(terminal, generation) {
            self.held = HeldKittyKeys::default();
            self.owner = Some((terminal.to_owned(), generation));
        }
        std::mem::take(&mut self.held)
    }

    pub fn admit_batch(&mut self, held: HeldKittyKeys) {
        if self.owner.is_some() {
            self.held = held;
        }
    }

    pub fn targets(&self, terminal: &str, generation: u64) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|(owner, active)| owner == terminal && *active == generation)
    }
}

struct NativePress {
    anchor: PressAnchor,
    text: Option<EventPosition>,
    key: NativeKeyEvent,
}

enum PressAnchor {
    Event(EventPosition),
    Gap(Box<GapAnchors>),
}

struct GapAnchors {
    legacy: Option<GapPosition>,
    ordered: Option<GapPosition>,
}

struct GapPosition {
    left: Option<EventPosition>,
    right: Option<EventPosition>,
}

struct EventPosition {
    identity: EventIdentity,
    ordinal: usize,
    occurrences: usize,
}

enum EventIdentity {
    Key {
        key: egui::Key,
        physical_key: Option<egui::Key>,
        pressed: bool,
        modifiers: egui::Modifiers,
    },
    Text(SmallVec<[u8; 8]>),
    Clipboard(egui::Key),
}

impl FrameKeyboard {
    // With an image-only clipboard winit may annotate Ctrl+V as a native
    // press with zero GUI events. Give it a single, consumable event at its
    // original position. Otherwise a Kitty gap report can outlive the host
    // paste and the orphan-release fallback can synthesize another press.
    #[cfg(target_os = "linux")]
    pub fn restore_codex_paste(
        events: &mut Vec<Event>,
        keyboard: &mut NativeKeyboardAnnotations,
        codex_active: impl FnOnce() -> bool,
    ) {
        let missing = |key: &NativeKeyEvent| {
            key.event_count == 0
                && key.phase != NativeKeyPhase::Release
                && key.modifiers.ctrl
                && !key.modifiers.alt
                && !key.modifiers.shift
                && !key.super_key
                && matches!(&key.kind, NativeKeyKind::Text(text) if text.base.eq_ignore_ascii_case(&'v'))
        };
        if !keyboard.events.iter().any(missing) || !codex_active() {
            return;
        }
        let mut inserted = 0;
        for key in &mut keyboard.events {
            key.first_event += inserted;
            if missing(key) && key.first_event <= events.len() {
                events.insert(
                    key.first_event,
                    Event::Key {
                        key: egui::Key::V,
                        physical_key: Some(egui::Key::V),
                        pressed: true,
                        repeat: key.phase == NativeKeyPhase::Repeat,
                        modifiers: key.modifiers,
                    },
                );
                key.event_count = 1;
                inserted += 1;
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.presses.is_empty() && self.host_pastes.is_empty()
    }

    pub fn has_modifier_press(&self) -> bool {
        self.presses.iter().any(|press| match press.key.kind {
            NativeKeyKind::Named(key) => modifier_key(key, press.key.physical_key).is_some(),
            _ => false,
        })
    }

    /// egui can represent a non-Latin shortcut by its physical US key. Match
    /// the layout symbol to the surviving press, including restored Copy/Cut.
    pub fn layout_shortcuts(&self, events: &[Event]) -> SmallVec<[(usize, char); 4]> {
        self.presses
            .iter()
            .filter_map(|press| {
                let NativeKeyKind::Text(text) = &press.key.kind else {
                    return None;
                };
                if text.base.is_ascii() {
                    return None;
                }
                let PressAnchor::Event(anchor) = &press.anchor else {
                    return None;
                };
                let EventIdentity::Key {
                    pressed: true,
                    modifiers,
                    ..
                } = &anchor.identity
                else {
                    return None;
                };
                if !(modifiers.ctrl || modifiers.alt || modifiers.mac_cmd) {
                    return None;
                }
                Some((anchor.locate(events)?, text.base))
            })
            .collect()
    }

    /// Match text by the native event group, independent of PTY mode.
    pub fn paired_text(&self, events: &[Event], key: usize) -> Option<usize> {
        self.presses.iter().find_map(|press| {
            let text = press.text.as_ref()?;
            if press.anchor.locate(events, true)? != key {
                return None;
            }
            text.locate(events).filter(|index| *index == key + 1)
        })
    }

    pub fn held_release_positions(
        &self,
        events: &[Event],
        state: &KittyKeyboardState,
    ) -> SmallVec<[usize; 4]> {
        self.presses
            .iter()
            .filter(|press| {
                press.key.phase == NativeKeyPhase::Release
                    && state.held.contains(press.key.physical_key)
            })
            .filter_map(|press| press.anchor.locate(events, true))
            .collect()
    }

    pub fn capture(
        input: &egui::RawInput,
        native: NativeKeyboardAnnotations,
        has_held_keys: bool,
    ) -> Self {
        if !input.focused || native.events.is_empty() {
            return Self::default();
        }
        let events = &input.events;
        let can_report_release = has_held_keys
            || native
                .events
                .iter()
                .any(|event| event.phase == NativeKeyPhase::Press);
        let focus_start = events
            .iter()
            .rposition(|event| matches!(event, Event::WindowFocused(false)))
            .map_or(0, |last| last + 1);
        Self {
            presses: native
                .events
                .into_iter()
                .filter_map(|native| {
                    let first = native.first_event;
                    if first < focus_start
                        || (!can_report_release && native.phase == NativeKeyPhase::Release)
                    {
                        return None;
                    }
                    let group = events.get(first..first.checked_add(native.event_count)?)?;
                    let down = native.phase != NativeKeyPhase::Release;
                    let (anchor, text) = match group {
                        [] => (PressAnchor::gap(events, first)?, None),
                        [Event::Key { pressed, .. }] if *pressed == down => (
                            PressAnchor::Event(EventPosition::capture(events, first)?),
                            None,
                        ),
                        [Event::Text(_)] if down => (
                            PressAnchor::Event(EventPosition::capture(events, first)?),
                            None,
                        ),
                        [Event::Copy | Event::Cut | Event::Paste(_)] if down => (
                            PressAnchor::Event(EventPosition::capture(events, first)?),
                            None,
                        ),
                        [Event::Key { pressed: true, .. }, Event::Text(_)] if down => (
                            PressAnchor::Event(EventPosition::capture(events, first)?),
                            Some(EventPosition::capture(events, first + 1)?),
                        ),
                        _ => return None,
                    };
                    Some(NativePress {
                        anchor,
                        text,
                        key: native,
                    })
                })
                .collect(),
            host_pastes: Vec::new(),
            palette_paste: None,
        }
    }

    pub fn discard_host_pastes(&mut self) {
        self.host_pastes.clear();
        self.palette_paste = None;
    }

    /// Only the very same native press may transfer a paste to a just-opened
    /// search field. Its anchor follows normalization and rejects ambiguity.
    pub fn take_palette_paste(&mut self, events: &[Event]) -> Option<(usize, String)> {
        let (first, text) = self.palette_paste.take()?;
        let press = self
            .presses
            .iter()
            .find(|press| press.key.first_event == first && press.key.event_count == 1)?;
        let index = press.anchor.locate(events, true)?;
        match events.get(index)? {
            Event::Paste(actual) if actual == &text => Some((index, text)),
            Event::Key {
                key: egui::Key::V,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } if *modifiers == press.key.modifiers => Some((index, text)),
            _ => None,
        }
    }

    /// An EditPaste binding can consume only its own surviving host event.
    /// Never use the last clipboard value for a different key or a later frame.
    pub fn take_host_paste(&mut self, events: &[Event], index: usize) -> Option<String> {
        let slot = self
            .host_pastes
            .iter()
            .position(|(anchor, _)| anchor.locate(events) == Some(index))?;
        Some(self.host_pastes.swap_remove(slot).1)
    }

    /// Transfer physical identity only when the host actually restores the
    /// clipboard shortcut as a terminal key press.
    pub fn normalize_clipboard_shortcuts(
        &mut self,
        events: &mut Vec<Event>,
        modifiers: egui::Modifiers,
        restore: bool,
        preserve_paste: bool,
        ui_owns_clipboard: bool,
    ) {
        use crate::app::events::normalize_terminal_shortcut_events_with_origin;
        self.discard_host_pastes();
        let mut clipboard: SmallVec<[(usize, Option<usize>, &mut NativePress); 4]> = self
            .presses
            .iter_mut()
            .filter_map(|press| {
                let position = press.clipboard_position()?.locate(events)?;
                Some((position, None, press))
            })
            .collect();
        // The palette shortcut may precede Ctrl+V in this terminal batch.
        // Keep ordinary Ctrl+V out of the terminal EditPaste path, including
        // when OSC 5522 leaves the semantic Paste event intact.
        if let [(index, _, press)] = clipboard.as_slice() {
            if !ui_owns_clipboard && restore {
                self.palette_paste = press.palette_paste(events, *index);
            }
        }
        let mut pastes = Vec::new();
        normalize_terminal_shortcut_events_with_origin(
            events,
            modifiers,
            restore,
            preserve_paste,
            ui_owns_clipboard,
            |source, destination, text| {
                if let Some(text) = text {
                    pastes.push((destination, text));
                }
                if let Some((_, mapped, _)) =
                    clipboard.iter_mut().find(|(index, _, _)| *index == source)
                {
                    *mapped = Some(destination);
                }
            },
        );
        if !pastes.is_empty() {
            let start = events
                .iter()
                .rposition(|e| matches!(e, Event::WindowFocused(false)))
                .map_or(0, |index| index + 1);
            for (index, text) in pastes {
                if index >= start {
                    if let Some(anchor) = EventPosition::capture(events, index) {
                        self.host_pastes.push((anchor, text));
                    }
                }
            }
        }
        for (_, destination, press) in clipboard {
            if let Some(position) =
                destination.and_then(|index| EventPosition::capture(events, index))
            {
                press.anchor = PressAnchor::Event(position);
            }
        }
    }

    pub fn route(
        self,
        events: &[Event],
        application: bool,
        flags: u16,
    ) -> SmallVec<[RoutedKeyPress; 4]> {
        let mut routed = SmallVec::<[RoutedKeyPress; 4]>::new();
        let report_all = flags & KITTY_REPORT_ALL_KEYS != 0;
        let report_associated = report_all && flags & KITTY_REPORT_ASSOCIATED_TEXT != 0;
        let report_events = flags & KITTY_REPORT_EVENT_TYPES != 0;
        let ordered = report_events || report_all;
        for press in self.presses {
            if press.clipboard_position().is_some() {
                continue;
            }
            if (!report_events && press.key.phase == NativeKeyPhase::Release)
                || (flags == 0 && !matches!(press.key.kind, NativeKeyKind::Keypad(_)))
            {
                continue;
            }
            let before_event = matches!(&press.anchor, PressAnchor::Gap(_));
            let text = press.text.as_ref().and_then(|text| text.locate(events));
            let Some(event) = press.anchor.locate(events, ordered) else {
                if let (true, Some(event)) = (report_all, text) {
                    // A host filter took the key. Its surviving text still
                    // belongs to that press and must not become a new report.
                    routed.push(RoutedKeyPress {
                        event,
                        text: None,
                        encoding: NativeKeyEncoding::SuppressText,
                        before_event: false,
                    });
                }
                continue;
            };
            if press.text.is_some() && text != Some(event + 1) {
                continue;
            }
            let committed = match events.get(text.unwrap_or(event)) {
                Some(Event::Text(value)) if !before_event => Some(value.as_str()),
                _ => None,
            };
            let associated = if report_associated && !report_events {
                committed.and_then(pty_text_payload)
            } else {
                None
            };
            let Some(encoding) = press.encode(
                application,
                flags,
                before_event,
                associated.as_deref(),
                committed,
            ) else {
                continue;
            };
            routed.push(RoutedKeyPress {
                event,
                text,
                encoding,
                before_event,
            });
        }
        // Stable sorting preserves hardware order when several presses
        // produced no GUI event at the same position.
        routed.sort_by_key(|press| (press.event, !press.before_event));
        routed
    }
}

impl NativePress {
    fn palette_paste(&self, events: &[Event], index: usize) -> Option<(usize, String)> {
        let Event::Paste(text) = &events[index] else {
            return None;
        };
        let key = &self.key;
        if key.phase != NativeKeyPhase::Press
            || !key.modifiers.ctrl
            || !key.modifiers.command
            || key.modifiers.alt
            || key.super_key
            || !matches!(key.kind, NativeKeyKind::Text(_))
            || text.is_empty()
            || text.len() > crate::command_palette::MAX_PALETTE_QUERY_BYTES
        {
            return None;
        }
        events[..index]
            .iter()
            .any(|e| matches!(e, Event::Key { key, pressed: true, .. } if !is_modifier_only_key(*key)))
            .then(|| (key.first_event, text.clone()))
    }

    fn clipboard_position(&self) -> Option<&EventPosition> {
        match &self.anchor {
            PressAnchor::Event(position)
                if matches!(position.identity, EventIdentity::Clipboard(_)) =>
            {
                Some(position)
            }
            _ => None,
        }
    }

    fn encode(
        self,
        application: bool,
        flags: u16,
        before_event: bool,
        text: Option<&str>,
        committed: Option<&str>,
    ) -> Option<NativeKeyEncoding> {
        let native = self.key;
        let mut modifiers = normalized_modifiers(native.modifiers);
        modifiers.super_key = native.super_key;
        let report_all = flags & KITTY_REPORT_ALL_KEYS != 0;
        let mut locks = KeyboardLocks {
            caps_lock: native.caps_lock,
            num_lock: native.num_lock,
        };
        let alt_shortcut = cfg!(target_os = "linux") && (modifiers.alt || modifiers.super_key);
        let text = text.filter(|_| !alt_shortcut);
        let event = match native.phase {
            NativeKeyPhase::Press => KittyEventType::Press,
            NativeKeyPhase::Repeat => KittyEventType::Repeat,
            NativeKeyPhase::Release => KittyEventType::Release,
        };
        let report = match native.kind {
            NativeKeyKind::Keypad(pad) => {
                let position = keypad_position(pad.key_code)?;
                if flags == 0 {
                    return if before_event || pad.numeric_layer || pad.modifiers.any() {
                        None
                    } else if application {
                        position
                            .application_sequence()
                            .map(NativeKeyEncoding::Application)
                    } else {
                        pad.center.then_some(NativeKeyEncoding::Center)
                    };
                }
                locks.num_lock = pad.numeric_layer;
                let logical = keypad_logical_key(&pad.logical_key);
                kitty_keypad_report(position, logical, modifiers, flags)
                    .or_else(|| kitty_named_report_with_locks(logical, modifiers, locks, flags))
            }
            NativeKeyKind::Text(key) if report_all || committed.is_none() || alt_shortcut => {
                kitty_text_report_with_locks(text_key(key), modifiers, locks, flags)
            }
            NativeKeyKind::Text(key) => {
                if event == KittyEventType::Press
                    && !modifiers.ctrl
                    && !modifiers.alt
                    && !modifiers.super_key
                    && committed?.chars().eq([key.direct?])
                {
                    return Some(NativeKeyEncoding::TextRelease(
                        native.physical_key,
                        kitty_text_release_report(text_key(key), flags)?,
                    ));
                }
                return None;
            }
            NativeKeyKind::Named(key) => {
                named_report(key, native.physical_key, modifiers, locks, flags)
            }
            NativeKeyKind::Release => None,
        };
        if flags & KITTY_REPORT_EVENT_TYPES == 0 {
            return report?
                .encode(event, modifiers, locks, flags, text)
                .map(NativeKeyEncoding::Kitty);
        }
        if event == KittyEventType::Press && report.is_none() {
            return None;
        }
        Some(NativeKeyEncoding::Lifecycle(KittyRoutedEvent {
            physical_key: native.physical_key,
            report,
            event,
            modifiers,
            locks,
            associates_text: !alt_shortcut,
        }))
    }
}

fn named_report(
    key: NamedKey,
    physical: PhysicalKey,
    modifiers: WireModifiers,
    locks: KeyboardLocks,
    flags: u16,
) -> Option<KittyKeyReport> {
    if let Some(logical) = named_key(key) {
        return kitty_named_report_with_locks(logical, modifiers, locks, flags);
    }
    if let Some(modifier) = modifier_key(key, physical) {
        return kitty_modifier_report(modifier, flags);
    }
    let system = match key {
        NamedKey::PrintScreen => KittySystemKey::PrintScreen,
        NamedKey::Pause => KittySystemKey::Pause,
        NamedKey::ContextMenu => KittySystemKey::Menu,
        _ => {
            let index = EXTENDED_FUNCTION_KEYS
                .iter()
                .position(|&(native, _)| native == key)?;
            return kitty_extended_function_report(13 + index as u8, flags);
        }
    };
    kitty_system_report(system, flags)
}

fn text_key(native: eframe::NativeTextKeyEvent) -> KittyTextKey {
    KittyTextKey {
        base: native.base,
        shifted: native.shifted,
        base_layout: native.physical_key.and_then(base_layout_char),
    }
}

fn modifier_key(key: NamedKey, physical: PhysicalKey) -> Option<KittyModifierKey> {
    use KittyModifierKey as Modifier;
    Some(match (key, physical) {
        (NamedKey::CapsLock, _) => Modifier::CapsLock,
        (NamedKey::ScrollLock, _) => Modifier::ScrollLock,
        (NamedKey::NumLock, _) => Modifier::NumLock,
        (NamedKey::Shift, PhysicalKey::Code(KeyCode::ShiftRight)) => Modifier::ShiftRight,
        (NamedKey::Shift, _) => Modifier::ShiftLeft,
        (NamedKey::Control, PhysicalKey::Code(KeyCode::ControlRight)) => Modifier::ControlRight,
        (NamedKey::Control, _) => Modifier::ControlLeft,
        (NamedKey::Alt | NamedKey::AltGraph, PhysicalKey::Code(KeyCode::AltRight)) => {
            Modifier::AltRight
        }
        (NamedKey::Alt | NamedKey::AltGraph, _) => Modifier::AltLeft,
        (NamedKey::Super | NamedKey::Meta, PhysicalKey::Code(KeyCode::SuperRight)) => {
            Modifier::SuperRight
        }
        (NamedKey::Super | NamedKey::Meta, _) => Modifier::SuperLeft,
        _ => return None,
    })
}

fn named_key(key: NamedKey) -> Option<Key> {
    Some(match key {
        NamedKey::Escape => Key::Escape,
        NamedKey::Enter => Key::Enter,
        NamedKey::Tab => Key::Tab,
        NamedKey::Backspace => Key::Backspace,
        NamedKey::ArrowUp => Key::ArrowUp,
        NamedKey::ArrowDown => Key::ArrowDown,
        NamedKey::ArrowLeft => Key::ArrowLeft,
        NamedKey::ArrowRight => Key::ArrowRight,
        NamedKey::Home => Key::Home,
        NamedKey::End => Key::End,
        NamedKey::PageUp => Key::PageUp,
        NamedKey::PageDown => Key::PageDown,
        NamedKey::Insert => Key::Insert,
        NamedKey::Delete => Key::Delete,
        NamedKey::F1 => Key::F1,
        NamedKey::F2 => Key::F2,
        NamedKey::F3 => Key::F3,
        NamedKey::F4 => Key::F4,
        NamedKey::F5 => Key::F5,
        NamedKey::F6 => Key::F6,
        NamedKey::F7 => Key::F7,
        NamedKey::F8 => Key::F8,
        NamedKey::F9 => Key::F9,
        NamedKey::F10 => Key::F10,
        NamedKey::F11 => Key::F11,
        NamedKey::F12 => Key::F12,
        _ => return None,
    })
}

fn base_layout_char(key: egui::Key) -> Option<char> {
    Some(match key {
        egui::Key::Space => ' ',
        egui::Key::Comma => ',',
        egui::Key::Period => '.',
        egui::Key::Semicolon => ';',
        egui::Key::Backslash => '\\',
        egui::Key::Slash => '/',
        egui::Key::OpenBracket => '[',
        egui::Key::CloseBracket => ']',
        egui::Key::Backtick => '`',
        egui::Key::Quote => '\'',
        egui::Key::Minus => '-',
        egui::Key::Equals => '=',
        other => match normalized_key(other) {
            Key::Character(ch) => ch,
            _ => return None,
        },
    })
}

impl PressAnchor {
    fn gap(events: &[Event], index: usize) -> Option<Self> {
        let legacy = GapPosition::capture(events, index, false);
        let ordered = GapPosition::capture(events, index, true);
        if legacy.is_none() && ordered.is_none() {
            return None;
        }
        Some(Self::Gap(Box::new(GapAnchors { legacy, ordered })))
    }

    fn locate(&self, events: &[Event], ordered: bool) -> Option<usize> {
        match self {
            Self::Event(event) => event.locate(events),
            Self::Gap(anchors) => {
                if ordered {
                    anchors.ordered.as_ref()?.locate(events, true)
                } else {
                    anchors.legacy.as_ref()?.locate(events, false)
                }
            }
        }
    }
}

impl GapPosition {
    fn capture(events: &[Event], index: usize, ordered: bool) -> Option<Self> {
        // A key lacking a GUI event needs a surviving neighbor on each
        // available side. In event-reporting modes modifier keys and key
        // releases can have wire bytes of their own.
        let left = match events[..index]
            .iter()
            .rposition(|event| !gap_ignores(event, ordered))
        {
            Some(index) => Some(EventPosition::neighbor(events, index)?),
            None => None,
        };
        let right = match events[index..]
            .iter()
            .position(|event| !gap_ignores(event, ordered))
        {
            Some(offset) => Some(EventPosition::neighbor(events, index + offset)?),
            None => None,
        };
        Some(Self { left, right })
    }

    fn locate(&self, events: &[Event], ordered: bool) -> Option<usize> {
        let first = match &self.left {
            Some(event) => event.locate(events)? + 1,
            None => 0,
        };
        let last = match &self.right {
            Some(event) => event.locate(events)?,
            None => events.len(),
        };
        (first <= last
            && events[first..last]
                .iter()
                .all(|event| gap_ignores(event, ordered)))
        .then_some(last)
    }
}

fn gap_ignores(event: &Event, ordered: bool) -> bool {
    match event {
        Event::Key { key, pressed, .. } => !ordered && (!pressed || is_modifier_only_key(*key)),
        Event::ModifiersChanged(_)
        | Event::WindowFocused(_)
        | Event::PointerMoved(_)
        | Event::PointerGone => true,
        _ => false,
    }
}

impl EventPosition {
    fn neighbor(events: &[Event], index: usize) -> Option<Self> {
        match events.get(index)? {
            Event::Key { .. } => Self::capture(events, index),
            Event::Text(text) if text.len() <= 4 => Self::capture(events, index),
            _ => None,
        }
    }

    fn capture(events: &[Event], index: usize) -> Option<Self> {
        let identity = match &events[index] {
            &Event::Key {
                key,
                physical_key,
                pressed,
                modifiers,
                ..
            } => EventIdentity::Key {
                key,
                physical_key,
                pressed,
                modifiers,
            },
            Event::Text(text) => EventIdentity::Text(SmallVec::from_slice(text.as_bytes())),
            event => EventIdentity::Clipboard(clipboard_key(event)?),
        };
        let ordinal = events[..index]
            .iter()
            .filter(|other| identity.matches(other))
            .count();
        let occurrences = events[index..]
            .iter()
            .filter(|other| identity.matches(other))
            .count()
            + ordinal;
        Some(Self {
            identity,
            ordinal,
            occurrences,
        })
    }

    fn locate(&self, events: &[Event]) -> Option<usize> {
        let mut candidates = events
            .iter()
            .enumerate()
            .filter_map(|(index, event)| self.identity.matches(event).then_some(index));
        let index = candidates.nth(self.ordinal)?;
        // If a filter changed the number of identical events, their ordinal
        // no longer identifies which physical press survived.
        (self.ordinal + 1 + candidates.count() == self.occurrences).then_some(index)
    }
}

impl EventIdentity {
    fn matches(&self, event: &Event) -> bool {
        match (self, event) {
            (
                Self::Key {
                    key,
                    physical_key,
                    pressed,
                    modifiers,
                },
                Event::Key {
                    key: other_key,
                    physical_key: other_physical_key,
                    pressed: other_pressed,
                    modifiers: other_modifiers,
                    ..
                },
            ) => {
                // egui computes repeat after the native event was annotated.
                (key, physical_key, pressed, modifiers)
                    == (
                        other_key,
                        other_physical_key,
                        other_pressed,
                        other_modifiers,
                    )
            }
            (Self::Text(bytes), Event::Text(text)) => bytes.as_slice() == text.as_bytes(),
            (Self::Clipboard(key), event) => clipboard_key(event) == Some(*key),
            _ => false,
        }
    }
}

fn clipboard_key(event: &Event) -> Option<egui::Key> {
    match event {
        Event::Copy => Some(egui::Key::C),
        Event::Cut => Some(egui::Key::X),
        Event::Paste(_) => Some(egui::Key::V),
        _ => None,
    }
}

fn keypad_logical_key(key: &NativeKey) -> Key {
    match key {
        NativeKey::Named(key) => named_key(*key).unwrap_or(Key::Unidentified),
        NativeKey::Character(text) => text
            .chars()
            .next()
            .map_or(Key::Unidentified, Key::Character),
        _ => Key::Unidentified,
    }
}

fn keypad_position(code: KeyCode) -> Option<KeypadKey> {
    Some(match code {
        KeyCode::Numpad0 => KeypadKey::Digit(0),
        KeyCode::Numpad1 => KeypadKey::Digit(1),
        KeyCode::Numpad2 => KeypadKey::Digit(2),
        KeyCode::Numpad3 => KeypadKey::Digit(3),
        KeyCode::Numpad4 => KeypadKey::Digit(4),
        KeyCode::Numpad5 => KeypadKey::Digit(5),
        KeyCode::Numpad6 => KeypadKey::Digit(6),
        KeyCode::Numpad7 => KeypadKey::Digit(7),
        KeyCode::Numpad8 => KeypadKey::Digit(8),
        KeyCode::Numpad9 => KeypadKey::Digit(9),
        KeyCode::NumpadDecimal => KeypadKey::Decimal,
        KeyCode::NumpadComma => KeypadKey::Separator,
        KeyCode::NumpadDivide => KeypadKey::Divide,
        KeyCode::NumpadMultiply => KeypadKey::Multiply,
        KeyCode::NumpadSubtract => KeypadKey::Subtract,
        KeyCode::NumpadAdd => KeypadKey::Add,
        KeyCode::NumpadEnter => KeypadKey::Enter,
        KeyCode::NumpadEqual => KeypadKey::Equal,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::NativeKeypadEvent;
    use egui::{Key, Modifiers};

    fn capture_keypads(input: &egui::RawInput, keys: Vec<NativeKeypadEvent>) -> FrameKeyboard {
        FrameKeyboard::capture(
            input,
            NativeKeyboardAnnotations {
                events: keys
                    .into_iter()
                    .map(|pad| NativeKeyEvent {
                        phase: NativeKeyPhase::Press,
                        first_event: pad.first_event,
                        event_count: pad.event_count,
                        physical_key: PhysicalKey::Code(pad.key_code),
                        modifiers: pad.modifiers,
                        super_key: false,
                        caps_lock: false,
                        num_lock: pad.numeric_layer,
                        kind: NativeKeyKind::Keypad(pad),
                    })
                    .collect(),
            },
            false,
        )
    }

    fn key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn native(key_code: KeyCode, first_event: usize, event_count: usize) -> NativeKeypadEvent {
        NativeKeypadEvent {
            key_code,
            first_event,
            event_count,
            numeric_layer: false,
            center: false,
            logical_key: NativeKey::Named(NamedKey::Enter),
            modifiers: Modifiers::NONE,
        }
    }

    fn named_press(named: NamedKey, code: KeyCode, event_count: usize) -> NativeKeyEvent {
        NativeKeyEvent {
            first_event: 0,
            event_count,
            physical_key: PhysicalKey::Code(code),
            phase: NativeKeyPhase::Press,
            kind: NativeKeyKind::Named(named),
            modifiers: Modifiers::NONE,
            super_key: false,
            caps_lock: false,
            num_lock: false,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn codex_image_paste_replaces_the_native_kitty_gap_once() {
        let mut events = vec![key(Key::Enter)];
        let paste = NativeKeyEvent {
            kind: NativeKeyKind::Text(eframe::NativeTextKeyEvent {
                base: 'v',
                shifted: None,
                direct: Some('v'),
                physical_key: Some(Key::V),
            }),
            modifiers: Modifiers::CTRL,
            ..named_press(NamedKey::Space, KeyCode::KeyV, 0)
        };
        let enter = named_press(NamedKey::Enter, KeyCode::Enter, 1);
        let mut keyboard = NativeKeyboardAnnotations {
            events: smallvec::smallvec![paste, enter],
        };
        FrameKeyboard::restore_codex_paste(&mut events, &mut keyboard, || false);
        assert_eq!(events.len(), 1);
        FrameKeyboard::restore_codex_paste(&mut events, &mut keyboard, || true);
        assert_eq!(events.len(), 2);
        assert_eq!(keyboard.events[1].first_event, 1);
        let raw = egui::RawInput {
            focused: true,
            events,
            ..Default::default()
        };
        let frame = FrameKeyboard::capture(&raw, keyboard, false);
        // Host EditPaste consumed V, leaving only the following Enter.
        let remaining = frame.route(&raw.events[1..], false, KITTY_REPORT_EVENT_TYPES);
        assert!(remaining.iter().all(|press| !press.before_event));
    }

    fn encode_batch(flags: u16, events: Vec<Event>, annotations: Vec<NativeKeyEvent>) -> Vec<u8> {
        let raw = egui::RawInput {
            focused: true,
            events,
            ..Default::default()
        };
        let batch = FrameKeyboard::capture(
            &raw,
            NativeKeyboardAnnotations {
                events: annotations.into_iter().collect(),
            },
            false,
        );
        let routed = batch.route(&raw.events, false, flags);
        let renderer = crate::ui::TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let mut bytes = Vec::new();
        renderer.handle_keyboard_input_with_native_keys(
            &routed,
            &mut bytes,
            &Default::default(),
            false,
            flags,
            false,
            0,
            0,
            false,
            false,
            false,
            true,
            false,
            &raw.events,
        );
        bytes
    }

    #[test]
    fn kitty_extended_function_keys_use_one_report_with_or_without_native_metadata() {
        for (index, (named, logical)) in EXTENDED_FUNCTION_KEYS.into_iter().enumerate() {
            let number = index + 13;
            assert_eq!(logical.name(), format!("F{number}"));
            assert_eq!(format!("{named:?}"), logical.name());
            let expected = format!("\x1b[{}u", 57363 + number);
            assert_eq!(
                encode_batch(4, vec![key(logical)], vec![]),
                expected.as_bytes()
            );
            let press = named_press(named, KeyCode::F13, 1);
            for flags in [0, 1, 2, 4, 8, 16, 31] {
                let bytes = encode_batch(flags, vec![key(logical)], vec![press.clone()]);
                assert_eq!(
                    bytes,
                    if matches!(flags, 0 | 16) {
                        &[][..]
                    } else {
                        expected.as_bytes()
                    }
                );
            }
        }
    }

    #[test]
    fn kitty_physical_repeat_and_release_keep_the_initial_key_and_event_locks() {
        let press = NativeKeyEvent {
            physical_key: PhysicalKey::Unidentified(winit::keyboard::NativeKeyCode::Xkb(0)),
            ..named_press(NamedKey::F35, KeyCode::F35, 1)
        };
        let repeat = NativeKeyEvent {
            first_event: 1,
            phase: NativeKeyPhase::Repeat,
            modifiers: Modifiers::CTRL,
            kind: NativeKeyKind::Named(NamedKey::F20),
            ..press.clone()
        };
        let release = NativeKeyEvent {
            first_event: 2,
            phase: NativeKeyPhase::Release,
            kind: NativeKeyKind::Release,
            caps_lock: true,
            ..repeat.clone()
        };
        let mut up = key(Key::F35);
        if let Event::Key { pressed, .. } = &mut up {
            *pressed = false;
        }
        let events = vec![key(Key::F35), key(Key::F20), up];
        assert_eq!(
            encode_batch(
                3,
                events.clone(),
                vec![press, repeat.clone(), release.clone()]
            ),
            b"\x1b[57398u\x1b[57398;5:2u\x1b[57398;69:3u"
        );
        let repeat = NativeKeyEvent {
            first_event: 0,
            ..repeat
        };
        let release = NativeKeyEvent {
            first_event: 1,
            ..release
        };
        assert!(encode_batch(3, events[1..].to_vec(), vec![repeat, release]).is_empty());
    }

    #[test]
    fn kitty_same_flags_after_protocol_or_screen_reset_retire_held_keys() {
        let mut terminal = crate::terminal::TerminalState::new(8, 2);
        terminal.process_input(b"\x1b[=2u");
        let mut state = KittyKeyboardState::default();
        for transition in [
            b"\x1b[>1u\x1b[<u".as_slice(),
            b"\x1b[?1049h\x1b[?1049l",
            b"\x1bc\x1b[=2u",
            b"\x1bc\x1b[=2u",
        ] {
            let (flags, generation) = terminal.keyboard_report_state();
            state.begin_batch("pane", flags, generation, true);
            terminal.process_input(b"output");
            assert!(state.targets("pane", terminal.keyboard_report_state().1));
            terminal.process_input(transition);
            let (flags, generation) = terminal.keyboard_report_state();
            assert_eq!(flags, 2);
            assert!(!state.targets("pane", generation));
        }
    }

    #[test]
    fn kitty_system_keys_without_egui_events_preserve_order_and_menu_negotiation() {
        let encode = |flags| {
            let mut annotations = Vec::new();
            for (named, code) in [
                (NamedKey::PrintScreen, KeyCode::PrintScreen),
                (NamedKey::Pause, KeyCode::Pause),
                (NamedKey::ContextMenu, KeyCode::ContextMenu),
            ] {
                let mut press = named_press(named, code, 0);
                if named == NamedKey::ContextMenu {
                    press.modifiers = Modifiers::CTRL;
                }
                annotations.push(press.clone());
                annotations.push(NativeKeyEvent {
                    phase: NativeKeyPhase::Release,
                    kind: NativeKeyKind::Release,
                    ..press
                });
            }
            encode_batch(flags, vec![], annotations)
        };
        assert!(encode(0).is_empty());
        assert!(encode(16).is_empty());
        assert_eq!(encode(4), b"\x1b[57361u\x1b[57362u\x1b[29;5~");
        assert_eq!(encode(1), b"\x1b[57361u\x1b[57362u\x1b[57363;5u");
        assert_eq!(
            encode(2),
            b"\x1b[57361u\x1b[57361;1:3u\x1b[57362u\x1b[57362;1:3u\x1b[57363;5u\x1b[57363;5:3u"
        );
    }

    #[test]
    fn kitty_plain_text_repeats_are_text_and_only_accepted_text_gets_a_release() {
        let encode = |flags, value: &str, direct, caps_lock| {
            let press = NativeKeyEvent {
                kind: NativeKeyKind::Text(eframe::NativeTextKeyEvent {
                    base: 'a',
                    shifted: Some('A'),
                    direct,
                    physical_key: Some(Key::A),
                }),
                caps_lock,
                modifiers: Modifiers::SHIFT,
                ..named_press(NamedKey::Space, KeyCode::KeyA, 2)
            };
            let repeat = NativeKeyEvent {
                first_event: 2,
                phase: NativeKeyPhase::Repeat,
                ..press.clone()
            };
            let release = NativeKeyEvent {
                first_event: 4,
                event_count: 0,
                phase: NativeKeyPhase::Release,
                kind: NativeKeyKind::Release,
                num_lock: true,
                ..press.clone()
            };
            encode_batch(
                flags,
                vec![
                    key(Key::A),
                    Event::Text(value.into()),
                    key(Key::A),
                    Event::Text(value.into()),
                ],
                vec![press, repeat, release],
            )
        };
        assert_eq!(encode(0, "A", Some('A'), false), b"AA");
        assert_eq!(encode(2, "A", Some('A'), false), b"AA\x1b[97;130:3u");
        assert_eq!(encode(6, "A", Some('A'), false), b"AA\x1b[97:65;130:3u");
        assert_eq!(encode(2, "a", Some('a'), true), b"aa\x1b[97;194:3u");
        assert_eq!(encode(6, "Á", None, false), "ÁÁ".as_bytes());
        assert_eq!(
            encode(6, "A\u{301}", Some('A'), false),
            "A\u{301}A\u{301}".as_bytes()
        );
        assert!(encode(6, "\x1b", Some('A'), false).is_empty());
    }

    #[test]
    fn kitty_alternate_only_retains_layout_and_lock_metadata_on_shortcuts() {
        let press = NativeKeyEvent {
            kind: NativeKeyKind::Text(eframe::NativeTextKeyEvent {
                base: 'ф',
                shifted: None,
                direct: Some('ф'),
                physical_key: Some(Key::A),
            }),
            modifiers: Modifiers::CTRL,
            ..named_press(NamedKey::Space, KeyCode::KeyA, 1)
        };
        let f3 = NativeKeyEvent {
            first_event: 1,
            caps_lock: true,
            modifiers: Modifiers::CTRL,
            ..named_press(NamedKey::F3, KeyCode::F3, 1)
        };
        assert_eq!(
            encode_batch(4, vec![key(Key::A), key(Key::F3)], vec![press, f3]),
            b"\x1b[1092::97;5u\x1b[13;69~"
        );
    }

    #[test]
    fn keypad_projection_keeps_adjacent_main_and_keypad_enter_distinct() {
        let raw = egui::RawInput {
            focused: true,
            events: vec![key(Key::Enter), key(Key::Enter), key(Key::Enter)],
            ..Default::default()
        };
        let events = &mut raw.events.clone();
        if let Event::Key { repeat, .. } = &mut events[1] {
            *repeat = true;
        }
        let batch = || capture_keypads(&raw, vec![native(KeyCode::NumpadEnter, 1, 1)]);
        assert_eq!(
            batch().route(events, true, 0).as_slice(),
            &[RoutedKeyPress {
                event: 1,
                text: None,
                encoding: NativeKeyEncoding::Application(*b"\x1bOM"),
                before_event: false,
            }]
        );
        assert!(batch().route(&events[1..], true, 0).is_empty());
    }

    #[test]
    fn keypad_projection_pairs_only_the_native_press_text() {
        let raw = egui::RawInput {
            focused: true,
            events: vec![
                key(Key::Plus),
                Event::Text("+".into()),
                Event::Text("+".into()),
            ],
            ..Default::default()
        };
        let batch = || capture_keypads(&raw, vec![native(KeyCode::NumpadAdd, 0, 2)]);
        assert_eq!(
            batch().route(&raw.events, true, 0).as_slice(),
            &[RoutedKeyPress {
                event: 0,
                text: Some(1),
                encoding: NativeKeyEncoding::Application(*b"\x1bOk"),
                before_event: false,
            }]
        );
        let remaining = [raw.events[0].clone(), raw.events[2].clone()];
        assert!(batch().route(&remaining, true, 0).is_empty());
        assert!(batch().route(&raw.events, false, 0).is_empty());
    }

    #[test]
    fn keypad_projection_excludes_numeric_text_and_pre_blur_keys() {
        let raw = egui::RawInput {
            focused: true,
            events: vec![
                key(Key::Enter),
                Event::WindowFocused(false),
                Event::WindowFocused(true),
                key(Key::Num7),
                Event::Text("7".into()),
                key(Key::Num5),
            ],
            ..Default::default()
        };
        let mut digit = native(KeyCode::Numpad7, 3, 2);
        digit.numeric_layer = true;
        let mut center = native(KeyCode::Numpad5, 5, 1);
        center.center = true;
        let batch = capture_keypads(
            &raw,
            vec![native(KeyCode::NumpadEnter, 0, 1), digit, center],
        );
        assert_eq!(
            batch.route(&raw.events, false, 0).as_slice(),
            &[RoutedKeyPress {
                event: 5,
                text: None,
                encoding: NativeKeyEncoding::Center,
                before_event: false,
            }]
        );
    }

    #[test]
    fn kitty_projection_preserves_a_modified_keypad_press_without_an_egui_key() {
        let raw = egui::RawInput {
            focused: true,
            events: vec![
                key(Key::Enter),
                key(Key::ControlLeft),
                Event::ModifiersChanged(Modifiers::CTRL),
                Event::ModifiersChanged(Modifiers::NONE),
                key(Key::Home),
            ],
            ..Default::default()
        };
        let mut multiply = native(KeyCode::NumpadMultiply, 3, 0);
        multiply.logical_key = NativeKey::Character("*".into());
        multiply.modifiers = Modifiers::CTRL;
        let batch = || capture_keypads(&raw, vec![multiply.clone()]);
        let filtered = [key(Key::Enter), key(Key::Home)];
        assert_eq!(
            batch().route(&filtered, true, 1).as_slice(),
            &[RoutedKeyPress {
                event: 1,
                text: None,
                encoding: NativeKeyEncoding::Kitty(b"\x1b[57411;5u".to_vec()),
                before_event: true,
            }]
        );
        assert!(batch().route(&filtered[1..], true, 1).is_empty());
        assert!(batch().route(&filtered, true, 0).is_empty());
    }

    #[test]
    fn kitty_projection_keeps_numeric_text_only_with_disambiguation() {
        let raw = egui::RawInput {
            focused: true,
            events: vec![key(Key::Num7), Event::Text("7".into())],
            ..Default::default()
        };
        let mut digit = native(KeyCode::Numpad7, 0, 2);
        digit.logical_key = NativeKey::Character("7".into());
        digit.numeric_layer = true;
        let batch = || capture_keypads(&raw, vec![digit.clone()]);
        assert!(batch().route(&raw.events, true, 1).is_empty());
        assert_eq!(
            batch().route(&raw.events, true, 24).as_slice(),
            &[RoutedKeyPress {
                event: 0,
                text: Some(1),
                encoding: NativeKeyEncoding::Kitty(b"\x1b[57406;129;55u".to_vec()),
                before_event: false,
            }]
        );
    }

    #[test]
    fn kitty_projection_pairs_printable_text_with_its_own_press() {
        let raw = egui::RawInput {
            focused: true,
            events: vec![
                key(Key::A),
                Event::Text("A".into()),
                key(Key::F3),
                Event::Text("A".into()),
                key(Key::Num3),
                Event::Text("#".into()),
            ],
            ..Default::default()
        };
        let a = NativeKeyEvent {
            phase: NativeKeyPhase::Press,
            first_event: 0,
            event_count: 2,
            kind: NativeKeyKind::Text(eframe::NativeTextKeyEvent {
                base: 'a',
                shifted: None,
                direct: Some('a'),
                physical_key: Some(Key::A),
            }),
            physical_key: PhysicalKey::Code(KeyCode::KeyA),
            modifiers: Modifiers::NONE,
            super_key: false,
            caps_lock: true,
            num_lock: false,
        };
        let hash = NativeKeyEvent {
            first_event: 4,
            kind: NativeKeyKind::Text(eframe::NativeTextKeyEvent {
                base: '3',
                shifted: Some('#'),
                direct: Some('#'),
                physical_key: Some(Key::Num3),
            }),
            physical_key: PhysicalKey::Code(KeyCode::Digit3),
            modifiers: Modifiers::SHIFT,
            caps_lock: false,
            ..a.clone()
        };
        let capture = || {
            FrameKeyboard::capture(
                &raw,
                NativeKeyboardAnnotations {
                    events: smallvec::smallvec![a.clone(), hash.clone()],
                },
                false,
            )
        };
        let flags = 4 | KITTY_REPORT_ALL_KEYS | KITTY_REPORT_ASSOCIATED_TEXT;
        let shifted = |event| RoutedKeyPress {
            event,
            text: Some(event + 1),
            encoding: NativeKeyEncoding::Kitty(b"\x1b[51:35;2;35u".to_vec()),
            before_event: false,
        };
        assert_eq!(
            capture().route(&raw.events, false, flags).as_slice(),
            &[
                RoutedKeyPress {
                    event: 0,
                    text: Some(1),
                    encoding: NativeKeyEncoding::Kitty(b"\x1b[97;65;65u".to_vec()),
                    before_event: false,
                },
                shifted(4),
            ],
        );
        // A filter claimed Key(A). Suppress its Text(A) only, keeping the
        // independent Text(A) and the later shifted digit in their places.
        assert_eq!(
            capture().route(&raw.events[1..], false, flags).as_slice(),
            &[
                RoutedKeyPress {
                    event: 0,
                    text: None,
                    encoding: NativeKeyEncoding::SuppressText,
                    before_event: false,
                },
                shifted(3),
            ],
        );
        assert!(capture().route(&raw.events, false, 1).is_empty());
    }

    #[test]
    fn restored_host_pastes_keep_their_own_text_and_are_consumed_once() {
        let modifiers = Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Modifiers::NONE
        };
        let mut batch = FrameKeyboard::default();
        let mut events = vec![
            Event::Paste("中文路径".into()),
            Event::Copy,
            Event::Paste("a\nb".into()),
        ];
        batch.normalize_clipboard_shortcuts(&mut events, modifiers, true, true, false);
        assert!(!batch.is_empty());
        assert_eq!(batch.take_host_paste(&events, 1), None);
        assert_eq!(batch.take_host_paste(&events, 2).as_deref(), Some("a\nb"));
        assert_eq!(batch.take_host_paste(&events, 2), None);
        assert_eq!(
            batch.take_host_paste(&events, 0).as_deref(),
            Some("中文路径")
        );
        assert!(batch.is_empty());
    }

    #[test]
    fn host_paste_never_crosses_owners_or_ambiguous_keys() {
        let mods = Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Modifiers::NONE
        };
        let mut batch = FrameKeyboard::default();
        let mut events = vec![Event::Paste("one".into()), Event::Paste("two".into())];
        batch.normalize_clipboard_shortcuts(&mut events, mods, true, true, false);
        let mut previous = FrameKeyboard::default();
        let mut copy = vec![Event::Copy, Event::Paste("stale".into())];
        previous.normalize_clipboard_shortcuts(&mut copy, mods, true, true, false);
        previous.discard_host_pastes();
        assert_eq!(previous.take_host_paste(&copy, 1), None);
        events.remove(0);
        assert_eq!(batch.take_host_paste(&events, 0), None);
        for (shift, ui, restore) in [
            (false, false, true),
            (true, true, true),
            (true, false, false),
        ] {
            let mut events = vec![Event::Paste("editor".into())];
            batch.normalize_clipboard_shortcuts(
                &mut events,
                Modifiers { shift, ..mods },
                restore,
                true,
                ui,
            );
            assert!(matches!(&events[..], [Event::Paste(_)]));
            assert!(batch.is_empty());
        }
        let mut events = vec![Event::Paste("old".into()), Event::WindowFocused(false)];
        batch.normalize_clipboard_shortcuts(&mut events, mods, true, false, false);
        assert!(batch.is_empty());
    }

    #[test]
    fn palette_paste_follows_a_unique_native_press_across_terminal_normalization() {
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        let capture = |text: &str, phase, preserve, ui| {
            let input = egui::RawInput {
                focused: true,
                events: vec![key(Key::P), Event::Paste(text.into())],
                ..Default::default()
            };
            let press = NativeKeyEvent {
                kind: NativeKeyKind::Text(eframe::NativeTextKeyEvent {
                    base: 'v',
                    shifted: None,
                    direct: Some('v'),
                    physical_key: Some(Key::V),
                }),
                first_event: 1,
                modifiers: ctrl,
                phase,
                ..named_press(NamedKey::Space, KeyCode::KeyV, 1)
            };
            let mut batch = FrameKeyboard::capture(
                &input,
                NativeKeyboardAnnotations {
                    events: smallvec::smallvec![press],
                },
                false,
            );
            let mut events = input.events;
            batch.normalize_clipboard_shortcuts(&mut events, ctrl, true, preserve, ui);
            (batch, events)
        };
        for preserve in [true, false] {
            let (mut batch, mut events) = capture("查询", NativeKeyPhase::Press, preserve, false);
            assert_eq!(batch.take_host_paste(&events, 1), None);
            events.insert(0, Event::WindowFocused(true));
            assert_eq!(batch.take_palette_paste(&events), Some((2, "查询".into())));
            assert_eq!(batch.take_palette_paste(&events), None);
            let (mut batch, mut events) = capture("查询", NativeKeyPhase::Press, preserve, false);
            events.push(events[1].clone());
            assert_eq!(batch.take_palette_paste(&events), None);
        }
        let oversized = "x".repeat(crate::command_palette::MAX_PALETTE_QUERY_BYTES + 1);
        for (mut batch, events) in [
            capture(&oversized, NativeKeyPhase::Press, false, false),
            capture("repeat", NativeKeyPhase::Repeat, false, false),
            capture("other", NativeKeyPhase::Press, false, true),
        ] {
            assert_eq!(batch.take_palette_paste(&events), None);
        }
    }

    #[test]
    fn layout_shortcuts_follow_only_surviving_restored_presses() {
        let input = egui::RawInput {
            focused: true,
            events: vec![Event::Copy],
            ..Default::default()
        };
        let modifiers = Modifiers {
            ctrl: true,
            command: true,
            shift: true,
            ..Modifiers::NONE
        };
        let press = NativeKeyEvent {
            kind: NativeKeyKind::Text(eframe::NativeTextKeyEvent {
                base: 'с',
                shifted: Some('С'),
                direct: Some('С'),
                physical_key: Some(Key::C),
            }),
            modifiers,
            ..named_press(NamedKey::Space, KeyCode::KeyC, 1)
        };
        let mut batch = FrameKeyboard::capture(
            &input,
            NativeKeyboardAnnotations {
                events: smallvec::smallvec![press],
            },
            false,
        );
        let mut events = input.events;
        assert!(batch.layout_shortcuts(&events).is_empty());
        batch.normalize_clipboard_shortcuts(&mut events, modifiers, true, false, false);
        events.insert(0, key(Key::F3));
        assert_eq!(batch.layout_shortcuts(&events).as_slice(), &[(1, 'с')]);
        events.push(events[1].clone());
        assert!(batch.layout_shortcuts(&events).is_empty());
        assert!(batch.layout_shortcuts(&[]).is_empty());
    }

    #[test]
    fn kitty_copy_annotation_is_projected_only_for_an_admitted_shortcut() {
        let input = egui::RawInput {
            focused: true,
            events: vec![Event::Copy],
            ..Default::default()
        };
        let modifier = Modifiers {
            ctrl: true,
            command: true,
            ..Modifiers::NONE
        };
        let key = NativeKeyEvent {
            first_event: 0,
            event_count: 1,
            physical_key: PhysicalKey::Code(KeyCode::KeyC),
            phase: NativeKeyPhase::Press,
            kind: NativeKeyKind::Text(eframe::NativeTextKeyEvent {
                base: 'c',
                shifted: None,
                direct: Some('c'),
                physical_key: Some(Key::C),
            }),
            modifiers: modifier,
            super_key: false,
            caps_lock: false,
            num_lock: false,
        };
        for ui in [true, false] {
            let mut batch = FrameKeyboard::capture(
                &input,
                NativeKeyboardAnnotations {
                    events: smallvec::smallvec![key.clone()],
                },
                false,
            );
            let mut admitted = input.events.clone();
            batch.normalize_clipboard_shortcuts(&mut admitted, modifier, true, false, ui);
            let keys = batch.route(&admitted, false, 3);
            if ui {
                assert!(keys.is_empty());
            } else {
                assert!(
                    matches!(&keys[0].encoding, NativeKeyEncoding::Lifecycle(event)
                    if event.physical_key == PhysicalKey::Code(KeyCode::KeyC))
                );
            }
        }
    }
}
