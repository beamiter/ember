// Input handling module

use super::events::build_keybinding_string;
use super::state::TerminalApp;
use crate::search::FindStep;
use crate::{clipboard::TerminalPaste, config, keybindings, layout};
use eframe::egui;
use jterm_core::terminal_find::FindCopy;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptFillEnterKeyRoute {
    Pass,
    Confirm,
    Suppress,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PromptFillEnterLatch {
    #[default]
    Idle,
    Held,
    // Backends can synthesize key-up on blur and mislabel a held repeat as a
    // fresh press on refocus. Require an observed focused release. If key-up
    // was lost, one press/release cycle may be swallowed to recover.
    AwaitingRelease,
}

/// Optional mouse controls must not bypass a still-owned confirming Enter.
/// This is separate from native keyboard/mouse admission: Ctrl+C and ordinary
/// terminal gestures keep their existing routing while a recall key is held.
pub(crate) fn chat_controls_allow_enter_state(down: bool, latch: PromptFillEnterLatch) -> bool {
    !down && latch == PromptFillEnterLatch::Idle
}

/// Keep the physical confirming key owned until release. Repeat must not
/// become a shell Enter merely because the picker disappeared after filling.
fn route_prompt_fill_enter_key(
    latch: &mut PromptFillEnterLatch,
    event: &egui::Event,
    owned_frame: bool,
) -> PromptFillEnterKeyRoute {
    match event {
        egui::Event::WindowFocused(false) => {
            if *latch == PromptFillEnterLatch::Held {
                *latch = PromptFillEnterLatch::AwaitingRelease;
            }
            PromptFillEnterKeyRoute::Pass
        }
        egui::Event::Key {
            key: egui::Key::Enter,
            pressed: false,
            ..
        } if *latch != PromptFillEnterLatch::Idle => {
            *latch = PromptFillEnterLatch::Idle;
            PromptFillEnterKeyRoute::Suppress
        }
        egui::Event::Key {
            key: egui::Key::Enter,
            pressed: true,
            repeat,
            ..
        } => {
            match *latch {
                PromptFillEnterLatch::Held => return PromptFillEnterKeyRoute::Suppress,
                PromptFillEnterLatch::AwaitingRelease => return PromptFillEnterKeyRoute::Suppress,
                PromptFillEnterLatch::Idle => {}
            }
            if owned_frame {
                *latch = PromptFillEnterLatch::Held;
                if *repeat {
                    PromptFillEnterKeyRoute::Suppress
                } else {
                    PromptFillEnterKeyRoute::Confirm
                }
            } else {
                PromptFillEnterKeyRoute::Pass
            }
        }
        _ => PromptFillEnterKeyRoute::Pass,
    }
}

fn route_prompt_fill_enter_event(
    latch: &mut PromptFillEnterLatch,
    event: &egui::Event,
    owned_frame: bool,
    loses_focus: bool,
) -> PromptFillEnterKeyRoute {
    if loses_focus
        && *latch != PromptFillEnterLatch::Idle
        && matches!(
            event,
            egui::Event::Key {
                key: egui::Key::Enter,
                pressed: false,
                ..
            }
        )
    {
        *latch = PromptFillEnterLatch::AwaitingRelease;
        PromptFillEnterKeyRoute::Suppress
    } else {
        route_prompt_fill_enter_key(latch, event, owned_frame)
    }
}

/// Observe Enter before any modal consumes its opener. A later mouse-driven
/// prompt fill must still be able to claim a key held in the previous modal.
pub(crate) fn track_prompt_fill_enter(
    down: &mut bool,
    latch: &mut PromptFillEnterLatch,
    events: &mut Vec<egui::Event>,
) {
    let loses_focus = events
        .iter()
        .any(|event| matches!(event, egui::Event::WindowFocused(false)));
    events.retain_mut(|event| {
        match event {
            egui::Event::Key {
                key: egui::Key::Enter,
                pressed: true,
                repeat,
                ..
            } => {
                // Repeat metadata may reset on blur; the passive held state
                // must outlive both the old modal and the focus transition.
                *repeat |= *down;
                *down = true;
            }
            egui::Event::Key {
                key: egui::Key::Enter,
                pressed: false,
                ..
            } if !loses_focus => *down = false,
            _ => {}
        }
        route_prompt_fill_enter_event(latch, event, false, loses_focus)
            == PromptFillEnterKeyRoute::Pass
    });
}

/// Claimed repeats belong to neither the PTY nor an egui button that happens
/// to gain focus after a recall. Preserve every unrelated event unchanged.
pub(crate) fn guard_prompt_fill_enter(
    ctx: &egui::Context,
    down: &mut bool,
    latch: &mut PromptFillEnterLatch,
    events: &mut Vec<egui::Event>,
) {
    let before = events.len();
    track_prompt_fill_enter(down, latch, events);
    if events.len() != before {
        ctx.input_mut(|input| sync_picker_keys(&mut input.events, events));
    }
}

fn claim_prompt_fill_enter(down: bool, latch: &mut PromptFillEnterLatch) {
    if down && *latch == PromptFillEnterLatch::Idle {
        *latch = PromptFillEnterLatch::Held;
    }
}

/// Modal routing only removes key events. The PTY's frame copy can
/// already have discarded IME input that the editor still needs. Preserve
/// all editor events and their order, including a commit before Enter.
fn sync_picker_keys(editor: &mut Vec<egui::Event>, routed: &[egui::Event]) {
    let key = |event: &egui::Event| match event {
        egui::Event::Key {
            key,
            pressed,
            modifiers,
            ..
        } => Some((*key, *pressed, *modifiers)),
        _ => None,
    };
    let mut remaining = routed.iter().filter_map(key).peekable();
    editor.retain(|event| key(event).is_none_or(|id| remaining.next_if_eq(&id).is_some()));
}

fn modified_picker_enter(event: &egui::Event) -> bool {
    matches!(event, egui::Event::Key {
        key: egui::Key::Enter, pressed: true, modifiers, ..
    } if !modifiers.is_none())
}

pub(super) fn history_picker_window_id(opening_id: u64) -> egui::Id {
    egui::Id::new(("Command History", opening_id))
}

// The PTY copy has already dropped IME events. Inspect the editor stream
// without removing an edit or changing the physical Enter latch. A commit
// before the press is a finished edit; one after it belongs to the IME.
#[derive(Default)]
struct HistoryEditGuard {
    unfocused: bool,
    block_filters: bool,
    modified_enter: bool,
    candidates: Vec<usize>,
}

impl HistoryEditGuard {
    fn boundary(event: &egui::Event) -> bool {
        matches!(
            event,
            egui::Event::Key {
                key: egui::Key::Enter,
                pressed: false,
                ..
            } | egui::Event::WindowFocused(false)
        )
    }

    fn from_editor(events: &[egui::Event]) -> Self {
        use egui::{Event, Key};
        let mut guard = Self::default();
        for (index, gesture) in events.split_inclusive(Self::boundary).enumerate() {
            let mut pressed = false;
            let mut candidate = false;
            for event in gesture {
                match event {
                    Event::Key {
                        key: Key::Enter,
                        pressed: true,
                        ..
                    } => pressed = true,
                    Event::Ime(_) if !crate::command_palette::ime_lifecycle(event) => {
                        guard.block_filters = true;
                        candidate |= pressed;
                    }
                    _ => {}
                }
            }
            if candidate {
                guard.candidates.push(index);
            } else {
                guard.modified_enter |= gesture.iter().any(modified_picker_enter);
            }
        }
        guard
    }
}

fn history_toolbar_shortcut(event: &egui::Event) -> bool {
    use egui::{Event, Key, Modifiers};
    matches!(
        event,
        Event::Key {
            key: Key::F2 | Key::F3 | Key::F4 | Key::F5 | Key::F6 | Key::F7,
            modifiers: Modifiers::NONE,
            pressed: true,
            ..
        }
    )
}

fn history_focus_changes(events: &[egui::Event]) -> bool {
    events.iter().any(|event| {
        is_picker_page_key(event)
            || history_toolbar_shortcut(event)
            || matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Tab,
                    pressed: true,
                    ..
                }
            )
    })
}

// A native shortcut can emit Text before or after Key. Reserve one matching
// text for every ordinary D press first, then remove at most one per Alt+D.
// Never remove IME commits or an unpaired ordinary text event.
fn remove_history_directory_text(events: &mut Vec<egui::Event>) {
    use egui::{Event, Key, Modifiers};
    let mut available: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, event)| {
            matches!(event, Event::Text(text) if text.eq_ignore_ascii_case("d")).then_some(i)
        })
        .collect();
    let mut removed = Vec::new();
    for shortcut in [false, true] {
        for (index, event) in events.iter().enumerate() {
            let Event::Key {
                key: Key::D,
                modifiers,
                pressed: true,
                ..
            } = event
            else {
                continue;
            };
            let eligible = if shortcut {
                *modifiers == Modifiers::ALT
            } else {
                *modifiers == Modifiers::NONE || *modifiers == Modifiers::SHIFT
            };
            if !eligible {
                continue;
            }
            if let Some(position) = available
                .iter()
                .enumerate()
                .min_by_key(|(_, text)| (index.abs_diff(**text), usize::from(**text < index)))
                .map(|(position, _)| position)
            {
                let text = available.remove(position);
                if shortcut {
                    removed.push(text);
                }
            }
        }
    }
    let mut index = 0;
    events.retain(|_| {
        let keep = !removed.contains(&index);
        index += 1;
        keep
    });
}

fn route_history_picker_frame(
    ctx: &egui::Context,
    picker: &mut Option<crate::history_picker::HistoryPickerState>,
    enter_held: &mut PromptFillEnterLatch,
    events: &mut Vec<egui::Event>,
    directory_shortcut: bool,
) -> bool {
    let before = events.len();
    // Pair shortcut text independently in the PTY and editor streams: IME
    // events may already be absent from the former.
    if directory_shortcut && picker.is_some() {
        ctx.input_mut(|input| remove_history_directory_text(&mut input.events));
    }
    let guard = if let Some(state) = picker.as_ref() {
        let mut guard = ctx.input(|input| HistoryEditGuard {
            unfocused: !input.focused,
            ..HistoryEditGuard::from_editor(&input.events)
        });
        if events.iter().any(|event| {
            history_toolbar_shortcut(event)
                || matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::D,
                        modifiers: egui::Modifiers::ALT,
                        ..
                    }
                )
        }) {
            let query = history_picker_window_id(state.opening_id()).with("query");
            guard.block_filters |= crate::edit_guard::has_preedit(ctx, query);
        }
        guard
    } else {
        HistoryEditGuard::default()
    };
    let owned = route_history_picker_input(picker, enter_held, events, &guard, directory_shortcut);
    if owned && events.len() != before {
        let editing = ctx.text_edit_focused();
        ctx.input_mut(|input| {
            // A plain Enter can still activate a focused button. A copy
            // gesture must never also toggle a checkbox or change pages.
            if editing
                || !guard.candidates.is_empty()
                || history_focus_changes(&input.events)
                || guard.modified_enter
                || (directory_shortcut
                    && input.events.iter().any(|event| {
                        matches!(
                            event,
                            egui::Event::Key {
                                key: egui::Key::D,
                                modifiers: egui::Modifiers::ALT,
                                pressed: true,
                                ..
                            }
                        )
                    }))
            {
                sync_picker_keys(&mut input.events, events);
            }
        });
    }
    owned
}

#[cfg(test)]
pub(super) fn route_history_picker_events(
    picker: &mut Option<crate::history_picker::HistoryPickerState>,
    enter_held: &mut PromptFillEnterLatch,
    events: &mut Vec<egui::Event>,
) -> bool {
    let guard = HistoryEditGuard::from_editor(events);
    route_history_picker_input(picker, enter_held, events, &guard, true)
}

fn route_history_picker_input(
    picker: &mut Option<crate::history_picker::HistoryPickerState>,
    enter_held: &mut PromptFillEnterLatch,
    events: &mut Vec<egui::Event>,
    guard: &HistoryEditGuard,
    directory_shortcut: bool,
) -> bool {
    let owned_frame = picker.is_some();
    if owned_frame && directory_shortcut {
        remove_history_directory_text(events);
    }
    // Tab and filter changes can move focus or change which row is first.
    // Don't fill a command before the user has seen the new selection.
    let changing_focus = owned_frame && history_focus_changes(events);
    // winit X11 emits synthetic releases before Focused(false), and egui
    // drops their synthetic flag. That whole frame is ambiguous: do not
    // release the confirming key into the PTY when the window regains focus.
    let loses_focus = events
        .iter()
        .any(|event| matches!(event, egui::Event::WindowFocused(false)));
    let mut gesture = 0;
    let changing_query = events.iter().any(|event| {
        matches!(
            event,
            egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Cut
        )
    });
    events.retain(|event| {
        gesture += usize::from(HistoryEditGuard::boundary(event));
        match route_prompt_fill_enter_event(enter_held, event, owned_frame, loses_focus) {
            PromptFillEnterKeyRoute::Confirm => {
                if guard.candidates.binary_search(&gesture).is_ok() {
                    return false;
                }
                if let Some(state) = picker.as_mut().filter(|_| !changing_focus && !loses_focus) {
                    if matches!(event, egui::Event::Key {modifiers, ..}
                        if modifiers.ctrl && !modifiers.alt && !modifiers.shift && !modifiers.mac_cmd)
                    {
                        state.request_copy();
                    } else if !guard.modified_enter {
                        state.request_confirm();
                    }
                }
                return false;
            }
            PromptFillEnterKeyRoute::Suppress => return false,
            PromptFillEnterKeyRoute::Pass => {}
        }
        // The confirming Enter can remain quarantined after the picker closes.
        // Every other key still belongs to the terminal when no picker owned
        // this batch, including Vim's completion and page-navigation chords.
        if !owned_frame {
            return true;
        }
        if let egui::Event::Key {
            key,
            modifiers,
            pressed: true,
            repeat,
            ..
        } = event
        {
            let ctrl_only = modifiers.ctrl && !modifiers.alt && !modifiers.shift;
            match key {
                egui::Key::D if directory_shortcut && *modifiers == egui::Modifiers::ALT => {
                    if !repeat && !loses_focus && !changing_focus && !changing_query && !guard.unfocused && !guard.block_filters {
                        if let Some(state) = picker.as_mut() { state.request_copy_directory(); }
                    }
                    return false;
                }
                egui::Key::Escape => *picker = None,
                egui::Key::ArrowUp => {
                    if let Some(state) = picker.as_mut() {
                        state.select_prev();
                    }
                    return false;
                }
                egui::Key::ArrowDown => {
                    if let Some(state) = picker.as_mut() {
                        state.select_next();
                    }
                    return false;
                }
                egui::Key::Home | egui::Key::End if *modifiers == egui::Modifiers::ALT => {
                    if let Some(state) = picker.as_mut() {
                        state.jump_to_boundary(*key == egui::Key::End);
                    }
                    return false;
                }
                _ if history_toolbar_shortcut(event) => {
                    // Refresh preserves the query and filter settings, even
                    // during composition. Only the toggles change filters.
                    let blocked = guard.block_filters && *key != egui::Key::F5;
                    if !repeat && !loses_focus && !guard.unfocused && !blocked {
                        if let Some(state) = picker.as_mut() {
                            match key {
                                egui::Key::F2 => state.toggle_failed(),
                                egui::Key::F3 => state.toggle_unique(),
                                egui::Key::F4 => state.toggle_directory(),
                                egui::Key::F5 => state.request_refresh(),
                                egui::Key::F6 => state.toggle_frequent(),
                                egui::Key::F7 => state.toggle_mixed(),
                                _ => {}
                            }
                        }
                    }
                    return false;
                }
                egui::Key::PageUp | egui::Key::PageDown if *modifiers == egui::Modifiers::ALT => {
                    if let Some(state) = picker.as_mut() {
                        state.change_page(*key == egui::Key::PageDown);
                    }
                    return false;
                }
                egui::Key::PageUp => {
                    if let Some(state) = picker.as_mut() {
                        state.select_viewport_page(false);
                    }
                    return false;
                }
                egui::Key::PageDown => {
                    if let Some(state) = picker.as_mut() {
                        state.select_viewport_page(true);
                    }
                    return false;
                }
                egui::Key::P if ctrl_only => {
                    if let Some(state) = picker.as_mut() {
                        state.select_prev();
                    }
                    return false;
                }
                egui::Key::N if ctrl_only => {
                    if let Some(state) = picker.as_mut() {
                        state.select_next();
                    }
                    return false;
                }
                egui::Key::Home if ctrl_only => {
                    if let Some(state) = picker.as_mut() {
                        state.select_first();
                    }
                    return false;
                }
                egui::Key::End if ctrl_only => {
                    if let Some(state) = picker.as_mut() {
                        state.select_last();
                    }
                    return false;
                }
                _ => {}
            }
        }
        true
    });
    owned_frame
}

fn is_picker_page_key(event: &egui::Event) -> bool {
    matches!(
        event,
        egui::Event::Key {
            key: egui::Key::PageUp | egui::Key::PageDown | egui::Key::Home | egui::Key::End,
            modifiers: egui::Modifiers::ALT,
            pressed: true,
            ..
        }
    )
}

/// Queue workflow confirmation until egui has applied this frame's edits.
/// The opening Enter remains owned if acceptance creates an argument dialog.
pub(super) fn route_workflow_events(
    picker: &mut Option<crate::workflow_picker::WorkflowPickerState>,
    args: &mut Option<crate::workflow_picker::WorkflowArgsState>,
    enter_held: &mut PromptFillEnterLatch,
    events: &mut Vec<egui::Event>,
) -> bool {
    let owned_frame = picker.is_some() || args.is_some();
    if !owned_frame {
        return false;
    }
    // A page switch can put an entirely different command under the same
    // screen position. Require a fresh Enter after the new page is visible.
    let paging = args.is_none() && events.iter().any(is_picker_page_key);
    let modified_enter = events.iter().any(modified_picker_enter);
    let tab = events.iter().any(|event| {
        matches!(
            event,
            egui::Event::Key {
                key: egui::Key::Tab,
                pressed: true,
                ..
            }
        )
    });
    let loses_focus = events
        .iter()
        .any(|event| matches!(event, egui::Event::WindowFocused(false)));
    events.retain(|event| {
        match route_prompt_fill_enter_event(enter_held, event, owned_frame, loses_focus) {
            PromptFillEnterKeyRoute::Confirm => {
                // Never let a modified Enter fall through to prompt insertion.
                // A simultaneous Tab makes the copy destination ambiguous.
                if !loses_focus && !paging {
                    if !tab && matches!(event, egui::Event::Key {modifiers, ..}
                        if modifiers.ctrl && !modifiers.alt && !modifiers.shift && !modifiers.mac_cmd)
                    {
                        if let Some(state) = args.as_mut() {
                            state.request_copy();
                        } else if let Some(state) = picker.as_mut() {
                            state.request_copy();
                        }
                    } else if !modified_enter {
                        if let Some(state) = args.as_mut() {
                            state.request_confirm();
                        } else if let Some(state) = picker.as_mut() {
                            state.request_confirm();
                        }
                    }
                }
                return false;
            }
            PromptFillEnterKeyRoute::Suppress => return false,
            PromptFillEnterKeyRoute::Pass => {}
        }
        let page_key = paging && is_picker_page_key(event);
        if let egui::Event::Key {
            key,
            modifiers,
            pressed: true,
            ..
        } = event
        {
            if *key == egui::Key::Escape {
                *args = None;
                *picker = None;
            } else if *key == egui::Key::Tab {
                // Leave Tab for egui. Moving away from Reset or Cancel must
                // not turn a preceding Enter into a submit on the next field.
                // Enter after Tab still targets the destination.
                if let Some(state) = args.as_mut() {
                    state.take_confirm_request();
                    state.take_copy_request();
                } else if let Some(state) = picker.as_mut() {
                    state.take_confirm_request();
                    state.take_copy_request();
                }
            } else if args.is_none() {
                if let Some(state) = picker.as_mut() {
                    let ctrl_only = modifiers.ctrl && !modifiers.alt && !modifiers.shift;
                    match key {
                        egui::Key::ArrowUp => state.select_prev(),
                        egui::Key::ArrowDown => state.select_next(),
                        egui::Key::PageUp | egui::Key::PageDown if page_key => {
                            state.change_page(*key == egui::Key::PageDown);
                        }
                        egui::Key::Home | egui::Key::End if page_key => {
                            state.jump_to_boundary(*key == egui::Key::End);
                        }
                        egui::Key::PageUp => state.select_page(-6),
                        egui::Key::PageDown => state.select_page(6),
                        egui::Key::P if ctrl_only => state.select_prev(),
                        egui::Key::N if ctrl_only => state.select_next(),
                        egui::Key::Home if ctrl_only => state.select_first(),
                        egui::Key::End if ctrl_only => state.select_last(),
                        _ => return true,
                    }
                    return false;
                }
            }
        }
        true
    });
    owned_frame
}

fn transformed_next_command_returns_to_bottom(
    next: bool,
    target_found: bool,
    offset_from_bottom: usize,
) -> bool {
    next && !target_found && offset_from_bottom > 0
}

/// F5 is the picker's refresh shortcut; modified function-key chords are not
/// reinterpreted as refresh, and key auto-repeat must not run another bounded
/// index rebuild for every repeated event.
fn is_plain_picker_refresh_key(key: egui::Key, modifiers: egui::Modifiers, repeat: bool) -> bool {
    key == egui::Key::F5 && modifiers == egui::Modifiers::NONE && !repeat
}

fn is_exact_block_search_bookmark_chord(key: egui::Key, modifiers: egui::Modifiers) -> bool {
    key == egui::Key::B && modifiers.ctrl && modifiers.shift && !modifiers.alt && !modifiers.mac_cmd
}

fn route_block_search_bookmark_key_event(
    state: &mut crate::block_search::BlockSearchState,
    event: &egui::Event,
) -> Option<crate::block_search::BlockSearchBookmarkKeyRoute> {
    match event {
        egui::Event::WindowFocused(false) => {
            state.reset_bookmark_key_latch();
            None
        }
        egui::Event::Key {
            key,
            pressed: false,
            ..
        } if *key == egui::Key::B => {
            state.release_bookmark_key();
            None
        }
        egui::Event::Key {
            key,
            pressed: true,
            repeat,
            modifiers,
            ..
        } if *key == egui::Key::B => Some(state.bookmark_logical_b_press(
            is_exact_block_search_bookmark_chord(*key, *modifiers),
            *repeat,
        )),
        _ => None,
    }
}

fn route_block_search_bookmark_after_primary(
    state: &mut crate::block_search::BlockSearchState,
    event: &egui::Event,
    primary: BlockSearchKeyRoute,
) -> Option<crate::block_search::BlockSearchBookmarkKeyRoute> {
    (primary == BlockSearchKeyRoute::Other)
        .then(|| route_block_search_bookmark_key_event(state, event))
        .flatten()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockSearchKeyRoute {
    CloseToggle,
    SuppressToggleRepeat,
    ManualRefresh,
    Confirm { keep_open: bool },
    Other,
}

/// Classify picker-owned actions in original event order. The configured
/// `block:search` chord wins even when a user binds it to F5 or Enter: while
/// the picker is open a fresh press means close-and-claim-rest, not a refresh
/// or activation that will be followed by a delayed toggle dispatch. A repeat
/// from the press that opened the picker is consumed without closing it.
fn block_search_key_route(
    key: egui::Key,
    modifiers: egui::Modifiers,
    repeat: bool,
    intent_control_owns_enter: bool,
    bindings: &keybindings::KeyBindings,
) -> BlockSearchKeyRoute {
    let command =
        build_keybinding_string(key, modifiers).and_then(|chord| bindings.get_command(&chord));
    if command == Some(keybindings::Command::BlockSearchToggle) {
        if repeat {
            BlockSearchKeyRoute::SuppressToggleRepeat
        } else {
            BlockSearchKeyRoute::CloseToggle
        }
    } else if is_plain_picker_refresh_key(key, modifiers, repeat) {
        BlockSearchKeyRoute::ManualRefresh
    } else if key == egui::Key::Enter && !intent_control_owns_enter {
        BlockSearchKeyRoute::Confirm {
            keep_open: modifiers.shift,
        }
    } else {
        BlockSearchKeyRoute::Other
    }
}

/// Egui applies Tab traversal and AccessKit focus requests while widgets are
/// rendered, after the app-level input prepass below. If either occurs before
/// Enter in the same raw event batch, the previous frame's focus snapshot is
/// stale and Enter must be left for egui to deliver to the newly focused
/// control.
fn overlay_event_may_change_focus(event: &egui::Event) -> bool {
    match event {
        egui::Event::Key {
            key: egui::Key::Tab,
            pressed: true,
            modifiers,
            ..
        } => !modifiers.any() || modifiers.shift_only(),
        egui::Event::AccessKitActionRequest(request) => {
            request.action == egui::accesskit::Action::Focus
        }
        _ => false,
    }
}

/// Central input-routing decision for UI surfaces that own keyboard input.
/// Keep this pure so regressions (especially Enter/Escape leaking into the PTY)
/// can be covered without constructing a PTY-backed [`TerminalApp`].
#[allow(clippy::too_many_arguments)] // 每个 UI surface 一个标志位，保持纯函数便于测试
pub(crate) fn should_block_terminal_input(
    search_open: bool,
    config_open: bool,
    replace_open: bool,
    paste_confirmation_open: bool,
    command_palette_open: bool,
    block_search_open: bool,
    history_picker_open: bool,
    workflow_picker_open: bool,
    text_edit_focused: bool,
) -> bool {
    search_open
        || config_open
        || replace_open
        || paste_confirmation_open
        || command_palette_open
        || block_search_open
        || history_picker_open
        || workflow_picker_open
        || text_edit_focused
}

pub(crate) enum DeferredFind {
    Step(FindStep),
    Copy(FindCopy, String),
    OpenNumber(Vec<egui::Event>),
    RefocusQuery,
}

// An overloaded frame can already contain repeats by the time the
// native hold is claimed. Drop only this press and its own paired text.
fn consume_find_shortcut(events: &mut Vec<egui::Event>, start: usize) {
    let egui::Event::Key {
        key, physical_key, ..
    } = events[start]
    else {
        return;
    };
    let mut presses = vec![start];
    for (index, event) in events.iter().enumerate().skip(start + 1) {
        if let egui::Event::Key {
            key: logical,
            physical_key: physical,
            pressed,
            repeat,
            ..
        } = event
        {
            if physical.unwrap_or(*logical) == physical_key.unwrap_or(key) {
                if !pressed || !repeat {
                    break;
                }
                presses.push(index);
            }
        }
    }
    remove_handled_frame_events(events, presses, Vec::new());
}

fn take_find_number_events(events: &mut Vec<egui::Event>) -> Vec<egui::Event> {
    let Some(start) = events.iter().position(|event| {
        matches!(
            event,
            egui::Event::Key {
                key: egui::Key::G,
                pressed: true,
                modifiers: egui::Modifiers::ALT,
                ..
            }
        )
    }) else {
        return Vec::new();
    };
    let mut after = events.split_off(start);
    consume_find_shortcut(&mut after, 0);
    after
}

/// These are local fallbacks, never global bindings. Leave even a command
/// that cannot run in a modal alone if the user claimed its chord.
#[derive(Clone, Copy)]
pub(super) struct FindShortcuts {
    pub next: bool,
    pub previous: bool,
    pub number: bool,
    pub jumps: [bool; 4],
    pub copies: [bool; 4],
}

// Keep the shortcut prepass and the visible Find controls in sync.
pub(super) const FIND_JUMPS: [(egui::Key, &str, FindStep); 4] = [
    (egui::Key::Home, "alt+home", FindStep::First),
    (egui::Key::PageUp, "alt+pageup", FindStep::PreviousRow),
    (egui::Key::PageDown, "alt+pagedown", FindStep::NextRow),
    (egui::Key::End, "alt+end", FindStep::Last),
];

// The two low bits are Shift and Alt, in that order.
pub(super) const FIND_COPIES: [(&str, FindCopy); 4] = [
    ("ctrl+y", FindCopy::Match),
    ("ctrl+shift+y", FindCopy::Line),
    ("ctrl+alt+y", FindCopy::Rows),
    ("ctrl+shift+alt+y", FindCopy::Matches),
];

impl FindShortcuts {
    pub(super) fn unbound(bindings: &keybindings::KeyBindings) -> Self {
        Self {
            next: !bindings.bindings.contains_key("f3"),
            previous: !bindings.bindings.contains_key("shift+f3"),
            number: !bindings.bindings.contains_key("alt+g"),
            copies: FIND_COPIES.map(|(chord, _)| !bindings.bindings.contains_key(chord)),
            jumps: FIND_JUMPS.map(|(_, chord, _)| !bindings.bindings.contains_key(chord)),
        }
    }

    fn copy(self, modifiers: egui::Modifiers) -> Option<FindCopy> {
        let i = usize::from(modifiers.shift) + 2 * usize::from(modifiers.alt);
        (modifiers.ctrl && !modifiers.mac_cmd && self.copies[i]).then_some(FIND_COPIES[i].1)
    }

    fn step(self, key: egui::Key, modifiers: egui::Modifiers) -> Option<FindStep> {
        match key {
            egui::Key::Enter => Some(if modifiers.shift {
                FindStep::Previous
            } else {
                FindStep::Next
            }),
            egui::Key::F3 if self.next && modifiers.is_none() => Some(FindStep::Next),
            egui::Key::F3 if self.previous && modifiers == egui::Modifiers::SHIFT => {
                Some(FindStep::Previous)
            }
            _ if modifiers == egui::Modifiers::ALT => FIND_JUMPS
                .iter()
                .zip(self.jumps)
                .find_map(|(&(k, _, step), enabled)| (enabled && k == key).then_some(step)),
            _ => None,
        }
    }
}

// Ctrl+Y is an existing TextEdit fallback for Redo. Preserve it when
// the query has a redo point or when undo can create one in this frame.
// Inspect the undo stack only on the rare, unmodified Ctrl+Y press.
fn find_redo_owns_ctrl_y(
    ctx: &egui::Context,
    id: egui::Id,
    query: &str,
    events: &[egui::Event],
) -> bool {
    let Some(index) = events.iter().position(|event| {
        matches!(event,
            egui::Event::Key { key: egui::Key::Y, pressed: true, modifiers, .. }
            if modifiers.command && modifiers.ctrl && !modifiers.shift && !modifiers.alt
        )
    }) else {
        return false;
    };
    if events[..index].iter().any(|event| {
        matches!(event,
            egui::Event::Key { key: egui::Key::Z, pressed: true, modifiers, .. }
            if modifiers.command && !modifiers.shift && !modifiers.alt
        )
    }) {
        return true;
    }
    egui::TextEdit::load_state(ctx, id).is_some_and(|state| {
        state
            .cursor
            .char_range()
            .is_some_and(|cursor| state.undoer().has_redo(&(cursor, query.to_owned())))
    })
}

// A layout can report AltGr as Ctrl+Alt. Do not steal a text-producing
// key from Find, even next to an identical unpaired shortcut.
fn find_copy_press(events: &[egui::Event], index: usize, modifiers: egui::Modifiers) -> bool {
    matches!(&events[index], egui::Event::Key {
        key: egui::Key::Y, pressed: true, repeat: false, modifiers: actual, ..
    } if modifiers == *actual)
        && paired_bound_text(events, index).is_none()
}

/// The terminal's frame_events deliberately omit IME when a text field owns
/// input. Read the editor's events without consuming them. The commit batch
/// still belongs to the IME because TextEdit applies it after this prepass.
fn find_ime_owns_navigation(ctx: &egui::Context, id: egui::Id) -> bool {
    let preedit = id.with("find_preedit");
    let mut composing = ctx.memory(|m| m.had_focus_last_frame(id))
        && ctx.data(|data| data.get_temp::<bool>(preedit).unwrap_or_default());
    let mut busy = composing;
    ctx.input(|input| {
        let events = crate::edit_guard::focused_events(&input.events, input.focused);
        for event in events.iter() {
            match event {
                egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                    composing = !text.is_empty();
                    busy |= composing;
                }
                egui::Event::Ime(egui::ImeEvent::Commit(_)) => {
                    composing = false;
                    busy = true;
                }
                #[allow(deprecated)]
                egui::Event::Ime(egui::ImeEvent::Disabled) | egui::Event::WindowFocused(false) => {
                    composing = false;
                }
                _ => {}
            }
        }
        composing &= input.focused;
    });
    ctx.data_mut(|data| data.insert_temp(preedit, composing));
    busy
}

/// Dispatch the search-owned prefix of one native event batch. Closing Find
/// retires the remaining search actions, while the caller keeps the frame's
/// existing terminal-input ownership until the next frame.
fn dispatch_search_panel_keys(
    events: &[egui::Event],
    open: bool,
    mut query_owns_navigation: bool,
    shortcuts: FindShortcuts,
    mut dispatch: impl FnMut(egui::Key, egui::Modifiers, bool),
) {
    if !open {
        return;
    }
    let mut pending_edit = false;
    for (index, event) in events.iter().enumerate() {
        if query_owns_navigation {
            if let egui::Event::Key {
                key: egui::Key::Y,
                modifiers,
                ..
            } = event
            {
                if shortcuts.copy(*modifiers).is_some()
                    && find_copy_press(events, index, *modifiers)
                {
                    dispatch(egui::Key::Y, *modifiers, pending_edit);
                    continue;
                }
            }
        }
        // TextEdit runs after this prepass. A pasted query followed by
        // Alt+End must never reveal the previous query's last match.
        pending_edit |= match event {
            egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Cut => true,
            egui::Event::Key {
                key,
                modifiers,
                pressed: true,
                ..
            } => {
                matches!(key, egui::Key::Backspace | egui::Key::Delete)
                    || (modifiers.command && matches!(key, egui::Key::Z | egui::Key::Y))
            }
            _ => false,
        };
        // A focus transfer earlier in this batch resolves when egui draws the
        // widgets. Leave its subsequent keys to the native controls.
        query_owns_navigation &= !overlay_event_may_change_focus(event)
            && !matches!(
                event,
                egui::Event::WindowFocused(false)
                    | egui::Event::PointerButton {
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        ..
                    }
            );
        if let egui::Event::Key {
            key,
            modifiers,
            pressed: true,
            ..
        } = event
        {
            match key {
                egui::Key::Escape => {
                    dispatch(*key, *modifiers, pending_edit);
                    break;
                }
                egui::Key::G
                    if query_owns_navigation
                        && shortcuts.number
                        && *modifiers == egui::Modifiers::ALT =>
                {
                    dispatch(*key, *modifiers, pending_edit);
                    // Following keys in this batch belong to the number field.
                    query_owns_navigation = false;
                }
                _ if query_owns_navigation
                    && (matches!(key, egui::Key::ArrowUp | egui::Key::ArrowDown)
                        || shortcuts.step(*key, *modifiers).is_some()) =>
                {
                    dispatch(*key, *modifiers, pending_edit);
                }
                _ => {}
            }
        }
    }
}

pub(crate) fn routed_terminal_events(
    events: &[egui::Event],
    terminal_input_blocked: bool,
) -> Vec<egui::Event> {
    if terminal_input_blocked {
        Vec::new()
    } else {
        events.to_vec()
    }
}

/// A click on empty chrome can clear the terminal widget's Tab lock while
/// the PTY still owns input. Cancel only egui's pending traversal in that
/// case, leaving the original key events intact for the terminal encoder.
pub(crate) fn guard_terminal_tab(ctx: &egui::Context, events: &[egui::Event]) {
    if events.iter().any(|event| {
        matches!(
            event,
            egui::Event::Key { key: egui::Key::Tab, pressed: true, modifiers, .. }
                if modifiers.is_none() || modifiers.shift_only()
        )
    }) && !egui::Popup::is_any_open(ctx)
    {
        ctx.memory_mut(|memory| {
            if memory.focused().is_none() {
                memory.move_focus(egui::FocusDirection::None);
            }
        });
    }
}

/// A semantic Paste that opens confirmation or starts an asynchronous OSC 5522
/// notification claims every later terminal event in the same OS batch. Keep
/// only the prefix before the first Paste; fail closed if the claimed boundary
/// cannot be found.
pub(crate) fn terminal_events_before_semantic_paste_claim(
    events: &[egui::Event],
    claim_rest: bool,
) -> Vec<egui::Event> {
    if !claim_rest {
        return events.to_vec();
    }
    events
        .iter()
        .position(|event| matches!(event, egui::Event::Paste(_)))
        .map_or_else(Vec::new, |boundary| events[..boundary].to_vec())
}

/// Whether the first semantic Paste in this batch has older terminal-bound
/// input that has not yet reached the session writer. Bound shortcuts and IME
/// commits already admitted by the ordered dispatcher have been removed from
/// `events`; the remaining variants are conservatively treated as PTY input.
pub(crate) fn semantic_paste_has_terminal_prefix(events: &[egui::Event]) -> bool {
    let Some(boundary) = events
        .iter()
        .position(|event| matches!(event, egui::Event::Paste(_)))
    else {
        return false;
    };
    events[..boundary].iter().any(|event| match event {
        egui::Event::Key { pressed: true, .. } => true,
        egui::Event::Text(text) => !text.is_empty(),
        egui::Event::Ime(egui::ImeEvent::Commit(text)) => !text.is_empty(),
        egui::Event::MouseWheel { .. }
        | egui::Event::PointerButton { .. }
        | egui::Event::PointerMoved(_)
        | egui::Event::MouseMoved(_) => true,
        _ => false,
    })
}

pub(crate) fn semantic_paste_has_mouse_prefix(events: &[egui::Event]) -> bool {
    let Some(boundary) = events
        .iter()
        .position(|event| matches!(event, egui::Event::Paste(_)))
    else {
        return false;
    };
    events[..boundary].iter().any(|event| {
        matches!(
            event,
            egui::Event::MouseWheel { .. }
                | egui::Event::PointerButton { .. }
                | egui::Event::PointerMoved(_)
                | egui::Event::MouseMoved(_)
        )
    })
}

/// Whether the first semantic Paste precedes every pointer event in the batch.
/// The pre-paste pane-focus fast path must not observe such a suffix before the
/// Paste router decides whether that input is accepted or claimed.
pub(crate) fn semantic_paste_precedes_mouse_input(events: &[egui::Event]) -> bool {
    let Some(boundary) = events
        .iter()
        .position(|event| matches!(event, egui::Event::Paste(_)))
    else {
        return false;
    };
    let is_mouse = |event: &egui::Event| {
        matches!(
            event,
            egui::Event::MouseWheel { .. }
                | egui::Event::PointerButton { .. }
                | egui::Event::PointerMoved(_)
                | egui::Event::MouseMoved(_)
        )
    };
    !events[..boundary].iter().any(&is_mouse) && events[boundary + 1..].iter().any(is_mouse)
}

pub(crate) fn semantic_paste_pointer_input_blocked(
    terminal_input_blocked: bool,
    rejected_mouse_prefix_allows_pointer: bool,
    accepted_or_confirmed_paste: bool,
) -> bool {
    (terminal_input_blocked && !rejected_mouse_prefix_allows_pointer) || accepted_or_confirmed_paste
}

/// A retained transcript has no live PTY input target, so local selection and
/// scrolling may bypass that read-only boundary. It must never bypass a modal
/// UI owner or the ordering claim made by semantic paste handling.
pub(crate) fn retained_terminal_pointer_input_blocked(
    base_blocked: bool,
    retained_terminal: bool,
    ui_input_blocked: bool,
    semantic_paste_blocks_pointer: bool,
) -> bool {
    if retained_terminal && !ui_input_blocked && !semantic_paste_blocks_pointer {
        false
    } else {
        base_blocked
    }
}

pub(crate) fn osc_paste_route_is_clean(
    pending_input: bool,
    session_route_blocked: bool,
    events: &[egui::Event],
) -> bool {
    !pending_input && !semantic_paste_direct_input_blocked(session_route_blocked, events)
}

pub(crate) fn semantic_paste_direct_input_blocked(
    session_route_blocked: bool,
    events: &[egui::Event],
) -> bool {
    session_route_blocked || semantic_paste_has_terminal_prefix(events)
}

/// Once a modal/UI surface owns a frame's keyboard input, it owns the entire
/// batch even if a shortcut closes that surface midway through processing.
/// Otherwise later events from the same OS batch could escape into the PTY.
pub(crate) fn terminal_input_blocked_after_commands(
    blocked_at_frame_start: bool,
    palette_owned_input: bool,
    currently_blocked: bool,
) -> bool {
    blocked_at_frame_start || palette_owned_input || currently_blocked
}

pub(crate) fn accepted_terminal_input_clears_block_selection(
    accepted_terminal_input: bool,
    selection_postdates_terminal_input: bool,
) -> bool {
    accepted_terminal_input && !selection_postdates_terminal_input
}

/// IME lifecycle events are sampled before shortcut dispatch so the current
/// preedit can render without lag. If a shortcut opens a modal in the same
/// batch, roll that speculative terminal preedit back: the new UI owner, not
/// the terminal, owns every event after the modal boundary.
pub(crate) fn clear_terminal_preedit_for_ui_owner(
    terminal: &mut crate::terminal::TerminalState,
    ui_owns_input: bool,
) {
    if ui_owns_input {
        terminal.ime_enabled = false;
        terminal.clear_preedit();
    }
}

#[derive(Clone, Debug)]
struct OrderedKeyPress {
    event_index: usize,
    event: egui::Event,
    key: egui::Key,
    modifiers: egui::Modifiers,
    command: Option<keybindings::Command>,
    /// A terminal-bound text/paste event appeared after the preceding key press
    /// and before this one. Terminal encoding happens later in `update`, so a
    /// subsequent command must yield instead of overtaking it.
    terminal_input_before: bool,
    ime_commits_before: Vec<OrderedImeCommit>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OrderedImeCommit {
    event_index: usize,
    text: String,
    /// Text/paste input still awaiting the deferred encoder appeared before
    /// this commit. In that rare mixed batch the IME must remain deferred too,
    /// rather than being queued ahead of older bytes.
    deferred_input_before: bool,
}

#[derive(Clone, Debug, Default)]
struct OrderedKeyBatch {
    presses: Vec<OrderedKeyPress>,
    /// Terminal input after the final key press still clears an older block
    /// selection even though there is no following press to carry the marker.
    trailing_terminal_input: bool,
    trailing_ime_commits: Vec<OrderedImeCommit>,
}

/// Keep key presses in the exact order delivered by egui while resolving each
/// configurable binding up front. Commands and unbound block-context keys must
/// be interleaved: batching commands first reverses `[Enter, Ctrl+Up]` into
/// "select, then recall" and `[Up, Ctrl+Up]` into "select, then move".
fn ordered_key_presses_with_native_keys(
    events: &[egui::Event],
    bindings: &keybindings::KeyBindings,
    held_releases: &[usize],
    layout_shortcuts: &[(usize, char)],
) -> OrderedKeyBatch {
    let mut batch = OrderedKeyBatch::default();
    let mut terminal_input_before = false;
    let mut paired_text_index = None;
    let mut ime_commits_before = Vec::new();

    for (event_index, event) in events.iter().enumerate() {
        terminal_input_before |= held_releases.contains(&event_index);
        match event {
            egui::Event::Key {
                key,
                physical_key,
                modifiers,
                pressed: true,
                ..
            } => {
                paired_text_index = paired_bound_text(events, event_index);
                let lookup = |key| {
                    build_keybinding_string(key, *modifiers)
                        .and_then(|chord| bindings.get_command(&chord))
                };
                // An explicit layout binding takes priority over egui's
                // physical fallback, but only for its own native press.
                let logical = layout_shortcuts
                    .iter()
                    .find(|(index, _)| *index == event_index)
                    .and_then(|(_, symbol)| {
                        bindings.get_command(&super::events::binding_for_symbol(
                            symbol.encode_utf8(&mut [0; 4]),
                            *modifiers,
                        ))
                    });
                let command = logical.or_else(|| lookup(*key)).or_else(|| {
                    // On layouts such as US X11, Shift+/ reports `?` on the
                    // physical Slash key. An explicit logical binding wins.
                    if *key == egui::Key::Questionmark
                        && *physical_key == Some(egui::Key::Slash)
                        && modifiers.shift
                    {
                        lookup(egui::Key::Slash)
                    } else {
                        None
                    }
                });
                // Some layouts report AltGr as Ctrl+Alt. A paired character
                // belongs to the current editor or terminal, not a tab switch.
                let command = command.filter(|command| {
                    !(matches!(
                        command,
                        keybindings::Command::SessionRecent | keybindings::Command::SessionSwitcher
                    )
                        && modifiers.ctrl
                        && modifiers.alt
                        && matches!(events.get(event_index + 1), Some(egui::Event::Text(text)) if !text.is_empty()))
                });
                batch.presses.push(OrderedKeyPress {
                    event_index,
                    event: event.clone(),
                    key: *key,
                    modifiers: *modifiers,
                    command,
                    terminal_input_before,
                    ime_commits_before: std::mem::take(&mut ime_commits_before),
                });
                terminal_input_before = false;
            }
            // egui normally emits Key then Text for one printable press. The
            // Key already determines whether that input was consumed or must
            // reach the PTY; do not treat its paired Text as a later action.
            egui::Event::Text(_) if paired_text_index == Some(event_index) => {}
            egui::Event::Text(text) if !text.is_empty() => terminal_input_before = true,
            // Paste is delivered later in update, possibly through the OSC
            // paste protocol, so later commands cannot overtake it.
            egui::Event::Paste(_) => terminal_input_before = true,
            // Non-empty IME commits are queued at their ordered position by
            // handle_keybindings. Empty commits carry no terminal input and
            // must not defer a following block command.
            egui::Event::Ime(egui::ImeEvent::Commit(text)) if !text.is_empty() => {
                ime_commits_before.push(OrderedImeCommit {
                    event_index,
                    text: text.clone(),
                    deferred_input_before: terminal_input_before,
                });
            }
            _ => {}
        }
    }

    batch.trailing_terminal_input = terminal_input_before;
    batch.trailing_ime_commits = ime_commits_before;
    batch
}

#[cfg(test)]
fn ordered_key_presses(
    events: &[egui::Event],
    bindings: &keybindings::KeyBindings,
) -> OrderedKeyBatch {
    ordered_key_presses_with_native_keys(events, bindings, &[], &[])
}

#[cfg(test)]
#[test]
fn configured_cyrillic_shortcut_wins_only_at_its_layout_position() {
    use keybindings::Command;
    let modifiers = egui::Modifiers {
        ctrl: true,
        command: true,
        shift: true,
        ..Default::default()
    };
    let press = egui::Event::Key {
        key: egui::Key::C,
        physical_key: Some(egui::Key::C),
        pressed: true,
        repeat: false,
        modifiers,
    };
    let events = [press.clone(), press];
    let mut bindings = keybindings::KeyBindings::default_bindings();
    let route = |bindings: &keybindings::KeyBindings| {
        ordered_key_presses_with_native_keys(&events, bindings, &[], &[(1, 'с')])
    };
    assert_eq!(route(&bindings).presses[1].command, Some(Command::EditCopy));
    bindings
        .bindings
        .insert("ctrl+shift+с".into(), "terminal:clear".into());
    let batch = route(&bindings);
    assert_eq!(batch.presses[0].command, Some(Command::EditCopy));
    assert_eq!(batch.presses[1].command, Some(Command::TerminalClear));
}

#[cfg(test)]
#[test]
fn help_shortcut_accepts_shifted_slash_without_overriding_a_logical_binding() {
    use keybindings::Command;

    let modifiers = egui::Modifiers {
        ctrl: true,
        shift: true,
        command: true,
        ..Default::default()
    };
    let questionmark = |physical_key| egui::Event::Key {
        key: egui::Key::Questionmark,
        physical_key,
        modifiers,
        pressed: true,
        repeat: false,
    };
    let mut bindings = keybindings::KeyBindings::default_bindings();
    let mut events = vec![
        questionmark(Some(egui::Key::Slash)),
        egui::Event::Text("?".into()),
    ];
    assert_eq!(
        ordered_key_presses(&events, &bindings).presses[0].command,
        Some(Command::HelpToggle)
    );
    consume_bound_key_event(&mut events, egui::Key::Questionmark, modifiers);
    assert!(events.is_empty());

    let unrelated = [questionmark(Some(egui::Key::Period))];
    assert_eq!(
        ordered_key_presses(&unrelated, &bindings).presses[0].command,
        None
    );
    let shifted_slash = [questionmark(Some(egui::Key::Slash))];
    bindings.bindings.remove("ctrl+shift+/");
    assert_eq!(
        ordered_key_presses(&shifted_slash, &bindings).presses[0].command,
        None
    );
    bindings
        .bindings
        .insert("ctrl+shift+/".into(), Command::HelpToggle.to_string());
    bindings
        .bindings
        .insert("ctrl+shift+?".into(), Command::ConfigToggle.to_string());
    assert_eq!(
        ordered_key_presses(&shifted_slash, &bindings).presses[0].command,
        Some(Command::ConfigToggle)
    );
}

#[cfg(test)]
#[test]
fn kitty_release_orders_a_later_ime_commit_only_when_held() {
    let events = [
        egui::Event::Key {
            key: egui::Key::F3,
            physical_key: Some(egui::Key::F3),
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::Ime(egui::ImeEvent::Commit("你".into())),
    ];
    let bindings = keybindings::KeyBindings::default_bindings();
    let held = ordered_key_presses_with_native_keys(&events, &bindings, &[0], &[]);
    let ordinary = ordered_key_presses_with_native_keys(&events, &bindings, &[], &[]);
    assert!(!ime_commit_can_queue_now(
        false,
        &held.trailing_ime_commits[0]
    ));
    assert!(ime_commit_can_queue_now(
        false,
        &ordinary.trailing_ime_commits[0]
    ));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrderedPressOutcome {
    Ignored,
    Consumed,
    /// Consume this press and let the newly opened/already-owning modal claim
    /// every later event in the OS batch.
    ClaimRest,
    CloseViewport,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct OrderedDispatchResult {
    /// Original event indices, not just chords. An AltGr character and a
    /// shortcut can have identical key and modifier fields in the same frame.
    consumed: Vec<usize>,
    close_requested: bool,
    claimed_rest: bool,
}

fn dispatch_ordered_key_presses(
    presses: &[OrderedKeyPress],
    mut dispatch: impl FnMut(&OrderedKeyPress, usize) -> OrderedPressOutcome,
) -> OrderedDispatchResult {
    let mut result = OrderedDispatchResult::default();
    for (index, press) in presses.iter().enumerate() {
        // The terminal pass sees only presses left behind by host shortcuts.
        match dispatch(press, index - result.consumed.len()) {
            OrderedPressOutcome::Ignored => {}
            OrderedPressOutcome::Consumed => {
                result.consumed.push(press.event_index);
            }
            OrderedPressOutcome::ClaimRest => {
                result.consumed.push(press.event_index);
                result.claimed_rest = true;
                break;
            }
            OrderedPressOutcome::CloseViewport => {
                result.consumed.push(press.event_index);
                result.close_requested = true;
                break;
            }
        }
    }
    result
}

/// Test-only view of [`is_printable_key`], so the events-layer chord test can
/// assert that a new bindable key also consumes its paired text event.
#[cfg(test)]
pub(crate) fn is_printable_key_for_test(key: egui::Key) -> bool {
    is_printable_key(key)
}

fn is_printable_key(key: egui::Key) -> bool {
    matches!(
        key,
        egui::Key::Space
            | egui::Key::A
            | egui::Key::B
            | egui::Key::C
            | egui::Key::D
            | egui::Key::E
            | egui::Key::F
            | egui::Key::G
            | egui::Key::H
            | egui::Key::I
            | egui::Key::J
            | egui::Key::K
            | egui::Key::L
            | egui::Key::M
            | egui::Key::N
            | egui::Key::O
            | egui::Key::P
            | egui::Key::Q
            | egui::Key::R
            | egui::Key::S
            | egui::Key::T
            | egui::Key::U
            | egui::Key::V
            | egui::Key::W
            | egui::Key::X
            | egui::Key::Y
            | egui::Key::Z
            | egui::Key::Num0
            | egui::Key::Num1
            | egui::Key::Num2
            | egui::Key::Num3
            | egui::Key::Num4
            | egui::Key::Num5
            | egui::Key::Num6
            | egui::Key::Num7
            | egui::Key::Num8
            | egui::Key::Num9
            | egui::Key::Comma
            | egui::Key::Period
            | egui::Key::Plus
            | egui::Key::Minus
            | egui::Key::Slash
            | egui::Key::Questionmark
            | egui::Key::Backslash
            | egui::Key::Semicolon
            | egui::Key::Quote
            | egui::Key::OpenBracket
            | egui::Key::CloseBracket
            | egui::Key::OpenCurlyBracket
            | egui::Key::CloseCurlyBracket
            | egui::Key::Equals
            | egui::Key::Backtick
    )
}

fn withhold_paste_suffix(events: &mut Vec<egui::Event>, boundary: usize) {
    // The encoder still needs releases of keys admitted before the paste.
    // It drops releases without a matching physical press.
    let mut index = 0;
    events.retain(|event| {
        let keep = index <= boundary || matches!(event, egui::Event::Key { pressed: false, .. });
        index += 1;
        keep
    });
}

/// egui emits Key and its Text consecutively. Never search past a release,
/// an IME event or any other boundary for an unrelated text-only input.
fn paired_bound_text(events: &[egui::Event], key_index: usize) -> Option<usize> {
    match events.get(key_index..)? {
        [egui::Event::Key {
            key, pressed: true, ..
        }, egui::Event::Text(_), ..]
            if is_printable_key(*key) =>
        {
            Some(key_index + 1)
        }
        _ => None,
    }
}

fn remove_handled_frame_events(
    events: &mut Vec<egui::Event>,
    presses: Vec<usize>,
    mut handled: Vec<usize>,
) {
    // Resolve pairs before removing anything. Removing an IME commit first
    // could make an unrelated Text appear adjacent to a shortcut.
    for index in presses {
        handled.push(index);
        handled.extend(paired_bound_text(events, index));
    }
    handled.sort_unstable();
    handled.dedup();
    for index in handled.into_iter().rev() {
        events.remove(index);
    }
}

/// Find and the ordered router hold separate copies of the frame. Earlier
/// shortcuts may already have been removed from the editor, so locate this
/// exact occurrence by counting identical presses still to come.
fn consume_widget_press(
    events: &mut Vec<egui::Event>,
    frame: &[egui::Event],
    press: &OrderedKeyPress,
) {
    let later = frame[press.event_index + 1..]
        .iter()
        .filter(|event| **event == press.event)
        .count();
    let Some((index, _)) = events
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, event)| **event == press.event)
        .nth(later)
    else {
        return;
    };
    if let Some(text) = paired_bound_text(frame, press.event_index) {
        if events.get(index + 1) == frame.get(text) {
            events.remove(index + 1);
        }
    }
    events.remove(index);
}

/// Remove one handled key press and the text event generated by that same
/// printable key. Without consuming both halves, a user binding such as
/// `alt+x = "config:toggle"` could open Settings and still type text. Do not
/// infer text emission from modifiers: Alt/Option and AltGr combinations can
/// still produce `Event::Text` on supported window systems.
fn consume_bound_key_event(
    events: &mut Vec<egui::Event>,
    key: egui::Key,
    modifiers: egui::Modifiers,
) {
    let Some(key_index) = events.iter().position(|event| {
        matches!(
            event,
            egui::Event::Key {
                key: event_key,
                modifiers: event_modifiers,
                pressed: true,
                ..
            } if *event_key == key && *event_modifiers == modifiers
        )
    }) else {
        return;
    };
    if let Some(index) = paired_bound_text(events, key_index) {
        events.remove(index);
    }
    events.remove(key_index);
}

/// Legacy viewport scrolling is intentionally limited to PageUp/PageDown.
/// Ctrl+Up/Ctrl+Down are configurable commands and must not also be handled by
/// a second hard-coded path.
pub(crate) fn viewport_scroll_delta(
    key: egui::Key,
    modifiers: egui::Modifiers,
    rows: usize,
) -> Option<isize> {
    if !crate::ui::viewport_owns_page_key(key, modifiers, false) {
        return None;
    }
    // Retain context across pages, including very small split panes.
    let page = rows.saturating_sub(2).max(1).min(isize::MAX as usize) as isize;
    match key {
        egui::Key::PageUp => Some(page),
        egui::Key::PageDown => Some(-page),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockSelectionKeyAction {
    Move(crate::block_mode::SelectStep),
    Extend(crate::block_mode::SelectStep),
    Reinput,
    ContextMenu,
    Clear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopySelectionRoute {
    TerminalText,
    CommandBlocks,
    None,
}

fn copy_selection_route(has_terminal_text: bool, has_command_blocks: bool) -> CopySelectionRoute {
    if has_terminal_text {
        CopySelectionRoute::TerminalText
    } else if has_command_blocks {
        CopySelectionRoute::CommandBlocks
    } else {
        CopySelectionRoute::None
    }
}

/// A paste following an ordinary key cannot be dispatched until its prefix
/// has been encoded. Track press positions because two physical shortcuts
/// can have identical egui events but different layout bindings.
#[derive(Default)]
pub(crate) struct DeferredPastes {
    pub(crate) session_id: Option<String>,
    presses: std::collections::VecDeque<(usize, Result<TerminalPaste, String>)>,
    position: usize,
    pub(crate) boundaries: Vec<PasteBoundary>,
    pub(crate) editor_action: Option<(keybindings::Command, Vec<egui::Event>)>,
    bytes: usize,
}

pub(crate) struct PasteBoundary {
    pub(crate) event: usize,
    pub(crate) offset: usize,
    pub(crate) clipboard: Result<TerminalPaste, String>,
    pub(crate) held: crate::ui::HeldKittyKeys,
}

impl DeferredPastes {
    pub(crate) fn all_marked(&self) -> bool {
        self.presses.is_empty()
    }

    fn record(
        &mut self,
        session_id: &str,
        position: usize,
        read: impl FnOnce() -> Result<TerminalPaste, String>,
    ) {
        // Snapshot before a later Copy in the same frame can replace the text.
        // Bound both the number of reads and all retained clipboard text.
        const LIMIT: usize = crate::clipboard::MAX_CLIPBOARD_READ_BYTES;
        self.session_id.get_or_insert_with(|| session_id.to_owned());
        let result = if self.presses.len() >= 8 || self.bytes >= LIMIT {
            Err("Too much pending clipboard input".into())
        } else {
            read().and_then(|paste| {
                if let TerminalPaste::Text(text) = &paste {
                    if text.len() > LIMIT - self.bytes {
                        return Err("Too much pending clipboard input".into());
                    }
                    self.bytes += text.len();
                }
                Ok(paste)
            })
        };
        self.presses.push_back((position, result));
    }

    pub(crate) fn mark(
        &mut self,
        event: usize,
        offset: usize,
        held: &crate::ui::HeldKittyKeys,
    ) -> bool {
        let Some(&(position, _)) = self.presses.front() else {
            return false;
        };
        self.position += 1;
        if position != self.position - 1 {
            return false;
        }
        let (_, clipboard) = self.presses.pop_front().unwrap();
        self.boundaries.push(PasteBoundary {
            event,
            offset,
            clipboard,
            held: held.clone(),
        });
        true
    }
}

/// Copy reads the current selection without writing to the PTY, changing focus
/// or opening a modal. It must remain a host action even when a slow frame
/// batches it with an earlier terminal key. Keep the barrier for other commands.
fn command_may_dispatch_after_input(command: &keybindings::Command, input_pending: bool) -> bool {
    !input_pending || *command == keybindings::Command::EditCopy
}

/// Decide whether a contextual command may dispatch, recording unavailable
/// nonmodifier chords as deferred terminal input in the same operation. Keeping
/// these decisions together prevents later commands/IME overtaking that input.
fn contextual_block_shortcut_may_dispatch(
    command: &keybindings::Command,
    has_target: bool,
    key: egui::Key,
    terminal_input_blocked: bool,
    terminal_input_seen: &mut bool,
    selection_postdates_terminal_input: &mut bool,
) -> bool {
    let available = !matches!(
        command,
        keybindings::Command::BlockReinputSelectedCommands
            | keybindings::Command::BlockToggleBookmark
            | keybindings::Command::BlockToggleCollapse
            | keybindings::Command::BlockCollapseSelected
            | keybindings::Command::BlockExpandSelected
            | keybindings::Command::BlockCompareSelected
            | keybindings::Command::BlockExportSelectedMarkdown
            | keybindings::Command::BlockExportSelectedJson
    ) || has_target;
    if !available && !terminal_input_blocked && !crate::ui::is_modifier_only_key(key) {
        *terminal_input_seen = true;
        *selection_postdates_terminal_input = false;
    }
    available
}

fn ime_commit_can_queue_now(terminal_input_seen: bool, commit: &OrderedImeCommit) -> bool {
    !terminal_input_seen && !commit.deferred_input_before
}

/// Context-only block keys: they are deliberately unbound while no block is
/// selected, so normal shell history, `read`, and full-screen applications keep
/// receiving arrows/Enter/Escape. Ctrl+Up/Down remain configurable commands and
/// enter this model through `TerminalScroll*` dispatch instead.
fn block_selection_key_action(
    event: &egui::Event,
    has_selection: bool,
) -> Option<BlockSelectionKeyAction> {
    if !has_selection {
        return None;
    }
    let egui::Event::Key {
        key,
        modifiers,
        pressed: true,
        ..
    } = event
    else {
        return None;
    };
    let no_command_modifier = !modifiers.ctrl && !modifiers.alt && !modifiers.command;
    match key {
        egui::Key::F10 if no_command_modifier && modifiers.shift => {
            Some(BlockSelectionKeyAction::ContextMenu)
        }
        egui::Key::ArrowUp if no_command_modifier && modifiers.shift => Some(
            BlockSelectionKeyAction::Extend(crate::block_mode::SelectStep::Older),
        ),
        egui::Key::ArrowDown if no_command_modifier && modifiers.shift => Some(
            BlockSelectionKeyAction::Extend(crate::block_mode::SelectStep::Newer),
        ),
        egui::Key::ArrowUp if no_command_modifier && !modifiers.shift => Some(
            BlockSelectionKeyAction::Move(crate::block_mode::SelectStep::Older),
        ),
        egui::Key::ArrowDown if no_command_modifier && !modifiers.shift => Some(
            BlockSelectionKeyAction::Move(crate::block_mode::SelectStep::Newer),
        ),
        egui::Key::Enter if no_command_modifier && !modifiers.shift => {
            Some(BlockSelectionKeyAction::Reinput)
        }
        egui::Key::Escape if no_command_modifier && !modifiers.shift => {
            Some(BlockSelectionKeyAction::Clear)
        }
        _ => None,
    }
}

/// A focused block control owns keyboard and clipboard intent, but not the
/// terminal pointer route. Keep egui's original input untouched so buttons,
/// menu traversal and assistive activation still work.
fn block_chrome_claims_event(event: &egui::Event) -> bool {
    matches!(
        event,
        egui::Event::Key { .. }
            | egui::Event::Text(_)
            | egui::Event::Ime(_)
            | egui::Event::Paste(_)
            | egui::Event::Copy
            | egui::Event::Cut
    )
}

fn claim_pending_block_menu_events(events: &mut Vec<egui::Event>, requested: bool) {
    if requested {
        // The popup is painted later in this frame. Until then it already
        // owns the remaining keyboard/IME/clipboard events, just like open chrome.
        events.retain(|event| !block_chrome_claims_event(event));
    }
}

fn block_chrome_escape_requested(events: &[egui::Event]) -> bool {
    events.iter().any(|event| {
        matches!(event,
            egui::Event::Key { key: egui::Key::Escape, pressed: true, modifiers, .. }
                if !modifiers.any()
        )
    })
}

fn block_selection_context_available(
    block_mode: bool,
    block_canvas_visible: bool,
    selection_targets_active_session: bool,
) -> bool {
    block_mode && block_canvas_visible && selection_targets_active_session
}

fn quick_select_digit(event: &egui::Event) -> Option<usize> {
    use egui::Key;
    let egui::Event::Key {
        key,
        pressed: true,
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    if !modifiers.alt || modifiers.ctrl || modifiers.shift || modifiers.command {
        return None;
    }
    [
        Key::Num1,
        Key::Num2,
        Key::Num3,
        Key::Num4,
        Key::Num5,
        Key::Num6,
        Key::Num7,
        Key::Num8,
        Key::Num9,
    ]
    .iter()
    .position(|k| k == key)
}

/// Escape cancels the whole batch. Return still belongs to the palette
/// through release, even if cancellation or a quick slot wins the batch.
fn prepare_palette_batch(events: &mut [egui::Event]) -> bool {
    let mut has_enter = false;
    let mut cancel = None;
    for (i, event) in events.iter().enumerate() {
        if let egui::Event::Key {
            key, pressed: true, ..
        } = event
        {
            match key {
                egui::Key::Enter => has_enter = true,
                egui::Key::Escape => cancel = Some(i),
                _ => {}
            }
        }
    }
    if let Some(index) = cancel {
        events.swap(0, index);
    }
    has_enter
}

#[derive(Clone, Copy, Default)]
pub(super) struct PaletteKeys {
    quick: bool,
    pub(super) toggle_mark: bool,
    pub(super) mark_range: bool,
    pub(super) copy_marked: bool,
    pub(super) copy_paths: bool,
    pub(super) copy_file_names: bool,
    pub(super) copy_directories: bool,
    pub(super) copy_args: bool,
    mark_held: bool,
}

impl PaletteKeys {
    pub(super) fn quick(bindings: &keybindings::KeyBindings, mark_held: bool) -> Self {
        Self {
            quick: true,
            toggle_mark: !bindings.bindings.contains_key("alt+m"),
            mark_range: !bindings.bindings.contains_key("shift+alt+m"),
            copy_marked: !bindings.bindings.contains_key("alt+return"),
            // The palette has always consumed modified Enter. The default
            // pane zoom is only active outside it. Respect other bindings.
            copy_paths: matches!(
                bindings
                    .bindings
                    .get("ctrl+shift+return")
                    .map(String::as_str),
                None | Some("pane:zoom_toggle")
            ),
            copy_file_names: !bindings.bindings.contains_key("alt+n"),
            copy_directories: !bindings.bindings.contains_key("alt+d"),
            copy_args: !bindings.bindings.contains_key("alt+a"),
            mark_held,
        }
    }
}

fn take_palette_batch(
    events: &mut Vec<egui::Event>,
    keys: &mut PaletteKeys,
) -> (Vec<egui::Event>, bool) {
    use egui::{Event, Key, Modifiers};
    // Tab and accessibility traversal resolve as the controls are drawn.
    // Claim Return through release, but don't confirm the old selection.
    let changing_focus = events.iter().any(overlay_event_may_change_focus);
    let mut actions = Vec::new();
    let skipped_mark = take_palette_keys(events, keys, |event| actions.push(event.clone()));
    let claim_enter = prepare_palette_batch(&mut actions);
    let exclusive = keys.quick && actions.iter().any(|event| {
        matches!(event, Event::Key { key: Key::M, .. }
            | Event::Key { key: Key::A | Key::D | Key::N | Key::Enter, modifiers: Modifiers::ALT, .. })
            || matches!(event, Event::Key { key: Key::Enter, modifiers, .. } if quick_paths_chord(*modifiers))
    });
    let other_shortcut = |event: &Event| {
        matches!(event, Event::Key { key, pressed: true, modifiers, .. }
            if (modifiers.alt || modifiers.ctrl || modifiers.command || modifiers.mac_cmd)
                && !crate::ui::is_modifier_only_key(*key))
    };
    if skipped_mark
        || (exclusive
            && (changing_focus || actions.len() != 1 || events.iter().any(other_shortcut)))
    {
        // A mark or file shortcut never doubles as a row copy or targets the new
        // snapshot of a simultaneous refresh. Escape still cancels the batch.
        actions.retain(|event| {
            matches!(
                event,
                Event::Key {
                    key: Key::Escape | Key::F5,
                    ..
                }
            )
        });
    } else if changing_focus {
        actions.retain(|event| {
            !matches!(event, egui::Event::Key { key: egui::Key::Enter, modifiers, .. }
                if modifiers.is_none())
        });
    }
    (actions, claim_enter)
}

fn take_palette_input(
    ctx: &egui::Context,
    palette: &mut crate::command_palette::CommandPalette,
    bindings: &keybindings::KeyBindings,
    events: &mut Vec<egui::Event>,
) -> (Vec<egui::Event>, bool) {
    let quick = palette.quick_select.is_some();
    let mut keys = if quick {
        PaletteKeys::quick(bindings, palette.quick_mark_held)
    } else {
        PaletteKeys::default()
    };
    // Reserved chords stay in frame_events for configured bindings. They
    // must not also type into the filter or activate an egui button.
    let mut editor_keys = PaletteKeys {
        toggle_mark: quick,
        mark_range: quick,
        copy_marked: quick,
        copy_paths: quick,
        copy_file_names: quick,
        copy_directories: quick,
        copy_args: quick,
        ..keys
    };
    let (actions, mut claim_enter) = take_palette_batch(events, &mut keys);
    palette.quick_mark_held = keys.mark_held;
    if quick && quick_control_owns_enter(ctx, palette, &actions) {
        return (Vec::new(), true);
    }
    ctx.input_mut(|input| {
        claim_enter |= input.key_pressed(egui::Key::Enter);
        take_palette_keys(&mut input.events, &mut editor_keys, |_| {});
    });
    (actions, claim_enter)
}

// egui activates focused buttons on any Enter, including modified keys and
// repeats. Leave it only one clean press on a control in this exact opening.
fn quick_control_owns_enter(
    ctx: &egui::Context,
    palette: &crate::command_palette::CommandPalette,
    actions: &[egui::Event],
) -> bool {
    use egui::{Event, Key, Modifiers};
    if !matches!(
        actions,
        [Event::Key {
            key: Key::Enter,
            modifiers: Modifiers::NONE,
            repeat: false,
            ..
        }]
    ) || !palette.can_refresh_quick_select()
        || palette.needs_focus
    {
        return false;
    }
    let Some(id) = ctx
        .memory(|m| m.focused())
        .filter(|&id| Some(id) != palette.query_widget_id)
    else {
        return false;
    };
    ctx.read_response(id).is_some_and(|widget| {
        let layer = widget.layer_id.id;
        let results = palette.quick_results_id();
        let menu = ["marks-menu", "more-marks", "copy-menu", "files-menu"]
            .iter()
            .any(|name| layer == results.with(name))
            && egui::Popup::is_id_open(ctx, layer);
        (layer == palette.window_id() || menu) && widget.enabled() && widget.sense.senses_click()
    }) && ctx.input(|input| {
        input.focused
            && input.events.iter().all(|event| {
                event == &actions[0]
                    || crate::command_palette::ime_lifecycle(event)
                    || matches!(
                        event,
                        Event::Key { pressed: false, .. }
                            | Event::ModifiersChanged(_)
                            | Event::PointerMoved(_)
                    )
            })
    })
}

fn quick_paths_chord(modifiers: egui::Modifiers) -> bool {
    modifiers.ctrl && modifiers.shift && !modifiers.alt && !modifiers.mac_cmd
}

/// Resolve only defined gestures. In particular, holding Shift after
/// opening the palette must not turn Ctrl+Enter into command execution.
fn request_palette_enter(
    palette: &mut crate::command_palette::CommandPalette,
    modifiers: egui::Modifiers,
) {
    let quick = palette.quick_select.is_some();
    if modifiers.is_none() {
        palette.request_confirm();
    } else if quick && modifiers == egui::Modifiers::SHIFT {
        palette.request_copy_json();
    } else if quick && modifiers == egui::Modifiers::ALT {
        palette.request_copy_marked();
    } else if quick && quick_paths_chord(modifiers) {
        palette.request_copy_paths();
    } else if modifiers.ctrl && !modifiers.alt && !modifiers.shift && !modifiers.mac_cmd {
        if quick {
            palette.request_copy_matches();
        } else {
            palette.request_ctrl_enter();
        }
    }
}

// X11 can deliver a shortcut's text before or after its key. Reserve text
// for ordinary presses first, then remove one adjacent matching character per
// owned file shortcut. IME commits and unrelated typed text remain intact.
fn remove_quick_file_text(events: &mut Vec<egui::Event>, keys: &PaletteKeys) {
    use egui::{Event, Key, Modifiers};
    if !keys.quick {
        return;
    }
    let slot = |key| match key {
        Key::A => Some(0),
        Key::D => Some(1),
        Key::N => Some(2),
        _ => None,
    };
    let enabled = [keys.copy_args, keys.copy_directories, keys.copy_file_names];
    // Ordinary frames allocate nothing. Inspect text only when this batch
    // contains a file shortcut that the palette actually owns.
    if !events.iter().any(|event| {
        matches!(event,
        Event::Key {key,pressed:true,modifiers,..}
        if *modifiers==Modifiers::ALT && slot(*key).is_some_and(|i|enabled[i]))
    }) {
        return;
    }
    let text_slot = |text: &str| match text.as_bytes() {
        [b'a' | b'A'] => Some(0),
        [b'd' | b'D'] => Some(1),
        [b'n' | b'N'] => Some(2),
        _ => None,
    };
    let mut text_first = [None; 3];
    for event in events.iter() {
        let seen = match event {
            Event::Text(text) => text_slot(text).map(|i| (i, true)),
            Event::Key {
                key, pressed: true, ..
            } => slot(*key).map(|i| (i, false)),
            _ => None,
        };
        if let Some((i, first)) = seen {
            text_first[i].get_or_insert(first);
        }
    }
    let mut removed = Vec::new();
    let mut claimed_key = None;
    for (i, event) in events.iter().enumerate() {
        let Event::Text(text) = event else { continue };
        let Some(letter) = text_slot(text) else {
            continue;
        };
        let before = i.checked_sub(1);
        let after = (i + 1 < events.len()).then_some(i + 1);
        let neighbors = if text_first[letter] == Some(true) {
            [after, before]
        } else {
            [before, after]
        };
        for at in neighbors.into_iter().flatten() {
            if claimed_key == Some(at) {
                continue;
            }
            let Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = &events[at]
            else {
                continue;
            };
            if slot(*key) != Some(letter)
                || !matches!(
                    *modifiers,
                    Modifiers::NONE | Modifiers::SHIFT | Modifiers::ALT
                )
            {
                continue;
            }
            claimed_key = Some(at);
            if *modifiers == Modifiers::ALT && enabled[letter] {
                removed.push(i);
            }
            break;
        }
    }
    let mut removed = removed.into_iter().peekable();
    let mut index = 0;
    events.retain(|_| {
        let keep = removed.next_if_eq(&index).is_none();
        index += 1;
        keep
    });
}

// Some window systems deliver Alt+digit or either mark shortcut as a key
// and as text. Remove only its paired character. Report reserved or repeated
// mark gestures so an adjacent Enter cannot fall through to a row copy.
fn take_palette_keys(
    events: &mut Vec<egui::Event>,
    keys: &mut PaletteKeys,
    mut take: impl FnMut(&egui::Event),
) -> bool {
    use egui::{Event, Key, Modifiers};
    remove_quick_file_text(events, keys);
    let mut paired_digit = None;
    let mut paired_letter = false;
    let mut skipped_mark = false;
    let mut mark_started = false;
    events.retain(|event| {
        // A physical letter key can emit a different character on other layouts.
        if std::mem::take(&mut paired_letter) && matches!(event, Event::Text(_)) {
            return false;
        }
        if let (Some(byte), Event::Text(text)) = (paired_digit.take(), event) {
            return text.as_bytes() != [byte];
        }
        match event {
            Event::Key {
                key,
                pressed: true,
                modifiers,
                repeat,
                ..
            } => {
                if keys.quick
                    && matches!(*key, Key::A | Key::N | Key::D)
                    && *modifiers == Modifiers::ALT
                {
                    let allowed = match key {
                        Key::A => keys.copy_args,
                        Key::D => keys.copy_directories,
                        _ => keys.copy_file_names,
                    };
                    if !allowed {
                        skipped_mark = true;
                        return true;
                    }
                    if !repeat {
                        take(event);
                    }
                    return false;
                }
                if keys.quick && *key == Key::M {
                    let mark = if *modifiers == Modifiers::ALT {
                        Some(keys.toggle_mark)
                    } else if *modifiers == (Modifiers::ALT | Modifiers::SHIFT) {
                        Some(keys.mark_range)
                    } else {
                        None
                    };
                    skipped_mark |= mark == Some(false);
                    keys.mark_held = mark == Some(true) || (*repeat && keys.mark_held);
                    if keys.mark_held {
                        paired_letter = true;
                        if *repeat {
                            skipped_mark |= !mark_started;
                        } else {
                            mark_started = true;
                            take(event);
                        }
                        return false;
                    }
                }
                if keys.quick
                    && *key == Key::Enter
                    && ((*modifiers == Modifiers::ALT && !keys.copy_marked)
                        || (quick_paths_chord(*modifiers) && !keys.copy_paths))
                {
                    skipped_mark = true;
                    return true;
                }
                paired_digit = quick_select_digit(event)
                    .filter(|_| keys.quick)
                    .map(|slot| b'1' + slot as u8);
                if (keys.quick && *key == Key::F5)
                    || paired_digit.is_some()
                    || command_palette_owns_key(event)
                {
                    take(event);
                    return false;
                }
            }
            Event::Key {
                key: Key::M,
                pressed: false,
                ..
            }
            | Event::WindowFocused(false) => {
                keys.mark_held = false;
            }
            _ => {}
        }
        true
    });
    skipped_mark
}

fn command_palette_owns_key(event: &egui::Event) -> bool {
    let egui::Event::Key {
        key,
        pressed: true,
        modifiers,
        ..
    } = event
    else {
        return false;
    };
    use egui::Key;
    matches!(
        key,
        Key::Escape | Key::Enter | Key::ArrowUp | Key::ArrowDown | Key::PageUp | Key::PageDown
    ) || (modifiers.ctrl
        && !modifiers.alt
        && !modifiers.shift
        && matches!(key, Key::P | Key::N | Key::Home | Key::End))
}

fn workspace_navigation_shortcut(
    command: &keybindings::Command,
    modifiers: egui::Modifiers,
) -> bool {
    (modifiers.ctrl || modifiers.alt || modifiers.command)
        && matches!(
            command,
            keybindings::Command::SessionNext
                | keybindings::Command::SessionPrev
                | keybindings::Command::SessionRecent
                | keybindings::Command::PaneFocusNext
                | keybindings::Command::PaneFocusPrev
                | keybindings::Command::PaneFocusLeft
                | keybindings::Command::PaneFocusRight
                | keybindings::Command::PaneFocusUp
                | keybindings::Command::PaneFocusDown
        )
}

fn recent_tab_owns_repeat(held: &mut Option<egui::Key>, event: &egui::Event) -> bool {
    if let egui::Event::Key {
        key,
        repeat,
        pressed,
        ..
    } = event
    {
        if *held == Some(*key) {
            if *pressed && *repeat {
                return true;
            }
            // Also handle a release and a fresh press in one OS batch.
            *held = None;
        }
    }
    false
}

fn tab_switcher_owns_repeat(held: &mut Option<egui::Key>, event: &egui::Event) -> bool {
    if let egui::Event::Key {
        key,
        physical_key,
        pressed,
        repeat,
        ..
    } = event
    {
        if *held == Some(physical_key.unwrap_or(*key)) {
            if *pressed && *repeat {
                return true;
            }
            *held = None;
        }
    } else if matches!(event, egui::Event::WindowFocused(false)) {
        *held = None;
    }
    false
}

fn recent_tab_key_blocked(
    ctx: &egui::Context,
    event: &egui::Event,
    terminal_ime: &crate::terminal_ime::Ownership,
    find_query: Option<egui::Id>,
) -> bool {
    // A held toggle would bounce between tabs at the OS repeat rate. Leave
    // the whole composition batch with its owner, including a final commit.
    matches!(event, egui::Event::Key { repeat: true, .. })
        || terminal_ime.has_visible_preedit()
        || ctx.input(|input| {
            // Returning from a text field can put IME Disabled/Enabled
            // before the next shortcut. As in route_opening_edits, permit
            // only that passive prefix, never an edit or a later handoff.
            let press = input.events.iter().position(|e| e == event).unwrap_or(0);
            input.events.iter().enumerate().any(|(index, e)| {
                matches!(e, egui::Event::Ime(_))
                    && (index >= press || !crate::command_palette::ime_lifecycle(e))
            })
        })
        || find_query.is_some_and(|id| find_ime_owns_navigation(ctx, id))
}

impl TerminalApp {
    fn current_terminal_ime_owner(&self) -> Option<crate::terminal_ime::Owner> {
        self.session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .map(|session| crate::terminal_ime::Owner {
                epoch: self.active_session_epoch,
                instance: std::sync::Arc::as_ptr(&session.terminal) as usize,
            })
    }

    pub(crate) fn cancel_terminal_ime(&mut self) {
        self.terminal_ime.sync(None);
        if let Some(terminal) = self.ime_origin_terminal.take() {
            let mut terminal = terminal.lock();
            terminal.clear_preedit();
            terminal.ime_enabled = false;
        }
    }

    fn sync_terminal_ime_owner(&mut self, ctx: &egui::Context, focused: bool) {
        let owner = (focused
            && !self.terminal_input_blocked(ctx)
            && !self.block_chrome_owns_keyboard(ctx)
            && !self.active_terminal_is_read_only())
        .then(|| self.current_terminal_ime_owner())
        .flatten();
        if self.terminal_ime.sync(owner) {
            if let Some(terminal) = self.ime_origin_terminal.take() {
                let mut terminal = terminal.lock();
                terminal.clear_preedit();
                terminal.ime_enabled = false;
            }
        }
    }

    /// Reset the real window input context after retiring a composition owner.
    /// Local quarantine remains in force until native Closed/Opened/Commit
    /// events retire it. Observers never reach this ROOT-only service.
    pub(crate) fn service_terminal_ime_reset(&mut self, ctx: &egui::Context) {
        if ctx.viewport_id() != egui::ViewportId::ROOT || !self.terminal_ime.take_native_reset() {
            return;
        }
        self.renderer.reset_ime_state();
        for renderer in &mut self.pane_renderers {
            renderer.reset_ime_state();
        }
        ctx.send_viewport_cmd_to(
            egui::ViewportId::ROOT,
            egui::ViewportCommand::IMEAllowed(false),
        );
        ctx.request_repaint();
    }

    pub(crate) fn finish_terminal_ime_reset(&mut self, ctx: &egui::Context) {
        self.service_terminal_ime_reset(ctx);
        if ctx.viewport_id() != egui::ViewportId::ROOT || !self.terminal_ime.take_native_restore() {
            return;
        }
        // Resolve the NEW input owner after pointer/modal/pane dispatch and
        // actual rendering. Pre-pass state can still name the old terminal.
        let text_editor = ctx.output(|output| output.ime.is_some());
        let terminal = !self.active_projection_unavailable()
            && !self.active_terminal_is_read_only()
            && !self.terminal_input_blocked(ctx)
            && !self.block_chrome_owns_keyboard(ctx);
        // Native IME capability and keyboard focus are separate. Keep an
        // eligible context ready while blurred so its first returning key is
        // filtered by IME; winit focuses it only for the active native window.
        ctx.send_viewport_cmd_to(
            egui::ViewportId::ROOT,
            egui::ViewportCommand::IMEAllowed(text_editor || terminal),
        );
        ctx.request_repaint();
    }

    /// Predict egui's interaction position for this batch, independently of
    /// the drag/drop hover tracker. egui starts from previous latest_pos,
    /// updates on moves AND button edges, and retains interact_pos on Gone.
    fn ime_batch_interaction_pos(
        previous_latest: Option<egui::Pos2>,
        events: &[egui::Event],
    ) -> Option<egui::Pos2> {
        let mut interaction = previous_latest;
        for event in events {
            match event {
                egui::Event::PointerMoved(pos) | egui::Event::PointerButton { pos, .. } => {
                    interaction = Some(*pos);
                }
                _ => {}
            }
        }
        interaction
    }

    /// Renderer slots are reused across tabs and pane reorders. A wheel can
    /// focus only the session whose live terminal content occupies the hit.
    pub(crate) fn split_terminal_wheel_pane_at(&self, pos: egui::Pos2) -> Option<usize> {
        let layout = self.layout();
        if layout.panes().len() < 2 || layout.divider_at(pos).is_some() {
            return None;
        }
        layout
            .panes()
            .iter()
            .zip(&self.pane_renderers)
            .find_map(|(pane, renderer)| {
                if !pane.rect.contains(pos) {
                    return None;
                }
                let session = self.session_manager.sessions().get(pane.session_idx)?;
                (session.shell.view_attached()
                    && renderer.live_content_contains(session.terminal.data_ptr() as usize, pos))
                .then_some(pane.session_idx)
            })
    }

    /// Run before egui sees this batch, including before modal Enter handlers.
    /// Lifecycle and candidate Enter retain event order; later delivery also
    /// checks this batch's original session rather than trusting active focus.
    pub(crate) fn prepare_terminal_ime_input(
        &mut self,
        ctx: &egui::Context,
        raw: &mut egui::RawInput,
    ) {
        self.sync_terminal_ime_owner(ctx, raw.focused);
        self.frame_ime_owner = (raw.focused
            && !self.terminal_input_blocked(ctx)
            && !self.block_chrome_owns_keyboard(ctx)
            && !self.active_terminal_is_read_only())
        .then(|| self.current_terminal_ime_owner())
        .flatten();
        // A native batch may already contain press/repeats/release before we
        // claim its hold. This local flag never survives to await a lost release.
        let mut claimed_in_batch = false;
        let mut pointer_owns_suffix = false;
        let mut pointer_candidate_pending = false;
        // Match the main input path's wheel-to-pane routing. Scrolling the
        // current pane is not an ownership change and preserves composition.
        let wheel_in_batch = raw
            .events
            .iter()
            .any(|event| matches!(event, egui::Event::MouseWheel { .. }));
        let wheel_changes_pane = wheel_in_batch
            && Self::ime_batch_interaction_pos(
                ctx.input(|input| input.pointer.latest_pos()),
                &raw.events,
            )
            .is_some_and(|pos| {
                !self
                    .reference_inspector_drawer_rect(ctx)
                    .is_some_and(|rect| rect.contains(pos))
                    && self
                        .split_terminal_wheel_pane_at(pos)
                        .is_some_and(|index| index != self.session_manager.active_index())
            });
        raw.events.retain(|event| {
            let pointer_boundary =
                matches!(event, egui::Event::PointerButton { pressed: true, .. })
                    || (wheel_changes_pane && matches!(event, egui::Event::MouseWheel { .. }));
            if pointer_boundary && self.frame_ime_owner.is_some() {
                // Pointer dispatch (including opening chrome) happens later.
                // Keep earlier Commit bytes in order; the suffix has no
                // proven terminal owner. Same-pane clicks are conservative.
                pointer_candidate_pending |= self.terminal_ime.has_composition();
                pointer_owns_suffix = true;
                self.cancel_terminal_ime();
            }
            match event {
                egui::Event::WindowFocused(false) => {
                    self.cancel_terminal_ime();
                    self.frame_ime_owner = None;
                }
                egui::Event::Key {
                    key: egui::Key::Enter,
                    pressed: true,
                    ..
                } => {
                    let ime_claims_enter = self.terminal_ime.claim_enter();
                    if claimed_in_batch || pointer_candidate_pending || ime_claims_enter {
                        pointer_candidate_pending = false;
                        claimed_in_batch = true;
                        return false;
                    }
                }
                egui::Event::Key {
                    key: egui::Key::Enter,
                    pressed: false,
                    ..
                } => {
                    claimed_in_batch = false;
                }
                egui::Event::Text(text)
                    if !pointer_owns_suffix
                        && self.frame_ime_owner.is_some()
                        && text.chars().any(|character| !character.is_control()) =>
                {
                    self.terminal_ime.observe_keyboard_text();
                }
                egui::Event::Ime(event) => {
                    use crate::terminal_ime::Event;
                    #[allow(deprecated)]
                    let lifecycle = match event {
                        egui::ImeEvent::Enabled => Event::Opened,
                        egui::ImeEvent::Disabled => Event::Closed,
                        egui::ImeEvent::Preedit { text, .. } => Event::Preedit {
                            empty: text.is_empty(),
                        },
                        egui::ImeEvent::Commit(_) => Event::Commit,
                        _ => Event::Other,
                    };
                    if pointer_owns_suffix {
                        if matches!(lifecycle, Event::Preedit { empty: false }) {
                            self.terminal_ime.reject_unowned_preedit();
                            pointer_candidate_pending = true;
                        }
                        if matches!(lifecycle, Event::Commit) {
                            pointer_candidate_pending = true;
                        }
                        // Still retire an old Commit/Closed tombstone. It must
                        // not consume the overlay's next genuine composition.
                        self.terminal_ime.admit(lifecycle);
                        return false;
                    }
                    if !self.terminal_ime.admit(lifecycle) {
                        return false;
                    }
                    if matches!(lifecycle, Event::Preedit { empty: false })
                        && self.frame_ime_owner.is_some()
                    {
                        self.ime_origin_terminal = self
                            .session_manager
                            .sessions()
                            .get(self.session_manager.active_index())
                            .map(|session| std::sync::Arc::clone(&session.terminal));
                    }
                    if matches!(lifecycle, Event::Commit | Event::Closed) {
                        if let Some(terminal) = self.ime_origin_terminal.take() {
                            terminal.lock().clear_preedit();
                        }
                    }
                }
                _ => {}
            }
            true
        });
        if pointer_owns_suffix {
            // The legacy display pre-scan must not redraw an earlier preedit
            // after we cancelled it. Earlier commits remain ordered input.
            raw.events.retain(|event| {
                !matches!(event, egui::Event::Ime(ime)
                if !matches!(ime, egui::ImeEvent::Commit(_)))
            });
        }
        // Native input has already observed the entire batch. Claim only if
        // its candidate hold survived: an earlier press/release must not adopt
        // a later fresh Enter whose physical press is now in the native set.
        if claimed_in_batch {
            self.native_enter_ownership.claim_pressed();
        }
    }

    pub(crate) fn discard_stale_frame_ime(&mut self) {
        if self.frame_ime_owner.is_none()
            || self.frame_ime_owner != self.current_terminal_ime_owner()
        {
            self.frame_events
                .retain(|event| !matches!(event, egui::Event::Ime(_)));
        }
    }

    pub(crate) fn claim_enter_for_prompt_recall(&mut self) {
        self.native_enter_ownership.claim_pressed();
        claim_prompt_fill_enter(
            self.prompt_fill_enter_down,
            &mut self.prompt_fill_enter_latch,
        );
    }

    /// Reconcile the input owner before any PTY may negotiate focus reporting.
    pub(crate) fn sync_terminal_focus(&self, ctx: &egui::Context, window_focused: bool) -> bool {
        let active = self.session_manager.active_index();
        let owner = (window_focused
            && self.layout().focused_session_idx() == Some(active)
            && self.layout().session_indices().contains(&active)
            && !self.terminal_input_blocked(ctx)
            && !self.block_chrome_owns_keyboard(ctx)
            && !self.active_terminal_is_read_only()
            && !self.active_projection_unavailable())
        .then_some(active);
        let changed = crate::terminal_focus::reconcile(
            self.session_manager
                .sessions()
                .iter()
                .map(|session| session.terminal.as_ref()),
            owner,
        );
        if changed {
            // Focus replies use the existing ordered response pump, including
            // transitions discovered after the frame's last PTY drain.
            ctx.request_repaint();
        }
        owner == Some(active)
    }

    pub(crate) fn block_chrome_owns_keyboard(&self, ctx: &egui::Context) -> bool {
        self.vim9_chrome_owns_keyboard(ctx)
            || crate::terminal_entry::picker_owns_keyboard(ctx)
            || self.config.command_cards_enabled()
                && (super::rendering::block_workspace_has_focus(ctx)
                    || crate::ui::block_action_has_focus(ctx))
    }

    pub(crate) fn return_focus_to_terminal(&mut self, ctx: &egui::Context) {
        self.local_preview_panel.set_escape_owner(false);
        egui::Popup::close_all(ctx);
        if let Some(id) = ctx.memory(|memory| memory.focused()) {
            ctx.memory_mut(|memory| memory.surrender_focus(id));
        }
        self.renderer.request_keyboard_focus();
        for renderer in &mut self.pane_renderers {
            renderer.request_keyboard_focus();
        }
    }

    pub(crate) fn codex_ide_open(&self) -> bool {
        #[cfg(unix)]
        {
            self.codex_ide_panel.open
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    pub(crate) fn terminal_input_blocked(&self, ctx: &egui::Context) -> bool {
        self.codex_ide_open() || self.terminal_input_blocked_by_ui(ctx, false, false)
    }

    /// The terminal's measured body region remains available beside an idle
    /// Eva dock even while that dock owns the keyboard.
    pub(crate) fn eva_body_input_blocked(&self, ctx: &egui::Context) -> bool {
        self.terminal_input_blocked_by_ui(ctx, true, false)
            || egui::Popup::is_any_open(ctx)
            || self.organism.eva.card_has_preedit()
            || (self.organism.eva.card_owns_input() && self.reference_eva_dock(ctx).is_none())
    }

    fn terminal_input_blocked_by_ui(
        &self,
        ctx: &egui::Context,
        ignore_eva_card: bool,
        ignore_focused_find_query: bool,
    ) -> bool {
        if self.codex_ide_open() {
            return true;
        }
        #[cfg(unix)]
        if self.notebook_panel.is_open() {
            return true;
        }
        self.terminal_close_confirmation_pending()
            || self.sidebar_name_dialog.is_some()
            || self.sidebar_delete_dialog.is_some()
            || self.organism.eva.close_dialog_owns_input()
            || self.remote_desktop.is_some()
            || self.remote_picker.is_open
            || self.help_panel.is_open
            || self.reference_navigation_drawer_rect(ctx).is_some()
            || (!ignore_eva_card && self.eva_card_owns_terminal_input(ctx))
            || self.block_review.is_some()
            || self.agent_sessions.is_open
            || self.agent_sessions.remote.open
            || self
                .agent_sessions
                .workspace_menu_ids
                .iter()
                .any(|id| egui::Popup::is_id_open(ctx, *id))
            || self.agent_sessions.workspace_task.is_some()
            || self.ai_chat_panel.is_open
            || self.sidebar.view == crate::sidebar::SidebarView::Tasks
            || (self.sidebar.view == crate::sidebar::SidebarView::Files
                && self.sidebar.path_entry_open
                && self.reference_inspector_visible(ctx)
                && !self.active_file_preview_is_open()
                && ctx.memory(|memory| memory.has_focus(egui::Id::new(crate::FILES_PATH_ENTRY_ID))))
            || self.vim9_dialog_is_open()
            || (egui::Popup::is_any_open(ctx)
                && self
                    .session_manager
                    .sessions()
                    .get(self.session_manager.active_index())
                    .is_some_and(|session| {
                        self.vim9_editors.contains_key(&session.metadata.session_id)
                    }))
            || should_block_terminal_input(
                self.search_state.is_open && !ignore_focused_find_query,
                self.config_panel.is_open,
                self.search_replace_panel.is_open,
                self.pending_paste_confirm.is_some(),
                self.command_palette.is_open,
                self.block_search.is_open,
                self.history_picker.is_some(),
                self.workflow_picker.is_some() || self.workflow_args.is_some(),
                ctx.text_edit_focused()
                    && !ignore_focused_find_query
                    && (!ignore_eva_card || !self.eva_card_has_keyboard_focus(ctx)),
            )
    }

    pub(crate) fn active_terminal_is_read_only(&self) -> bool {
        self.session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .is_some_and(|session| {
                session.purpose == crate::session::SessionPurpose::RetainedCommand
                    || !session.shell.view_attached()
            })
    }

    pub(crate) fn session_projection_unavailable(&self, session_id: &str) -> bool {
        self.session_manager
            .index_of(session_id)
            .and_then(|index| self.session_manager.sessions().get(index))
            .is_none_or(|session| session.terminal.lock().projection_unavailable().is_some())
    }

    pub(crate) fn active_projection_unavailable(&self) -> bool {
        self.session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .is_some_and(|session| session.terminal.lock().projection_unavailable().is_some())
    }

    fn copy_active_selection(&mut self) {
        if self.active_projection_unavailable() {
            self.block_selection = None;
            self.set_status("Copy unavailable: terminal content is not displayed");
            return;
        }
        let selected = {
            let session = self.session_manager.get_active_session_mut();
            session.terminal.lock().copy_selection()
        };

        let active_session_id = self
            .session_manager
            .get_active_session_mut()
            .metadata
            .session_id
            .clone();
        let has_blocks = self
            .block_selection
            .as_ref()
            .is_some_and(|selection| selection.session_id == active_session_id);
        match copy_selection_route(selected.is_some(), has_blocks) {
            CopySelectionRoute::TerminalText => {
                let text = selected.expect("route checked terminal selection");
                let char_count = text.chars().count();
                match self
                    .clipboard
                    .as_ref()
                    .map(|clipboard| clipboard.copy(&text))
                {
                    Some(Ok(())) => self.set_status(format!("Copied {} characters", char_count)),
                    Some(Err(error)) => self.set_status_for(
                        format!("Copy failed: {}", error),
                        std::time::Duration::from_secs(4),
                    ),
                    None => self.set_status("Clipboard is unavailable"),
                }
            }
            CopySelectionRoute::CommandBlocks => self.block_copy_block(),
            CopySelectionRoute::None => self.set_status("Nothing selected"),
        }
    }

    fn paste_active_clipboard(&mut self, host_text: Option<String>) -> bool {
        if self.active_terminal_is_read_only() {
            self.set_status("Exited Agent terminals are read-only");
            return false;
        }
        let session = self.session_manager.get_active_session_mut();
        let paste = match crate::clipboard_paste(self.clipboard.as_ref(), session, host_text) {
            Ok(paste) => paste,
            Err(error) => {
                self.set_status_for(error, std::time::Duration::from_secs(4));
                return false;
            }
        };
        let active_session_id = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .map(|session| session.metadata.session_id.clone());
        let direct_input_blocked = active_session_id
            .as_deref()
            .is_none_or(|session_id| self.direct_input_is_blocked_for_session(session_id));
        let session = self.session_manager.get_active_session_mut();
        match crate::paste_clipboard_into_session(
            session,
            paste,
            self.config.paste_confirm,
            direct_input_blocked,
            &mut self.pending_paste_confirm,
            #[cfg(target_os = "linux")]
            &mut self.ssh_image,
            #[cfg(target_os = "linux")]
            &self.osc_paste_input_barriers,
        ) {
            // 粘贴也是用户字节:与键盘输入一样丢弃 block 选中。
            Ok(true) if self.pending_paste_confirm.is_none() => {
                if let Some(session_id) = active_session_id {
                    self.clear_block_selection_for_session(&session_id);
                }
                return true;
            }
            Ok(true) => {}
            Ok(false) => self.set_status("Clipboard contains no text"),
            Err(error) => self.set_status_for(
                format!("Paste failed: {error}"),
                std::time::Duration::from_secs(4),
            ),
        }
        false
    }

    fn queue_terminal_control_input(&mut self, byte: u8) {
        if self.active_terminal_is_read_only() {
            self.set_status("Exited Agent terminals are read-only");
            return;
        }
        let (accepted, session_id) = {
            let session = self.session_manager.get_active_session_mut();
            (
                session.queue_input(&[byte]),
                session.metadata.session_id.clone(),
            )
        };
        if accepted_terminal_input_clears_block_selection(accepted, false) {
            self.clear_block_selection_for_session(&session_id);
            self.organism.accepted_input(&session_id);
        } else {
            self.set_status("Terminal input retry buffer is full");
        }
    }

    fn set_font_size_from_command(&mut self, ctx: &egui::Context, target_size: f32, action: &str) {
        if self.set_vim9_buffer_font_size(target_size) {
            ctx.request_repaint();
            self.set_status(format!(
                "Vim buffer {action}: {:.0} pt",
                self.vim9_buffer_font_size()
            ));
            return;
        }
        let new_font_size = config::Config::clamp_font_size(target_size);
        if (new_font_size - self.config.font_size).abs() <= 0.01 {
            self.set_status(format!(
                "Font size is already at {:.0} pt",
                self.config.font_size
            ));
            return;
        }

        let old_main = self.config.font_size;
        let old_ui = self.config.effective_ui_font_size();
        self.config.font_size = new_font_size;
        self.config_panel
            .adopt_font_sizes(old_main, old_ui, &self.config);
        self.apply_font_size_change(ctx);
        self.schedule_config_save();
        self.set_status(format!("{action}: {:.0} pt", self.config.font_size));
    }

    fn adjust_opacity_from_command(&mut self, ctx: &egui::Context, delta: f32) {
        let new_opacity = (self.config.opacity + delta).clamp(0.05, 1.0);
        if (new_opacity - self.config.opacity).abs() <= f32::EPSILON {
            self.set_status(format!(
                "Opacity is already at {:.0}%",
                self.config.opacity * 100.0
            ));
            return;
        }

        self.config.opacity = new_opacity;
        // Surgical apply: only the renderers' opacity changes. The full
        // apply_runtime_config path re-applies pixels_per_point and rebuilds
        // fonts, which visibly rescales the whole UI on every keypress.
        self.renderer.opacity = new_opacity;
        for renderer in &mut self.pane_renderers {
            renderer.opacity = new_opacity;
        }
        ctx.request_repaint();
        self.schedule_config_save();
        self.set_status(format!("Opacity: {:.0}%", self.config.opacity * 100.0));
    }

    /// The one execution path for commands, independent of whether they came
    /// from a configurable keybinding or the command palette. `true` means the
    /// application requested that the viewport close.
    pub(crate) fn dispatch_command(
        &mut self,
        ctx: &egui::Context,
        command: keybindings::Command,
    ) -> bool {
        match command {
            keybindings::Command::Vim9Open => {
                let target = self.vim9_project_target();
                self.open_vim9_ide(jterm_core::vim9::Vim9EntryRequest::user_action(target));
            }
            command @ (keybindings::Command::Vim9QuickOpen
            | keybindings::Command::Vim9Goto
            | keybindings::Command::Vim9NavigateBack
            | keybindings::Command::Vim9NavigateForward
            | keybindings::Command::Vim9Save
            | keybindings::Command::Vim9SaveAll
            | keybindings::Command::Vim9Search
            | keybindings::Command::Vim9CancelSearch
            | keybindings::Command::Vim9Build
            | keybindings::Command::Vim9PreviousBuffer
            | keybindings::Command::Vim9NextBuffer
            | keybindings::Command::Vim9CloseBuffer
            | keybindings::Command::Vim9NextProblem
            | keybindings::Command::Vim9PreviousProblem) => self.dispatch_vim9_command(command),
            keybindings::Command::SessionNew => {
                self.new_tab();
            }
            command @ (keybindings::Command::SessionNewShell
            | keybindings::Command::SessionNewBlock
            | keybindings::Command::SessionNewUnified
            | keybindings::Command::SessionNewChat) => {
                self.new_tab_with_mode(command.new_tab_mode().expect("explicit tab mode"));
            }
            keybindings::Command::SessionClose => {
                // 关 tab 连带关掉它所有的分屏窗格。
                let active_tab = self.tabs.active_index();
                if !self.request_tab_close(active_tab, ctx) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return true;
                }
            }
            keybindings::Command::SessionNext => self.activate_next_session(),
            keybindings::Command::SessionPrev => self.activate_prev_session(),
            keybindings::Command::SessionJump(index) => {
                // Alt+N 选第 N 个 tab,与 tab 栏上看到的顺序一致。
                if !self.activate_tab(index) {
                    self.set_status(format!("Tab {} is not available", index + 1));
                }
            }
            keybindings::Command::SessionLast => {
                if let Some(last_tab) = self.tabs.len().checked_sub(1) {
                    self.activate_tab(last_tab);
                }
            }
            keybindings::Command::SessionSwitcher => self.open_tab_switcher(ctx),
            keybindings::Command::SessionRecent => {
                self.clear_workspace_drag();
                if let Some(tab_idx) = self.tabs.recent_tab_index() {
                    self.activate_tab(tab_idx);
                } else {
                    self.set_status("No other recently used tab");
                }
            }
            keybindings::Command::SessionPrevActive => {
                if !self.activate_previous_session() {
                    self.set_status("No previous session to switch to");
                }
            }
            keybindings::Command::EditCopy => self.copy_active_selection(),
            keybindings::Command::QuickSelect => self.open_quick_select(ctx),
            keybindings::Command::EditPaste => {
                self.paste_active_clipboard(None);
            }
            keybindings::Command::SearchOpen => {
                self.search_state.open();
                self.refresh_search_matches();
            }
            keybindings::Command::SearchClose => {
                self.search_state.close();
                self.save_ui_history();
            }
            keybindings::Command::SearchNext => self.select_next_search_match(),
            keybindings::Command::SearchPrev => self.select_prev_search_match(),
            keybindings::Command::SearchHistoryPrev => {
                self.search_state.history_prev();
                self.refresh_search_matches();
            }
            keybindings::Command::SearchHistoryNext => {
                self.search_state.history_next();
                self.refresh_search_matches();
            }
            keybindings::Command::UiHistoryReload => self.reload_ui_history(),
            keybindings::Command::SearchReplaceToggle => self.search_replace_panel.toggle(),
            keybindings::Command::HistoryPickerToggle => self.history_picker_toggle(),
            keybindings::Command::WorkflowPickerToggle => self.workflow_picker_toggle(),
            keybindings::Command::TerminalSendSigint => self.queue_terminal_control_input(0x03),
            keybindings::Command::TerminalSendEof => self.queue_terminal_control_input(0x04),
            keybindings::Command::TerminalClear => self.queue_terminal_control_input(0x0c),
            keybindings::Command::TerminalScrollUp => {
                if !self.block_context_scroll(crate::block_mode::SelectStep::Older) {
                    self.scroll_active_terminal(3);
                }
            }
            keybindings::Command::TerminalScrollDown => {
                if !self.block_context_scroll(crate::block_mode::SelectStep::Newer) {
                    self.scroll_active_terminal(-3);
                }
            }
            keybindings::Command::TerminalJumpPrevMark => {
                if self.block_scroll_selected_edge(false) {
                    return false;
                }
                let jumped = self.jump_adjacent_command(false);
                if !jumped {
                    self.set_status("No previous command mark");
                }
            }
            keybindings::Command::TerminalJumpNextMark => {
                if self.block_scroll_selected_edge(true) {
                    return false;
                }
                let jumped = self.jump_adjacent_command(true);
                if !jumped {
                    self.set_status("No next command mark");
                }
            }
            keybindings::Command::BlockJumpFirstFailed => self.block_jump_first_failed(),
            keybindings::Command::BlockCopyCommand => self.block_copy_command(),
            keybindings::Command::BlockCopyOutput => self.block_copy_output(),
            keybindings::Command::BlockRecallCommand => self.block_recall_command(),
            keybindings::Command::BlockSelectPrev => self.block_select_prev(),
            keybindings::Command::BlockSelectNext => self.block_select_next(),
            keybindings::Command::BlockSelectAll => self.block_select_all(),
            keybindings::Command::BlockReinputSelectedCommands => {
                self.block_reinput_selected_commands()
            }
            keybindings::Command::BlockCopyBlock => self.block_copy_block(),
            keybindings::Command::BlockCopyMarkdown => self.block_copy_markdown(),
            keybindings::Command::BlockJumpPrevFailed => self.block_jump_prev_failed(),
            keybindings::Command::BlockJumpNextFailed => self.block_jump_next_failed(),
            keybindings::Command::BlockSearchToggle => self.block_search_toggle(),
            keybindings::Command::BlockToggleBookmark => self.block_toggle_bookmark(),
            keybindings::Command::BlockToggleCollapse => self.block_toggle_collapse(),
            keybindings::Command::BlockCollapseSelected => {
                self.block_set_selected_output_collapsed(true)
            }
            keybindings::Command::BlockExpandSelected => {
                self.block_set_selected_output_collapsed(false)
            }
            keybindings::Command::BlockJumpPrevBookmark => {
                self.block_jump_bookmark(crate::block_mode::SelectStep::Older)
            }
            keybindings::Command::BlockJumpNextBookmark => {
                self.block_jump_bookmark(crate::block_mode::SelectStep::Newer)
            }
            keybindings::Command::BlockClear => self.block_clear_blocks(),
            keybindings::Command::BlockUndoClear => self.block_undo_clear(),
            keybindings::Command::BlockExportSessionMarkdown => {
                self.block_export_session(crate::block_export::SessionExportFormat::Markdown)
            }
            keybindings::Command::BlockExportSessionJson => {
                self.block_export_session(crate::block_export::SessionExportFormat::Json)
            }
            keybindings::Command::BlockCompareSelected => self.block_compare_selected(),
            keybindings::Command::BlockExportSelectedMarkdown => {
                self.block_export_selected(crate::block_export::SessionExportFormat::Markdown)
            }
            keybindings::Command::BlockExportSelectedJson => {
                self.block_export_selected(crate::block_export::SessionExportFormat::Json)
            }
            keybindings::Command::FontIncrease => self.set_font_size_from_command(
                ctx,
                self.vim9_buffer_font_size() + 1.0,
                "Font increased",
            ),
            keybindings::Command::FontDecrease => self.set_font_size_from_command(
                ctx,
                self.vim9_buffer_font_size() - 1.0,
                "Font decreased",
            ),
            keybindings::Command::FontReset => {
                self.set_font_size_from_command(ctx, config::DEFAULT_FONT_SIZE, "Font size reset")
            }
            keybindings::Command::OpacityIncrease => self.adjust_opacity_from_command(ctx, 0.025),
            keybindings::Command::OpacityDecrease => self.adjust_opacity_from_command(ctx, -0.025),
            keybindings::Command::TerminalSplitVertical => self.split_terminal(false),
            keybindings::Command::TerminalSplitHorizontal => self.split_terminal(true),
            keybindings::Command::TerminalClosePane => self.close_focused_pane_or_session(ctx),
            keybindings::Command::PaneFocusNext => {
                if !self.layout_mut().focus_pane(layout::PaneDirection::Next) {
                    self.set_status("Only one pane is open");
                }
                self.sync_active_session_to_focused_pane();
            }
            keybindings::Command::PaneFocusPrev => {
                if !self.layout_mut().focus_pane(layout::PaneDirection::Prev) {
                    self.set_status("Only one pane is open");
                }
                self.sync_active_session_to_focused_pane();
            }
            keybindings::Command::PaneFocusLeft => {
                self.focus_physical_pane(layout::PaneDirection::Left, "left")
            }
            keybindings::Command::PaneFocusRight => {
                self.focus_physical_pane(layout::PaneDirection::Right, "right")
            }
            keybindings::Command::PaneFocusUp => {
                self.focus_physical_pane(layout::PaneDirection::Up, "above")
            }
            keybindings::Command::PaneFocusDown => {
                self.focus_physical_pane(layout::PaneDirection::Down, "below")
            }
            keybindings::Command::PaneResizeLeft => {
                self.resize_pane(layout::PaneDirection::Left, "left")
            }
            keybindings::Command::PaneResizeRight => {
                self.resize_pane(layout::PaneDirection::Right, "right")
            }
            keybindings::Command::PaneResizeUp => self.resize_pane(layout::PaneDirection::Up, "up"),
            keybindings::Command::PaneResizeDown => {
                self.resize_pane(layout::PaneDirection::Down, "down")
            }
            keybindings::Command::PaneZoomToggle => {
                if self.layout_mut().toggle_focused_pane_zoom() {
                    self.force_resize_session = true;
                    ctx.request_repaint();
                    self.set_status(if self.layout().is_zoomed() {
                        "Focused pane zoomed"
                    } else {
                        "Pane zoom restored"
                    });
                } else {
                    self.set_status("Only one pane is open");
                }
            }
            keybindings::Command::PaneEqualize => {
                if self.layout_mut().equalize_splits() {
                    self.schedule_session_save();
                    ctx.request_repaint();
                    self.set_status("Pane dividers reset to 50/50");
                } else {
                    self.set_status("Pane dividers are already equal");
                }
            }
            keybindings::Command::PaneSwap => {
                // frost 的 pane:swap:焦点窗格与渲染顺序中的下一个叶子互换,
                // 多窗格时各 pane 的 shell 在下一帧按各自 rect 自动 resize。
                if self.layout_mut().swap_focused_with_next() {
                    self.sync_active_session_to_focused_pane();
                    self.schedule_session_save();
                    self.set_status("Swapped panes");
                    ctx.request_repaint();
                } else {
                    self.set_status("Only one pane is open");
                }
            }
            keybindings::Command::WindowClose => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return true;
            }
            keybindings::Command::CommandPaletteToggle => {
                if self.command_palette.is_open {
                    self.command_palette.close();
                } else {
                    self.open_command_palette(ctx);
                }
            }
            keybindings::Command::EvaAsk
            | keybindings::Command::EvaExplainSelection
            | keybindings::Command::EvaNeedsYou
            | keybindings::Command::EvaPauseCloud => {
                self.organism
                    .eva
                    .configure(self.config.eva_companion_enabled);
                if !self.organism.eva.enabled() {
                    self.set_status("Enable Eva in Settings first.");
                } else if command == keybindings::Command::EvaPauseCloud {
                    let message = self
                        .organism
                        .eva
                        .pause_cloud(ctx)
                        .map_or_else(|reason| reason, |()| "Cloud pause requested.");
                    self.set_status(message);
                } else {
                    self.organism
                        .eva
                        .open_palette_chat(command == keybindings::Command::EvaNeedsYou);
                    if command == keybindings::Command::EvaExplainSelection {
                        if let Err(reason) = self.organism.eva.queue_selection_review(true) {
                            self.set_status(reason);
                        }
                    }
                    ctx.request_repaint();
                }
            }
            keybindings::Command::OrganismHello => {
                let target = self
                    .session_manager
                    .sessions()
                    .get(self.session_manager.active_index())
                    .map(|session| session.metadata.session_id.clone());
                self.say_hello_to_organism(ctx, target.as_deref());
            }
            keybindings::Command::OrganismCompany
            | keybindings::Command::OrganismStory
            | keybindings::Command::OrganismRest => {
                let target = self
                    .session_manager
                    .sessions()
                    .get(self.session_manager.active_index())
                    .map(|session| session.metadata.session_id.clone());
                let intent = match command {
                    keybindings::Command::OrganismStory => {
                        jterm_core::organism_companion::CompanionIntent::Story
                    }
                    keybindings::Command::OrganismRest => {
                        jterm_core::organism_companion::CompanionIntent::Rest
                    }
                    _ => jterm_core::organism_companion::CompanionIntent::Company,
                };
                self.talk_to_organism(ctx, target.as_deref(), intent);
            }
            keybindings::Command::OrganismCareToggle | keybindings::Command::OrganismCareSnooze => {
                let target = self
                    .session_manager
                    .sessions()
                    .get(self.session_manager.active_index())
                    .map(|session| session.metadata.session_id.clone());
                self.configure_organism_care(
                    ctx,
                    target.as_deref(),
                    command == keybindings::Command::OrganismCareSnooze,
                );
            }
            keybindings::Command::HelpToggle => {
                self.help_panel.toggle();
                if !self.help_panel.is_open {
                    self.return_focus_to_terminal(ctx);
                    self.set_status("Shortcut help closed");
                }
            }
            keybindings::Command::ConfigOpen => {
                self.config_panel.open(&self.config);
                self.config_panel.edit_debug_overlay = self.debug_panel.is_open;
            }
            keybindings::Command::ConfigClose => self.config_panel.close(),
            keybindings::Command::ConfigToggle => self.config_panel.toggle(&self.config),
            keybindings::Command::DebugToggle => {
                self.debug_panel.toggle();
                self.set_status("Debug overlay toggled");
            }
            keybindings::Command::CopyDirectory => {
                if let Some(directory) = self.palette_directory_copy() {
                    ctx.copy_text(directory);
                    self.set_status("Copied current directory");
                } else {
                    self.set_status("The current directory is unavailable or private");
                }
            }
            command @ (keybindings::Command::WallpaperToggle
            | keybindings::Command::WallpaperShow
            | keybindings::Command::WallpaperHide
            | keybindings::Command::WallpaperSet(_)
            | keybindings::Command::WallpaperMotion
            | keybindings::Command::WallpaperNext
            | keybindings::Command::WallpaperPrevious) => {
                match command {
                    keybindings::Command::WallpaperToggle => {
                        self.config.workspace_wallpaper = !self.config.workspace_wallpaper
                    }
                    keybindings::Command::WallpaperShow => self.config.workspace_wallpaper = true,
                    keybindings::Command::WallpaperHide => self.config.workspace_wallpaper = false,
                    keybindings::Command::WallpaperSet(theme) => {
                        self.config.welcome_theme = theme;
                        self.config.workspace_wallpaper = true;
                    }
                    keybindings::Command::WallpaperMotion => {
                        self.config.wallpaper_animation = !self.config.wallpaper_animation;
                    }
                    keybindings::Command::WallpaperNext => {
                        self.config.welcome_theme = self.config.welcome_theme.offset(1);
                        self.config.workspace_wallpaper = true;
                    }
                    keybindings::Command::WallpaperPrevious => {
                        self.config.welcome_theme = self.config.welcome_theme.offset(-1);
                        self.config.workspace_wallpaper = true;
                    }
                    _ => unreachable!(),
                }
                self.config_panel.sync_from_config(&self.config);
                if let Err(error) = self.save_config_now() {
                    self.set_status(format!("Wallpaper changed, but saving failed: {error}"));
                } else {
                    self.set_status(format!(
                        "{} · {} wallpaper {} · animation {}",
                        self.config.welcome_theme.label(),
                        self.config.welcome_theme.chinese_name(),
                        if self.config.workspace_wallpaper {
                            "enabled"
                        } else {
                            "hidden"
                        },
                        if self.config.wallpaper_animation {
                            "on"
                        } else {
                            "paused"
                        }
                    ));
                }
                self.return_focus_to_terminal(ctx);
                ctx.request_repaint();
            }
            keybindings::Command::SidebarToggle => {
                if self.toggle_reference_navigation_drawer(ctx) {
                    return true;
                }
                self.sidebar.note_files_user_intent();
                self.sidebar.visible = !self.sidebar.visible;
                if self.sidebar.visible && self.sidebar.view == crate::sidebar::SidebarView::Files {
                    if let Some(error) = self.sidebar.refresh() {
                        self.set_status(format!("Files refresh failed: {error}"));
                    }
                }
                self.force_resize_session = true;
                self.return_focus_to_terminal(ctx);
                ctx.request_repaint();
            }
            keybindings::Command::AgentWorkspaceToggle => {
                self.set_agent_workspace_enabled(ctx, !self.config.agent_workspace_enabled);
            }
            keybindings::Command::ShowCodexCli => self.show_codex_cli(ctx),
            keybindings::Command::AgentLaunchCodex => {
                self.open_cli_tab(ctx, crate::cli_tab::Cli::Codex);
            }
            keybindings::Command::AgentLaunchAgy => {
                self.open_cli_tab(ctx, crate::cli_tab::Cli::Agy);
            }
            keybindings::Command::AgentResumeCodex => {
                self.open_cli_tab(ctx, crate::cli_tab::Cli::ResumeCodex);
            }
            keybindings::Command::AgentResumeAgy => {
                self.open_cli_tab(ctx, crate::cli_tab::Cli::ResumeAgy);
            }
            keybindings::Command::ShowCodexIde => {
                #[cfg(unix)]
                self.show_reference_codex_ide(ctx);
                #[cfg(not(unix))]
                self.set_status("Codex IDE requires a Unix platform");
            }
            keybindings::Command::JshInstall => {
                self.install_or_update_jsh();
            }
            keybindings::Command::RemoteDesktop => {
                if self.remote_desktop.is_none() {
                    self.remote_desktop = Some(crate::remote_desktop::Panel::new());
                }
                ctx.request_repaint();
            }
            keybindings::Command::RemotePicker => {
                self.remote_picker.toggle();
                if self.remote_picker.is_open && self.config.remote_hosts.is_empty() {
                    self.set_status(
                        "No [[remote_hosts]] in config; the panel includes copyable examples",
                    );
                }
            }
            keybindings::Command::AgentSessions => self.toggle_agent_sessions(),
            keybindings::Command::TaskToggle => self.toggle_tasks_view(),
            keybindings::Command::AgentToggle => {
                let session_id = self
                    .session_manager
                    .get_active_session_mut()
                    .metadata
                    .session_id
                    .clone();
                self.agent_panel.toggle(&self.config, session_id);
                self.set_status(if self.agent_panel.is_open {
                    "AI agent is open: every command waits for your approval before it runs"
                } else {
                    "AI agent closed"
                });
            }
            keybindings::Command::AiChatToggle => match self.ai_chat_panel.toggle(&self.config) {
                Ok(()) => {
                    self.set_status(if self.ai_chat_panel.is_open {
                        "AI chats are open: the conversation is read-only and does not run commands"
                    } else {
                        "AI chats closed"
                    });
                }
                Err(message) => {
                    self.set_status_for(message, std::time::Duration::from_secs(5));
                }
            },
        }
        false
    }

    pub(crate) fn dispatch_palette_command(
        &mut self,
        ctx: &egui::Context,
        command: keybindings::Command,
    ) -> bool {
        self.command_palette.execute_command(command.clone());
        if command == keybindings::Command::CommandPaletteToggle {
            let close_requested = self.dispatch_command(ctx, command);
            self.save_ui_history();
            return close_requested;
        }
        let hello_target = self.command_palette.organism_target.clone();
        let query_id = self.command_palette.query_widget_id;
        self.command_palette.close();
        // Reload is excluded from recents. Do not flush the current lists
        // before reading, even when this window has not detected a conflict.
        if command == keybindings::Command::UiHistoryReload {
            self.restore_palette_focus(ctx);
            return self.dispatch_command(ctx, command);
        }
        self.save_ui_history();
        if matches!(
            command,
            keybindings::Command::AgentLaunchCodex
                | keybindings::Command::AgentLaunchAgy
                | keybindings::Command::AgentResumeCodex
                | keybindings::Command::AgentResumeAgy
        ) {
            // Release the palette editor before checking terminal ownership.
            self.restore_palette_focus(ctx);
            if !self.palette_source_is_current() {
                self.set_status(
                    "The source pane changed. Reopen the palette in the target terminal.",
                );
                return false;
            }
        }
        if command == keybindings::Command::CopyDirectory {
            self.restore_palette_focus(ctx);
            if !self.palette_source_is_current() {
                self.set_status(
                    "The source pane changed. Reopen the command palette to copy its directory.",
                );
                return false;
            }
        }
        if command == keybindings::Command::SessionSwitcher {
            self.restore_palette_focus(ctx);
            if self.palette_source_is_current() {
                self.open_tab_switcher(ctx);
            } else {
                self.set_status("The source pane changed. Reopen Switch Tab.");
            }
            return false;
        }
        if command == keybindings::Command::QuickSelect {
            self.restore_palette_focus(ctx);
            if self.palette_source_is_current() {
                self.open_quick_select(ctx);
            } else {
                self.set_status("The source pane changed. Reopen Quick Select.");
            }
            return false;
        }
        if matches!(
            command,
            keybindings::Command::EvaAsk
                | keybindings::Command::EvaExplainSelection
                | keybindings::Command::EvaNeedsYou
                | keybindings::Command::EvaPauseCloud
        ) {
            if let Some(id) = query_id {
                ctx.memory_mut(|memory| memory.surrender_focus(id));
            }
            if command == keybindings::Command::EvaExplainSelection
                && hello_target.as_deref().is_none_or(|target| {
                    self.session_manager
                        .sessions()
                        .get(self.session_manager.active_index())
                        .is_none_or(|session| session.metadata.session_id != target)
                })
            {
                self.set_status(
                    "The source pane changed. Reopen the command palette in the pane to review.",
                );
                return false;
            }
        }
        if command == keybindings::Command::OrganismHello {
            // Release only this palette's actual editor, never another overlay.
            if let Some(id) = query_id {
                ctx.memory_mut(|memory| memory.surrender_focus(id));
            }
            self.say_hello_to_organism(ctx, hello_target.as_deref());
            return false;
        }
        if matches!(
            command,
            keybindings::Command::OrganismCompany
                | keybindings::Command::OrganismStory
                | keybindings::Command::OrganismRest
        ) {
            if let Some(id) = query_id {
                ctx.memory_mut(|memory| memory.surrender_focus(id));
            }
            let intent = match command {
                keybindings::Command::OrganismStory => {
                    jterm_core::organism_companion::CompanionIntent::Story
                }
                keybindings::Command::OrganismRest => {
                    jterm_core::organism_companion::CompanionIntent::Rest
                }
                _ => jterm_core::organism_companion::CompanionIntent::Company,
            };
            self.talk_to_organism(ctx, hello_target.as_deref(), intent);
            return false;
        }
        if matches!(
            command,
            keybindings::Command::OrganismCareToggle | keybindings::Command::OrganismCareSnooze
        ) {
            if let Some(id) = query_id {
                ctx.memory_mut(|memory| memory.surrender_focus(id));
            }
            self.configure_organism_care(
                ctx,
                hello_target.as_deref(),
                command == keybindings::Command::OrganismCareSnooze,
            );
            return false;
        }
        self.dispatch_command(ctx, command)
    }

    fn palette_source_is_current(&self) -> bool {
        self.session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .is_some_and(|session| {
                session.shell.view_attached()
                    && Some(&session.metadata.session_id)
                        == self.command_palette.organism_target.as_ref()
            })
    }

    fn restore_palette_focus(&mut self, ctx: &egui::Context) {
        ctx.memory_mut(|memory| {
            if let Some(editor) = self.command_palette.query_widget_id.take() {
                memory.surrender_focus(editor);
            }
            if let Some(previous) = self.command_palette.previous_focus.take() {
                memory.request_focus(previous);
            }
        });
    }

    fn quick_select_snapshot(&self) -> Option<crate::quick_select::QuickSelect> {
        self.session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .filter(|session| session.shell.view_attached())
            .and_then(|session| {
                let frame = session.terminal_presentation.last_frame.as_ref()?;
                let terminal = session.terminal.try_lock()?;
                if !frame.viewport.is_available()
                    || terminal.projection_unavailable().is_some()
                    || frame.viewport.key().alt_screen != terminal.is_alt_buffer_active()
                {
                    return None;
                }
                Some(crate::quick_select::QuickSelect::from_frame(
                    &frame.viewport,
                    &terminal,
                ))
            })
    }

    fn open_quick_select(&mut self, ctx: &egui::Context) {
        let Some(picker) = self.quick_select_snapshot() else {
            self.set_status("Quick Select needs a displayed terminal frame. Try again.");
            return;
        };
        self.open_command_palette(ctx);
        self.command_palette
            .set_quick_select(self.active_session_epoch, picker);
        ctx.request_repaint();
    }

    fn quick_select_source_is_current(&self) -> bool {
        self.palette_source_is_current()
            && self
                .command_palette
                .quick_select
                .as_ref()
                .is_some_and(|(epoch, _)| *epoch == self.active_session_epoch)
    }

    pub(crate) fn refresh_quick_select(&mut self, ctx: &egui::Context) {
        if !self.command_palette.can_refresh_quick_select() {
            return;
        }
        if !self.quick_select_source_is_current() {
            self.command_palette.close();
            self.restore_palette_focus(ctx);
            self.set_status("The source pane changed. Reopen Quick Select.");
            return;
        }
        let picker = self
            .quick_select_snapshot()
            .unwrap_or_else(crate::quick_select::QuickSelect::unavailable);
        self.command_palette
            .set_quick_select(self.active_session_epoch, picker);
        ctx.request_repaint();
    }

    pub(crate) fn finish_palette_id_copy(&mut self, ctx: &egui::Context, id: &str) {
        match self.clipboard.as_ref().map(|clipboard| clipboard.copy(id)) {
            Some(Ok(())) => {
                self.command_palette.close();
                self.restore_palette_focus(ctx);
                self.set_status(format!("Copied command ID {id}"));
            }
            Some(Err(_)) => {
                self.set_status("Copy failed. Check the system clipboard and try again.")
            }
            None => self.set_status("Clipboard is unavailable"),
        }
    }

    pub(crate) fn finish_quick_select(&mut self, ctx: &egui::Context, text: String) {
        if !self.quick_select_source_is_current() {
            self.set_status("The source pane changed. Reopen Quick Select.");
        } else {
            let result = self
                .clipboard
                .as_ref()
                .map(|clipboard| clipboard.copy(&text));
            match &result {
                Some(Ok(())) => {
                    self.set_status(format!("Copied {} characters", text.chars().count()))
                }
                Some(Err(error)) => self.set_status(format!("Copy failed: {error}")),
                None => self.set_status("Clipboard is unavailable"),
            }
            if !matches!(result, Some(Ok(()))) {
                self.command_palette.note_quick_copy_failure(ctx);
                return;
            }
        }
        self.command_palette.close();
        self.restore_palette_focus(ctx);
    }

    pub(crate) fn open_tab_switcher(&mut self, ctx: &egui::Context) {
        if self.command_palette.is_open && self.command_palette.tab_picker.is_some() {
            self.command_palette.close();
            self.restore_palette_focus(ctx);
            return;
        }
        let choices = self.tab_switch_choices();
        self.open_command_palette(ctx);
        self.command_palette.set_tab_choices(choices);
    }

    pub(crate) fn finish_tab_switcher(
        &mut self,
        ctx: &egui::Context,
        target: crate::tab_picker::TabTarget,
        query: String,
    ) {
        let source_current = self.palette_source_is_current();
        let choices = self.tab_switch_choices();
        let index = source_current
            .then(|| crate::tab_picker::resolve_target(&target, &query, &choices))
            .flatten();
        self.command_palette.close();
        self.restore_palette_focus(ctx);
        if let Some(index) = index {
            if self.activate_tab(index) {
                self.return_focus_to_terminal(ctx);
                return;
            }
        }
        self.set_status("The tab or source pane changed. Reopen Switch Tab.");
    }

    pub(crate) fn open_command_palette(&mut self, ctx: &egui::Context) {
        self.command_palette.open();
        self.command_palette.previous_focus = ctx.memory(|memory| memory.focused());
        self.command_palette.organism_target = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .map(|session| session.metadata.session_id.clone());
    }

    /// 切换活跃会话并同步分屏布局。会话归某个 tab 的某个窗格所有，因此这里
    /// 先切到拥有它的 tab，再在 tab 内聚焦对应窗格——绝不把它搬进别的窗格，
    /// 那会让 tab 高亮、键盘输入和可见内容三者分离。
    pub fn activate_session(&mut self, index: usize) -> bool {
        let previous_session_id = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .map(|session| session.metadata.session_id.clone());
        let target_session_id = self
            .session_manager
            .sessions()
            .get(index)
            .map(|session| session.metadata.session_id.clone());
        if !self.session_manager.switch_session(index) {
            return false;
        }
        if previous_session_id != target_session_id {
            self.bump_active_session_epoch();
        }
        if let Some(tab_idx) = self.tabs.tab_of_session(index) {
            self.select_tab_and_suspend_canvas(tab_idx);
            self.layout_mut().focus_session(index);
        }
        self.sync_tab_presentation();
        self.force_resize_session = true;
        self.smooth_scroll_velocity = 0.0;
        self.smooth_scroll_pixel_offset = 0.0;
        // Application mouse reporting remains routed to the press-time PTY.
        // A local text selection cannot safely continue after its pane/tab is
        // replaced, so cancel it while retaining capture until button-up; this
        // also prevents PRIMARY from being overwritten by the new session.
        let cancelled_local_terminal = self
            .terminal_mouse_capture
            .as_mut()
            .filter(|capture| {
                !capture.reported_to_app && target_session_id.as_ref() != Some(&capture.session_id)
            })
            .map(|capture| {
                capture.local_selection_cancelled = true;
                std::sync::Arc::clone(&capture.terminal)
            });
        if let Some(terminal) = cancelled_local_terminal {
            terminal.lock().clear_text_selection();
            self.renderer.cancel_local_selection_capture();
            for renderer in &mut self.pane_renderers {
                renderer.cancel_local_selection_capture();
            }
        } else if self.terminal_mouse_capture.is_none() {
            self.last_terminal_mouse_motion = None;
        }
        self.renderer.scroll_pixel_offset = 0.0;
        self.renderer.cursor_move_input.clear();
        self.renderer.cursor_move_terminal_ptr = None;
        for renderer in &mut self.pane_renderers {
            renderer.scroll_pixel_offset = 0.0;
            renderer.cursor_move_input.clear();
            renderer.cursor_move_terminal_ptr = None;
        }
        if self.search_state.is_open {
            self.refresh_search_matches();
        }
        true
    }

    /// 针对当前活跃会话重算搜索结果，并记录结果所属的 grid/session 版本。
    pub(super) fn refresh_search_matches(&mut self) {
        let session_idx = self.session_manager.active_index();
        let session = self.session_manager.get_active_session_mut();
        let terminal = session.terminal.lock();
        self.search_state.refresh_preview(
            &terminal,
            session_idx,
            &session.metadata.session_id,
            session.projection_policy.revision(),
            session
                .terminal_presentation
                .last_frame
                .as_ref()
                .map(|frame| &frame.viewport),
        );
    }

    pub(super) fn copy_find_result(&mut self, part: FindCopy) {
        let index = self.session_manager.active_index();
        let result = {
            let session = self.session_manager.get_active_session_mut();
            let terminal = session.terminal.lock();
            self.search_state
                .copy_find_text(&terminal, index, &session.metadata.session_id, part)
        };
        // Clipboard providers may wait on an external process. Release
        // the terminal before starting that work.
        let note = match (result, &self.clipboard) {
            (Err(reason), _) => reason,
            (_, None) => "Clipboard is unavailable",
            (Ok(text), Some(clipboard)) => match clipboard.copy(&text) {
                Ok(()) => match part {
                    FindCopy::Match => "Hit copied",
                    FindCopy::Line => "Row copied",
                    FindCopy::Rows => "Rows copied",
                    FindCopy::Matches => "Hits copied",
                },
                Err(_) => "Copy failed. Check the system clipboard and try again.",
            },
        };
        // A floating toast could cover the count, the selected hit or the
        // next copy button. Keep this feedback inside the editor instead.
        self.search_state.copy_feedback = Some((note, std::time::Instant::now()));
    }

    pub(crate) fn reveal_current_search_match(&mut self) {
        self.reveal_search_match(None);
    }

    pub(super) fn reveal_search_match(&mut self, step: Option<FindStep>) {
        let session_idx = self.session_manager.active_index();
        let panes = self.layout().panes();
        let renderer = if panes.len() > 1 {
            panes
                .iter()
                .position(|pane| pane.focused)
                .and_then(|index| self.pane_renderers.get(index))
                .unwrap_or(&self.renderer)
        } else {
            &self.renderer
        };
        let (location, policy_revision) = {
            let session = self.session_manager.get_active_session_mut();
            let terminal_arc = std::sync::Arc::clone(&session.terminal);
            let policy = &session.projection_policy;
            let mut terminal = terminal_arc.lock();
            let session_id = &session.metadata.session_id;
            let hit = if let Some(step) = step {
                self.search_state.navigate_to(
                    &terminal,
                    session_idx,
                    session_id,
                    policy.revision(),
                    step,
                )
            } else {
                self.search_state.validated_match(
                    &terminal,
                    session_idx,
                    session_id,
                    policy.revision(),
                )
            };
            self.search_state.clear_projection_diagnostic();
            let Some(search_match) = hit else { return };
            (
                renderer.reveal_find_match(
                    &mut terminal,
                    policy,
                    &mut session.projection_view_state,
                    search_match.anchor(),
                ),
                policy.revision(),
            )
        };
        match location {
            crate::terminal::ProjectedBufferAnchorLocation::Hidden { zone_id } => {
                self.search_state.hidden_projection_zone = Some(zone_id);
                self.search_state.projection_message =
                    Some("Match is hidden in a collapsed block".to_owned());
                self.search_state.projection_policy_revision = Some(policy_revision);
            }
            crate::terminal::ProjectedBufferAnchorLocation::Unmapped => {
                self.search_state.projection_message =
                    Some("Match is no longer retained in the terminal".to_owned());
                self.search_state.projection_policy_revision = Some(policy_revision);
            }
            crate::terminal::ProjectedBufferAnchorLocation::Identity
            | crate::terminal::ProjectedBufferAnchorLocation::Visible { .. } => {}
        }
    }

    pub(super) fn reveal_hidden_search_match(&mut self) {
        let Some(zone_id) = self.search_state.hidden_projection_zone else {
            return;
        };
        let session_idx = self.session_manager.active_index();
        {
            let session = self.session_manager.get_active_session_mut();
            let mut terminal = session.terminal.lock();
            let policy = &mut session.projection_policy;
            let view_state = &mut session.projection_view_state;
            let session_id = &session.metadata.session_id;
            let Some(search_match) = self.search_state.validated_match(
                &terminal,
                session_idx,
                session_id,
                policy.revision(),
            ) else {
                self.search_state.clear_projection_diagnostic();
                return;
            };
            if !self
                .search_state
                .projection_diagnostic_is_current(session_id, policy.revision())
            {
                self.search_state.clear_projection_diagnostic();
                return;
            }
            let viewport = terminal.projected_viewport_with_state(
                crate::terminal::HistoryProjection::identity(),
                self.config.command_cards_enabled(),
                policy,
                view_state,
            );
            let still_hidden_by_same_zone = viewport.is_transformed()
                && matches!(
                    terminal.reveal_buffer_anchor_in_projection(
                        policy,
                        view_state,
                        search_match.anchor(),
                    ),
                    crate::terminal::ProjectedBufferAnchorLocation::Hidden {
                        zone_id: current_zone
                    } if current_zone == zone_id
                );
            if still_hidden_by_same_zone && policy.expand(zone_id) {
                terminal.clear_text_selection();
            }
        }
        self.reveal_current_search_match();
    }

    fn scroll_active_terminal(&mut self, lines: isize) {
        let block_mode = self.config.command_cards_enabled();
        let session = self.session_manager.get_active_session_mut();
        let terminal_arc = std::sync::Arc::clone(&session.terminal);
        let policy = &session.projection_policy;
        let view_state = &mut session.projection_view_state;
        let mut terminal = terminal_arc.lock();
        let viewport = terminal.projected_viewport_with_state(
            crate::terminal::HistoryProjection::identity(),
            block_mode,
            policy,
            view_state,
        );
        if !viewport.is_available() {
            return;
        }
        if viewport.is_transformed() {
            view_state.scroll(lines, &viewport);
        } else if !terminal.is_alt_buffer_active() {
            terminal.scroll(lines);
        }
    }

    fn jump_adjacent_command(&mut self, next: bool) -> bool {
        let block_mode = self.config.command_cards_enabled();
        let session = self.session_manager.get_active_session_mut();
        let terminal_arc = std::sync::Arc::clone(&session.terminal);
        let policy = &session.projection_policy;
        let view_state = &mut session.projection_view_state;
        let mut terminal = terminal_arc.lock();
        let viewport = terminal.projected_viewport_with_state(
            crate::terminal::HistoryProjection::identity(),
            block_mode,
            policy,
            view_state,
        );
        if !viewport.is_available() {
            return false;
        }
        if !viewport.is_transformed() {
            return if next {
                terminal.jump_to_next_command()
            } else {
                terminal.jump_to_prev_command()
            };
        }

        let top_row = viewport.top_padding();
        let current_top = match viewport.row_kind(top_row) {
            Some(crate::terminal::ProjectedRowKind::CollapsedSummary { hidden_range, .. }) => {
                terminal.raw_cell_anchor_to_buffer_anchor(crate::terminal::RawCellAnchor {
                    row_id: hidden_range.start.row,
                    column: hidden_range.start.col,
                })
            }
            _ => viewport
                .view_row_absolute(top_row)
                .and_then(|absolute| terminal.absolute_to_buffer_anchor((absolute, 0))),
        }
        .map(|anchor| anchor.line_id)
        .unwrap_or(terminal.total_lines_scrolled);
        let cols = terminal.vt.screen.grid.row_len();
        let target = if next {
            terminal.command_records().iter().find(|record| {
                crate::block_mode::prompt_row_line_id(
                    record.prompt_start.line_id,
                    record.prompt_start.column,
                    cols,
                ) > current_top
            })
        } else {
            terminal.command_records().iter().rev().find(|record| {
                crate::block_mode::prompt_row_line_id(
                    record.prompt_start.line_id,
                    record.prompt_start.column,
                    cols,
                ) < current_top
            })
        };
        let anchor = target.map(|record| record.prompt_start);
        if transformed_next_command_returns_to_bottom(
            next,
            anchor.is_some(),
            view_state.offset_from_bottom(),
        ) {
            view_state.scroll_to_bottom();
            return true;
        }
        let Some(anchor) = anchor else {
            return false;
        };
        matches!(
            terminal.reveal_buffer_anchor_in_projection(policy, view_state, anchor),
            crate::terminal::ProjectedBufferAnchorLocation::Visible { .. }
        )
    }

    pub(super) fn select_next_search_match(&mut self) {
        self.reveal_search_match(Some(FindStep::Next));
    }

    pub(super) fn select_prev_search_match(&mut self) {
        self.reveal_search_match(Some(FindStep::Previous));
    }

    /// Next/Prev 走 tab,不走底层会话向量:分屏产生的会话属于某个 tab 内部,
    /// 让 Ctrl+Tab 轮询它们会把窗格当成 tab 来用。tab 内切窗格是 PaneNext/Prev。
    fn activate_next_session(&mut self) {
        if self.tabs.len() < 2 {
            return;
        }
        let next = (self.tabs.active_index() + 1) % self.tabs.len();
        self.activate_tab(next);
    }

    fn activate_prev_session(&mut self) {
        if self.tabs.len() < 2 {
            return;
        }
        let prev = (self.tabs.active_index() + self.tabs.len() - 1) % self.tabs.len();
        self.activate_tab(prev);
    }

    fn activate_previous_session(&mut self) -> bool {
        // A dwell preview must be rolled back before resolving pane history.
        self.clear_workspace_drag();
        let Some(index) = self.session_manager.previous_active_index() else {
            return false;
        };
        self.activate_session(index)
    }

    fn focus_physical_pane(&mut self, direction: layout::PaneDirection, label: &str) {
        if self.layout_mut().focus_pane(direction) {
            self.sync_active_session_to_focused_pane();
        } else {
            self.set_status(format!("No pane {label}"));
        }
    }

    fn resize_pane(&mut self, direction: layout::PaneDirection, label: &str) {
        const RESIZE_STEP: f32 = 0.05;
        if self.layout_mut().resize_split(direction, RESIZE_STEP) {
            self.schedule_session_save();
        } else {
            self.set_status(format!("Cannot resize pane {label}"));
        }
    }

    /// 关闭 pane 时同时关闭它拥有的 shell session。旧行为只从布局中摘掉
    /// pane，却把 PTY 留成隐藏 tab，既泄漏后台进程，也让 split 看起来像
    /// 在拼接已有 session。
    ///
    /// 关掉 tab 里最后一个窗格,就等于关掉这个 tab。
    fn close_focused_pane_or_session(&mut self, ctx: &egui::Context) {
        if self.layout().pane_count() > 1 {
            let Some(closing_session_idx) = self.layout().focused_session_idx() else {
                self.set_status("No focused pane to close");
                return;
            };
            if let Some(session) = self.session_manager.sessions().get(closing_session_idx) {
                if super::window::split_pane_has_foreground_work(session) {
                    self.pane_close_confirmation = Some(session.metadata.session_id.clone());
                    ctx.request_repaint();
                    return;
                }
            }
            self.close_split_pane(closing_session_idx);
            return;
        }

        let active_tab = self.tabs.active_index();
        if !self.request_tab_close(active_tab, ctx) {
            self.set_status("Cannot close the last pane");
        }
    }

    pub(super) fn close_split_pane(&mut self, session_idx: usize) {
        if self.close_session_or_owning_tab(session_idx) {
            self.set_status("Closed pane and session");
            self.schedule_session_save();
        }
    }

    /// 创建一个全新的 shell session，并从当前焦点 pane 原地分出新 pane。
    /// session 创建失败时不改变布局，布局更新失败时回滚刚创建的 session。
    fn split_terminal(&mut self, horizontal: bool) {
        if !self.layout().can_split() {
            self.set_status("No focused pane to split");
            return;
        }

        let minimum_pane_size = self.renderer.minimum_split_pane_size();
        if !self
            .layout()
            .can_split_focused_pane(horizontal, minimum_pane_size)
        {
            self.set_status("Pane is too small to split; resize it or choose a larger pane");
            return;
        }

        let old_len = self.session_manager.len();
        let new_session_idx = self.create_session_with_current_config(None, None);
        if self.session_manager.len() == old_len {
            self.set_status("Failed to create session for split");
            return;
        }

        match self.layout_mut().split(new_session_idx, horizontal) {
            Ok(()) => {
                self.sync_active_session_to_focused_pane();
                self.set_status(if horizontal {
                    "Created new session in horizontal split"
                } else {
                    "Created new session in vertical split"
                });
                self.schedule_session_save();
            }
            Err(error) => {
                // 若布局状态意外变化，回滚刚创建的 session。
                self.close_session_synced(new_session_idx);
                self.set_status(error);
            }
        }
    }

    /// 把全局活跃会话切换到当前焦点窗格对应的会话,使键盘输入/复制等
    /// 路由到正确的分屏窗格。focus 变化(分屏、Next/Prev、关闭、点击)后调用。
    pub fn sync_active_session_to_focused_pane(&mut self) {
        let Some(idx) = self.layout().focused_session_idx() else {
            return;
        };
        if idx != self.session_manager.active_index() && self.activate_session(idx) {
            self.schedule_session_save();
        }
    }

    /// 处理搜索面板打开时的键盘事件（Esc 关闭、Enter/F3 跳转、上下键浏览历史）。
    pub fn handle_search_panel_input(&mut self, ctx: &egui::Context) {
        if !self.search_state.is_open {
            return;
        }
        let window_focused = ctx.input(|input| input.focused);
        let events =
            crate::edit_guard::focused_events(&self.frame_events, window_focused).into_owned();
        let escape_in_batch = events.iter().any(|event| {
            matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed: true,
                    ..
                }
            )
        });
        let query_owns_navigation = self.search_state.search_focused
            || self.find_query_focus_id.is_some_and(|id| {
                ctx.memory(|memory| {
                    memory.has_focus(id)
                        // egui clears focus up front on Escape. A query that
                        // owned the start still owns the keys before Escape.
                        || (escape_in_batch
                            && memory.focused().is_none()
                            && memory.had_focus_last_frame(id))
                })
            });
        let query_owns_navigation = query_owns_navigation
            && !self
                .find_query_focus_id
                .is_some_and(|id| find_ime_owns_navigation(ctx, id))
            && window_focused
            && !egui::Popup::is_any_open(ctx);
        let mut shortcuts = FindShortcuts::unbound(&self.keybindings);
        if query_owns_navigation
            && shortcuts.copies[0]
            && self
                .find_query_focus_id
                .is_some_and(|id| find_redo_owns_ctrl_y(ctx, id, &self.search_state.query, &events))
        {
            shortcuts.copies[0] = false;
        }
        dispatch_search_panel_keys(
            &events,
            true,
            query_owns_navigation,
            shortcuts,
            |key, modifiers, pending_edit| {
                if key == egui::Key::Y {
                    if let Some(part) = shortcuts.copy(modifiers) {
                        self.native_enter_ownership
                            .claim_find_shortcut(crate::native_enter::FindShortcut::Copy);
                        ctx.input_mut(|input| {
                            if let Some(index) = (0..input.events.len())
                                .find(|&index| find_copy_press(&input.events, index, modifiers))
                            {
                                consume_find_shortcut(&mut input.events, index);
                            }
                        });
                        if pending_edit {
                            let session = self.session_manager.get_active_session_mut();
                            self.deferred_find.push(DeferredFind::Copy(
                                part,
                                session.metadata.session_id.clone(),
                            ));
                        } else {
                            self.copy_find_result(part);
                        }
                    }
                    return;
                }
                // TextEdit reads a copy of the event list. Split at the
                // shortcut so a paste can never populate both fields.
                if key == egui::Key::G {
                    self.native_enter_ownership
                        .claim_find_shortcut(crate::native_enter::FindShortcut::Number);
                    let after = ctx.input_mut(|input| take_find_number_events(&mut input.events));
                    self.deferred_find.push(DeferredFind::OpenNumber(after));
                    return;
                }
                ctx.input_mut(|input| consume_bound_key_event(&mut input.events, key, modifiers));
                match key {
                    egui::Key::Escape => {
                        let opening =
                            matches!(self.deferred_find.last(), Some(DeferredFind::OpenNumber(_)));
                        self.deferred_find.clear();
                        if self.search_state.number_draft.take().is_some() || opening {
                            self.deferred_find.push(DeferredFind::RefocusQuery);
                        } else {
                            self.search_state.close();
                            self.save_ui_history();
                        }
                    }
                    egui::Key::ArrowUp => {
                        self.search_state.history_prev();
                        self.refresh_search_matches();
                    }
                    egui::Key::ArrowDown => {
                        self.search_state.history_next();
                        self.refresh_search_matches();
                    }
                    _ => {
                        if let Some(step) = shortcuts.step(key, modifiers) {
                            if pending_edit {
                                self.deferred_find.push(DeferredFind::Step(step));
                            } else {
                                self.reveal_search_match(Some(step));
                            }
                        }
                    }
                }
            },
        );
    }

    /// Handle palette-owned keys without ending the frame. PTY parsing,
    /// protocol replies and persistence must continue while the overlay stays
    /// open, otherwise a full event channel back-pressures the foreground job.
    /// Returns `(close_viewport, palette_owned_this_frame)`.
    pub fn handle_command_palette_input(&mut self, ctx: &egui::Context) -> (bool, bool) {
        if !self.command_palette.is_open {
            return (false, false);
        }

        // Once the palette owns these presses, neither the underlying skin
        // settings nor a focused work-card composer may act on the same keys.
        let quick = self.command_palette.quick_select.is_some();
        let (palette_events, claim_enter) = take_palette_input(
            ctx,
            &mut self.command_palette,
            &self.keybindings,
            &mut self.frame_events,
        );
        if claim_enter {
            self.claim_enter_for_prompt_recall();
        }
        // Consume owned keys, including Return, but never redirect a late
        // navigation key, refresh or Escape to a background palette.
        if !crate::edit_guard::window_focused(ctx) {
            return (false, true);
        }
        for evt in &palette_events {
            let egui::Event::Key {
                key,
                modifiers,
                pressed: true,
                repeat,
                ..
            } = evt
            else {
                continue;
            };
            let ctrl_only = modifiers.ctrl && !modifiers.alt && !modifiers.shift;
            if quick && is_plain_picker_refresh_key(*key, *modifiers, *repeat) {
                self.refresh_quick_select(ctx);
                if !self.command_palette.is_open {
                    return (false, true);
                }
                continue;
            }
            if let Some(index) = quick_select_digit(evt).filter(|_| quick && !*repeat) {
                self.command_palette.request_quick_slot(index);
                break;
            }
            match key {
                egui::Key::Escape => {
                    self.command_palette.close();
                    self.restore_palette_focus(ctx);
                    // Cancellation owns the rest of this OS batch too. A
                    // later Enter must neither dispatch the old selection nor
                    // start an Ask-AI request after the palette has closed.
                    return (false, true);
                }
                egui::Key::ArrowUp => self.command_palette.select_prev(),
                egui::Key::ArrowDown => self.command_palette.select_next(),
                egui::Key::PageUp => self.command_palette.select_viewport_page(false),
                egui::Key::PageDown => self.command_palette.select_viewport_page(true),
                egui::Key::P if ctrl_only => self.command_palette.select_prev(),
                egui::Key::N if ctrl_only => self.command_palette.select_next(),
                egui::Key::Home if ctrl_only => self.command_palette.select_first(),
                egui::Key::End if ctrl_only => self.command_palette.select_last(),
                egui::Key::A if quick && *modifiers == egui::Modifiers::ALT && !repeat => {
                    self.command_palette.request_copy_args();
                    break;
                }
                egui::Key::D if quick && *modifiers == egui::Modifiers::ALT && !repeat => {
                    self.command_palette.request_copy_directories();
                    break;
                }
                egui::Key::N if quick && *modifiers == egui::Modifiers::ALT && !repeat => {
                    self.command_palette.request_copy_file_names();
                    break;
                }
                egui::Key::M if quick && !repeat => {
                    if modifiers.shift {
                        self.command_palette.request_mark_range();
                    } else {
                        self.command_palette.request_toggle_mark();
                    }
                    break;
                }
                egui::Key::Enter if *repeat => {}
                egui::Key::Enter => {
                    // Text/paste/IME in this batch has not reached TextEdit yet.
                    // Resolve against its final normalized query during rendering.
                    request_palette_enter(&mut self.command_palette, *modifiers);
                    break;
                }
                _ => {}
            }
        }

        (false, true)
    }

    /// Handle keys the history picker owns (same routing pattern as the
    /// command palette; the `history:picker` chord itself toggles through the
    /// modal-command path in `handle_keybindings`). Enter fills the highlighted
    /// command at the prompt for review. Ctrl+Enter only copies it.
    /// Returns whether the picker owned this frame's input; it never requests
    /// a viewport close.
    pub fn handle_history_picker_input(&mut self, ctx: &egui::Context) -> bool {
        let owned = route_history_picker_frame(
            ctx,
            &mut self.history_picker,
            &mut self.prompt_fill_enter_latch,
            &mut self.frame_events,
            !self.keybindings.bindings.contains_key("alt+d"),
        );
        if owned {
            // Native identities may still be held even if an aliased logical
            // release ended this frame with an idle egui latch.
            self.native_enter_ownership.claim_pressed();
        }
        owned
    }

    /// Handle keys the workflow picker and its parameter dialog own (same
    /// routing pattern as the history picker). Picker: arrows navigate, Enter
    /// accepts (arg-less workflows fill the prompt directly; parameterized ones
    /// open the parameter dialog), Escape closes. Dialog: Enter submits,
    /// Escape closes; every other key belongs to the egui text fields. Returns
    /// whether either surface owned this frame's input; it never requests a
    /// viewport close.
    pub fn handle_workflow_picker_input(&mut self, ctx: &egui::Context) -> bool {
        let before = self.frame_events.len();
        let paging = self.workflow_picker.is_some()
            && self.workflow_args.is_none()
            && self.frame_events.iter().any(is_picker_page_key);
        let modified_enter = self.frame_events.iter().any(modified_picker_enter);
        let owned = route_workflow_events(
            &mut self.workflow_picker,
            &mut self.workflow_args,
            &mut self.prompt_fill_enter_latch,
            &mut self.frame_events,
        );
        if owned {
            // Keep navigation out of the editor's own event stream. Fields in
            // the arguments dialog still receive Tab, arrows and edits.
            if self.frame_events.len() != before
                && (paging || modified_enter || ctx.text_edit_focused())
            {
                ctx.input_mut(|input| sync_picker_keys(&mut input.events, &self.frame_events));
            }
            // Native identities may still be held even if an aliased logical
            // release ended this frame with an idle egui latch.
            self.native_enter_ownership.claim_pressed();
        }
        owned
    }

    /// Handle keys while the remote host picker is open so arrow/page/Enter/Esc
    /// navigation works smoothly and never leaks into the underlying PTY.
    pub fn handle_remote_picker_input(&mut self) -> bool {
        if !self.remote_picker.is_open {
            return false;
        }
        let events_copy = self.frame_events.clone();
        for evt in &events_copy {
            let egui::Event::Key {
                key,
                modifiers,
                pressed: true,
                repeat,
                ..
            } = evt
            else {
                continue;
            };
            let ctrl_only = modifiers.ctrl && !modifiers.alt && !modifiers.shift;
            match key {
                egui::Key::Escape => {
                    self.remote_picker.close();
                    return true;
                }
                egui::Key::ArrowUp => self.remote_picker.select_prev(&self.config.remote_hosts),
                egui::Key::ArrowDown => self.remote_picker.select_next(&self.config.remote_hosts),
                egui::Key::PageUp => self
                    .remote_picker
                    .select_page(&self.config.remote_hosts, -6),
                egui::Key::PageDown => self.remote_picker.select_page(&self.config.remote_hosts, 6),
                egui::Key::P if ctrl_only => {
                    self.remote_picker.select_prev(&self.config.remote_hosts)
                }
                egui::Key::N if ctrl_only => {
                    self.remote_picker.select_next(&self.config.remote_hosts)
                }
                egui::Key::Home if ctrl_only => {
                    self.remote_picker.select_first(&self.config.remote_hosts)
                }
                egui::Key::End if ctrl_only => {
                    self.remote_picker.select_last(&self.config.remote_hosts)
                }
                egui::Key::Enter if *repeat => {}
                egui::Key::Enter => {
                    self.remote_picker.request_confirm();
                    break;
                }
                _ => {}
            }
        }
        true
    }

    /// Handle keys the block-search picker owns (same routing pattern as the
    /// command palette; the `block:search` chord itself closes it through the
    /// modal-command path in `handle_keybindings`). Returns whether the
    /// picker owned this frame's input; it never requests a viewport close.
    pub fn handle_block_search_input(&mut self) -> bool {
        if !self.block_search.is_open {
            return false;
        }

        let events_copy = self.frame_events.clone();
        let mut confirm = None;
        let mut focus_may_have_changed = false;
        for evt in &events_copy {
            focus_may_have_changed |= overlay_event_may_change_focus(evt);
            let egui::Event::Key {
                key,
                pressed: true,
                repeat,
                modifiers,
                ..
            } = evt
            else {
                // Release/focus-loss transitions must reset the logical-B
                // latch even though they are not press actions.
                let _ = route_block_search_bookmark_key_event(&mut self.block_search, evt);
                continue;
            };
            // egui makes every button Tab-focusable and activates a focused
            // button with Enter. Let that focused intent control see Enter;
            // otherwise the picker-wide result confirmation below would run
            // before the button is rendered and turn Refresh/Reset/Aa into an
            // unrelated result jump. A pending query refocus already owns the
            // next Enter as the normal picker confirmation.
            let intent_control_owns_enter = focus_may_have_changed
                || (self.block_search.intent_control_focused && !self.block_search.needs_focus);
            let primary_route = block_search_key_route(
                *key,
                *modifiers,
                *repeat,
                intent_control_owns_enter,
                &self.keybindings,
            );
            match primary_route {
                BlockSearchKeyRoute::CloseToggle => {
                    self.block_search.close();
                    // Remove the chord before the global keybinding pass, so
                    // it cannot reopen the picker or be dispatched twice.
                    consume_bound_key_event(&mut self.frame_events, *key, *modifiers);
                    return true;
                }
                BlockSearchKeyRoute::SuppressToggleRepeat => {
                    // The first physical press opened this picker. Consume its
                    // auto-repeat edge so holding the chord cannot immediately
                    // toggle the newly opened picker closed.
                    consume_bound_key_event(&mut self.frame_events, *key, *modifiers);
                    continue;
                }
                BlockSearchKeyRoute::ManualRefresh => {
                    self.block_search_manual_refresh();
                    continue;
                }
                BlockSearchKeyRoute::Confirm { keep_open } => {
                    confirm = Some(keep_open);
                    break;
                }
                BlockSearchKeyRoute::Other => {}
            }
            if let Some(route) = route_block_search_bookmark_after_primary(
                &mut self.block_search,
                evt,
                primary_route,
            ) {
                match route {
                    crate::block_search::BlockSearchBookmarkKeyRoute::Toggle => {
                        // Clone the currently highlighted stable identity
                        // before any refresh can move the visual index. The
                        // shared action revalidates its pane/generation/live
                        // record and refreshes with an anchor on success.
                        let index = self.block_search.selected_index;
                        let target = self.block_search.bookmark_target(index);
                        let _ = self.block_search_toggle_bookmark(target);
                        // Own both the key and any generated text so neither
                        // the query editor nor the pane-level bookmark action
                        // sees this picker-local chord.
                        consume_bound_key_event(&mut self.frame_events, *key, *modifiers);
                        continue;
                    }
                    crate::block_search::BlockSearchBookmarkKeyRoute::Suppress => {
                        // A claimed logical key remains claimed even if the
                        // user releases Ctrl/Shift before B. This is the edge
                        // that prevents a repeat from leaking `b` into query.
                        consume_bound_key_event(&mut self.frame_events, *key, *modifiers);
                        continue;
                    }
                    crate::block_search::BlockSearchBookmarkKeyRoute::Propagate => {}
                }
            }
            match key {
                egui::Key::Escape => {
                    self.block_search.close();
                    // Closing releases the bounded cache and hit identities.
                    // No later event from this same OS frame may repopulate or
                    // act on that closed picker (for example Escape then F5).
                    return true;
                }
                egui::Key::ArrowUp => self.block_search.select_prev(),
                egui::Key::ArrowDown => self.block_search.select_next(),
                egui::Key::Home => self.block_search.select_first(),
                egui::Key::End => self.block_search.select_last(),
                egui::Key::PageUp => self.block_search.select_page(false),
                egui::Key::PageDown => self.block_search.select_page(true),
                egui::Key::I if modifiers.ctrl => {
                    self.block_search.case_sensitive = !self.block_search.case_sensitive;
                    self.block_search.computed_query = None;
                    self.refresh_block_search_hits();
                }
                egui::Key::R if modifiers.ctrl => {
                    self.block_search.regex = !self.block_search.regex;
                    self.block_search.computed_query = None;
                    self.refresh_block_search_hits();
                }
                egui::Key::W if modifiers.ctrl => {
                    self.block_search.whole_word = !self.block_search.whole_word;
                    self.block_search.computed_query = None;
                    self.refresh_block_search_hits();
                }
                egui::Key::O if modifiers.ctrl => {
                    self.block_search.scope = self.block_search.scope.cycled();
                    self.block_search.computed_query = None;
                    self.refresh_block_search_hits();
                }
                egui::Key::U if modifiers.ctrl => {
                    if modifiers.shift {
                        self.block_search.reset_intent();
                    } else {
                        self.block_search.query.clear();
                        self.block_search.computed_query = None;
                        self.block_search.needs_focus = true;
                    }
                    self.refresh_block_search_hits();
                }
                _ => {}
            }
        }
        if let Some(keep_open) = confirm {
            self.block_search_accept(keep_open);
        }
        true
    }

    fn command_belongs_to_open_modal(
        &self,
        command: &keybindings::Command,
        modifiers: egui::Modifiers,
    ) -> bool {
        match command {
            keybindings::Command::SearchClose
            | keybindings::Command::SearchNext
            | keybindings::Command::SearchPrev
            | keybindings::Command::SearchHistoryPrev
            | keybindings::Command::SearchHistoryNext => self.search_state.is_open,
            keybindings::Command::ConfigClose | keybindings::Command::ConfigToggle => {
                self.config_panel.is_open
            }
            keybindings::Command::CommandPaletteToggle | keybindings::Command::SessionSwitcher => {
                self.command_palette.is_open
            }
            keybindings::Command::HelpToggle => self.help_panel.is_open,
            keybindings::Command::AgentSessions => self.agent_sessions.is_open,
            keybindings::Command::BlockSearchToggle => self.block_search.is_open,
            keybindings::Command::HistoryPickerToggle => self.history_picker.is_some(),
            keybindings::Command::WorkflowPickerToggle => {
                self.workflow_picker.is_some() || self.workflow_args.is_some()
            }
            keybindings::Command::RemotePicker => self.remote_picker.is_open,
            keybindings::Command::SearchReplaceToggle => self.search_replace_panel.is_open,
            // A workflow form keeps plain Tab, text, Enter and IME.
            _ => self.workflow_args.is_some() && workspace_navigation_shortcut(command, modifiers),
        }
    }

    /// Queue a non-empty IME commit at its position in the original event
    /// batch. `Session::queue_input` is atomic and records user-input taint.
    /// Clearing selection here lets a later Ctrl+Up establish a genuinely
    /// newer selection, while a commit after Ctrl+Up clears it immediately.
    fn queue_ordered_ime_commit(&mut self, text: &str) -> bool {
        if self.frame_ime_owner.is_none()
            || self.frame_ime_owner != self.current_terminal_ime_owner()
        {
            return false;
        }
        crate::debug_log!("[IME] Commit: {} bytes", text.len());
        let queued = self
            .session_manager
            .get_active_session_mut()
            .queue_input(text.as_bytes());
        if queued {
            self.clear_block_selection();
        } else {
            log::warn!(
                "terminal input retry buffer full; IME commit retained by neither PTY nor UI"
            );
            self.status_message =
                "Terminal input retry buffer is full; IME text was not sent".to_string();
            self.status_expires_at =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
        }
        queued
    }

    /// Interleave configurable commands and context-sensitive block keys in
    /// original event order. The second return value says a block selection was
    /// (re)established after the most recent accepted/deferred terminal input;
    /// the third reports a non-empty IME commit accepted directly into the
    /// session FIFO before the later keyboard encoder runs.
    pub fn handle_keybindings(
        &mut self,
        ctx: &egui::Context,
        ui_input_blocked: bool,
        terminal_input_blocked: bool,
        overlay_owned_input: bool,
        frame_keyboard: &mut crate::native_keypad::FrameKeyboard,
        deferred_pastes: &mut DeferredPastes,
    ) -> (bool, bool, bool) {
        if self.terminal_close_confirmation_pending() {
            self.claim_enter_for_prompt_recall();
            return (false, false, false);
        }
        let find_open_at_start = self.search_state.is_open;
        let workspace_navigation_from_find = find_open_at_start
            && !overlay_owned_input
            && self
                .find_query_focus_id
                .is_some_and(|id| ctx.memory(|memory| memory.has_focus(id)))
            && !egui::Popup::is_any_open(ctx)
            && !self.block_chrome_owns_keyboard(ctx)
            && !self.terminal_input_blocked_by_ui(ctx, false, true);
        let closing_owned = self.organism.eva.close_dialog_owns_input();
        if closing_owned {
            // A held dialog Enter stays owned when Escape or a pointer keeps
            // the window open. Its later repeats must not execute the prompt.
            self.claim_enter_for_prompt_recall();
        }
        let ui_input_blocked = ui_input_blocked || closing_owned;
        let focused = ctx.input(|i| i.focused)
            && !self
                .frame_events
                .iter()
                .any(|e| matches!(e, egui::Event::WindowFocused(false)));
        let preview_rect = self.reference_file_preview_rect(ctx);
        let pane_count = self.layout().panes().len();
        let terminal_hit = |point| {
            if pane_count > 1 {
                self.pane_renderers.iter().take(pane_count).any(|renderer| {
                    renderer
                        .last_content_rect
                        .is_some_and(|rect| rect.contains(point))
                })
            } else {
                self.renderer
                    .last_content_rect
                    .is_some_and(|rect| rect.contains(point))
            }
        };
        let mut escape_claimed = false;
        let mut preview_closed = false;
        let mut settings_closed = false;
        let mut preview_focused = preview_rect.is_some_and(|rect| {
            ctx.memory(|memory| memory.focused())
                .and_then(|id| ctx.read_response(id))
                .is_some_and(|response| rect.contains(response.rect.center()))
        });
        let mut preview_shortcuts = Vec::new();
        let local_dialog_available = (self.config_panel.is_open || preview_rect.is_some())
            && !overlay_owned_input
            && !closing_owned
            && self.pending_paste_confirm.is_none()
            && self.sidebar_name_dialog.is_none()
            && self.sidebar_delete_dialog.is_none()
            && !self.help_panel.is_open
            && !egui::Popup::is_any_open(ctx);
        // Let the closest dropdown or higher-priority dialog handle Escape first.
        let settings_can_close = self.config_panel.is_open && local_dialog_available;
        let preview_can_route = focused
            && !self.config_panel.is_open
            && !self.search_replace_panel.is_open
            && local_dialog_available;
        self.frame_events.retain(|event| {
            if self.organism.eva.route_close_escape(event, ctx, focused) {
                escape_claimed = true;
                return false;
            }
            let preview = &mut self.local_preview_panel;
            if let (
                Some(rect),
                egui::Event::PointerButton {
                    pos, pressed: true, ..
                },
            ) = (preview_rect, event)
            {
                preview_focused = rect.contains(*pos);
                if preview_focused {
                    preview.set_escape_owner(true);
                } else if terminal_hit(*pos) {
                    preview.set_escape_owner(false);
                }
            }
            let route = preview.route_escape(
                event,
                preview_rect.is_some() && !preview_closed && !ui_input_blocked,
                focused,
            );
            if route == companion_host::CancelKeyAction::Cancel && preview.dismiss_escape() {
                preview_closed = true;
            }
            if preview_can_route
                && preview_rect.is_some()
                && (preview_focused || !ui_input_blocked)
                && !preview_closed
                && preview.route_shortcut(event, ctx.cumulative_frame_nr(), preview_focused)
            {
                preview_shortcuts.push(event.clone());
                return false;
            }
            let route = if route == companion_host::CancelKeyAction::Pass {
                let settings_route =
                    self.config_panel
                        .route_escape(event, settings_can_close, focused);
                if settings_route == companion_host::CancelKeyAction::Cancel {
                    self.config_panel.close();
                    settings_closed = true;
                }
                settings_route
            } else {
                route
            };
            let claimed = route != companion_host::CancelKeyAction::Pass;
            escape_claimed |= claimed;
            !claimed
        });
        if !preview_shortcuts.is_empty() {
            ctx.input_mut(|input| {
                input
                    .events
                    .retain(|event| !preview_shortcuts.contains(event))
            });
        }
        if preview_closed || settings_closed {
            self.return_focus_to_terminal(ctx);
            ctx.request_repaint();
        }
        if escape_claimed {
            ctx.input_mut(|i| {
                i.events.retain(|event| {
                    !matches!(
                        event,
                        egui::Event::Key {
                            key: egui::Key::Escape,
                            ..
                        }
                    )
                })
            });
        }
        if !self.config.command_cards_enabled() && self.block_selection.is_some() {
            self.clear_block_selection();
        }

        // Do not fold chrome focus into terminal_input_blocked: main.rs also
        // uses that flag to suppress pointer input. Buttons would then disable
        // themselves and users could not click back into the terminal.
        if !self.organism.eva.close_dialog_owns_input()
            && !ui_input_blocked
            && self.block_chrome_owns_keyboard(ctx)
        {
            if block_chrome_escape_requested(&self.frame_events) {
                self.return_focus_to_terminal(ctx);
            }
            self.session_manager
                .get_active_session_mut()
                .terminal
                .lock()
                .clear_preedit();
            self.frame_events
                .retain(|event| !block_chrome_claims_event(event));
            // Even Escape + Enter in one OS batch belongs to the UI. The next
            // frame resumes ordinary block-selection or terminal key handling.
            return (false, false, false);
        }

        let (kitty_flags, held_releases) = if !terminal_input_blocked
            && (self.kitty_keyboard.has_held_keys() || frame_keyboard.has_modifier_press())
        {
            let session = self.session_manager.get_active_session_mut();
            let (flags, generation) = session.terminal.lock().keyboard_report_state();
            let releases = if self
                .kitty_keyboard
                .targets(&session.metadata.session_id, generation)
            {
                frame_keyboard.held_release_positions(&self.frame_events, &self.kitty_keyboard)
            } else {
                Default::default()
            };
            (flags, releases)
        } else {
            (0, Default::default())
        };
        let batch = ordered_key_presses_with_native_keys(
            &self.frame_events,
            &self.keybindings,
            &held_releases,
            &frame_keyboard.layout_shortcuts(&self.frame_events),
        );
        let mut terminal_input_seen = false;
        let mut selection_postdates_terminal_input = false;
        let mut accepted_ime_input = false;
        let mut handled_event_indices = Vec::new();
        let mut deferred_vim9 = None;
        let mut withheld_at = None;
        let mut dispatch = dispatch_ordered_key_presses(&batch.presses, |press, position| {
            if !terminal_input_blocked {
                for commit in &press.ime_commits_before {
                    if !ime_commit_can_queue_now(terminal_input_seen, commit) {
                        continue;
                    }
                    handled_event_indices.push(commit.event_index);
                    if self.queue_ordered_ime_commit(&commit.text) {
                        accepted_ime_input = true;
                        selection_postdates_terminal_input = false;
                    }
                }
            }
            if !terminal_input_blocked && press.terminal_input_before {
                terminal_input_seen = true;
                selection_postdates_terminal_input = false;
            }
            // A held binding can become Ctrl+P or printable 'p' once Alt or
            // Ctrl lifts. Discard those repeats before resolving any new
            // command, including their paired text in a focused Find field.
            if tab_switcher_owns_repeat(&mut self.held_tab_switcher_key, &press.event)
                || recent_tab_owns_repeat(&mut self.held_recent_tab_key, &press.event)
            {
                ctx.input_mut(|input| {
                    consume_widget_press(&mut input.events, &self.frame_events, press)
                });
                return OrderedPressOutcome::Consumed;
            }
            // Editor shortcuts are contextual: shell sessions keep every
            // existing terminal binding, and a native text field keeps its
            // own editing keys. Use the same ordered router as other commands
            // so a modal cannot overtake earlier text/IME in this OS batch.
            let ide_command = (!ui_input_blocked)
                .then(|| self.active_vim9_editor())
                .flatten()
                .and_then(|editor| {
                    crate::vim9_ide::shortcut_command(
                        press.key,
                        press.modifiers,
                        editor.diagnostic_shortcuts_visible(&self.config.vim9),
                    )
                });
            let command = ide_command.or_else(|| press.command.clone());
            #[cfg(target_os = "linux")]
            let command = command.or_else(|| {
                if !focused
                    || terminal_input_blocked
                    || ui_input_blocked
                    || press.key != egui::Key::V
                    || !press.modifiers.ctrl
                    || press.modifiers.alt
                    || press.modifiers.shift
                    || press.modifiers.mac_cmd
                    || self.terminal_ime.has_composition()
                {
                    return None;
                }
                let session = self.session_manager.get_active_session_mut();
                session.terminal.lock().codex_image_paste_flags()?;
                jterm_core::ssh_image::Target::observe(session.get_shell_pid())?;
                self.clipboard
                    .as_ref()?
                    .image_only()
                    .then_some(keybindings::Command::EditPaste)
            });
            if let Some(command) = command {
                if command == keybindings::Command::EditPaste {
                    #[cfg(target_os = "linux")]
                    if press.command.is_none()
                        && matches!(press.event, egui::Event::Key { repeat: true, .. })
                    {
                        return OrderedPressOutcome::Consumed;
                    }
                    log::debug!(target: "ember::clipboard_route",
                        "paste_dispatch ui_blocked={} older_terminal_input={}",
                        ui_input_blocked, terminal_input_seen);
                }

                crate::debug_log!(
                    "[KEYBINDING] Looking up: '{}' => {:?}",
                    build_keybinding_string(press.key, press.modifiers).unwrap_or_default(),
                    command
                );
                if matches!(
                    command,
                    keybindings::Command::SessionRecent | keybindings::Command::SessionSwitcher
                ) && (!focused
                    || recent_tab_key_blocked(
                        ctx,
                        &press.event,
                        &self.terminal_ime,
                        self.find_query_focus_id
                            .filter(|_| workspace_navigation_from_find),
                    ))
                {
                    return OrderedPressOutcome::Consumed;
                }
                if workspace_navigation_from_find
                    && workspace_navigation_shortcut(&command, press.modifiers)
                {
                    if command == keybindings::Command::SessionRecent {
                        self.held_recent_tab_key = Some(press.key);
                    }
                    // Only the search target changes. Leave the editor's
                    // pending text, composition and selection with Find.
                    self.dispatch_command(ctx, command);
                    ctx.input_mut(|input| {
                        consume_widget_press(&mut input.events, &self.frame_events, press)
                    });
                    return OrderedPressOutcome::Consumed;
                }
                if ui_input_blocked
                    && !self.command_belongs_to_open_modal(&command, press.modifiers)
                    // Allow only the configured, explicit launcher chord to
                    // open over Eva. Other input owners remain modal.
                    && !(command == keybindings::Command::CommandPaletteToggle
                        && !overlay_owned_input
                        && (press.modifiers.ctrl || press.modifiers.alt || press.modifiers.command)
                        && !matches!(press.event, egui::Event::Key { repeat: true, .. })
                        && self.eva_card_owns_terminal_input(ctx)
                        && !self.organism.eva.card_has_preedit()
                        && !egui::Popup::is_any_open(ctx)
                        && !self.terminal_input_blocked_by_ui(ctx, true, false)
                        && !ctx.input(|input| input.events.iter().any(|event| {
                            matches!(event, egui::Event::Ime(_))
                        })))
                {
                    return OrderedPressOutcome::Ignored;
                }
                if command == keybindings::Command::HelpToggle
                    && matches!(press.event, egui::Event::Key { repeat: true, .. })
                {
                    return OrderedPressOutcome::Consumed;
                }
                if crate::vim9_ide::is_editor_command(&command)
                    && self.active_vim9_editor().is_some()
                {
                    if matches!(press.event, egui::Event::Key { repeat: true, .. }) {
                        return OrderedPressOutcome::Consumed;
                    }
                    // A native command is not a terminal control byte. Keep
                    // its input suffix behind both the PTY writer and Vim's
                    // eventual command response instead of dropping Ctrl+S
                    // into the encoder when Escape preceded it in this batch.
                    deferred_vim9 = Some((press.event_index, command, press.event.clone()));
                    return OrderedPressOutcome::ClaimRest;
                }
                let terminal_paste =
                    command == keybindings::Command::EditPaste && !terminal_input_blocked;
                let host_text = if terminal_paste {
                    frame_keyboard.take_host_paste(&self.frame_events, press.event_index)
                } else {
                    None
                };
                if terminal_paste && terminal_input_seen {
                    // A printable binding can have an associated Text even
                    // when the terminal has no enhanced keyboard protocol.
                    if let Some(text) =
                        frame_keyboard.paired_text(&self.frame_events, press.event_index)
                    {
                        handled_event_indices.push(text);
                    }
                    let session = self.session_manager.get_active_session_mut();
                    deferred_pastes.record(&session.metadata.session_id, position, || {
                        crate::clipboard_paste(self.clipboard.as_ref(), session, host_text)
                    });
                    terminal_input_seen = true;
                    selection_postdates_terminal_input = false;
                    return OrderedPressOutcome::Ignored;
                }
                if !command_may_dispatch_after_input(&command, terminal_input_seen) {
                    // A replay or a newly opened modal must not overtake older
                    // bytes that are still waiting for the terminal encoder.
                    return OrderedPressOutcome::Ignored;
                }
                let has_contextual_target = match command {
                    keybindings::Command::BlockToggleCollapse => {
                        self.block_collapse_request().is_some()
                    }
                    keybindings::Command::BlockCollapseSelected => {
                        self.selected_output_action_available(true)
                    }
                    keybindings::Command::BlockExpandSelected => {
                        self.selected_output_action_available(false)
                    }
                    _ => self.live_block_target().is_some(),
                };
                if !contextual_block_shortcut_may_dispatch(
                    &command,
                    has_contextual_target,
                    press.key,
                    terminal_input_blocked,
                    &mut terminal_input_seen,
                    &mut selection_postdates_terminal_input,
                ) {
                    // Contextual shortcuts with no immutable card target stay
                    // in frame_events for the terminal encoder. Command-palette
                    // invocation still dispatches normally and may show a toast.
                    return OrderedPressOutcome::Ignored;
                }

                let selection_before = self.block_selection.clone();
                if command == keybindings::Command::SessionRecent {
                    self.held_recent_tab_key = Some(press.key);
                }
                if command == keybindings::Command::SessionSwitcher {
                    self.held_tab_switcher_key = match &press.event {
                        egui::Event::Key { physical_key, .. } => {
                            Some(physical_key.unwrap_or(press.key))
                        }
                        _ => Some(press.key),
                    };
                }
                if terminal_paste {
                    // Successful leading pastes leave later host shortcuts
                    // available. A rejected paste owns the remaining input.
                    if !self.paste_active_clipboard(host_text) {
                        withheld_at = Some(press.event_index);
                        if self.pending_paste_confirm.is_none() {
                            let active = self.session_manager.get_active_session_mut();
                            self.paste_key_state.rejected_paste(
                                &active.metadata.session_id,
                                &self.frame_events[press.event_index + 1..],
                                std::time::Instant::now(),
                            );
                        }
                    }
                } else {
                    // A preceding host Copy can change the clipboard after
                    // winit has already collected the entire input batch.
                    if matches!(
                        command,
                        keybindings::Command::EditCopy
                            | keybindings::Command::BlockCopyCommand
                            | keybindings::Command::BlockCopyOutput
                            | keybindings::Command::BlockCopyBlock
                            | keybindings::Command::BlockCopyMarkdown
                    ) {
                        frame_keyboard.discard_host_pastes();
                    }
                    if self.dispatch_command(ctx, command.clone()) {
                        return OrderedPressOutcome::CloseViewport;
                    }
                }
                if matches!(
                    command,
                    keybindings::Command::CommandPaletteToggle
                        | keybindings::Command::SessionSwitcher
                ) && self.command_palette.is_open
                {
                    let first = paired_bound_text(&self.frame_events, press.event_index)
                        .unwrap_or(press.event_index)
                        + 1;
                    let can_edit = focused && !ui_input_blocked && !terminal_input_blocked;
                    let paste = if can_edit && !self.terminal_ime.has_composition() {
                        frame_keyboard.take_palette_paste(&self.frame_events)
                    } else {
                        None
                    };
                    self.command_palette.route_opening_edits(
                        ctx,
                        &self.frame_events,
                        first,
                        can_edit,
                        paste,
                    );
                }
                self.sync_terminal_ime_owner(ctx, ctx.input(|input| input.focused));
                if self.terminal_input_blocked(ctx) || self.block_chrome_owns_keyboard(ctx) {
                    // A new overlay must not adopt this terminal batch's IME
                    // suffix when it paints its text field later in the frame.
                    ctx.input_mut(|input| {
                        input
                            .events
                            .retain(|event| !matches!(event, egui::Event::Ime(_)))
                    });
                }
                let selection_command = matches!(
                    command,
                    keybindings::Command::TerminalScrollUp
                        | keybindings::Command::TerminalScrollDown
                        | keybindings::Command::BlockJumpFirstFailed
                        | keybindings::Command::BlockSelectPrev
                        | keybindings::Command::BlockSelectNext
                        | keybindings::Command::BlockSelectAll
                        | keybindings::Command::BlockJumpPrevFailed
                        | keybindings::Command::BlockJumpNextFailed
                        | keybindings::Command::BlockJumpPrevBookmark
                        | keybindings::Command::BlockJumpNextBookmark
                );
                if self.block_selection.is_some()
                    && (self.block_selection != selection_before || selection_command)
                {
                    selection_postdates_terminal_input = true;
                }

                // A modal opened by this exact press owns the rest of the
                // batch immediately. Its input handler ran before the open, so
                // later Enter/Escape/arrows are withheld until the next frame.
                if withheld_at.is_some() || ui_input_blocked || self.terminal_input_blocked(ctx) {
                    OrderedPressOutcome::ClaimRest
                } else {
                    OrderedPressOutcome::Consumed
                }
            } else if terminal_input_blocked || terminal_input_seen {
                OrderedPressOutcome::Ignored
            } else if self.handle_block_selection_key_event(ctx, &press.event) {
                if self.block_selection.is_some() {
                    selection_postdates_terminal_input = true;
                }
                if self
                    .renderer
                    .block_context_menu_requested(ctx.cumulative_frame_nr())
                    || self.pane_renderers.iter().any(|renderer| {
                        renderer.block_context_menu_requested(ctx.cumulative_frame_nr())
                    })
                {
                    // Shift+F10 opens chrome after input dispatch. Claim the
                    // rest now so same-batch Enter/text never reaches the PTY.
                    OrderedPressOutcome::ClaimRest
                } else {
                    OrderedPressOutcome::Consumed
                }
            } else {
                // This key remains for the deferred terminal encoder. Any
                // selection action before it is older and must be cleared once
                // the bytes are accepted; a later selection action can set the
                // bit again.
                if !crate::ui::is_modifier_only_key(press.key)
                    || kitty_flags & jterm_engine::input::KITTY_REPORT_ALL_KEYS != 0
                {
                    terminal_input_seen = true;
                    selection_postdates_terminal_input = false;
                }
                OrderedPressOutcome::Ignored
            }
        });

        self.held_recent_tab_key = self
            .held_recent_tab_key
            .filter(|key| ctx.input(|input| input.key_down(*key)));
        self.held_tab_switcher_key = self.held_tab_switcher_key.filter(|held| {
            ctx.input(|input| input.focused)
                && self
                    .frame_events
                    .iter()
                    .rev()
                    .find_map(|event| match event {
                        egui::Event::Key {
                            key,
                            physical_key,
                            pressed,
                            ..
                        } if physical_key.unwrap_or(*key) == *held => Some(*pressed),
                        _ => None,
                    })
                    .unwrap_or(true)
        });
        if !terminal_input_blocked && !dispatch.claimed_rest && !dispatch.close_requested {
            for commit in &batch.trailing_ime_commits {
                if !ime_commit_can_queue_now(terminal_input_seen, commit) {
                    continue;
                }
                handled_event_indices.push(commit.event_index);
                if self.queue_ordered_ime_commit(&commit.text) {
                    accepted_ime_input = true;
                    selection_postdates_terminal_input = false;
                }
            }
            if batch.trailing_terminal_input {
                selection_postdates_terminal_input = false;
            }
        }

        if let Some(boundary) = withheld_at {
            withhold_paste_suffix(&mut self.frame_events, boundary);
        }
        if let Some((event_index, command, press)) = deferred_vim9 {
            let mut suffix = self.frame_events.split_off(event_index);
            if let egui::Event::Key { key, modifiers, .. } = &press {
                consume_bound_key_event(&mut suffix, *key, *modifiers);
            }
            let mut following = Vec::new();
            for event in suffix {
                if crate::vim9_ide::is_deferred_input(&event) {
                    following.push(event);
                } else {
                    self.frame_events.push(event);
                }
            }
            let session_id = &self
                .session_manager
                .get_active_session_mut()
                .metadata
                .session_id;
            if deferred_pastes.session_id.is_some() {
                // Commit the shortcut and its suffix only after all older
                // paste requests have reached this editor's PTY.
                deferred_pastes.editor_action = Some((command, following));
            } else if let Some(editor) = self.vim9_editors.get_mut(session_id) {
                editor.defer_vim9_action(ctx, command, following);
            }
            ctx.input_mut(|input| {
                if let Some(boundary) = input.events.iter().position(|event| event == &press) {
                    let mut index = 0;
                    input.events.retain(|event| {
                        let keep = index < boundary || !crate::vim9_ide::is_deferred_input(event);
                        index += 1;
                        keep
                    });
                }
            });
            // The action itself has already been removed with its suffix.
            dispatch.consumed.pop();
        }

        if find_open_at_start {
            for &index in &dispatch.consumed {
                if let egui::Event::Key {
                    key: key @ (egui::Key::Enter | egui::Key::F3),
                    modifiers,
                    ..
                } = &self.frame_events[index]
                {
                    // A configured Find shortcut already handled this press.
                    ctx.input_mut(|input| {
                        consume_bound_key_event(&mut input.events, *key, *modifiers)
                    });
                }
            }
        }
        remove_handled_frame_events(
            &mut self.frame_events,
            dispatch.consumed,
            handled_event_indices,
        );
        let menu_requested =
            self.renderer
                .block_context_menu_requested(ctx.cumulative_frame_nr())
                || self.pane_renderers.iter().any(|renderer| {
                    renderer.block_context_menu_requested(ctx.cumulative_frame_nr())
                });
        claim_pending_block_menu_events(&mut self.frame_events, menu_requested);
        (
            dispatch.close_requested,
            selection_postdates_terminal_input,
            accepted_ime_input,
        )
    }

    /// Handle one unbound context key for a visible active-pane block range.
    /// Enter returns false when the child owns it (running/alt screen) or the
    /// range has no commands; validation/backpressure failures are consumed and
    /// surfaced so they cannot submit unrelated prompt text.
    fn handle_block_selection_key_event(
        &mut self,
        ctx: &egui::Context,
        event: &egui::Event,
    ) -> bool {
        if !self.config.command_cards_enabled() {
            self.clear_block_selection();
            return false;
        }
        let (active_session_id, block_canvas_visible) = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .map(|session| {
                (
                    Some(session.metadata.session_id.clone()),
                    !session.terminal.lock().is_alt_buffer_active(),
                )
            })
            .unwrap_or((None, false));
        let has_selection = block_selection_context_available(
            self.config.command_cards_enabled(),
            block_canvas_visible,
            active_session_id.as_ref().is_some_and(|session_id| {
                self.block_selection
                    .as_ref()
                    .is_some_and(|selection| &selection.session_id == session_id)
            }),
        );
        let Some(action) = block_selection_key_action(event, has_selection) else {
            return false;
        };
        match action {
            BlockSelectionKeyAction::Move(step) => self.block_move_selection(step, false),
            BlockSelectionKeyAction::Extend(step) => self.block_move_selection(step, true),
            BlockSelectionKeyAction::Reinput => self.block_reinput_selected_commands_from_enter(),
            BlockSelectionKeyAction::ContextMenu => {
                let Some(record_id) = self
                    .block_selection
                    .as_ref()
                    .map(|selection| selection.active_id.clone())
                else {
                    return false;
                };
                let pane_index = (self.layout().panes().len() > 1)
                    .then(|| self.layout().panes().iter().position(|pane| pane.focused))
                    .flatten();
                let session = self.session_manager.get_active_session_mut();
                let terminal = session.terminal.lock();
                let renderer = if let Some(index) = pane_index {
                    let Some(renderer) = self.pane_renderers.get_mut(index) else {
                        return false;
                    };
                    renderer
                } else {
                    &mut self.renderer
                };
                renderer.request_block_context_menu(
                    &terminal,
                    record_id,
                    ctx.cumulative_frame_nr(),
                );
                true
            }
            BlockSelectionKeyAction::Clear => {
                self.clear_block_selection();
                true
            }
        }
    }

    /// 处理 IME 生命周期和预编辑状态。非空 Commit 的实际
    /// 入队由 `handle_keybindings` 按原始事件顺序完成，这样新打开的 modal
    /// 可以截断其后的 commit，而其前的 commit 已先进入 session FIFO。
    pub fn handle_ime_events(&mut self) -> bool {
        let session = self.session_manager.get_active_session_mut();

        // Step 1: 处理 IME 事件
        for evt in &self.frame_events {
            if let egui::Event::Ime(ime_event) = evt {
                let mut terminal = session.terminal.lock();
                #[allow(deprecated)]
                match ime_event {
                    egui::ImeEvent::Enabled => {
                        crate::debug_log!("[IME] Enabled");
                        terminal.ime_enabled = true;
                    }
                    egui::ImeEvent::Preedit { text, .. } => {
                        crate::debug_log!("[IME] Preedit: {} bytes", text.len());
                        // egui 0.35 起 Enabled/Disabled 不再触发,改由 Preedit 的 text 是否为空来表达
                        // IME 活跃状态:非空 = 输入中,空 = 已退出。
                        crate::ui::apply_terminal_preedit_event(&mut terminal, ime_event);
                        if !text.is_empty() {
                            self.organism.accepted_input(&session.metadata.session_id);
                        }
                    }
                    egui::ImeEvent::Commit(_text) => {
                        terminal.clear_preedit();
                        crate::debug_log!("[IME] Commit state: {} bytes", _text.len());
                        // 不要在 commit 时置 ime_enabled = false
                        // commit 只是确认一个字/词，不代表用户要退出中文输入模式
                        // 只有 ImeEvent::Disabled 才是真正的 IME 关闭信号
                    }
                    // egui 0.36 新增。光标前后文本的删除权在 shell/readline，
                    // 终端无法擅自删除，忽略即可。
                    egui::ImeEvent::DeleteSurrounding { .. } => {
                        crate::debug_log!("[IME] DeleteSurrounding (ignored)");
                    }
                    egui::ImeEvent::Disabled => {
                        crate::debug_log!("[IME] Disabled");
                        terminal.ime_enabled = false;
                        terminal.clear_preedit();
                    }
                }
            }
        }
        // 使用 terminal 持久状态判断是否有预编辑，而不是帧局部变量
        // 这样即使跨帧也能正确抑制 Text 事件
        let terminal = session.terminal.lock();
        !terminal.preedit_text.is_empty()
    }

    /// Update after tab and privacy actions, even if a text field or dialog
    /// owns keyboard input and terminal IME processing was skipped.
    pub(crate) fn sync_window_title(&mut self, ctx: &egui::Context) {
        let title = self.tab_title(self.tabs.active_index());
        let window_title = format!(
            "Ember · {}",
            super::window::safe_window_title(&title, "Ember")
        );
        if window_title != self.last_window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(window_title.clone()));
            self.last_window_title = window_title;
        }
    }

    /// Apply pointer-owned zoom after layout, independently of keyboard focus.
    pub fn handle_font_zoom(&mut self, ctx: &egui::Context) {
        let editor_panes: Vec<_> = self
            .layout()
            .panes()
            .iter()
            .filter_map(|pane| {
                let session = self.session_manager.sessions().get(pane.session_idx)?;
                let id = &session.metadata.session_id;
                self.vim9_editors
                    .contains_key(id)
                    .then(|| (pane.rect, id.clone()))
            })
            .collect();
        let mut editor_deltas = std::collections::HashMap::<String, f64>::new();
        let inspector_owner = self.font_zoom.inspector_drawer_owner();
        let [ui_delta, main_delta] = self.font_zoom.drain_with_main(
            |pos| crate::font_zoom::workspace_layer_at_with_inspector(ctx, pos, inspector_owner),
            |pos, points| {
                let Some((_, id)) = editor_panes.iter().find(|(rect, _)| {
                    pos.x >= rect.min.x
                        && pos.x < rect.max.x
                        && pos.y >= rect.min.y
                        && pos.y < rect.max.y
                }) else {
                    return false;
                };
                *editor_deltas.entry(id.clone()).or_default() += f64::from(points);
                true
            },
        );
        for (id, delta) in editor_deltas {
            let Some(editor) = self.vim9_editors.get_mut(&id) else {
                continue;
            };
            editor.native_input.lock().cancel();
            let size = f64::from(editor.font_size(self.config.font_size)) + delta;
            editor.buffer_font_size = Some(config::Config::clamp_font_size(
                size.clamp(-f64::from(f32::MAX), f64::from(f32::MAX)) as f32,
            ));
            self.force_resize_session = true;
            ctx.request_repaint();
        }
        let old_main = self.config.font_size;
        let old_ui = self.config.effective_ui_font_size();
        let new_ui = config::Config::clamp_font_size(old_ui + ui_delta);
        let new_main = config::Config::clamp_font_size(self.config.font_size + main_delta);
        let ui_changed = new_ui != old_ui;
        let main_changed = new_main != self.config.font_size;
        if ui_changed {
            self.config.ui_font_size = Some(new_ui);
        }
        if main_changed {
            self.config.font_size = new_main;
            self.apply_font_size_change(ctx);
        }
        if ui_changed || main_changed {
            self.config_panel
                .adopt_font_sizes(old_main, old_ui, &self.config);
            self.schedule_config_save();
            ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_directory_shortcut_is_explicit_and_composition_safe() {
        use egui::{Event, Key, Modifiers};
        let mut picker = Some(crate::history_picker::HistoryPickerState::new(vec![]));
        let mut latch = PromptFillEnterLatch::Idle;
        let d = Event::Key {
            key: Key::D,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::ALT,
        };
        let mut events = vec![d.clone(), Event::Text("d".into())];
        let guard = HistoryEditGuard::default();
        assert!(route_history_picker_input(
            &mut picker,
            &mut latch,
            &mut events,
            &guard,
            false
        ));
        assert_eq!(events[0], d);
        assert!(!picker.as_ref().unwrap().directory_copy_requested());
        let mut events = vec![d, Event::Text("d".into())];
        let guard = HistoryEditGuard {
            block_filters: true,
            ..Default::default()
        };
        route_history_picker_input(&mut picker, &mut latch, &mut events, &guard, true);
        assert!(events.is_empty());
        assert!(!picker.as_ref().unwrap().directory_copy_requested());
    }

    #[test]
    fn history_directory_shortcut_removes_x11_text_from_both_streams() {
        use egui::{Event, ImeEvent, Key, Modifiers};
        for text_first in [false, true] {
            let ctx = egui::Context::default();
            let mut picker = Some(crate::history_picker::HistoryPickerState::new(vec![]));
            let mut latch = PromptFillEnterLatch::Idle;
            let key = key_press(Key::D, Modifiers::ALT);
            let text = Event::Text("d".into());
            let commit = Event::Ime(ImeEvent::Commit("d".into()));
            let mut events = if text_first {
                vec![text, key]
            } else {
                vec![key, text]
            };
            events.push(commit.clone());
            ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |_| {
                    let mut frame = ctx.input(|i| i.events.clone());
                    route_history_picker_frame(&ctx, &mut picker, &mut latch, &mut frame, true);
                    assert!(!frame.iter().any(|e| matches!(e, Event::Text(_))));
                    ctx.input(|i| {
                        assert!(!i.events.iter().any(|e| matches!(e, Event::Text(_))));
                        assert!(i.events.contains(&commit));
                    });
                },
            )
            .drop_without_applying_deltas();
        }
    }

    #[test]
    fn history_directory_chord_preserves_same_frame_plain_d_and_blocks_stale_copy() {
        use egui::{Event, Key, Modifiers};
        for text_first in [false, true] {
            let ctx = egui::Context::default();
            let record = jterm_core::command_history::CommandHistoryRecord {
                command: "echo old".into(),
                cwd: Some("/old directory".into()),
                exit_code: 0,
                end_time_ms: None,
            };
            let mut picker = Some(crate::history_picker::HistoryPickerState::new(vec![record]));
            let mut latch = PromptFillEnterLatch::Idle;
            let pair = |mods| {
                let key = key_press(Key::D, mods);
                let text = Event::Text("d".into());
                if text_first {
                    vec![text, key]
                } else {
                    vec![key, text]
                }
            };
            let mut events = pair(Modifiers::NONE);
            events.extend(pair(Modifiers::ALT));
            ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |_| {
                    let mut frame = ctx.input(|i| i.events.clone());
                    route_history_picker_frame(&ctx, &mut picker, &mut latch, &mut frame, true);
                    assert_eq!(
                        frame.iter().filter(|e| matches!(e, Event::Text(_))).count(),
                        1
                    );
                    ctx.input(|i| {
                        assert_eq!(
                            i.events
                                .iter()
                                .filter(|e| matches!(e, Event::Text(_)))
                                .count(),
                            1
                        )
                    });
                    assert!(!picker.as_ref().unwrap().directory_copy_requested());
                },
            )
            .drop_without_applying_deltas();
        }
    }

    #[test]
    fn terminal_tab_after_focus_loss_does_not_arm_the_next_control() {
        use egui::{Key, Modifiers};
        for modifiers in [Modifiers::NONE, Modifiers::SHIFT] {
            let ctx = egui::Context::default();
            let render = |events: Vec<egui::Event>| {
                let input = egui::RawInput {
                    events: events.clone(),
                    ..Default::default()
                };
                ctx.run_ui(input, |ui| {
                    guard_terminal_tab(&ctx, &events);
                    let control = ui.button("Settings");
                    assert!(!control.has_focus() && !control.clicked());
                    assert_eq!(ui.input(|i| i.events.clone()), events);
                })
                .drop_without_applying_deltas();
            };
            render(vec![]);
            render(vec![key_press(Key::Tab, modifiers)]);
            render(vec![key_press(Key::Enter, Modifiers::NONE)]);
        }
    }

    #[test]
    fn terminal_tab_guard_preserves_existing_widget_navigation() {
        let ctx = egui::Context::default();
        ctx.run_ui(Default::default(), |ui| {
            ui.button("First").request_focus();
        })
        .drop_without_applying_deltas();
        let input = egui::RawInput {
            events: vec![key_press(egui::Key::Tab, egui::Modifiers::NONE)],
            ..Default::default()
        };
        ctx.run_ui(input.clone(), |ui| {
            guard_terminal_tab(&ctx, &input.events);
            assert!(!ui.button("First").has_focus());
            assert!(ui.button("Second").has_focus());
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn recent_tab_hold_keeps_modifier_release_repeats_out_of_the_new_pty() {
        use egui::{Event, Key, Modifiers};
        let mut held = Some(Key::P);
        let mut events = vec![
            key_repeat(Key::P, Modifiers::CTRL),
            key_repeat(Key::P, Modifiers::NONE),
            Event::Text("p".into()),
            key_press(Key::X, Modifiers::NONE),
            Event::Text("x".into()),
            key_press(Key::P, Modifiers::NONE),
            Event::Text("p".into()),
        ];
        let batch = ordered_key_presses(&events, &keybindings::KeyBindings::default());
        let mut widget = events.clone();
        let result = dispatch_ordered_key_presses(&batch.presses, |press, _| {
            if recent_tab_owns_repeat(&mut held, &press.event) {
                consume_widget_press(&mut widget, &events, press);
                OrderedPressOutcome::Consumed
            } else {
                OrderedPressOutcome::Ignored
            }
        });
        remove_handled_frame_events(&mut events, result.consumed, Vec::new());
        assert_eq!(widget, events);
        assert_eq!(held, None);
        assert_eq!(
            events,
            [
                key_press(Key::X, Modifiers::NONE),
                Event::Text("x".into()),
                key_press(Key::P, Modifiers::NONE),
                Event::Text("p".into()),
            ]
        );
    }

    #[test]
    fn tab_switcher_hold_keeps_modifier_release_repeats_out_of_picker_and_pty() {
        use egui::{Event, Key, Modifiers};
        let mut held = Some(Key::P);
        let mut events = vec![
            key_repeat(Key::P, Modifiers::CTRL),
            key_repeat(Key::P, Modifiers::NONE),
            Event::Text("p".into()),
            key_press(Key::X, Modifiers::NONE),
            Event::Text("x".into()),
            key_press(Key::P, Modifiers::NONE),
            Event::Text("p".into()),
        ];
        let batch = ordered_key_presses(&events, &keybindings::KeyBindings::default());
        let mut widget = events.clone();
        let result = dispatch_ordered_key_presses(&batch.presses, |press, _| {
            if tab_switcher_owns_repeat(&mut held, &press.event) {
                consume_widget_press(&mut widget, &events, press);
                OrderedPressOutcome::Consumed
            } else {
                OrderedPressOutcome::Ignored
            }
        });
        remove_handled_frame_events(&mut events, result.consumed, Vec::new());
        assert_eq!(widget, events);
        assert_eq!(held, None);
        assert_eq!(
            events,
            [
                key_press(Key::X, Modifiers::NONE),
                Event::Text("x".into()),
                key_press(Key::P, Modifiers::NONE),
                Event::Text("p".into()),
            ]
        );
    }

    #[test]
    fn tab_switcher_hold_uses_the_physical_key_and_retires_on_release_or_blur() {
        use egui::{Event, Key, Modifiers};
        let event = |key, pressed, repeat| Event::Key {
            key,
            physical_key: Some(Key::Slash),
            pressed,
            repeat,
            modifiers: Modifiers::NONE,
        };
        let mut held = Some(Key::Slash);
        assert!(tab_switcher_owns_repeat(
            &mut held,
            &event(Key::Questionmark, true, true)
        ));
        assert!(tab_switcher_owns_repeat(
            &mut held,
            &event(Key::Slash, true, true)
        ));
        assert!(!tab_switcher_owns_repeat(
            &mut held,
            &event(Key::Slash, false, false)
        ));
        assert_eq!(held, None);
        held = Some(Key::Slash);
        assert!(!tab_switcher_owns_repeat(
            &mut held,
            &Event::WindowFocused(false)
        ));
        assert_eq!(held, None);
        held = Some(Key::Slash);
        assert!(!tab_switcher_owns_repeat(
            &mut held,
            &event(Key::Slash, true, false)
        ));
        assert_eq!(held, None);
    }

    #[test]
    fn recent_tab_consumes_only_its_own_press_between_altgr_and_text_only_input() {
        use egui::{Event, Key, Modifiers};
        let modifiers = Modifiers::CTRL | Modifiers::ALT;
        let press = key_press(Key::P, modifiers);
        let release = key_release(Key::P, modifiers);
        let mut events = vec![
            press.clone(),
            Event::Text("π".into()),
            release.clone(),
            press.clone(),
            release.clone(),
            Event::Text("雪".into()),
            press.clone(),
            Event::Text("π".into()),
        ];
        let batch = ordered_key_presses(&events, &keybindings::KeyBindings::default());
        assert!(batch.presses[2].terminal_input_before);
        let mut widget = events.clone();
        let result = dispatch_ordered_key_presses(&batch.presses, |press, _| {
            if press.command == Some(keybindings::Command::SessionRecent) {
                consume_widget_press(&mut widget, &events, press);
                OrderedPressOutcome::Consumed
            } else {
                OrderedPressOutcome::Ignored
            }
        });
        assert_eq!(result.consumed, [3]);
        remove_handled_frame_events(&mut events, result.consumed, Vec::new());
        assert_eq!(widget, events);
        assert_eq!(
            events,
            [
                press.clone(),
                Event::Text("π".into()),
                release.clone(),
                release,
                Event::Text("雪".into()),
                press,
                Event::Text("π".into()),
            ]
        );
    }

    #[test]
    fn removing_an_admitted_ime_commit_does_not_pair_later_text_with_a_shortcut() {
        use egui::{Event, ImeEvent, Key, Modifiers};
        let mut events = vec![
            key_press(Key::P, Modifiers::CTRL | Modifiers::ALT),
            Event::Ime(ImeEvent::Commit("中".into())),
            Event::Text("雪".into()),
        ];
        remove_handled_frame_events(&mut events, vec![0], vec![1]);
        assert_eq!(events, [Event::Text("雪".into())]);
    }

    #[test]
    #[allow(deprecated)]
    fn tab_switcher_reopens_after_ime_lifecycle_without_stealing_composition() {
        use crate::terminal_ime::{Owner, Ownership};
        use egui::{Event, ImeEvent, Key, Modifiers};

        let mut ime = Ownership::default();
        ime.sync(Some(Owner {
            epoch: 1,
            instance: 1,
        }));
        let modifiers = Modifiers::CTRL | Modifiers::SHIFT;
        let press = key_press(Key::L, modifiers);
        let disabled = Event::Ime(ImeEvent::Disabled);
        let enabled = Event::Ime(ImeEvent::Enabled);
        let check = |events: Vec<Event>, state: &Ownership, blocked: bool| {
            let batch = ordered_key_presses(&events, &keybindings::KeyBindings::default());
            let binding = &batch.presses[0];
            assert_eq!(binding.command, Some(keybindings::Command::SessionSwitcher));
            let ctx = egui::Context::default();
            ctx.run_ui(
                egui::RawInput {
                    events: events.clone(),
                    ..Default::default()
                },
                |ui| {
                    assert_eq!(
                        recent_tab_key_blocked(ui.ctx(), &binding.event, state, None),
                        blocked,
                        "{events:?}"
                    );
                },
            )
            .drop_without_applying_deltas();
        };
        check(
            vec![
                disabled.clone(),
                enabled.clone(),
                press.clone(),
                Event::Text("work".into()),
            ],
            &ime,
            false,
        );
        check(
            vec![enabled.clone(), key_repeat(Key::L, modifiers)],
            &ime,
            true,
        );
        check(vec![press.clone(), disabled.clone()], &ime, true);
        for edit in [
            Event::Ime(ImeEvent::Preedit {
                text: "ni".into(),
                active_range_chars: None,
            }),
            Event::Ime(ImeEvent::Commit("你".into())),
            Event::Ime(ImeEvent::DeleteSurrounding {
                before_chars: 1,
                after_chars: 0,
            }),
        ] {
            check(
                vec![edit.clone(), disabled.clone(), press.clone()],
                &ime,
                true,
            );
            check(vec![enabled.clone(), press.clone(), edit], &ime, true);
        }
        assert!(ime.admit(crate::terminal_ime::Event::Preedit { empty: false }));
        check(vec![enabled, press], &ime, true);
    }

    #[test]
    fn tab_switcher_rebinding_respects_altgr_text() {
        use egui::{Event, Key, Modifiers};
        let mut bindings = keybindings::KeyBindings::default();
        bindings
            .bindings
            .insert("ctrl+alt+q".into(), "session:switcher".into());
        let press = key_press(Key::Q, Modifiers::CTRL | Modifiers::ALT);
        let batch =
            ordered_key_presses(&[press.clone(), press, Event::Text("@".into())], &bindings);
        assert_eq!(
            batch.presses[0].command,
            Some(keybindings::Command::SessionSwitcher)
        );
        assert_eq!(batch.presses[1].command, None);
    }

    #[test]
    fn recent_tab_key_respects_altgr_repeats_and_ime_ownership() {
        use crate::terminal_ime::{Event, Owner, Ownership};
        use egui::{Key, Modifiers};
        let ctx = egui::Context::default();
        let modifiers = Modifiers::CTRL | Modifiers::ALT;
        let press = key_press(Key::P, modifiers);
        let batch = ordered_key_presses(
            &[press.clone(), press.clone(), egui::Event::Text("π".into())],
            &keybindings::KeyBindings::default(),
        );
        assert_eq!(
            batch.presses[0].command,
            Some(keybindings::Command::SessionRecent)
        );
        assert_eq!(batch.presses[1].command, None);
        let mut ime = Ownership::default();
        ime.sync(Some(Owner {
            epoch: 0,
            instance: 1,
        }));
        assert!(!recent_tab_key_blocked(&ctx, &press, &ime, None));
        assert!(recent_tab_key_blocked(
            &ctx,
            &key_repeat(Key::P, modifiers),
            &ime,
            None
        ));
        assert!(ime.admit(Event::Preedit { empty: false }));
        assert!(recent_tab_key_blocked(&ctx, &press, &ime, None));
        assert!(ime.admit(Event::Preedit { empty: true }));
        assert!(!recent_tab_key_blocked(&ctx, &press, &ime, None));
    }

    #[test]
    fn workspace_navigation_keeps_plain_editor_keys_with_the_editor() {
        use keybindings::Command;

        for command in [
            Command::PaneFocusLeft,
            Command::SessionNext,
            Command::SessionRecent,
        ] {
            assert!(!workspace_navigation_shortcut(
                &command,
                egui::Modifiers::NONE,
            ));
            assert!(!workspace_navigation_shortcut(
                &command,
                egui::Modifiers::SHIFT,
            ));
            for modifiers in [
                egui::Modifiers::CTRL,
                egui::Modifiers::ALT,
                egui::Modifiers::COMMAND,
            ] {
                assert!(workspace_navigation_shortcut(&command, modifiers));
            }
        }
        assert!(!workspace_navigation_shortcut(
            &Command::TerminalClosePane,
            egui::Modifiers::CTRL,
        ));
    }

    #[test]
    fn palette_owns_action_presses_without_retaining_editor_text() {
        let event = |key, pressed, modifiers| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        };
        use egui::{Key, Modifiers};
        for key in [
            Key::Escape,
            Key::Enter,
            Key::ArrowUp,
            Key::ArrowDown,
            Key::PageUp,
            Key::PageDown,
        ] {
            assert!(command_palette_owns_key(&event(key, true, Modifiers::NONE)));
            assert!(!command_palette_owns_key(&event(
                key,
                false,
                Modifiers::NONE
            )));
        }
        assert!(command_palette_owns_key(&event(
            Key::Enter,
            true,
            Modifiers::CTRL
        )));
        assert!(command_palette_owns_key(&event(
            Key::P,
            true,
            Modifiers::CTRL
        )));
        assert!(!command_palette_owns_key(&event(
            Key::P,
            true,
            Modifiers::NONE
        )));
        assert!(!command_palette_owns_key(&egui::Event::Text(
            "typed".into()
        )));
        assert!(!command_palette_owns_key(&egui::Event::Ime(
            egui::ImeEvent::Commit("字".into())
        )));
    }

    #[test]
    fn quick_select_owns_refresh_key_only_in_its_own_palette() {
        use egui::{Event, Key, Modifiers};
        let refresh = Event::Key {
            key: Key::F5,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let edit = Event::Text("界".into());
        let mut events = vec![refresh.clone(), edit.clone()];
        take_palette_keys(&mut events, &mut PaletteKeys::default(), |_| {
            panic!("command palette took F5")
        });
        assert_eq!(events, vec![refresh.clone(), edit.clone()]);
        let mut taken = Vec::new();
        let mut keys = PaletteKeys::quick(&keybindings::KeyBindings::new(), false);
        take_palette_keys(&mut events, &mut keys, |event| taken.push(event.clone()));
        assert_eq!(taken, vec![refresh]);
        assert_eq!(events, vec![edit]);
    }

    #[test]
    fn quick_file_shortcuts_leave_custom_bindings_and_ime_input_alone() {
        use egui::{Event, Key, Modifiers};
        let key = |key, modifiers, repeat| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers,
        };
        let names = key(Key::N, Modifiers::ALT, false);
        let directories = key(Key::D, Modifiers::ALT, false);
        let args = key(Key::A, Modifiers::ALT, false);
        let paths = key(Key::Enter, Modifiers::CTRL | Modifiers::SHIFT, false);
        let defaults = keybindings::KeyBindings::default_bindings();
        let mut keys = PaletteKeys::quick(&defaults, false);
        assert!(keys.copy_paths && keys.copy_file_names && keys.copy_args);
        let mut enter = vec![paths.clone()];
        let (actions, owned) = take_palette_batch(&mut enter, &mut keys);
        assert_eq!(actions, std::slice::from_ref(&paths));
        assert!(owned && enter.is_empty());
        let ime = Event::Ime(egui::ImeEvent::Commit("字".into()));
        let mut events = vec![names.clone(), Event::Text("n".into()), ime.clone()];
        let mut bindings = keybindings::KeyBindings::new();
        let mut keys = PaletteKeys::quick(&bindings, false);
        assert_eq!(
            take_palette_batch(&mut events, &mut keys).0,
            std::slice::from_ref(&names)
        );
        assert_eq!(events, [ime]);
        let mut folder_events = vec![directories.clone(), Event::Text("d".into())];
        let mut folder_keys = PaletteKeys::quick(&bindings, false);
        assert_eq!(
            take_palette_batch(&mut folder_events, &mut folder_keys).0,
            std::slice::from_ref(&directories)
        );
        assert!(folder_events.is_empty());
        let mut repeated = vec![key(Key::N, Modifiers::ALT, true), Event::Text("n".into())];
        assert!(take_palette_batch(&mut repeated, &mut keys).0.is_empty());
        assert!(repeated.is_empty());
        for (binding, event) in [
            ("alt+n", names),
            ("alt+d", directories),
            ("alt+a", args),
            ("ctrl+shift+return", paths),
        ] {
            bindings
                .bindings
                .insert(binding.into(), "session:new".into());
            let mut keys = PaletteKeys::quick(&bindings, false);
            let mut events = vec![event.clone()];
            assert!(take_palette_batch(&mut events, &mut keys).0.is_empty());
            assert_eq!(events, [event]);
        }
    }

    #[test]
    fn quick_arguments_and_directories_remove_paired_text_in_either_order_without_swallowing_typing(
    ) {
        use egui::{Event, ImeEvent, Key, Modifiers};
        for (key, letter) in [(Key::A, "a"), (Key::D, "d")] {
            for text_first in [false, true] {
                let press = |modifiers| Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed: true,
                    repeat: false,
                    modifiers,
                };
                let pair = |modifiers| {
                    let k = press(modifiers);
                    let text = Event::Text(letter.into());
                    if text_first {
                        vec![text, k]
                    } else {
                        vec![k, text]
                    }
                };
                let mut events = pair(Modifiers::NONE);
                events.extend(pair(Modifiers::ALT));
                let commit = Event::Ime(ImeEvent::Commit(letter.into()));
                events.push(commit.clone());
                let mut keys = PaletteKeys::quick(&keybindings::KeyBindings::new(), false);
                let mut taken = Vec::new();
                take_palette_keys(&mut events, &mut keys, |e| taken.push(e.clone()));
                assert_eq!(taken, [press(Modifiers::ALT)]);
                assert!(events.contains(&press(Modifiers::NONE)));
                assert_eq!(
                    events
                        .iter()
                        .filter(|e| matches!(e, Event::Text(_)))
                        .count(),
                    1
                );
                assert!(events.contains(&commit));
            }
        }
    }

    #[test]
    fn quick_select_removes_only_the_shortcuts_paired_digit() {
        use egui::{Event, Key, Modifiers};
        let digit = |modifiers| Event::Key {
            key: Key::Num3,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let alt = digit(Modifiers::ALT);
        let plain = digit(Modifiers::NONE);
        let text = Event::Text("3".into());
        let ime = Event::Ime(egui::ImeEvent::Commit("字".into()));
        let mut events = vec![
            alt.clone(),
            text.clone(),
            text.clone(),
            alt.clone(),
            plain.clone(),
            text.clone(),
            alt.clone(),
            ime.clone(),
            text.clone(),
            alt.clone(),
            Event::Text("path".into()),
        ];
        let original = events.clone();
        take_palette_keys(&mut events, &mut PaletteKeys::default(), |_| {
            panic!("command palette must ignore Alt+3")
        });
        assert_eq!(events, original);
        let mut taken = Vec::new();
        let mut keys = PaletteKeys::quick(&keybindings::KeyBindings::new(), false);
        take_palette_keys(&mut events, &mut keys, |event| taken.push(event.clone()));
        assert_eq!(taken, vec![alt; 4]);
        assert_eq!(
            events,
            vec![
                text.clone(),
                plain,
                text.clone(),
                ime,
                text,
                Event::Text("path".into())
            ]
        );
    }

    #[test]
    fn quick_mark_claims_paired_text_and_repeats_until_release() {
        use egui::{Event, Key, Modifiers};
        let mark = key_press(Key::M, Modifiers::ALT);
        let plain = key_press(Key::M, Modifiers::NONE);
        let text = Event::Text("m".into());
        let mut keys = PaletteKeys::quick(&keybindings::KeyBindings::new(), false);
        let mut events = vec![mark.clone(), Event::Text("µ".into()), text.clone()];
        assert_eq!(
            take_palette_batch(&mut events, &mut keys),
            (vec![mark], false)
        );
        assert_eq!(events, std::slice::from_ref(&text));
        let release = key_release(Key::M, Modifiers::NONE);
        let mut events = vec![
            key_repeat(Key::M, Modifiers::ALT),
            text.clone(),
            key_repeat(Key::M, Modifiers::NONE),
            text.clone(),
            release.clone(),
            plain.clone(),
            text.clone(),
        ];
        assert_eq!(take_palette_batch(&mut events, &mut keys), (vec![], false));
        assert_eq!(events, [release, plain, text]);
        assert!(!keys.mark_held);
    }

    #[test]
    fn quick_marks_respect_each_custom_binding_and_cancel_ambiguous_batches() {
        use egui::{Key, Modifiers};
        let range = Modifiers::ALT | Modifiers::SHIFT;
        for (key, modifiers, chord) in [
            (Key::M, Modifiers::ALT, "alt+m"),
            (Key::M, range, "shift+alt+m"),
            (Key::Enter, Modifiers::ALT, "alt+return"),
        ] {
            let mut bindings = keybindings::KeyBindings::default_bindings();
            let press = key_press(key, modifiers);
            let mut events = vec![press.clone()];
            let mut keys = PaletteKeys::quick(&bindings, false);
            assert_eq!(
                take_palette_batch(&mut events, &mut keys).0,
                std::slice::from_ref(&press)
            );
            for conflict in [
                key_press(Key::Tab, Modifiers::SHIFT),
                key_press(Key::Num1, Modifiers::ALT),
                key_press(Key::K, Modifiers::CTRL),
                key_press(Key::Enter, Modifiers::NONE),
                key_press(Key::Enter, Modifiers::SHIFT),
                key_press(Key::Enter, Modifiers::CTRL),
                key_press(Key::Enter, Modifiers::ALT),
                key_press(Key::M, Modifiers::ALT),
                key_press(Key::M, range),
            ] {
                for mut events in [
                    vec![conflict.clone(), press.clone()],
                    vec![press.clone(), conflict],
                ] {
                    let (actions, claimed) = take_palette_batch(&mut events, &mut keys);
                    assert!(actions.is_empty());
                    assert!(claimed || key != Key::Enter);
                }
            }
            let refresh = key_press(Key::F5, Modifiers::NONE);
            let mut events = vec![press.clone(), refresh.clone()];
            assert_eq!(take_palette_batch(&mut events, &mut keys).0, [refresh]);
            bindings
                .bindings
                .insert(chord.into(), "session:next".into());
            let mut keys = PaletteKeys::quick(&bindings, false);
            let mut events = vec![press.clone()];
            assert_eq!(take_palette_batch(&mut events, &mut keys), (vec![], false));
            assert_eq!(events, std::slice::from_ref(&press));
            events.push(key_press(Key::Enter, Modifiers::NONE));
            assert_eq!(take_palette_batch(&mut events, &mut keys), (vec![], true));
            assert_eq!(events, [press]);
        }
    }

    #[test]
    fn quick_range_claims_repeats_without_triggering_copy_or_typing_into_the_filter() {
        use egui::{Event, Key, Modifiers};
        let range = Modifiers::ALT | Modifiers::SHIFT;
        let press = key_press(Key::M, range);
        let mut events = vec![
            press.clone(),
            Event::Text("M".into()),
            key_repeat(Key::M, range),
            Event::Text("Ь".into()),
        ];
        let mut plain = events.clone();
        assert_eq!(
            take_palette_batch(&mut plain, &mut PaletteKeys::default()),
            (vec![], false)
        );
        assert_eq!(plain, events);
        let mut keys = PaletteKeys::quick(&keybindings::KeyBindings::new(), false);
        assert_eq!(
            take_palette_batch(&mut events, &mut keys),
            (vec![press], false)
        );
        assert!(events.is_empty() && keys.mark_held);
        let mut held = vec![
            key_repeat(Key::M, Modifiers::NONE),
            Event::Text("m".into()),
            key_press(Key::Enter, Modifiers::ALT),
        ];
        assert_eq!(take_palette_batch(&mut held, &mut keys), (vec![], true));
        assert!(held.is_empty());
    }

    #[test]
    #[allow(deprecated)]
    fn quick_select_leaves_only_plain_enter_for_its_focused_control() {
        use egui::{Key, Modifiers};
        let ctx = egui::Context::default();
        let mut palette = crate::command_palette::CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./item");
        palette.set_quick_select(1, picker);
        let mut bindings = keybindings::KeyBindings::new();
        bindings
            .bindings
            .insert("alt+return".into(), "session:next".into());
        let enter = key_press(Key::Enter, Modifiers::NONE);
        for (events, click) in [
            (vec![], false),
            (vec![], false),
            (vec![key_press(Key::Enter, Modifiers::ALT)], false),
            (vec![key_repeat(Key::Enter, Modifiers::NONE)], false),
            (vec![key_release(Key::Enter, Modifiers::NONE)], false),
            (vec![enter.clone()], true),
            (vec![key_release(Key::Enter, Modifiers::NONE)], false),
            (
                vec![egui::Event::Ime(egui::ImeEvent::Disabled), enter.clone()],
                true,
            ),
            (vec![key_release(Key::Enter, Modifiers::NONE)], false),
            (vec![enter, egui::Event::Ime(egui::ImeEvent::Enabled)], true),
        ] {
            let mut clicked = false;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let mut events = ui.input(|input| input.events.clone());
                    let (actions, claimed) =
                        take_palette_input(ui.ctx(), &mut palette, &bindings, &mut events);
                    assert!(actions
                        .iter()
                        .all(|event| matches!(event, egui::Event::Key { repeat: true, .. })));
                    if ui.input(|input| input.key_pressed(Key::Enter)) {
                        assert!(claimed);
                    }
                    egui::Window::new("Quick Select")
                        .id(palette.window_id())
                        .show(ui.ctx(), |ui| {
                            palette.query_edit(ui);
                            let button = ui.button("Mark all");
                            clicked |= button.clicked();
                            button.request_focus();
                        });
                    assert_eq!(palette.take_confirm_action(), None);
                },
            );
            output.textures_delta.clear();
            assert_eq!(clicked, click);
        }
    }

    #[test]
    fn quick_select_more_menu_routes_enter_only_to_its_focused_button() {
        use egui::{Key, Modifiers, Popup};
        let ctx = egui::Context::default();
        let mut palette = crate::command_palette::CommandPalette::new();
        palette.open();
        palette.set_quick_select(1, crate::quick_select::QuickSelect::new());
        let popup = palette.quick_results_id().with("more-marks");
        let bindings = keybindings::KeyBindings::new();
        let mut clicked = false;
        for press in [false, false, true] {
            let mut raw = egui::RawInput::default();
            if press {
                raw.events.push(key_press(Key::Enter, Modifiers::NONE));
            }
            let mut output = ctx.run_ui(raw, |ui| {
                let mut events = ctx.input(|input| input.events.clone());
                let (actions, claimed) =
                    take_palette_input(&ctx, &mut palette, &bindings, &mut events);
                assert!(actions.is_empty());
                if claimed {
                    assert!(ctx.input(|input| input.key_pressed(Key::Enter)));
                }
                palette.query_edit(ui);
                if !press {
                    Popup::open_id(&ctx, popup);
                }
                Popup::menu(&ui.button("More")).id(popup).show(|ui| {
                    let button = ui.button("Invert");
                    clicked |= button.clicked();
                    button.request_focus();
                });
            });
            output.textures_delta.clear();
            assert_eq!(clicked, press);
        }
        assert_eq!(palette.take_confirm_action(), None);
    }

    #[test]
    fn palette_escape_retires_the_batch_before_later_acceptance() {
        // Behavioral coverage uses the exact handler with inert dispatch in
        // the audit fixture. Keep the production cancellation wiring pinned
        // here without constructing a native window or a PTY-backed app.
        let source = include_str!("input.rs");
        let handler = source
            .split_once("    pub fn handle_command_palette_input(")
            .expect("palette input handler")
            .1
            .split_once("    pub fn handle_history_picker_input(")
            .expect("next input handler")
            .0;
        let escape = handler
            .split_once("egui::Key::Escape => {")
            .expect("Escape cancellation branch")
            .1
            .split_once("egui::Key::ArrowUp")
            .expect("next palette key branch")
            .0;
        let close = escape.find("self.command_palette.close();").expect("close");
        let claim = escape.find("return (false, true);").expect("claim batch");
        assert!(close < claim, "cancel before returning palette-owned input");
    }

    #[test]
    fn palette_cancel_wins_and_retains_return_in_both_event_orders() {
        use egui::{Event, Key, Modifiers};
        let press = |key, modifiers| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let copy = press(Key::Enter, Modifiers::CTRL);
        let cancel = press(Key::Escape, Modifiers::NONE);
        for mut batch in [
            vec![copy.clone(), cancel.clone()],
            vec![cancel.clone(), copy],
        ] {
            assert!(prepare_palette_batch(&mut batch));
            assert_eq!(batch[0], cancel);
        }
        assert!(!prepare_palette_batch(&mut [cancel]));
    }

    #[test]
    fn palette_focus_transfer_claims_return_without_confirming_the_previous_row() {
        use egui::{Key, Modifiers};
        for modifiers in [Modifiers::NONE, Modifiers::SHIFT] {
            let tab = key_press(Key::Tab, modifiers);
            let mut events = vec![tab.clone(), key_press(Key::Enter, Modifiers::NONE)];
            let (actions, claimed) = take_palette_batch(&mut events, &mut PaletteKeys::default());
            assert!(claimed && actions.is_empty());
            assert_eq!(events, [tab]);
        }
        let enter = key_press(Key::Enter, Modifiers::NONE);
        let mut events = vec![enter.clone()];
        assert_eq!(
            take_palette_batch(&mut events, &mut PaletteKeys::default()),
            (vec![enter], true)
        );
        assert!(events.is_empty());
    }

    #[test]
    fn palette_enter_routes_copy_only_in_its_own_mode() {
        use crate::command_palette::{CommandPalette, PaletteAction};
        let mut palette = CommandPalette::new();
        palette.open();
        palette.set_query("session:new");
        request_palette_enter(&mut palette, egui::Modifiers::CTRL);
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("session:new".into()))
        );
        for modifier in [egui::Modifiers::SHIFT, egui::Modifiers::ALT] {
            request_palette_enter(&mut palette, egui::Modifiers::CTRL | modifier);
            assert_eq!(palette.take_confirm_action(), None);
        }
        request_palette_enter(&mut palette, egui::Modifiers::NONE);
        assert!(matches!(
            palette.take_confirm_action(),
            Some(PaletteAction::Command(_))
        ));
        palette.set_query("? explain");
        request_palette_enter(&mut palette, egui::Modifiers::CTRL);
        palette.set_query("session:new");
        assert_eq!(palette.take_confirm_action(), None);
        request_palette_enter(&mut palette, egui::Modifiers::CTRL);
        palette.set_query("? explain");
        assert_eq!(palette.take_confirm_action(), None);
        request_palette_enter(&mut palette, egui::Modifiers::CTRL);
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::AskAi("explain".into()))
        );
        palette.set_query("");
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./old.rs:12 ./new.rs:13");
        palette.set_quick_select(1, picker);
        request_palette_enter(&mut palette, egui::Modifiers::ALT);
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_toggle_mark();
        assert_eq!(palette.take_confirm_action(), None);
        request_palette_enter(&mut palette, egui::Modifiers::ALT);
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("./old.rs:12".into()))
        );
        request_palette_enter(&mut palette, egui::Modifiers::CTRL);
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("./old.rs:12\n./new.rs:13".into()))
        );
        request_palette_enter(&mut palette, egui::Modifiers::CTRL | egui::Modifiers::SHIFT);
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("./old.rs\n./new.rs".into()))
        );
        palette.request_copy_file_names();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("old.rs\nnew.rs".into()))
        );
        request_palette_enter(&mut palette, egui::Modifiers::SHIFT);
        assert!(
            matches!(palette.take_confirm_action(), Some(PaletteAction::QuickCopy(text)) if text.starts_with('['))
        );
    }

    fn confirm_test_workflow() -> crate::workflows::Workflow {
        crate::workflows::Workflow {
            name: "confirmation".into(),
            description: String::new(),
            command: "printf {{value}}".into(),
            tags: Vec::new(),
            shell: None,
            args: vec![crate::workflows::WorkflowArg {
                name: "value".into(),
                description: String::new(),
                default: Some("A".into()),
            }],
            source_path: None,
        }
    }

    fn workflow_enter(pressed: bool, repeat: bool) -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed,
            repeat,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn workflow_confirmation_is_deferred_and_preserves_edit_events() {
        for edit in [
            egui::Event::Text("B".into()),
            egui::Event::Paste("B".into()),
            egui::Event::Ime(egui::ImeEvent::Commit("B".into())),
        ] {
            for arguments in [false, true] {
                let mut picker = (!arguments).then(|| {
                    crate::workflow_picker::WorkflowPickerState::new(vec![confirm_test_workflow()])
                });
                let mut args = arguments.then(|| {
                    crate::workflow_picker::WorkflowArgsState::new(confirm_test_workflow())
                });
                let mut latch = PromptFillEnterLatch::Idle;
                let mut events = vec![edit.clone(), workflow_enter(true, false)];
                assert!(route_workflow_events(
                    &mut picker,
                    &mut args,
                    &mut latch,
                    &mut events
                ));
                assert_eq!(events, vec![edit.clone()]);
                assert_eq!(latch, PromptFillEnterLatch::Held);
                if let Some(state) = picker.as_mut() {
                    assert!(state.take_confirm_request());
                    assert!(!state.take_confirm_request());
                }
                if let Some(state) = args.as_mut() {
                    assert!(state.take_confirm_request());
                    assert_eq!(
                        state.render().unwrap(),
                        "printf A",
                        "routing must not render or edit values"
                    );
                    *state.row_mut(0).unwrap().1 = "B".into();
                    state.sync();
                    assert_eq!(state.render().unwrap(), "printf B");
                    assert!(!state.take_confirm_request());
                }
            }
        }
    }

    #[test]
    fn chat_controls_wait_for_a_focused_release_of_recall_enter() {
        let mut down = false;
        let mut latch = PromptFillEnterLatch::Idle;
        assert!(chat_controls_allow_enter_state(down, latch));
        let mut press = vec![workflow_enter(true, false)];
        track_prompt_fill_enter(&mut down, &mut latch, &mut press);
        assert!(!chat_controls_allow_enter_state(down, latch));
        claim_prompt_fill_enter(down, &mut latch);
        assert_eq!(latch, PromptFillEnterLatch::Held);
        let interrupt = egui::Event::Key {
            key: egui::Key::C,
            physical_key: Some(egui::Key::C),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        };
        let mut native_events = vec![interrupt.clone()];
        track_prompt_fill_enter(&mut down, &mut latch, &mut native_events);
        assert_eq!(
            native_events,
            vec![interrupt],
            "native Ctrl+C stays available"
        );
        let mut blur = vec![
            egui::Event::WindowFocused(false),
            workflow_enter(false, false),
        ];
        track_prompt_fill_enter(&mut down, &mut latch, &mut blur);
        assert_eq!(latch, PromptFillEnterLatch::AwaitingRelease);
        assert!(!chat_controls_allow_enter_state(down, latch));
        assert!(!chat_controls_allow_enter_state(false, latch));
        let mut refocus = vec![
            egui::Event::WindowFocused(true),
            workflow_enter(true, false),
        ];
        track_prompt_fill_enter(&mut down, &mut latch, &mut refocus);
        assert!(!chat_controls_allow_enter_state(down, latch));
        let mut release = vec![workflow_enter(false, false)];
        track_prompt_fill_enter(&mut down, &mut latch, &mut release);
        assert!(chat_controls_allow_enter_state(down, latch));
    }

    #[test]
    fn workflow_copy_is_exclusive_and_held_enter_never_submits() {
        let ctrl_enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        };
        for form in [false, true] {
            let mut picker = (!form).then(|| {
                crate::workflow_picker::WorkflowPickerState::new(vec![confirm_test_workflow()])
            });
            let mut args = form
                .then(|| crate::workflow_picker::WorkflowArgsState::new(confirm_test_workflow()));
            let mut held = PromptFillEnterLatch::Idle;
            let mut route = |mut events: Vec<egui::Event>| {
                assert!(route_workflow_events(
                    &mut picker,
                    &mut args,
                    &mut held,
                    &mut events
                ));
                if let Some(state) = args.as_mut() {
                    (state.take_confirm_request(), state.take_copy_request())
                } else {
                    let state = picker.as_mut().unwrap();
                    (state.take_confirm_request(), state.take_copy_request())
                }
            };
            assert_eq!(route(vec![ctrl_enter.clone()]), (false, true));
            assert_eq!(
                route(vec![
                    workflow_enter(true, true),
                    workflow_enter(true, false)
                ]),
                (false, false)
            );
            let release = workflow_enter(false, false);
            assert_eq!(
                route(vec![
                    release.clone(),
                    workflow_enter(true, false),
                    release.clone(),
                    ctrl_enter.clone()
                ]),
                (false, true)
            );
            let tab = egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            };
            assert_eq!(
                route(vec![release.clone(), tab.clone(), ctrl_enter.clone()]),
                (false, false)
            );
            assert_eq!(
                route(vec![release.clone(), ctrl_enter.clone(), tab]),
                (false, false)
            );
            let alt_enter = egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::ALT,
            };
            assert_eq!(route(vec![release.clone(), alt_enter]), (false, false));
            assert_eq!(
                route(vec![release.clone(), workflow_enter(true, false)]),
                (true, false)
            );
            assert_eq!(
                route(vec![
                    release,
                    ctrl_enter.clone(),
                    egui::Event::WindowFocused(false)
                ]),
                (false, false)
            );
        }
    }

    #[test]
    fn workflow_navigation_after_enter_requires_fresh_confirmation() {
        let mut other = confirm_test_workflow();
        other.name = "second".into();
        let mut picker = Some(crate::workflow_picker::WorkflowPickerState::new(vec![
            confirm_test_workflow(),
            other,
        ]));
        let arrow = egui::Event::Key {
            key: egui::Key::ArrowDown,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut held = PromptFillEnterLatch::Idle;
        let mut events = vec![workflow_enter(true, false), arrow.clone()];
        assert!(route_workflow_events(
            &mut picker,
            &mut None,
            &mut held,
            &mut events
        ));
        assert!(events.is_empty());
        assert_eq!(picker.as_ref().unwrap().selected(), 1);
        assert!(!picker.as_mut().unwrap().take_confirm_request());

        let mut events = vec![
            workflow_enter(false, false),
            arrow,
            workflow_enter(true, false),
        ];
        assert!(route_workflow_events(
            &mut picker,
            &mut None,
            &mut held,
            &mut events
        ));
        assert!(events.is_empty());
        assert_eq!(picker.as_ref().unwrap().selected(), 0);
        assert!(picker.as_mut().unwrap().take_confirm_request());

        let tab = egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut events = vec![
            workflow_enter(false, false),
            workflow_enter(true, false),
            tab.clone(),
        ];
        route_workflow_events(&mut picker, &mut None, &mut held, &mut events);
        assert_eq!(events, [tab]);
        assert!(!picker.as_mut().unwrap().take_confirm_request());
    }

    #[test]
    fn workflow_alt_navigation_needs_a_fresh_enter_and_leaves_arguments_alone() {
        let entries = (0..33)
            .map(|index| {
                let mut workflow = confirm_test_workflow();
                workflow.name = format!("choice {index}");
                workflow
            })
            .collect();
        let mut picker = Some(crate::workflow_picker::WorkflowPickerState::new(entries));
        let alt = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::ALT,
        };
        for (key, expected) in [
            (egui::Key::PageDown, 15),
            (egui::Key::End, 32),
            (egui::Key::PageUp, 15),
            (egui::Key::Home, 0),
        ] {
            let mut latch = PromptFillEnterLatch::Idle;
            let mut events = vec![alt(key), workflow_enter(true, false)];
            if expected == 15 {
                events.reverse();
            }
            assert!(route_workflow_events(
                &mut picker,
                &mut None,
                &mut latch,
                &mut events
            ));
            assert!(events.is_empty());
            assert_eq!(latch, PromptFillEnterLatch::Held);
            let state = picker.as_mut().unwrap();
            assert!(!state.take_confirm_request());
            assert_eq!(
                state.selected_workflow().unwrap().name,
                format!("choice {expected}")
            );
        }
        let mut args = Some(crate::workflow_picker::WorkflowArgsState::new(
            confirm_test_workflow(),
        ));
        let mut latch = PromptFillEnterLatch::Idle;
        let mut events = vec![alt(egui::Key::End), workflow_enter(true, false)];
        assert!(route_workflow_events(
            &mut None,
            &mut args,
            &mut latch,
            &mut events
        ));
        assert_eq!(events, [alt(egui::Key::End)]);
        assert!(args.unwrap().take_confirm_request());
    }

    #[test]
    fn workflow_argument_tab_only_cancels_an_earlier_enter() {
        for modifiers in [egui::Modifiers::NONE, egui::Modifiers::SHIFT] {
            let tab = egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            };
            for tab_first in [false, true] {
                let mut args = Some(crate::workflow_picker::WorkflowArgsState::new(
                    confirm_test_workflow(),
                ));
                let mut held = PromptFillEnterLatch::Idle;
                let mut events = vec![workflow_enter(true, false), tab.clone()];
                if tab_first {
                    events.reverse();
                }
                assert!(route_workflow_events(
                    &mut None,
                    &mut args,
                    &mut held,
                    &mut events
                ));
                assert_eq!(events.as_slice(), std::slice::from_ref(&tab));
                assert_eq!(held, PromptFillEnterLatch::Held);
                assert_eq!(args.as_mut().unwrap().take_confirm_request(), tab_first);
            }
        }
    }

    #[test]
    fn workflow_opener_repeat_cannot_submit_new_argument_dialog() {
        let mut picker = Some(crate::workflow_picker::WorkflowPickerState::new(vec![
            confirm_test_workflow(),
        ]));
        let mut args = None;
        let mut latch = PromptFillEnterLatch::Idle;
        route_workflow_events(
            &mut picker,
            &mut args,
            &mut latch,
            &mut vec![workflow_enter(true, false)],
        );
        assert!(picker.as_mut().unwrap().take_confirm_request());
        picker = None;
        args = Some(crate::workflow_picker::WorkflowArgsState::new(
            confirm_test_workflow(),
        ));
        for repeat in [true, false] {
            let mut events = vec![workflow_enter(true, repeat)];
            route_workflow_events(&mut picker, &mut args, &mut latch, &mut events);
            assert!(events.is_empty());
            assert!(!args.as_mut().unwrap().take_confirm_request());
        }
        route_workflow_events(
            &mut picker,
            &mut args,
            &mut latch,
            &mut vec![workflow_enter(false, false), workflow_enter(true, false)],
        );
        assert!(
            args.as_mut().unwrap().take_confirm_request(),
            "fresh intentional Enter still submits"
        );
    }

    #[test]
    fn workflow_escape_cancels_queued_confirmation_without_releasing_held_enter() {
        let mut picker = None;
        let mut args = Some(crate::workflow_picker::WorkflowArgsState::new(
            confirm_test_workflow(),
        ));
        let mut latch = PromptFillEnterLatch::Idle;
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        route_workflow_events(
            &mut picker,
            &mut args,
            &mut latch,
            &mut vec![workflow_enter(true, false), escape],
        );
        assert!(args.is_none());
        assert_eq!(latch, PromptFillEnterLatch::Held);
    }

    #[test]
    fn claimed_enter_repeat_cannot_click_a_newly_focused_egui_button() {
        let ctx = egui::Context::default();
        let raw = |events| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(300.0, 200.0),
            )),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw(vec![]), |ui| {
            ui.button("Unrelated action").request_focus();
        });
        output.textures_delta.clear();
        let mut down = true;
        let mut latch = PromptFillEnterLatch::Held;
        let event = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: true,
            modifiers: egui::Modifiers::NONE,
        };
        let mut clicked = false;
        let mut output = ctx.run_ui(raw(vec![event]), |ui| {
            let mut events = ctx.input(|input| input.events.clone());
            guard_prompt_fill_enter(&ctx, &mut down, &mut latch, &mut events);
            assert!(events.is_empty());
            clicked = ui.button("Unrelated action").clicked();
        });
        output.textures_delta.clear();
        assert!(
            !clicked,
            "an owned repeat must not become a synthetic button click"
        );
    }

    #[test]
    fn preheld_enter_transfers_from_consumed_opener_to_mouse_recall() {
        let key = |pressed, repeat| egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed,
            repeat,
            modifiers: egui::Modifiers::NONE,
        };
        let mut down = false;
        let mut latch = PromptFillEnterLatch::Idle;
        let mut events = vec![key(true, false)];
        track_prompt_fill_enter(&mut down, &mut latch, &mut events);
        assert!(down);
        assert_eq!(
            events.len(),
            1,
            "ordinary Enter is not claimed before recall"
        );
        events.clear(); // The palette consumes its opener before history renders.
        track_prompt_fill_enter(&mut down, &mut latch, &mut events);
        assert!(
            down,
            "the opening surface cannot hide a physically held Enter"
        );
        claim_prompt_fill_enter(down, &mut latch); // Mouse/assistive recall intent.
        assert_eq!(latch, PromptFillEnterLatch::Held);
        for repeat in [false, true] {
            let mut events = vec![key(true, repeat)];
            track_prompt_fill_enter(&mut down, &mut latch, &mut events);
            assert!(
                events.is_empty(),
                "pre-held Enter cannot submit a filled or refused draft"
            );
        }
        let mut events = vec![key(false, false)];
        track_prompt_fill_enter(&mut down, &mut latch, &mut events);
        assert!(!down);
        assert_eq!(latch, PromptFillEnterLatch::Idle);
        assert!(events.is_empty());
        let mut events = vec![key(true, false)];
        track_prompt_fill_enter(&mut down, &mut latch, &mut events);
        assert_eq!(
            events.len(),
            1,
            "new intentional Enter still reaches the prompt"
        );
    }

    #[test]
    fn passive_enter_state_survives_synthetic_blur_release_before_recall() {
        let key = |pressed| egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut down = true;
        let mut latch = PromptFillEnterLatch::Idle;
        let mut events = vec![key(false), egui::Event::WindowFocused(false)];
        track_prompt_fill_enter(&mut down, &mut latch, &mut events);
        assert!(down);
        claim_prompt_fill_enter(down, &mut latch);
        let mut events = vec![egui::Event::WindowFocused(true), key(true)];
        track_prompt_fill_enter(&mut down, &mut latch, &mut events);
        assert!(events.iter().all(|event| !matches!(
            event,
            egui::Event::Key {
                key: egui::Key::Enter,
                ..
            }
        )));
        let mut events = vec![key(false)];
        track_prompt_fill_enter(&mut down, &mut latch, &mut events);
        assert!(!down);
        assert_eq!(latch, PromptFillEnterLatch::Idle);
        claim_prompt_fill_enter(down, &mut latch);
        assert_eq!(
            latch,
            PromptFillEnterLatch::Idle,
            "a mouse recall with no held key adds no keyboard barrier"
        );
    }

    #[test]
    fn history_confirmation_owns_repeats_until_release_after_modal_closes() {
        let key = |pressed, repeat| egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed,
            repeat,
            modifiers: egui::Modifiers::NONE,
        };
        let mut held = PromptFillEnterLatch::default();
        assert_eq!(
            route_prompt_fill_enter_key(&mut held, &key(true, false), false),
            PromptFillEnterKeyRoute::Pass
        );
        assert_eq!(
            route_prompt_fill_enter_key(&mut held, &key(true, false), true),
            PromptFillEnterKeyRoute::Confirm
        );
        assert_eq!(held, PromptFillEnterLatch::Held);
        for owner in [true, false] {
            assert_eq!(
                route_prompt_fill_enter_key(&mut held, &key(true, true), owner),
                PromptFillEnterKeyRoute::Suppress
            );
        }
        assert_eq!(
            route_prompt_fill_enter_key(&mut held, &key(false, false), false),
            PromptFillEnterKeyRoute::Suppress
        );
        assert_eq!(held, PromptFillEnterLatch::Idle);
        assert_eq!(
            route_prompt_fill_enter_key(&mut held, &key(true, false), false),
            PromptFillEnterKeyRoute::Pass,
            "a new intentional prompt Enter remains available"
        );
        assert_eq!(
            route_prompt_fill_enter_key(&mut held, &key(true, true), true),
            PromptFillEnterKeyRoute::Suppress,
            "an already-held key cannot newly confirm a picker"
        );
        route_prompt_fill_enter_key(&mut held, &egui::Event::WindowFocused(false), true);
        assert_eq!(held, PromptFillEnterLatch::AwaitingRelease);
        route_prompt_fill_enter_key(&mut held, &egui::Event::WindowFocused(true), false);
        assert_eq!(
            route_prompt_fill_enter_key(&mut held, &key(true, true), false),
            PromptFillEnterKeyRoute::Suppress,
            "refocus must not leak a held confirming key"
        );
        assert_eq!(
            route_prompt_fill_enter_key(&mut held, &key(true, false), false),
            PromptFillEnterKeyRoute::Suppress,
            "a backend can mislabel a held refocus repeat as a fresh edge"
        );
        assert_eq!(
            route_prompt_fill_enter_key(&mut held, &key(false, false), false),
            PromptFillEnterKeyRoute::Suppress
        );
        assert_eq!(held, PromptFillEnterLatch::Idle);
        assert_eq!(
            route_prompt_fill_enter_key(&mut held, &key(true, false), false),
            PromptFillEnterKeyRoute::Pass,
            "an observed release permits the next intentional Enter"
        );
    }

    #[test]
    fn history_copy_owns_return_and_never_falls_back_to_fill() {
        use egui::{Event, Key, Modifiers};
        let press = |key, modifiers| Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        };
        let copy = press(Key::Enter, Modifiers::CTRL | Modifiers::COMMAND);
        for (mut events, expected) in [
            (vec![copy.clone()], true),
            (vec![copy.clone(), press(Key::Enter, Modifiers::NONE)], true),
            (
                vec![press(Key::Enter, Modifiers::CTRL | Modifiers::SHIFT)],
                false,
            ),
            (vec![press(Key::F2, Modifiers::NONE), copy.clone()], false),
            (
                vec![press(Key::PageDown, Modifiers::ALT), copy.clone()],
                false,
            ),
            (
                vec![copy.clone(), press(Key::ArrowDown, Modifiers::NONE)],
                false,
            ),
            (vec![copy.clone(), Event::WindowFocused(false)], false),
        ] {
            let mut picker = Some(crate::history_picker::HistoryPickerState::new(vec![
                jterm_core::command_history::CommandHistoryRecord {
                    command: "cargo test".into(),
                    cwd: None,
                    exit_code: 1,
                    end_time_ms: None,
                },
            ]));
            let mut latch = PromptFillEnterLatch::default();
            assert!(route_history_picker_events(
                &mut picker,
                &mut latch,
                &mut events
            ));
            assert_ne!(latch, PromptFillEnterLatch::Idle);
            let state = picker.as_mut().unwrap();
            assert!(!state.take_confirm_request());
            assert_eq!(state.take_copy_request(), expected);
            assert!(!state.take_copy_request());
        }
    }

    #[test]
    fn history_copy_retry_keeps_commit_between_old_release_and_new_press() {
        use egui::{Event, ImeEvent, Key, Modifiers};
        let ctx = egui::Context::default();
        let mut latch = PromptFillEnterLatch::Held;
        let mut down = true;
        let key = |pressed| Event::Key {
            key: Key::Enter,
            physical_key: Some(Key::Enter),
            pressed,
            repeat: false,
            modifiers: Modifiers::CTRL,
        };
        let commit = Event::Ime(ImeEvent::Commit("文字".into()));
        let mut picker = Some(crate::history_picker::HistoryPickerState::new(Vec::new()));
        let mut output = ctx.run_ui(
            egui::RawInput {
                events: vec![key(false), commit.clone(), key(true)],
                ..Default::default()
            },
            |_| {
                let mut frame = ctx.input(|i| i.events.clone());
                frame.retain(|event| !matches!(event, Event::Ime(_)));
                guard_prompt_fill_enter(&ctx, &mut down, &mut latch, &mut frame);
                assert!(route_history_picker_frame(
                    &ctx,
                    &mut picker,
                    &mut latch,
                    &mut frame,
                    true
                ));
                ctx.input(|i| assert_eq!(i.events.as_slice(), std::slice::from_ref(&commit)));
            },
        );
        output.textures_delta.clear();
        assert!(picker.unwrap().take_copy_request());
        assert_eq!(latch, PromptFillEnterLatch::Held);
    }

    fn finish_history_loading(state: &mut crate::history_picker::HistoryPickerState) {
        assert!(
            state.apply_library_snapshot(&jterm_core::workflows::RefreshSnapshot {
                value: std::sync::Arc::new(crate::history_picker::HistoryLibrary {
                    path: state.source_path().map(std::path::Path::to_owned),
                    ..Default::default()
                }),
                revision: 1,
                loading: false,
                error: None,
            })
        );
    }

    // Mirror the native path: the terminal stream drops IME events but the
    // editor keeps the original edits, even if they consume a shortcut.
    fn history_editor_frame(
        events: Vec<egui::Event>,
        focused: bool,
        draft: bool,
    ) -> crate::history_picker::HistoryPickerState {
        use egui::{Event, Key};
        let ctx = egui::Context::default();
        let mut state = crate::history_picker::HistoryPickerState::new(Vec::new())
            .with_current_directory(Some("/work".into()));
        state.begin_loading("/history.jsonl".into(), 0);
        finish_history_loading(&mut state);
        let id = history_picker_window_id(state.opening_id()).with("query");
        let mut picker = Some(state);
        let mut query = String::new();
        let mut render = |events| {
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| {
                let (field, _) = crate::edit_guard::field(ui, |ui| {
                    ui.add(egui::TextEdit::singleline(&mut query).id(id))
                });
                field.request_focus();
            });
            output.textures_delta.clear();
        };
        render(Vec::new());
        if draft {
            render(vec![Event::Ime(egui::ImeEvent::Preedit {
                text: "文".into(),
                active_range_chars: None,
            })]);
            assert!(crate::edit_guard::has_preedit(&ctx, id));
        }
        let raw = egui::RawInput {
            events,
            focused,
            ..Default::default()
        };
        let mut held = PromptFillEnterLatch::Idle;
        let mut output = ctx.run_ui(raw, |_| {
            let (ime, mut frame): (Vec<_>, Vec<_>) = ctx.input(|input| {
                input
                    .events
                    .iter()
                    .cloned()
                    .partition(|e| matches!(e, Event::Ime(_)))
            });
            assert!(route_history_picker_frame(
                &ctx,
                &mut picker,
                &mut held,
                &mut frame,
                true
            ));
            assert!(!frame.iter().any(|e| matches!(e, Event::Key { .. })));
            ctx.input(|input| {
                assert!(input
                    .events
                    .iter()
                    .filter(|e| matches!(e, Event::Ime(_)))
                    .eq(&ime));
                assert!(!input.key_pressed(Key::Enter));
                assert!(!input.events.iter().any(history_toolbar_shortcut));
            });
        });
        output.textures_delta.clear();
        picker.unwrap()
    }

    #[test]
    #[allow(deprecated)]
    fn history_late_ime_edit_consumes_only_the_candidate_enter() {
        use egui::{Event, ImeEvent, Key, Modifiers};
        let enter = || key_press(Key::Enter, Modifiers::NONE);
        let copy = || key_press(Key::Enter, Modifiers::CTRL);
        let release = || key_release(Key::Enter, Modifiers::NONE);
        let commit = || Event::Ime(ImeEvent::Commit("测试".into()));
        let delete = Event::Ime(ImeEvent::DeleteSurrounding {
            before_chars: 1,
            after_chars: 0,
        });
        let draft = Event::Ime(ImeEvent::Preedit {
            text: "测".into(),
            active_range_chars: None,
        });
        for (events, fill, copied) in [
            (vec![enter(), commit(), release()], false, false),
            (vec![copy(), commit()], false, false),
            (vec![enter(), draft], false, false),
            (vec![copy(), delete], false, false),
            (vec![commit(), enter()], true, false),
            (vec![enter(), Event::Ime(ImeEvent::Disabled)], true, false),
            (vec![copy(), commit(), release(), enter()], true, false),
            (vec![enter(), commit(), release(), copy()], false, true),
        ] {
            let mut state = history_editor_frame(events, true, false);
            assert_eq!(state.take_confirm_request(), fill);
            assert_eq!(state.take_copy_request(), copied);
        }
    }

    #[test]
    fn history_routing_keeps_editor_ime_and_suppresses_copy_on_focused_controls() {
        use egui::{Event, Key, Modifiers};
        let ctx = egui::Context::default();
        let mut picker = Some(crate::history_picker::HistoryPickerState::new(Vec::new()));
        let mut latch = PromptFillEnterLatch::default();
        let enter = Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::CTRL,
        };
        let commit = Event::Ime(egui::ImeEvent::Commit("测试".into()));
        let mut checked = false;
        for events in [vec![], vec![commit.clone(), enter]] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let mut routed = ctx.input(|input| input.events.clone());
                    let has_commit = routed.contains(&commit);
                    routed.retain(|event| !matches!(event, Event::Ime(_)));
                    assert!(route_history_picker_frame(
                        &ctx,
                        &mut picker,
                        &mut latch,
                        &mut routed,
                        true
                    ));
                    if has_commit {
                        ctx.input(|input| {
                            assert!(input.events.contains(&commit));
                            assert!(!input.key_pressed(Key::Enter));
                        });
                    }
                    ui.checkbox(&mut checked, "Failed").request_focus();
                },
            );
            output.textures_delta.clear();
        }
        assert!(!checked);
        assert!(picker.unwrap().take_copy_request());
    }

    #[test]
    fn history_page_keys_and_failure_filter_cannot_retarget_pending_enter() {
        let mut picker = Some(crate::history_picker::HistoryPickerState::new(
            (0..46)
                .map(|i| jterm_core::command_history::CommandHistoryRecord {
                    command: format!("cmd-{i}"),
                    cwd: None,
                    exit_code: i % 2,
                    end_time_ms: None,
                })
                .collect(),
        ));
        let press = |key, repeat| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers: if matches!(key, egui::Key::F2 | egui::Key::F3) {
                egui::Modifiers::NONE
            } else {
                egui::Modifiers::ALT
            },
        };
        let mut held = PromptFillEnterLatch::Idle;
        for (key, command) in [
            (egui::Key::PageDown, "cmd-15"),
            (egui::Key::F2, "cmd-1"),
            (egui::Key::PageDown, "cmd-31"),
            (egui::Key::PageUp, "cmd-1"),
            (egui::Key::End, "cmd-45"),
            (egui::Key::Home, "cmd-1"),
            (egui::Key::End, "cmd-45"),
            (egui::Key::F3, "cmd-1"),
        ] {
            picker.as_mut().unwrap().request_confirm();
            let mut events = vec![press(key, false)];
            if matches!(key, egui::Key::F2 | egui::Key::F3) {
                events.push(press(key, true));
            }
            assert!(route_history_picker_events(
                &mut picker,
                &mut held,
                &mut events
            ));
            assert!(events.is_empty());
            let state = picker.as_mut().unwrap();
            assert_eq!(state.selected_command().as_deref(), Some(command));
            assert_eq!(state.unique_only(), key == egui::Key::F3);
            assert!(!state.take_confirm_request());
        }
    }

    #[test]
    fn history_folder_shortcut_owns_repeats_and_prevents_same_batch_fills() {
        let key = |key, repeat| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers: egui::Modifiers::NONE,
        };
        for directory in [None, Some("/work")] {
            let records = ["/other", "/work"]
                .into_iter()
                .map(|cwd| jterm_core::command_history::CommandHistoryRecord {
                    command: format!("ls {cwd}"),
                    cwd: Some(cwd.into()),
                    exit_code: 0,
                    end_time_ms: None,
                })
                .collect();
            let mut picker = Some(
                crate::history_picker::HistoryPickerState::new(records)
                    .with_current_directory(directory.map(str::to_owned)),
            );
            let mut latch = PromptFillEnterLatch::Idle;
            let mut events = vec![
                key(egui::Key::F4, false),
                key(egui::Key::F4, true),
                key(egui::Key::Enter, false),
            ];
            assert!(route_history_picker_events(
                &mut picker,
                &mut latch,
                &mut events
            ));
            assert!(events.is_empty());
            assert_eq!(latch, PromptFillEnterLatch::Held);
            let state = picker.as_mut().unwrap();
            assert_eq!(state.directory_only(), directory.is_some());
            let expected = if directory.is_some() {
                "ls /work"
            } else {
                "ls /other"
            };
            assert_eq!(state.selected_command().as_deref(), Some(expected));
            assert!(!state.take_confirm_request());
        }
    }

    #[test]
    fn history_f5_refreshes_once_only_after_loading_and_suppresses_same_batch_enter() {
        use crate::history_picker::HistoryPickerState;
        use egui::{Key, Modifiers};

        let mut picker = Some(HistoryPickerState::new(Vec::new()));
        let mut held = PromptFillEnterLatch::Idle;
        let refresh = key_press(Key::F5, Modifiers::NONE);
        let mut route = |picker: &mut Option<HistoryPickerState>, mut events| {
            assert!(route_history_picker_events(picker, &mut held, &mut events));
            assert!(events.is_empty());
        };
        route(&mut picker, vec![refresh.clone()]);
        let state = picker.as_mut().unwrap();
        assert!(!state.take_refresh_request());
        state.begin_loading("/history.jsonl".into(), 0);
        state.set_query("git");
        route(&mut picker, vec![refresh.clone()]);
        let state = picker.as_mut().unwrap();
        assert!(!state.take_refresh_request());
        finish_history_loading(state);
        route(
            &mut picker,
            vec![refresh, key_press(Key::Enter, Modifiers::NONE)],
        );
        let state = picker.as_mut().unwrap();
        assert!(state.take_refresh_request());
        assert!(!state.take_refresh_request());
        assert!(!state.take_confirm_request());
        assert_eq!(state.query(), "git");
        route(&mut picker, vec![key_repeat(Key::F5, Modifiers::NONE)]);
        assert!(!picker.unwrap().take_refresh_request());
        assert_eq!(held, PromptFillEnterLatch::Held);
    }

    #[test]
    fn history_f6_sorts_once_per_press_without_recalling_the_new_first_row() {
        use egui::{Key, Modifiers};

        let records = ["pwd", "git status", "git status"]
            .map(
                |command| jterm_core::command_history::CommandHistoryRecord {
                    command: command.into(),
                    cwd: None,
                    exit_code: 0,
                    end_time_ms: None,
                },
            )
            .into();
        let mut picker = Some(crate::history_picker::HistoryPickerState::new(records));
        for (modifiers, frequent, first) in [
            (Modifiers::NONE, true, "git status"),
            (Modifiers::CTRL, false, "pwd"),
        ] {
            let mut events = vec![
                key_press(Key::F6, Modifiers::NONE),
                key_repeat(Key::F6, Modifiers::NONE),
                key_press(Key::Enter, modifiers),
            ];
            let mut held = PromptFillEnterLatch::Idle;
            assert!(route_history_picker_events(
                &mut picker,
                &mut held,
                &mut events
            ));
            assert!(events.is_empty());
            assert_eq!(held, PromptFillEnterLatch::Held);
            let state = picker.as_mut().unwrap();
            assert!(state.unique_only());
            assert_eq!(state.frequent(), frequent);
            assert_eq!(state.match_count(), 2);
            assert_eq!(state.selected_command().as_deref(), Some(first));
            assert!(!state.take_confirm_request());
            assert!(!state.take_copy_request());
        }
    }

    #[test]
    fn history_f7_filters_once_and_never_confirms_a_new_selection() {
        use egui::{Key, Modifiers};
        for frequent in [false, true] {
            let records = [("pwd", 0), ("test", 1), ("test", 0)]
                .map(
                    |(command, exit_code)| jterm_core::command_history::CommandHistoryRecord {
                        command: command.into(),
                        cwd: Some("/work".into()),
                        exit_code,
                        end_time_ms: None,
                    },
                )
                .into();
            let mut picker = Some(crate::history_picker::HistoryPickerState::new(records));
            if frequent {
                picker.as_mut().unwrap().toggle_frequent();
            }
            let toggle = || key_press(Key::F7, Modifiers::NONE);
            let repeat = key_repeat(Key::F7, Modifiers::NONE);
            let copy = key_press(Key::Enter, Modifiers::CTRL);
            let fill = key_press(Key::Enter, Modifiers::NONE);
            for (mut events, mixed) in [
                (vec![copy, toggle(), repeat], true),
                (vec![toggle(), fill], false),
            ] {
                let mut held = PromptFillEnterLatch::Idle;
                assert!(route_history_picker_events(
                    &mut picker,
                    &mut held,
                    &mut events
                ));
                assert!(events.is_empty());
                assert_eq!(held, PromptFillEnterLatch::Held);
                let state = picker.as_mut().unwrap();
                assert_eq!(state.mixed_only(), mixed);
                assert!(state.unique_only());
                assert_eq!(state.frequent(), frequent);
                assert_eq!(state.match_count(), if mixed { 1 } else { 2 });
                assert!(!state.take_confirm_request());
                assert!(!state.take_copy_request());
            }
        }
    }

    #[test]
    #[allow(deprecated)]
    fn history_toolbar_respects_composition_focus_and_modified_bindings() {
        use egui::{Event, ImeEvent, Key, Modifiers};
        for key in [Key::F2, Key::F3, Key::F4, Key::F5, Key::F6, Key::F7] {
            let press = || key_press(key, Modifiers::NONE);
            let blur = Event::WindowFocused(false);
            let commit = || Event::Ime(ImeEvent::Commit("文".into()));
            let enabled = Event::Ime(ImeEvent::Enabled);
            let refresh = key == Key::F5;
            for (events, focused, draft, expected) in [
                (vec![press(), blur], true, false, false),
                (vec![press()], false, false, false),
                (vec![press()], true, true, refresh),
                (vec![press(), commit()], true, false, refresh),
                (vec![commit(), press()], true, false, refresh),
                (vec![enabled, press()], true, false, true),
            ] {
                let mut state = history_editor_frame(events, focused, draft);
                let applied = match key {
                    Key::F2 => state.failed_only(),
                    Key::F3 => state.unique_only(),
                    Key::F4 => state.directory_only(),
                    Key::F5 => state.take_refresh_request(),
                    Key::F6 => state.frequent(),
                    Key::F7 => state.mixed_only(),
                    _ => unreachable!(),
                };
                assert_eq!(applied, expected, "{key:?} focused={focused} draft={draft}");
            }
        }
        let chord = || key_press(Key::F7, Modifiers::CTRL);
        let mut events = vec![chord()];
        let mut picker = Some(crate::history_picker::HistoryPickerState::new(Vec::new()));
        let mut held = PromptFillEnterLatch::Idle;
        assert!(route_history_picker_events(
            &mut picker,
            &mut held,
            &mut events
        ));
        assert_eq!(events, [chord()]);
        assert!(!picker.unwrap().mixed_only());
    }

    #[test]
    fn history_filter_batch_does_not_activate_a_focused_checkbox_twice() {
        let ctx = egui::Context::default();
        let mut picker = Some(
            crate::history_picker::HistoryPickerState::new(Vec::new())
                .with_current_directory(Some("/work".into())),
        );
        let mut latch = PromptFillEnterLatch::Idle;
        let press = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut frame = |events: Vec<egui::Event>| {
            let mut changed = false;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let mut batch = ctx.input(|input| input.events.clone());
                    assert!(route_history_picker_frame(
                        &ctx,
                        &mut picker,
                        &mut latch,
                        &mut batch,
                        true
                    ));
                    let mut checked = picker.as_ref().unwrap().directory_only();
                    let response = ui.checkbox(&mut checked, "Folder");
                    response.request_focus();
                    changed |= response.changed();
                },
            );
            output.textures_delta.clear();
            changed
        };
        assert!(!frame(vec![]));
        assert!(!frame(vec![press(egui::Key::F4), press(egui::Key::Enter)]));
        assert!(picker.unwrap().directory_only());
    }

    #[test]
    fn history_arrows_after_enter_cannot_retarget_the_pending_fill() {
        let mut picker = Some(crate::history_picker::HistoryPickerState::new(
            ["first", "second"]
                .into_iter()
                .map(
                    |command| jterm_core::command_history::CommandHistoryRecord {
                        command: command.into(),
                        cwd: None,
                        exit_code: 0,
                        end_time_ms: None,
                    },
                )
                .collect(),
        ));
        let press = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        for (before, after, expected, confirmed) in [
            (egui::Key::Enter, egui::Key::ArrowDown, "second", false),
            (egui::Key::ArrowUp, egui::Key::Enter, "first", true),
            (egui::Key::Tab, egui::Key::Enter, "first", false),
            (egui::Key::Enter, egui::Key::Tab, "first", false),
        ] {
            let mut events = vec![press(before), press(after)];
            let mut latch = PromptFillEnterLatch::Idle;
            assert!(route_history_picker_events(
                &mut picker,
                &mut latch,
                &mut events
            ));
            assert_eq!(latch, PromptFillEnterLatch::Held);
            if [before, after].contains(&egui::Key::Tab) {
                assert_eq!(events, [press(egui::Key::Tab)]);
            } else {
                assert!(events.is_empty());
            }
            let state = picker.as_mut().unwrap();
            assert_eq!(state.selected_command().as_deref(), Some(expected));
            assert_eq!(state.take_confirm_request(), confirmed);
        }
    }

    #[test]
    fn closed_history_picker_preserves_terminal_navigation_and_held_enter() {
        let press = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let navigation = vec![
            press(egui::Key::F2, egui::Modifiers::NONE),
            press(egui::Key::F3, egui::Modifiers::NONE),
            press(egui::Key::F4, egui::Modifiers::NONE),
            press(egui::Key::F5, egui::Modifiers::NONE),
            press(egui::Key::F6, egui::Modifiers::NONE),
            press(egui::Key::F7, egui::Modifiers::NONE),
            press(egui::Key::PageUp, egui::Modifiers::ALT),
            press(egui::Key::PageDown, egui::Modifiers::ALT),
            press(egui::Key::Home, egui::Modifiers::ALT),
            press(egui::Key::End, egui::Modifiers::ALT),
            press(egui::Key::N, egui::Modifiers::CTRL),
            press(egui::Key::P, egui::Modifiers::CTRL),
            press(egui::Key::PageUp, egui::Modifiers::NONE),
            press(egui::Key::PageDown, egui::Modifiers::NONE),
            press(egui::Key::Home, egui::Modifiers::CTRL),
            press(egui::Key::End, egui::Modifiers::CTRL),
        ];
        for mut latch in [PromptFillEnterLatch::Idle, PromptFillEnterLatch::Held] {
            let mut events = navigation.clone();
            events.push(press(egui::Key::Enter, egui::Modifiers::NONE));
            let mut expected = navigation.clone();
            if latch == PromptFillEnterLatch::Idle {
                expected.push(press(egui::Key::Enter, egui::Modifiers::NONE));
            }
            assert!(!route_history_picker_events(
                &mut None,
                &mut latch,
                &mut events
            ));
            assert_eq!(events, expected);
        }
        let mut picker = Some(crate::history_picker::HistoryPickerState::new(Vec::new()));
        let mut navigation_owned_by_picker = navigation;
        assert!(route_history_picker_events(
            &mut picker,
            &mut PromptFillEnterLatch::Idle,
            &mut navigation_owned_by_picker,
        ));
        assert!(navigation_owned_by_picker.is_empty());
    }

    #[test]
    fn history_confirm_ignores_synthetic_release_in_blur_frame() {
        let key = |pressed, repeat| egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed,
            repeat,
            modifiers: egui::Modifiers::NONE,
        };
        let mut picker = None;
        let mut held = PromptFillEnterLatch::Held;
        let mut events = vec![key(false, false), egui::Event::WindowFocused(false)];
        assert!(!route_history_picker_events(
            &mut picker,
            &mut held,
            &mut events
        ));
        assert_eq!(held, PromptFillEnterLatch::AwaitingRelease);
        let mut events = vec![
            egui::Event::WindowFocused(true),
            key(true, false),
            key(true, true),
        ];
        assert!(!route_history_picker_events(
            &mut picker,
            &mut held,
            &mut events
        ));
        assert!(events.iter().all(|event| !matches!(
            event,
            egui::Event::Key {
                key: egui::Key::Enter,
                ..
            }
        )));
        let mut events = vec![key(false, false), key(true, false)];
        route_history_picker_events(&mut picker, &mut held, &mut events);
        assert_eq!(held, PromptFillEnterLatch::Idle);
        assert!(matches!(
            events.as_slice(),
            [egui::Event::Key {
                pressed: true,
                repeat: false,
                ..
            }]
        ));
    }

    #[test]
    fn history_confirm_and_release_in_one_batch_do_not_leave_a_stuck_latch() {
        let mut picker = Some(crate::history_picker::HistoryPickerState::new(Vec::new()));
        let mut held = PromptFillEnterLatch::default();
        let key = |key, pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut events = vec![
            egui::Event::Text("query".into()),
            key(egui::Key::Enter, true),
            key(egui::Key::Enter, false),
        ];
        assert!(route_history_picker_events(
            &mut picker,
            &mut held,
            &mut events
        ));
        assert_eq!(held, PromptFillEnterLatch::Idle);
        assert!(picker.as_mut().unwrap().take_confirm_request());
        assert!(matches!(events.as_slice(), [egui::Event::Text(_)]));
        let mut events = vec![
            key(egui::Key::Enter, true),
            key(egui::Key::Escape, true),
            key(egui::Key::Enter, false),
        ];
        assert!(route_history_picker_events(
            &mut picker,
            &mut held,
            &mut events
        ));
        assert!(
            picker.is_none(),
            "Escape cancels queued confirmation in the same batch"
        );
        assert_eq!(held, PromptFillEnterLatch::Idle);
        let mut events = vec![key(egui::Key::Enter, true)];
        assert!(!route_history_picker_events(
            &mut picker,
            &mut held,
            &mut events
        ));
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn block_chrome_claims_terminal_keys_clipboard_and_ime_but_leaves_pointer_input() {
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        for event in [
            key(egui::Key::Enter),
            key(egui::Key::Space),
            key(egui::Key::Tab),
            key(egui::Key::ArrowUp),
            egui::Event::Text(" ".to_owned()),
            egui::Event::Paste("dangerous command\n".to_owned()),
            egui::Event::Copy,
            egui::Event::Cut,
            egui::Event::Ime(egui::ImeEvent::Commit("入力".to_owned())),
        ] {
            assert!(block_chrome_claims_event(&event));
        }
        for event in [
            egui::Event::PointerMoved(egui::pos2(10.0, 10.0)),
            egui::Event::PointerButton {
                pos: egui::pos2(10.0, 10.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::MouseWheel {
                phase: egui::TouchPhase::Move,
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, 1.0),
                modifiers: egui::Modifiers::NONE,
            },
        ] {
            assert!(!block_chrome_claims_event(&event));
        }
    }

    #[test]
    fn block_chrome_escape_claims_its_entire_keyboard_batch() {
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut events = vec![
            key(egui::Key::Escape),
            key(egui::Key::Enter),
            egui::Event::Text("later text".to_owned()),
            egui::Event::PointerGone,
        ];
        assert!(block_chrome_escape_requested(&events));
        events.retain(|event| !block_chrome_claims_event(event));
        assert_eq!(events, vec![egui::Event::PointerGone]);
        assert!(!block_chrome_escape_requested(&events));
        let modified_escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        };
        assert!(!block_chrome_escape_requested(&[modified_escape]));
    }

    #[test]
    fn block_search_refresh_owns_only_plain_non_repeated_f5() {
        assert!(is_plain_picker_refresh_key(
            egui::Key::F5,
            egui::Modifiers::NONE,
            false
        ));
        assert!(!is_plain_picker_refresh_key(
            egui::Key::F5,
            egui::Modifiers::NONE,
            true
        ));
        for mask in 1_u8..32 {
            let modifiers = egui::Modifiers {
                alt: mask & 1 != 0,
                ctrl: mask & 2 != 0,
                shift: mask & 4 != 0,
                mac_cmd: mask & 8 != 0,
                command: mask & 16 != 0,
            };
            assert!(!is_plain_picker_refresh_key(
                egui::Key::F5,
                modifiers,
                false
            ));
        }
        assert!(!is_plain_picker_refresh_key(
            egui::Key::F4,
            egui::Modifiers::NONE,
            false
        ));
    }

    #[test]
    fn block_search_bookmark_chord_is_exact_ctrl_shift_b() {
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            // Linux/Windows mirror Ctrl in the logical command bit; that is
            // not an additional physical modifier.
            command: true,
            ..Default::default()
        };
        assert!(is_exact_block_search_bookmark_chord(
            egui::Key::B,
            ctrl_shift
        ));
        assert!(!is_exact_block_search_bookmark_chord(
            egui::Key::G,
            ctrl_shift
        ));
        for extra in [
            egui::Modifiers {
                alt: true,
                ..ctrl_shift
            },
            egui::Modifiers {
                mac_cmd: true,
                ..ctrl_shift
            },
            egui::Modifiers {
                ctrl: false,
                ..ctrl_shift
            },
            egui::Modifiers {
                shift: false,
                ..ctrl_shift
            },
        ] {
            assert!(!is_exact_block_search_bookmark_chord(egui::Key::B, extra));
        }
    }

    #[test]
    fn configured_block_search_binding_wins_ctrl_shift_b_collision() {
        let modifiers = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        let mut bindings = keybindings::KeyBindings::new();
        bindings
            .bindings
            .insert("ctrl+shift+b".to_string(), "block:search".to_string());
        let press = key_press(egui::Key::B, modifiers);
        let primary = block_search_key_route(egui::Key::B, modifiers, false, false, &bindings);
        assert_eq!(primary, BlockSearchKeyRoute::CloseToggle);
        let mut state = crate::block_search::BlockSearchState::default();
        assert_eq!(
            route_block_search_bookmark_after_primary(&mut state, &press, primary),
            None,
            "the configured close action must not also arm or toggle Bookmarked"
        );
        assert_eq!(
            route_block_search_bookmark_after_primary(
                &mut state,
                &press,
                BlockSearchKeyRoute::Other,
            ),
            Some(crate::block_search::BlockSearchBookmarkKeyRoute::Toggle),
            "the rejected lower-priority route did not mutate the B latch"
        );

        state.reset_bookmark_key_latch();
        let repeat = key_repeat(egui::Key::B, modifiers);
        let repeat_primary =
            block_search_key_route(egui::Key::B, modifiers, true, false, &bindings);
        assert_eq!(repeat_primary, BlockSearchKeyRoute::SuppressToggleRepeat);
        assert_eq!(
            route_block_search_bookmark_after_primary(&mut state, &repeat, repeat_primary,),
            None
        );
    }

    #[test]
    fn transformed_next_after_last_mark_returns_to_live_bottom() {
        assert!(transformed_next_command_returns_to_bottom(true, false, 7));
        assert!(!transformed_next_command_returns_to_bottom(true, false, 0));
        assert!(!transformed_next_command_returns_to_bottom(true, true, 7));
        assert!(!transformed_next_command_returns_to_bottom(false, false, 7));
    }

    #[derive(Debug)]
    struct ContextualShortcutTestRoute {
        dispatched: Vec<keybindings::Command>,
        queued_ime: Vec<String>,
        terminal_input_seen: bool,
        selection_postdates_input: bool,
    }

    // Use the production event ordering and atomic dispatch/barrier decision.
    // Full handle_keybindings wiring is also checked by the source-bound harness.
    fn contextual_shortcut_test_route(
        events: &[egui::Event],
        has_target: bool,
        terminal_input_blocked: bool,
    ) -> ContextualShortcutTestRoute {
        let mut bindings = keybindings::KeyBindings::new();
        for (key, command) in [
            ("alt+c", "block:toggle_collapse"),
            ("f6", "block:toggle_collapse"),
            ("f7", "block:collapse_selected"),
            ("f8", "block:expand_selected"),
            ("alt+b", "block:toggle_bookmark"),
            ("alt+i", "block:reinput_selected_commands"),
            ("ctrl+shift+p", "command_palette:toggle"),
            ("ctrl+shift+c", "edit:copy"),
            ("ctrl+shift+v", "edit:paste"),
        ] {
            bindings.bindings.insert(key.into(), command.into());
        }
        let batch = ordered_key_presses(events, &bindings);
        let mut route = ContextualShortcutTestRoute {
            dispatched: Vec::new(),
            queued_ime: Vec::new(),
            terminal_input_seen: false,
            selection_postdates_input: true,
        };
        let dispatch = dispatch_ordered_key_presses(&batch.presses, |press, _| {
            if !terminal_input_blocked {
                for commit in &press.ime_commits_before {
                    if ime_commit_can_queue_now(route.terminal_input_seen, commit) {
                        route.queued_ime.push(commit.text.clone());
                        route.selection_postdates_input = false;
                    }
                }
                if press.terminal_input_before {
                    route.terminal_input_seen = true;
                    route.selection_postdates_input = false;
                }
            }
            let Some(command) = &press.command else {
                return OrderedPressOutcome::Ignored;
            };
            if !command_may_dispatch_after_input(command, route.terminal_input_seen)
                || !contextual_block_shortcut_may_dispatch(
                    command,
                    has_target,
                    press.key,
                    terminal_input_blocked,
                    &mut route.terminal_input_seen,
                    &mut route.selection_postdates_input,
                )
            {
                return OrderedPressOutcome::Ignored;
            }
            route.dispatched.push(command.clone());
            if *command == keybindings::Command::CommandPaletteToggle {
                OrderedPressOutcome::ClaimRest
            } else {
                OrderedPressOutcome::Consumed
            }
        });
        if !terminal_input_blocked && !dispatch.claimed_rest {
            for commit in &batch.trailing_ime_commits {
                if ime_commit_can_queue_now(route.terminal_input_seen, commit) {
                    route.queued_ime.push(commit.text.clone());
                    route.selection_postdates_input = false;
                }
            }
        }
        route
    }

    fn collapse_test_chord() -> Vec<egui::Event> {
        vec![
            key_press(egui::Key::C, egui::Modifiers::ALT),
            egui::Event::Text("ç".into()),
        ]
    }

    fn collapse_test_palette_chord() -> egui::Event {
        key_press(egui::Key::P, egui::Modifiers::CTRL | egui::Modifiers::SHIFT)
    }

    #[test]
    fn selected_block_collapse_invalid_batch_defers_later_modal_and_selection() {
        for mut events in [
            collapse_test_chord(),
            vec![key_press(egui::Key::F6, egui::Modifiers::NONE)],
        ] {
            events.push(collapse_test_palette_chord());
            let route = contextual_shortcut_test_route(&events, false, false);
            assert!(route.dispatched.is_empty());
            assert!(route.terminal_input_seen);
            assert!(!route.selection_postdates_input);
        }
    }

    #[test]
    fn selected_block_collapse_invalid_batch_keeps_later_ime_deferred() {
        for later_modal in [false, true] {
            let mut events = collapse_test_chord();
            events.push(egui::Event::Ime(egui::ImeEvent::Commit("中".into())));
            if later_modal {
                events.push(collapse_test_palette_chord());
            }
            let route = contextual_shortcut_test_route(&events, false, false);
            assert!(route.dispatched.is_empty());
            assert!(route.queued_ime.is_empty());
            assert!(route.terminal_input_seen);
            assert!(!route.selection_postdates_input);
        }
    }

    #[test]
    fn bulk_output_shortcuts_keep_unavailable_keys_and_later_ime_in_terminal_order() {
        for (key, command) in [
            (egui::Key::F7, keybindings::Command::BlockCollapseSelected),
            (egui::Key::F8, keybindings::Command::BlockExpandSelected),
        ] {
            let events = vec![
                key_press(key, egui::Modifiers::NONE),
                egui::Event::Ime(egui::ImeEvent::Commit("编译".into())),
                collapse_test_palette_chord(),
            ];
            let unavailable = contextual_shortcut_test_route(&events, false, false);
            assert!(unavailable.dispatched.is_empty());
            assert!(unavailable.queued_ime.is_empty());
            assert!(unavailable.terminal_input_seen);
            let available = contextual_shortcut_test_route(&events, true, false);
            assert_eq!(
                available.dispatched,
                vec![command, keybindings::Command::CommandPaletteToggle]
            );
            assert_eq!(available.queued_ime, vec!["编译"]);
            assert!(!available.terminal_input_seen);
        }
    }

    #[test]
    fn selected_block_collapse_valid_batch_allows_later_ime_or_modal() {
        let mut events = collapse_test_chord();
        events.push(egui::Event::Ime(egui::ImeEvent::Commit("中".into())));
        let route = contextual_shortcut_test_route(&events, true, false);
        assert_eq!(
            route.dispatched,
            vec![keybindings::Command::BlockToggleCollapse]
        );
        assert_eq!(route.queued_ime, vec!["中"]);
        assert!(!route.terminal_input_seen);
        let mut events = collapse_test_chord();
        events.push(collapse_test_palette_chord());
        let route = contextual_shortcut_test_route(&events, true, false);
        assert_eq!(
            route.dispatched,
            vec![
                keybindings::Command::BlockToggleCollapse,
                keybindings::Command::CommandPaletteToggle
            ]
        );
        assert!(!route.terminal_input_seen);
        assert!(route.selection_postdates_input);
    }

    #[test]
    fn selected_block_collapse_blocked_or_modifier_decision_leaves_barrier_unchanged() {
        for key in [
            egui::Key::C,
            egui::Key::F6,
            egui::Key::ShiftLeft,
            egui::Key::ShiftRight,
            egui::Key::ControlLeft,
            egui::Key::ControlRight,
            egui::Key::AltLeft,
            egui::Key::AltRight,
            egui::Key::SuperLeft,
            egui::Key::SuperRight,
        ] {
            for blocked in [false, true] {
                for old_seen in [false, true] {
                    let mut seen = old_seen;
                    let mut selection_postdates = true;
                    assert!(!contextual_block_shortcut_may_dispatch(
                        &keybindings::Command::BlockToggleCollapse,
                        false,
                        key,
                        blocked,
                        &mut seen,
                        &mut selection_postdates,
                    ));
                    let should_defer = !blocked && !crate::ui::is_modifier_only_key(key);
                    assert_eq!(seen, old_seen || should_defer);
                    assert_eq!(selection_postdates, !should_defer);
                }
            }
        }
        let mut events = collapse_test_chord();
        events.push(collapse_test_palette_chord());
        let route = contextual_shortcut_test_route(&events, false, true);
        assert_eq!(
            route.dispatched,
            vec![keybindings::Command::CommandPaletteToggle]
        );
        assert!(!route.terminal_input_seen);
        assert!(route.selection_postdates_input);
    }

    #[test]
    fn selected_block_collapse_batch_preserves_earlier_ime_and_defers_later_ime() {
        let mut events = collapse_test_chord();
        events.insert(0, egui::Event::Ime(egui::ImeEvent::Commit("先".into())));
        events.push(egui::Event::Ime(egui::ImeEvent::Commit("后".into())));
        let route = contextual_shortcut_test_route(&events, false, false);
        assert_eq!(route.queued_ime, vec!["先"]);
        assert!(route.dispatched.is_empty());
        assert!(route.terminal_input_seen);
    }

    #[test]
    fn selected_block_collapse_shared_contextual_decision_preserves_other_commands() {
        for key in [egui::Key::B, egui::Key::I] {
            let events = vec![
                key_press(key, egui::Modifiers::ALT),
                collapse_test_palette_chord(),
            ];
            let unavailable = contextual_shortcut_test_route(&events, false, false);
            assert!(unavailable.dispatched.is_empty());
            assert!(unavailable.terminal_input_seen);
            let available = contextual_shortcut_test_route(&events, true, false);
            assert_eq!(available.dispatched.len(), 2);
            assert!(!available.terminal_input_seen);
        }
    }

    #[test]
    fn selected_block_collapse_chord_preserves_terminal_events_without_a_target() {
        let mut bindings = keybindings::KeyBindings::new();
        bindings
            .bindings
            .insert("alt+c".into(), "block:toggle_collapse".into());
        let modifiers = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        let original = vec![
            key_press(egui::Key::C, modifiers),
            egui::Event::Text("ç".into()),
        ];
        for has_target in [false, true] {
            let mut events = original.clone();
            let batch = ordered_key_presses(&events, &bindings);
            let mut terminal_input_seen = false;
            let mut selection_postdates_terminal_input = true;
            let result = dispatch_ordered_key_presses(&batch.presses, |press, _| {
                let command = press.command.as_ref().unwrap();
                assert_eq!(*command, keybindings::Command::BlockToggleCollapse);
                if contextual_block_shortcut_may_dispatch(
                    command,
                    has_target,
                    press.key,
                    false,
                    &mut terminal_input_seen,
                    &mut selection_postdates_terminal_input,
                ) {
                    OrderedPressOutcome::Consumed
                } else {
                    OrderedPressOutcome::Ignored
                }
            });
            remove_handled_frame_events(&mut events, result.consumed, Vec::new());
            if has_target {
                assert!(events.is_empty(), "handled chord must not leak paired text");
            } else {
                assert_eq!(
                    events, original,
                    "invalid target must leave normal/VTE input unchanged"
                );
            }
        }
    }

    #[test]
    fn pending_terminal_input_keeps_copy_on_the_host_without_lifting_the_barrier() {
        let chord = egui::Modifiers {
            ctrl: true,
            command: true,
            shift: true,
            ..Default::default()
        };
        let events = [
            egui::Event::Text("earlier".into()),
            key_press(egui::Key::C, chord),
            key_press(egui::Key::V, chord),
            key_press(egui::Key::P, chord),
        ];
        let route = contextual_shortcut_test_route(&events, true, false);
        assert_eq!(route.dispatched, [keybindings::Command::EditCopy]);
        assert!(route.terminal_input_seen);
        assert!(!route.selection_postdates_input);
    }

    #[test]
    fn copy_prefers_terminal_text_then_whole_blocks() {
        assert_eq!(
            copy_selection_route(true, true),
            CopySelectionRoute::TerminalText
        );
        assert_eq!(
            copy_selection_route(false, true),
            CopySelectionRoute::CommandBlocks
        );
        assert_eq!(copy_selection_route(false, false), CopySelectionRoute::None);
    }

    fn key_press(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn key_repeat(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: true,
            modifiers,
        }
    }

    fn key_release(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: false,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn block_search_logical_b_event_latch_survives_modifier_release_and_resets() {
        use crate::block_search::BlockSearchBookmarkKeyRoute::{Propagate, Suppress, Toggle};

        let exact = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        let mut state = crate::block_search::BlockSearchState::default();
        assert_eq!(
            route_block_search_bookmark_key_event(&mut state, &key_press(egui::Key::B, exact)),
            Some(Toggle)
        );
        assert_eq!(
            route_block_search_bookmark_key_event(
                &mut state,
                &key_repeat(egui::Key::B, egui::Modifiers::NONE)
            ),
            Some(Suppress),
            "modifier release cannot leak a held bookmark B into query text"
        );
        assert_eq!(
            route_block_search_bookmark_key_event(
                &mut state,
                &key_release(egui::Key::B, egui::Modifiers::NONE)
            ),
            None
        );
        assert_eq!(
            route_block_search_bookmark_key_event(&mut state, &key_press(egui::Key::B, exact)),
            Some(Toggle)
        );

        assert_eq!(
            route_block_search_bookmark_key_event(&mut state, &egui::Event::WindowFocused(false)),
            None
        );
        assert_eq!(
            route_block_search_bookmark_key_event(
                &mut state,
                &key_press(egui::Key::B, egui::Modifiers::SHIFT)
            ),
            Some(Propagate)
        );
        assert_eq!(
            route_block_search_bookmark_key_event(
                &mut state,
                &key_repeat(egui::Key::B, egui::Modifiers::SHIFT)
            ),
            Some(Propagate),
            "ordinary uppercase text retains auto-repeat"
        );

        let _ = route_block_search_bookmark_key_event(
            &mut state,
            &key_release(egui::Key::B, egui::Modifiers::SHIFT),
        );
        let logical_b_on_another_physical_key = egui::Event::Key {
            key: egui::Key::B,
            physical_key: Some(egui::Key::P),
            pressed: true,
            repeat: false,
            modifiers: exact,
        };
        assert_eq!(
            route_block_search_bookmark_key_event(&mut state, &logical_b_on_another_physical_key,),
            Some(Toggle),
            "shortcut recognition follows the user's logical keyboard layout"
        );
        let logical_b_release = egui::Event::Key {
            key: egui::Key::B,
            physical_key: Some(egui::Key::P),
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = route_block_search_bookmark_key_event(&mut state, &logical_b_release);
        let physical_b_with_another_logical_key = egui::Event::Key {
            key: egui::Key::X,
            physical_key: Some(egui::Key::B),
            pressed: true,
            repeat: false,
            modifiers: exact,
        };
        assert_eq!(
            route_block_search_bookmark_key_event(&mut state, &physical_b_with_another_logical_key,),
            None,
            "an unrelated logical shortcut is not stolen by physical position"
        );
    }

    fn block_search_route_prefix(
        events: &[egui::Event],
        bindings: &keybindings::KeyBindings,
    ) -> Vec<BlockSearchKeyRoute> {
        let mut routes = Vec::new();
        let mut focus_may_have_changed = false;
        for event in events {
            focus_may_have_changed |= overlay_event_may_change_focus(event);
            let egui::Event::Key {
                key,
                modifiers,
                pressed: true,
                repeat,
                ..
            } = event
            else {
                continue;
            };
            let route =
                block_search_key_route(*key, *modifiers, *repeat, focus_may_have_changed, bindings);
            if route != BlockSearchKeyRoute::Other {
                routes.push(route);
            }
            if matches!(
                route,
                BlockSearchKeyRoute::CloseToggle | BlockSearchKeyRoute::Confirm { .. }
            ) {
                break;
            }
        }
        routes
    }

    #[test]
    fn block_search_toggle_claims_later_refresh_and_enter_in_the_same_frame() {
        let bindings = keybindings::KeyBindings::default_bindings();
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        let toggle = key_press(egui::Key::G, ctrl_shift);

        for trailing in [
            key_press(egui::Key::F5, egui::Modifiers::NONE),
            key_press(egui::Key::Enter, egui::Modifiers::NONE),
        ] {
            assert_eq!(
                block_search_route_prefix(&[toggle.clone(), trailing], &bindings),
                [BlockSearchKeyRoute::CloseToggle]
            );
        }
        let mut remaining = vec![
            toggle.clone(),
            key_press(egui::Key::F5, egui::Modifiers::NONE),
        ];
        consume_bound_key_event(&mut remaining, egui::Key::G, ctrl_shift);
        let delayed = ordered_key_presses(&remaining, &bindings);
        assert!(delayed
            .presses
            .iter()
            .all(|press| press.command != Some(keybindings::Command::BlockSearchToggle)));

        // The binding is runtime-configurable; classification must consult
        // the active table rather than hard-code Ctrl+Shift+G.
        let mut custom = keybindings::KeyBindings::new();
        custom
            .bindings
            .insert("alt+b".to_string(), "block:search".to_string());
        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            block_search_route_prefix(
                &[
                    key_press(egui::Key::B, alt),
                    key_press(egui::Key::Enter, egui::Modifiers::NONE),
                ],
                &custom,
            ),
            [BlockSearchKeyRoute::CloseToggle]
        );
    }

    #[test]
    fn block_search_toggle_repeat_is_consumed_without_closing_the_picker() {
        let bindings = keybindings::KeyBindings::default_bindings();
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        assert_eq!(
            block_search_key_route(egui::Key::G, ctrl_shift, true, false, &bindings),
            BlockSearchKeyRoute::SuppressToggleRepeat
        );

        // Suppressing a held opening chord does not suppress a later,
        // independent picker action in the same input batch.
        assert_eq!(
            block_search_route_prefix(
                &[
                    key_repeat(egui::Key::G, ctrl_shift),
                    key_press(egui::Key::F5, egui::Modifiers::NONE),
                ],
                &bindings,
            ),
            [
                BlockSearchKeyRoute::SuppressToggleRepeat,
                BlockSearchKeyRoute::ManualRefresh,
            ]
        );

        let mut custom = keybindings::KeyBindings::new();
        custom
            .bindings
            .insert("alt+b".to_string(), "block:search".to_string());
        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            block_search_key_route(egui::Key::B, alt, true, false, &custom),
            BlockSearchKeyRoute::SuppressToggleRepeat,
            "runtime-remapped toggle chords need the same repeat guard"
        );
    }

    #[test]
    fn block_search_focused_intent_control_owns_enter_activation() {
        let bindings = keybindings::KeyBindings::default_bindings();
        assert_eq!(
            block_search_key_route(
                egui::Key::Enter,
                egui::Modifiers::NONE,
                false,
                true,
                &bindings,
            ),
            BlockSearchKeyRoute::Other,
            "egui must deliver Enter to the focused Refresh/Reset/toggle button"
        );
        assert_eq!(
            block_search_key_route(
                egui::Key::Enter,
                egui::Modifiers::NONE,
                false,
                false,
                &bindings,
            ),
            BlockSearchKeyRoute::Confirm { keep_open: false }
        );
        assert_eq!(
            block_search_key_route(
                egui::Key::Enter,
                egui::Modifiers::SHIFT,
                false,
                false,
                &bindings,
            ),
            BlockSearchKeyRoute::Confirm { keep_open: true }
        );
    }

    #[test]
    fn block_search_same_frame_focus_move_leaves_enter_for_egui() {
        let bindings = keybindings::KeyBindings::default_bindings();
        let enter = key_press(egui::Key::Enter, egui::Modifiers::NONE);
        for focus_event in [
            key_press(egui::Key::Tab, egui::Modifiers::NONE),
            key_press(egui::Key::Tab, egui::Modifiers::SHIFT),
            egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Focus,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: egui::accesskit::NodeId(42),
                data: None,
            }),
        ] {
            assert!(
                block_search_route_prefix(&[focus_event, enter.clone()], &bindings).is_empty(),
                "focus traversal followed by Enter must be rendered by egui"
            );
        }

        // A runtime binding remains the highest-priority picker action even
        // when focus traversal occurred earlier in the same event batch.
        let mut f5_toggle = keybindings::KeyBindings::new();
        f5_toggle
            .bindings
            .insert("f5".to_string(), "block:search".to_string());
        assert_eq!(
            block_search_route_prefix(
                &[
                    key_press(egui::Key::Tab, egui::Modifiers::NONE),
                    key_press(egui::Key::F5, egui::Modifiers::NONE),
                ],
                &f5_toggle,
            ),
            [BlockSearchKeyRoute::CloseToggle]
        );
    }

    #[test]
    fn refused_paste_keeps_earlier_input_and_releases_but_no_later_submit_or_commit() {
        let mut events = vec![
            egui::Event::Text("before".into()),
            search_key(egui::Key::V, true),
            search_key(egui::Key::V, false),
            search_key(egui::Key::Enter, true),
            egui::Event::Text("after".into()),
            egui::Event::Ime(egui::ImeEvent::Commit("后".into())),
            egui::Event::Paste("second".into()),
            search_key(egui::Key::Enter, false),
        ];
        withhold_paste_suffix(&mut events, 1);
        consume_bound_key_event(&mut events, egui::Key::V, egui::Modifiers::NONE);
        assert_eq!(
            events,
            vec![
                egui::Event::Text("before".into()),
                search_key(egui::Key::V, false),
                search_key(egui::Key::Enter, false),
            ]
        );
    }

    #[test]
    fn deferred_paste_snapshots_clipboard_before_copy_and_preserves_byte_boundaries() {
        let mut batch = DeferredPastes::default();
        let held = Default::default();
        let mut clipboard = "中文".to_owned();
        batch.record("left", 1, || Ok(TerminalPaste::Text(clipboard.clone())));
        clipboard = "new selection".to_owned();
        batch.record("left", 2, || Ok(TerminalPaste::ImageShortcut));
        batch.record("left", 3, || Ok(TerminalPaste::Text(clipboard)));
        assert_eq!(batch.session_id.as_deref(), Some("left"));
        assert!(!batch.mark(0, 0, &held));
        assert!(batch.mark(1, 3, &held));
        assert!(batch.mark(2, 3, &held));
        assert!(batch.mark(3, 6, &held));
        assert!(!batch.mark(4, 6, &held));
        let positions: Vec<_> = batch
            .boundaries
            .into_iter()
            .map(|b| (b.offset, b.clipboard))
            .collect();
        assert_eq!(
            positions,
            [
                (3, Ok(TerminalPaste::Text("中文".into()))),
                (3, Ok(TerminalPaste::ImageShortcut)),
                (6, Ok(TerminalPaste::Text("new selection".into())))
            ]
        );
    }

    #[test]
    fn deferred_paste_caps_native_reads_and_keeps_failures_in_order() {
        let mut batch = DeferredPastes::default();
        let held = Default::default();
        for i in 0..8 {
            batch.record("left", i, || Ok(TerminalPaste::Text("x".into())));
        }
        batch.record("left", 8, || panic!("too many reads"));
        for i in 0..9 {
            assert!(batch.mark(i, i, &held));
            assert_eq!(batch.boundaries[i].clipboard.is_ok(), i < 8);
        }
    }

    #[test]
    fn modifier_only_presses_do_not_defer_paste_or_erase_real_input_barriers() {
        let chord = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        for key in [
            egui::Key::ShiftLeft,
            egui::Key::ShiftRight,
            egui::Key::ControlLeft,
            egui::Key::ControlRight,
            egui::Key::AltLeft,
            egui::Key::AltRight,
            egui::Key::SuperLeft,
            egui::Key::SuperRight,
        ] {
            let modifier = key_press(key, chord);
            let paste = key_press(egui::Key::V, chord);
            for prefix in [
                vec![],
                vec![egui::Event::Text("older".into())],
                vec![key_press(egui::Key::Enter, egui::Modifiers::NONE)],
                vec![key_press(egui::Key::ArrowLeft, egui::Modifiers::NONE)],
                vec![egui::Event::Paste("older".into())],
            ] {
                let should_defer = !prefix.is_empty();
                let mut events = prefix;
                events.extend([modifier.clone(), paste.clone()]);
                let batch =
                    ordered_key_presses(&events, &keybindings::KeyBindings::default_bindings());
                let mut pending = false;
                let mut executed = 0;
                let mut deferred = 0;
                dispatch_ordered_key_presses(&batch.presses, |press, _| {
                    pending |= press.terminal_input_before;
                    if press.command == Some(keybindings::Command::EditPaste) {
                        if pending {
                            deferred += 1;
                            OrderedPressOutcome::Ignored
                        } else {
                            executed += 1;
                            OrderedPressOutcome::Consumed
                        }
                    } else {
                        if !crate::ui::is_modifier_only_key(press.key) {
                            pending = true;
                        }
                        OrderedPressOutcome::Ignored
                    }
                });
                assert_eq!(
                    (executed, deferred),
                    if should_defer { (0, 1) } else { (1, 0) }
                );
                assert_eq!(events.iter().filter(|event| **event == modifier).count(), 1);
            }
        }
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    struct SimulatedOrderedRoute {
        trace: Vec<&'static str>,
        accepted_ime: Vec<String>,
        selected: bool,
        selection_postdates_input: bool,
        claimed_rest: bool,
    }

    /// Exercise the pure batch model with the same ordering decisions used by
    /// handle_keybindings. IME queue admission is assumed to succeed here; the
    /// Session FIFO's atomic cap behavior is covered in session tests.
    fn simulate_ime_selection_route(events: &[egui::Event]) -> SimulatedOrderedRoute {
        let bindings = keybindings::KeyBindings::default_bindings();
        let batch = ordered_key_presses(events, &bindings);
        let mut route = SimulatedOrderedRoute::default();
        let mut terminal_input_seen = false;
        let dispatch = dispatch_ordered_key_presses(&batch.presses, |press, _| {
            for commit in &press.ime_commits_before {
                if ime_commit_can_queue_now(terminal_input_seen, commit) {
                    route.accepted_ime.push(commit.text.clone());
                    route.selected = false;
                    route.selection_postdates_input = false;
                }
            }
            if press.terminal_input_before {
                terminal_input_seen = true;
                route.selection_postdates_input = false;
            }
            match press.command {
                Some(keybindings::Command::TerminalScrollUp) if terminal_input_seen => {
                    route.trace.push("deferred");
                    OrderedPressOutcome::Ignored
                }
                Some(keybindings::Command::TerminalScrollUp) => {
                    route.trace.push("select");
                    route.selected = true;
                    route.selection_postdates_input = true;
                    OrderedPressOutcome::Consumed
                }
                Some(keybindings::Command::CommandPaletteToggle) if terminal_input_seen => {
                    route.trace.push("deferred-modal");
                    OrderedPressOutcome::Ignored
                }
                Some(keybindings::Command::CommandPaletteToggle) => {
                    route.trace.push("open-palette");
                    OrderedPressOutcome::ClaimRest
                }
                _ => OrderedPressOutcome::Ignored,
            }
        });
        route.claimed_rest = dispatch.claimed_rest;
        if !dispatch.claimed_rest && !dispatch.close_requested {
            for commit in &batch.trailing_ime_commits {
                if ime_commit_can_queue_now(terminal_input_seen, commit) {
                    route.accepted_ime.push(commit.text.clone());
                    route.selected = false;
                    route.selection_postdates_input = false;
                }
            }
            if batch.trailing_terminal_input {
                route.selection_postdates_input = false;
            }
        }
        route
    }

    #[test]
    fn interactive_ui_surfaces_block_terminal_input() {
        assert!(!should_block_terminal_input(
            false, false, false, false, false, false, false, false, false
        ));
        // Each surface blocks on its own: search, settings, replace, paste
        // confirmation, palette, block-search picker, history picker, workflow
        // picker, focused text edit.
        for index in 0..9 {
            let mut flags = [false; 9];
            flags[index] = true;
            let [search, config, replace, paste, palette, block_search, history_picker, workflow_picker, text_edit] =
                flags;
            assert!(
                should_block_terminal_input(
                    search,
                    config,
                    replace,
                    paste,
                    palette,
                    block_search,
                    history_picker,
                    workflow_picker,
                    text_edit
                ),
                "surface {index} must block terminal input"
            );
        }
    }

    #[test]
    fn queued_block_menu_withholds_same_batch_terminal_events() {
        let events = vec![
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Text("must not run".into()),
            egui::Event::Paste("must not paste".into()),
            egui::Event::Ime(egui::ImeEvent::Commit("must not commit".into())),
            egui::Event::Copy,
            egui::Event::Cut,
            egui::Event::PointerMoved(egui::pos2(10.0, 10.0)),
        ];
        let mut ordinary = events.clone();
        claim_pending_block_menu_events(&mut ordinary, false);
        assert_eq!(ordinary, events);
        let mut pending = events;
        claim_pending_block_menu_events(&mut pending, true);
        assert_eq!(
            pending,
            vec![egui::Event::PointerMoved(egui::pos2(10.0, 10.0))]
        );
    }

    #[test]
    fn selected_block_menu_key_is_contextual_and_exact() {
        let key = |modifiers, pressed| egui::Event::Key {
            key: egui::Key::F10,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        assert_eq!(
            block_selection_key_action(&key(egui::Modifiers::SHIFT, true), true),
            Some(BlockSelectionKeyAction::ContextMenu)
        );
        assert_eq!(
            block_selection_key_action(&key(egui::Modifiers::SHIFT, true), false),
            None
        );
        assert_eq!(
            block_selection_key_action(&key(egui::Modifiers::SHIFT, false), true),
            None
        );
        assert_eq!(
            block_selection_key_action(&key(egui::Modifiers::NONE, true), true),
            None
        );
        assert_eq!(
            block_selection_key_action(
                &key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, true),
                true
            ),
            None
        );
    }

    #[test]
    fn block_range_keys_are_contextual_and_leave_running_program_input_alone() {
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };

        let up = key(egui::Key::ArrowUp, egui::Modifiers::NONE);
        let shift_up = key(egui::Key::ArrowUp, egui::Modifiers::SHIFT);
        let enter = key(egui::Key::Enter, egui::Modifiers::NONE);
        let escape = key(egui::Key::Escape, egui::Modifiers::NONE);

        // With no selection all four continue into the normal terminal path.
        for event in [&up, &shift_up, &enter, &escape] {
            assert_eq!(block_selection_key_action(event, false), None);
        }
        assert_eq!(
            block_selection_key_action(&up, true),
            Some(BlockSelectionKeyAction::Move(
                crate::block_mode::SelectStep::Older
            ))
        );
        assert_eq!(
            block_selection_key_action(&shift_up, true),
            Some(BlockSelectionKeyAction::Extend(
                crate::block_mode::SelectStep::Older
            ))
        );
        assert_eq!(
            block_selection_key_action(&enter, true),
            Some(BlockSelectionKeyAction::Reinput)
        );
        assert_eq!(
            block_selection_key_action(&escape, true),
            Some(BlockSelectionKeyAction::Clear)
        );

        let alt_up = key(egui::Key::ArrowUp, egui::Modifiers::ALT);
        let ctrl_enter = key(egui::Key::Enter, egui::Modifiers::CTRL);
        let shift_enter = key(egui::Key::Enter, egui::Modifiers::SHIFT);
        let shift_escape = key(egui::Key::Escape, egui::Modifiers::SHIFT);
        assert_eq!(block_selection_key_action(&alt_up, true), None);
        assert_eq!(block_selection_key_action(&ctrl_enter, true), None);
        assert_eq!(block_selection_key_action(&shift_enter, true), None);
        assert_eq!(block_selection_key_action(&shift_escape, true), None);
    }

    #[test]
    fn configurable_ctrl_arrows_have_no_legacy_second_scroll() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        assert_eq!(viewport_scroll_delta(egui::Key::ArrowUp, ctrl, 24), None);
        assert_eq!(viewport_scroll_delta(egui::Key::ArrowDown, ctrl, 24), None);

        assert_eq!(
            viewport_scroll_delta(egui::Key::PageUp, egui::Modifiers::NONE, 24),
            Some(22)
        );
        assert_eq!(
            viewport_scroll_delta(egui::Key::PageDown, egui::Modifiers::NONE, 24),
            Some(-22)
        );
    }

    #[test]
    fn viewport_pages_keep_overlap_and_modified_shortcuts_native() {
        for rows in [0, 1, 2, 3, 24] {
            assert_eq!(
                viewport_scroll_delta(egui::Key::PageUp, egui::Modifiers::NONE, rows),
                Some(rows.saturating_sub(2).max(1) as isize)
            );
        }
        for modifiers in [
            egui::Modifiers::ALT,
            egui::Modifiers::CTRL,
            egui::Modifiers::COMMAND,
        ] {
            assert_eq!(
                viewport_scroll_delta(egui::Key::PageDown, modifiers, 24),
                None
            );
        }
    }

    #[test]
    fn bound_commands_consume_printable_text_and_all_shortcuts_in_the_batch() {
        let mut bindings = keybindings::KeyBindings::new();
        bindings
            .bindings
            .insert("shift+x".to_string(), "config:toggle".to_string());
        bindings
            .bindings
            .insert("alt+y".to_string(), "search:open".to_string());
        bindings
            .bindings
            .insert("ctrl+=".to_string(), "font:increase".to_string());
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        let mut events = vec![
            egui::Event::Key {
                key: egui::Key::X,
                physical_key: Some(egui::Key::X),
                pressed: true,
                repeat: false,
                modifiers: shift,
            },
            egui::Event::Text("X".to_string()),
            egui::Event::Key {
                key: egui::Key::Y,
                physical_key: Some(egui::Key::Y),
                pressed: true,
                repeat: false,
                modifiers: alt,
            },
            egui::Event::Text("¥".to_string()),
            egui::Event::Key {
                key: egui::Key::Equals,
                physical_key: Some(egui::Key::Equals),
                pressed: true,
                repeat: false,
                modifiers: ctrl,
            },
        ];

        let batch = ordered_key_presses(&events, &bindings);
        assert_eq!(
            batch
                .presses
                .iter()
                .filter_map(|press| press.command.clone())
                .collect::<Vec<_>>(),
            vec![
                keybindings::Command::ConfigToggle,
                keybindings::Command::SearchOpen,
                keybindings::Command::FontIncrease
            ]
        );
        assert!(
            batch
                .presses
                .iter()
                .all(|press| !press.terminal_input_before),
            "Text paired with consumed printable shortcuts is not later PTY input"
        );
        assert!(!batch.trailing_terminal_input);
        for press in batch.presses {
            consume_bound_key_event(&mut events, press.key, press.modifiers);
        }
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn earlier_terminal_keys_defer_later_block_selection_instead_of_reordering() {
        let bindings = keybindings::KeyBindings::default_bindings();
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        };

        for first in [egui::Key::Enter, egui::Key::ArrowUp] {
            let batch = ordered_key_presses(
                &[
                    key(first, egui::Modifiers::NONE),
                    key(egui::Key::ArrowUp, ctrl),
                ],
                &bindings,
            );
            let mut selected = false;
            let mut terminal_input_seen = false;
            let mut trace = Vec::new();
            let result = dispatch_ordered_key_presses(&batch.presses, |press, _| {
                terminal_input_seen |= press.terminal_input_before;
                if press.command == Some(keybindings::Command::TerminalScrollUp) {
                    if terminal_input_seen {
                        trace.push("deferred-block-key");
                        OrderedPressOutcome::Ignored
                    } else {
                        selected = true;
                        trace.push("select");
                        OrderedPressOutcome::Consumed
                    }
                } else if block_selection_key_action(&press.event, selected).is_some() {
                    trace.push("block-context");
                    OrderedPressOutcome::Consumed
                } else {
                    terminal_input_seen = true;
                    trace.push("terminal");
                    OrderedPressOutcome::Ignored
                }
            });
            assert_eq!(trace, ["terminal", "deferred-block-key"]);
            assert!(result.consumed.is_empty());
            assert!(!selected);
        }

        // The forward order intentionally does the opposite: selection exists
        // by the time Enter is visited, so Enter becomes block recall.
        let batch = ordered_key_presses(
            &[
                key(egui::Key::ArrowUp, ctrl),
                key(egui::Key::Enter, egui::Modifiers::NONE),
            ],
            &bindings,
        );
        let mut selected = false;
        let mut trace = Vec::new();
        dispatch_ordered_key_presses(&batch.presses, |press, _| {
            if press.command == Some(keybindings::Command::TerminalScrollUp) {
                selected = true;
                trace.push("select");
            } else if block_selection_key_action(&press.event, selected)
                == Some(BlockSelectionKeyAction::Reinput)
            {
                trace.push("reinput");
            }
            OrderedPressOutcome::Consumed
        });
        assert_eq!(trace, ["select", "reinput"]);
    }

    #[test]
    fn earlier_text_defers_selected_reinput_and_trailing_text_is_recorded() {
        let bindings = keybindings::KeyBindings::default_bindings();
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            command: true,
            shift: true,
            ..Default::default()
        };
        let reinput = egui::Event::Key {
            key: egui::Key::I,
            physical_key: Some(egui::Key::I),
            pressed: true,
            repeat: false,
            modifiers: ctrl_shift,
        };
        let batch = ordered_key_presses(
            &[egui::Event::Text("echo old".to_owned()), reinput],
            &bindings,
        );
        assert_eq!(batch.presses.len(), 1);
        let press = &batch.presses[0];
        assert!(press.terminal_input_before);
        assert_eq!(
            press.command,
            Some(keybindings::Command::BlockReinputSelectedCommands)
        );
        let mut terminal_input_seen = false;
        let mut replay_dispatched = false;
        let result = dispatch_ordered_key_presses(&batch.presses, |press, _| {
            terminal_input_seen |= press.terminal_input_before;
            if terminal_input_seen {
                OrderedPressOutcome::Ignored
            } else {
                replay_dispatched = true;
                OrderedPressOutcome::Consumed
            }
        });
        assert!(!replay_dispatched);
        assert!(result.consumed.is_empty());

        let trailing = ordered_key_presses(
            &[
                egui::Event::Key {
                    key: egui::Key::ArrowUp,
                    physical_key: Some(egui::Key::ArrowUp),
                    pressed: true,
                    repeat: false,
                    modifiers: ctrl_shift,
                },
                egui::Event::Text("later".to_owned()),
            ],
            &bindings,
        );
        assert!(trailing.trailing_terminal_input);
    }

    #[test]
    fn ime_commit_and_block_selection_follow_both_event_orders() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let commit = egui::Event::Ime(egui::ImeEvent::Commit("你".to_owned()));

        let commit_then_select =
            simulate_ime_selection_route(&[commit.clone(), key_press(egui::Key::ArrowUp, ctrl)]);
        assert_eq!(commit_then_select.accepted_ime, ["你"]);
        assert_eq!(commit_then_select.trace, ["select"]);
        assert!(commit_then_select.selected);
        assert!(commit_then_select.selection_postdates_input);

        let select_then_commit =
            simulate_ime_selection_route(&[key_press(egui::Key::ArrowUp, ctrl), commit]);
        assert_eq!(select_then_commit.trace, ["select"]);
        assert_eq!(select_then_commit.accepted_ime, ["你"]);
        assert!(!select_then_commit.selected);
        assert!(!select_then_commit.selection_postdates_input);

        let empty_then_select = simulate_ime_selection_route(&[
            egui::Event::Ime(egui::ImeEvent::Commit(String::new())),
            key_press(egui::Key::ArrowUp, ctrl),
        ]);
        assert!(empty_then_select.accepted_ime.is_empty());
        assert_eq!(empty_then_select.trace, ["select"]);
        assert!(empty_then_select.selected);
    }

    #[test]
    fn modal_boundary_accepts_only_ime_commits_before_the_opener() {
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            command: true,
            shift: true,
            ..Default::default()
        };
        let opener = key_press(egui::Key::P, ctrl_shift);
        let commit = egui::Event::Ime(egui::ImeEvent::Commit("你".to_owned()));

        let opener_then_commit = simulate_ime_selection_route(&[opener.clone(), commit.clone()]);
        assert_eq!(opener_then_commit.trace, ["open-palette"]);
        assert!(opener_then_commit.claimed_rest);
        assert!(opener_then_commit.accepted_ime.is_empty());

        let commit_then_opener = simulate_ime_selection_route(&[commit, opener]);
        assert_eq!(commit_then_opener.trace, ["open-palette"]);
        assert!(commit_then_opener.claimed_rest);
        assert_eq!(commit_then_opener.accepted_ime, ["你"]);

        let mut terminal = crate::terminal::TerminalState::new(80, 24);
        terminal.ime_enabled = true;
        terminal.set_preedit("leaked-after-opener".to_owned(), 4);
        clear_terminal_preedit_for_ui_owner(&mut terminal, opener_then_commit.claimed_rest);
        assert!(!terminal.ime_enabled);
        assert!(terminal.preedit_text.is_empty());
    }

    #[test]
    fn accepted_paste_clears_selection_on_either_side_of_ctrl_up() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let paste = egui::Event::Paste("clipboard".to_owned());

        let paste_then_select =
            simulate_ime_selection_route(&[paste.clone(), key_press(egui::Key::ArrowUp, ctrl)]);
        assert_eq!(paste_then_select.trace, ["deferred"]);
        assert!(!paste_then_select.selected);
        assert!(accepted_terminal_input_clears_block_selection(
            true,
            paste_then_select.selection_postdates_input
        ));

        let select_then_paste =
            simulate_ime_selection_route(&[key_press(egui::Key::ArrowUp, ctrl), paste]);
        assert_eq!(select_then_paste.trace, ["select"]);
        assert!(select_then_paste.selected);
        assert!(!select_then_paste.selection_postdates_input);
        assert!(accepted_terminal_input_clears_block_selection(
            true,
            select_then_paste.selection_postdates_input
        ));
        assert!(!accepted_terminal_input_clears_block_selection(
            false, false
        ));
    }

    #[test]
    fn semantic_paste_claim_boundary_withholds_enter_and_ime_suffixes() {
        let enter = key_press(egui::Key::Enter, egui::Modifiers::NONE);
        let commit = egui::Event::Ime(egui::ImeEvent::Commit("你".to_owned()));

        let risky_paste_then_enter = [
            egui::Event::Paste("first\nsecond".to_owned()),
            enter.clone(),
        ];
        assert!(
            terminal_events_before_semantic_paste_claim(&risky_paste_then_enter, true).is_empty()
        );

        let paste_then_commit = [egui::Event::Paste("clipboard".to_owned()), commit];
        assert!(terminal_events_before_semantic_paste_claim(&paste_then_commit, true).is_empty());

        // Input before the semantic Paste remains reachable and therefore
        // precedes the OSC notification/confirmation boundary.
        let with_prefix = [
            egui::Event::Text("before".to_owned()),
            egui::Event::Paste("clipboard".to_owned()),
            enter,
        ];
        assert_eq!(
            terminal_events_before_semantic_paste_claim(&with_prefix, true),
            [egui::Event::Text("before".to_owned())]
        );
        assert_eq!(
            terminal_events_before_semantic_paste_claim(&with_prefix, false),
            with_prefix
        );
    }

    #[test]
    fn osc_paste_starts_only_at_a_clean_terminal_input_boundary() {
        let paste = egui::Event::Paste("clipboard".to_owned());
        assert!(osc_paste_route_is_clean(
            false,
            false,
            std::slice::from_ref(&paste)
        ));
        assert!(!osc_paste_route_is_clean(
            true,
            false,
            std::slice::from_ref(&paste)
        ));
        assert!(!osc_paste_route_is_clean(
            false,
            true,
            std::slice::from_ref(&paste)
        ));
        assert!(
            osc_paste_route_is_clean(
                false,
                false,
                &[paste.clone(), egui::Event::Text("suffix".to_owned())]
            ),
            "input after Paste is claimed rather than an older FIFO prefix"
        );

        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, 1.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        };
        let pointer_button = egui::Event::PointerButton {
            pos: egui::pos2(1.0, 1.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        };
        for prefix in [
            key_press(egui::Key::Enter, egui::Modifiers::NONE),
            egui::Event::Text("prefix".to_owned()),
            egui::Event::Ime(egui::ImeEvent::Commit("你".to_owned())),
            wheel,
            pointer_button,
            egui::Event::PointerMoved(egui::pos2(2.0, 2.0)),
        ] {
            assert!(!osc_paste_route_is_clean(
                false,
                false,
                &[prefix, paste.clone()]
            ));
        }

        for empty_prefix in [
            egui::Event::Text(String::new()),
            egui::Event::Ime(egui::ImeEvent::Commit(String::new())),
        ] {
            assert!(osc_paste_route_is_clean(
                false,
                false,
                &[empty_prefix, paste.clone()]
            ));
        }
    }

    #[test]
    fn fallback_paste_defers_behind_text_key_and_ime_prefixes() {
        let paste = egui::Event::Paste("safe".to_owned());
        for prefix in [
            egui::Event::Text("before".to_owned()),
            key_press(egui::Key::Enter, egui::Modifiers::NONE),
            egui::Event::Ime(egui::ImeEvent::Commit("先".to_owned())),
        ] {
            assert!(semantic_paste_direct_input_blocked(
                false,
                &[prefix, paste.clone()]
            ));
        }
        assert!(!semantic_paste_direct_input_blocked(
            false,
            std::slice::from_ref(&paste)
        ));
        assert!(semantic_paste_direct_input_blocked(true, &[paste]));
    }

    #[test]
    fn rejected_mouse_prefix_paste_keeps_pointer_route_but_accepted_paste_claims_it() {
        let paste = egui::Event::Paste("clipboard".to_owned());
        let pointer = egui::Event::PointerButton {
            pos: egui::pos2(1.0, 1.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        };
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, 1.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        };

        for prefix in [pointer, wheel] {
            assert!(semantic_paste_has_mouse_prefix(&[
                prefix.clone(),
                paste.clone()
            ]));
            assert!(!semantic_paste_precedes_mouse_input(&[
                prefix,
                paste.clone()
            ]));
            assert!(!semantic_paste_pointer_input_blocked(true, true, false));
        }
        assert!(!semantic_paste_has_mouse_prefix(std::slice::from_ref(
            &paste
        )));
        let pointer_suffix = egui::Event::PointerButton {
            pos: egui::pos2(1.0, 1.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(semantic_paste_precedes_mouse_input(&[
            paste.clone(),
            pointer_suffix
        ]));
        assert!(semantic_paste_pointer_input_blocked(true, false, true));
        assert!(semantic_paste_pointer_input_blocked(false, false, true));
    }

    #[test]
    fn retained_transcript_only_bypasses_its_own_read_only_pointer_boundary() {
        assert!(!retained_terminal_pointer_input_blocked(
            true, true, false, false
        ));
        assert!(retained_terminal_pointer_input_blocked(
            true, true, true, false
        ));
        assert!(retained_terminal_pointer_input_blocked(
            true, true, false, true
        ));
        assert!(retained_terminal_pointer_input_blocked(
            true, false, false, false
        ));
        assert!(!retained_terminal_pointer_input_blocked(
            false, false, false, false
        ));
    }

    #[test]
    fn rejected_keyboard_fifo_batch_does_not_clear_block_selection() {
        // `Session::queue_input` returns false atomically at its 8-MiB cap.
        // The final selection decision must use that admission result, not the
        // mere presence of encoded bytes in keyboard_input_buffer.
        let keyboard_input_accepted = false;
        let accepted_ime_input = false;
        let accepted_paste_input = false;
        let accepted_terminal_input =
            keyboard_input_accepted || accepted_ime_input || accepted_paste_input;
        assert!(!accepted_terminal_input_clears_block_selection(
            accepted_terminal_input,
            false
        ));
        assert!(accepted_terminal_input_clears_block_selection(true, false));
    }

    #[test]
    fn accepted_ctrl_d_retires_block_key_ownership_but_rejected_input_does_not() {
        assert!(accepted_terminal_input_clears_block_selection(true, false));
        assert!(!accepted_terminal_input_clears_block_selection(
            false, false
        ));
    }

    #[test]
    fn newly_opened_palette_claims_the_rest_of_the_same_batch() {
        let bindings = keybindings::KeyBindings::default_bindings();
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            command: true,
            shift: true,
            ..Default::default()
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        };
        let batch = ordered_key_presses(
            &[
                key(egui::Key::P, ctrl_shift),
                key(egui::Key::ArrowUp, egui::Modifiers::NONE),
                key(egui::Key::Enter, egui::Modifiers::NONE),
            ],
            &bindings,
        );
        let mut trace = Vec::new();
        let result = dispatch_ordered_key_presses(&batch.presses, |press, _| {
            if press.command == Some(keybindings::Command::CommandPaletteToggle) {
                trace.push("open-palette");
                OrderedPressOutcome::ClaimRest
            } else {
                trace.push("leaked");
                OrderedPressOutcome::Consumed
            }
        });
        assert_eq!(trace, ["open-palette"]);
        assert_eq!(result.consumed, [0]);
    }

    #[test]
    fn disabled_block_mode_keeps_ctrl_scroll_and_terminal_keys() {
        let bindings = keybindings::KeyBindings::default_bindings();
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        };
        let batch = ordered_key_presses(
            &[
                key(egui::Key::ArrowUp, ctrl),
                key(egui::Key::ArrowUp, egui::Modifiers::NONE),
                key(egui::Key::Enter, egui::Modifiers::NONE),
            ],
            &bindings,
        );
        let block_mode = false;
        let stale_selection = true;
        let mut trace = Vec::new();
        dispatch_ordered_key_presses(&batch.presses, |press, _| {
            if press.command == Some(keybindings::Command::TerminalScrollUp) {
                trace.push(if block_mode { "select" } else { "scroll" });
            } else if block_selection_key_action(
                &press.event,
                block_selection_context_available(block_mode, true, stale_selection),
            )
            .is_some()
            {
                trace.push("block-context");
            } else {
                trace.push("terminal");
            }
            OrderedPressOutcome::Consumed
        });
        assert_eq!(trace, ["scroll", "terminal", "terminal"]);
    }

    fn search_key(key: egui::Key, pressed: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn search_event_frame(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        state: &mut crate::search::SearchState,
        terminal: &crate::terminal::TerminalState,
    ) -> (Vec<egui::Key>, Vec<egui::Event>) {
        let mut actions = Vec::new();
        let mut terminal_events = Vec::new();
        let mut output = ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                let events = ui.ctx().input(|input| input.raw.events.clone());
                let open_at_start = state.is_open;
                // The exact production dispatcher owns ordering. These adapters
                // use the real search model without creating a window or shell.
                let shortcuts = FindShortcuts::unbound(&keybindings::KeyBindings::default());
                dispatch_search_panel_keys(
                    &events,
                    open_at_start,
                    true,
                    shortcuts,
                    |key, modifiers, _| {
                        actions.push(key);
                        match key {
                            egui::Key::Escape => state.close(),
                            egui::Key::ArrowUp => {
                                state.history_prev();
                                state.refresh_for_terminal(terminal, 0, "search-event-test", 0);
                            }
                            egui::Key::ArrowDown => {
                                state.history_next();
                                state.refresh_for_terminal(terminal, 0, "search-event-test", 0);
                            }
                            _ => {
                                if let Some(step) = shortcuts.step(key, modifiers) {
                                    state.navigate_to(terminal, 0, "search-event-test", 0, step);
                                }
                            }
                        }
                    },
                );
                terminal_events = routed_terminal_events(
                    &events,
                    terminal_input_blocked_after_commands(open_at_start, false, state.is_open),
                );
            },
        );
        output.textures_delta.clear();
        (actions, terminal_events)
    }

    fn search_event_model() -> (crate::search::SearchState, crate::terminal::TerminalState) {
        let mut terminal = crate::terminal::TerminalState::new(24, 4);
        terminal.process_batch(b"needle A\r\nneedle B\r\nneedle C");
        let mut state = crate::search::SearchState::new();
        state.set_query("older query");
        state.close();
        state.set_query("needle");
        state.open();
        state.refresh_for_terminal(&terminal, 0, "search-event-test", 0);
        (state, terminal)
    }

    #[test]
    fn find_f3_navigates_both_ways_and_returns_to_the_terminal_after_close() {
        use egui::{Key, Modifiers};
        let ctx = egui::Context::default();
        let (mut state, terminal) = search_event_model();
        for (mods, index) in [(Modifiers::SHIFT, 2), (Modifiers::NONE, 0)] {
            let keys = vec![key_press(Key::F3, mods), search_key(Key::F3, false)];
            let (actions, routed) = search_event_frame(&ctx, keys, &mut state, &terminal);
            assert_eq!(actions, [Key::F3]);
            assert_eq!(state.current_match_index, index);
            assert!(routed.is_empty());
        }
        let f3 = key_press(Key::F3, Modifiers::NONE);
        let (actions, routed) = search_event_frame(
            &ctx,
            vec![
                search_key(Key::Escape, true),
                f3.clone(),
                search_key(Key::F3, false),
                search_key(Key::Escape, false),
            ],
            &mut state,
            &terminal,
        );
        assert_eq!(actions, [Key::Escape]);
        assert!(routed.is_empty());
        let (actions, routed) = search_event_frame(&ctx, vec![f3.clone()], &mut state, &terminal);
        assert!(actions.is_empty());
        assert_eq!(routed, [f3]);
    }

    #[test]
    fn find_shortcut_retires_batch_repeats_until_a_fresh_press() {
        use egui::{Event, Key, Modifiers};
        for (key, modifiers) in [(Key::G, Modifiers::ALT), (Key::Y, Modifiers::CTRL)] {
            let mut repeat = key_press(key, Modifiers::NONE);
            if let Event::Key { repeat, .. } = &mut repeat {
                *repeat = true;
            }
            let fresh = key_press(key, Modifiers::NONE);
            let mut events = vec![
                key_press(key, modifiers),
                Event::Text("old".into()),
                key_press(Key::Num1, Modifiers::NONE),
                Event::Text("1".into()),
                repeat,
                Event::Text("repeat".into()),
                fresh.clone(),
                Event::Text("fresh".into()),
            ];
            consume_find_shortcut(&mut events, 0);
            assert_eq!(
                events,
                [
                    key_press(Key::Num1, Modifiers::NONE),
                    Event::Text("1".into()),
                    fresh,
                    Event::Text("fresh".into())
                ]
            );
        }
    }

    #[test]
    fn find_number_shortcut_separates_edits_and_yields_to_configured_keys() {
        use egui::{Event, Key, Modifiers};
        let mut bindings = keybindings::KeyBindings::default();
        let mut events = vec![
            Event::Paste("word".into()),
            key_press(Key::G, Modifiers::ALT),
            Event::Text("g".into()),
            Event::Paste("42".into()),
            key_press(Key::Enter, Modifiers::NONE),
        ];
        let mut actions = Vec::new();
        dispatch_search_panel_keys(
            &events,
            true,
            true,
            FindShortcuts::unbound(&bindings),
            |key, _, _| actions.push(key),
        );
        assert_eq!(actions, [Key::G]);
        let after = take_find_number_events(&mut events);
        assert_eq!(events, [Event::Paste("word".into())]);
        assert_eq!(
            after,
            [
                Event::Paste("42".into()),
                key_press(Key::Enter, Modifiers::NONE)
            ]
        );
        bindings
            .bindings
            .insert("alt+g".into(), "session:next".into());
        dispatch_search_panel_keys(
            &[key_press(Key::G, Modifiers::ALT)],
            true,
            true,
            FindShortcuts::unbound(&bindings),
            |_, _, _| panic!("custom shortcut"),
        );
    }

    #[test]
    fn find_jumps_after_an_edit_wait_for_the_query_field() {
        use egui::{Event, Key, Modifiers};
        let shortcuts = FindShortcuts::unbound(&keybindings::KeyBindings::default());
        for edit in [
            Event::Paste("port".into()),
            Event::Text("口".into()),
            Event::Cut,
            key_press(Key::Backspace, Modifiers::NONE),
            key_press(Key::Delete, Modifiers::NONE),
            key_press(Key::Z, Modifiers::COMMAND),
        ] {
            let events = [
                key_press(Key::Home, Modifiers::ALT),
                edit,
                key_press(Key::End, Modifiers::ALT),
                key_press(Key::Enter, Modifiers::NONE),
            ];
            let mut actions = Vec::new();
            dispatch_search_panel_keys(&events, true, true, shortcuts, |key, _, deferred| {
                actions.push((key, deferred));
            });
            assert_eq!(
                actions,
                [(Key::Home, false), (Key::End, true), (Key::Enter, true)]
            );
        }
    }

    #[test]
    fn find_copy_chords_follow_edits_and_yield_to_altgr_bindings_and_redo() {
        use egui::{Event, Key, Modifiers};
        let ctx = egui::Context::default();
        let id = egui::Id::new("query");
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        let y = key_press(Key::Y, ctrl);
        assert!(!find_redo_owns_ctrl_y(
            &ctx,
            id,
            "",
            std::slice::from_ref(&y)
        ));
        assert!(find_redo_owns_ctrl_y(
            &ctx,
            id,
            "",
            &[key_press(Key::Z, ctrl), y]
        ));
        let mut state = egui::text_edit::TextEditState::default();
        let cursor = egui::text::CCursorRange::default();
        state.cursor.set_char_range(Some(cursor));
        let mut undoer = state.undoer();
        undoer.add_undo(&(cursor, "ab".to_owned()));
        undoer.undo(&(cursor, "abc".to_owned())).unwrap();
        state.set_undoer(undoer);
        state.store(&ctx, id);
        let y = key_press(Key::Y, ctrl);
        assert!(find_redo_owns_ctrl_y(
            &ctx,
            id,
            "ab",
            std::slice::from_ref(&y)
        ));
        assert!(!find_redo_owns_ctrl_y(&ctx, id, "abc", &[y]));
        for (i, (chord, part)) in FIND_COPIES.into_iter().enumerate() {
            let mut bindings = keybindings::KeyBindings::default();
            let mods = Modifiers {
                ctrl: true,
                command: true,
                shift: i & 1 != 0,
                alt: i & 2 != 0,
                ..Default::default()
            };
            let press = key_press(Key::Y, mods);
            let mut repeat = press.clone();
            if let Event::Key { repeat, .. } = &mut repeat {
                *repeat = true;
            }
            let events = [
                press.clone(),
                repeat,
                press.clone(),
                Event::Text("¥".into()),
                Event::Paste("tag".into()),
                press.clone(),
                key_press(Key::Tab, Modifiers::NONE),
                press,
            ];
            let actions = |bindings: &keybindings::KeyBindings, owns| {
                let shortcuts = FindShortcuts::unbound(bindings);
                let mut actions = Vec::new();
                dispatch_search_panel_keys(
                    &events,
                    true,
                    owns,
                    shortcuts,
                    |key, modifiers, edited| {
                        assert_eq!(key, Key::Y);
                        actions.push((shortcuts.copy(modifiers), edited));
                    },
                );
                actions
            };
            assert_eq!(
                actions(&bindings, true),
                [(Some(part), false), (Some(part), true)]
            );
            assert!(actions(&bindings, false).is_empty());
            bindings
                .bindings
                .insert(chord.to_owned(), "session:next".to_owned());
            assert!(actions(&bindings, true).is_empty());
        }
    }

    #[test]
    fn find_jump_shortcuts_respect_focus_modifiers_and_each_custom_binding() {
        use egui::{Key, Modifiers};
        let ctx = egui::Context::default();
        let (mut state, terminal) = search_event_model();
        let mut bindings = keybindings::KeyBindings::default();
        for (key, chord, expected) in [
            (Key::End, "alt+end", 2),
            (Key::PageUp, "alt+pageup", 1),
            (Key::Home, "alt+home", 0),
            (Key::PageDown, "alt+pagedown", 1),
        ] {
            let press = key_press(key, Modifiers::ALT);
            let (actions, routed) =
                search_event_frame(&ctx, vec![press.clone()], &mut state, &terminal);
            assert_eq!(actions, [key]);
            assert!(routed.is_empty());
            assert_eq!(state.current_match_index, expected);
            assert_eq!(
                build_keybinding_string(key, Modifiers::ALT).as_deref(),
                Some(chord)
            );
            let shortcuts = FindShortcuts::unbound(&bindings);
            for modifiers in [
                Modifiers::NONE,
                Modifiers::SHIFT,
                Modifiers::CTRL,
                Modifiers::ALT | Modifiers::SHIFT,
                Modifiers::ALT | Modifiers::CTRL,
            ] {
                assert_eq!(shortcuts.step(key, modifiers), None);
            }
            dispatch_search_panel_keys(
                std::slice::from_ref(&press),
                true,
                false,
                shortcuts,
                |_, _, _| panic!("the query does not own focus"),
            );
            dispatch_search_panel_keys(
                &[key_press(Key::Tab, Modifiers::NONE), press.clone()],
                true,
                true,
                shortcuts,
                |_, _, _| panic!("focus moved earlier in this batch"),
            );
            bindings
                .bindings
                .insert(chord.into(), "session:next".into());
            dispatch_search_panel_keys(
                &[press],
                true,
                true,
                FindShortcuts::unbound(&bindings),
                |_, _, _| panic!("configured shortcut must take priority"),
            );
        }
    }

    #[test]
    fn find_f3_defers_to_configured_chords_and_requires_exact_modifiers() {
        use egui::{Key, Modifiers};
        let mut bindings = keybindings::KeyBindings::default();
        let mut events = vec![
            key_press(Key::F3, Modifiers::NONE),
            key_press(Key::F3, Modifiers::SHIFT),
        ];
        for extra in [
            Modifiers::CTRL,
            Modifiers::ALT,
            Modifiers::MAC_CMD,
            Modifiers::COMMAND,
        ] {
            events.push(key_press(Key::F3, extra));
            events.push(key_press(Key::F3, extra | Modifiers::SHIFT));
        }
        let route = |bindings: &keybindings::KeyBindings| {
            let mut actions = Vec::new();
            dispatch_search_panel_keys(
                &events,
                true,
                true,
                FindShortcuts::unbound(bindings),
                |_, mods, _| actions.push(mods),
            );
            actions
        };
        assert_eq!(route(&bindings), [Modifiers::NONE, Modifiers::SHIFT]);
        bindings.bindings.insert("f3".into(), "search:prev".into());
        assert_eq!(route(&bindings), [Modifiers::SHIFT]);
        bindings
            .bindings
            .insert("shift+f3".into(), "session:new".into());
        assert!(route(&bindings).is_empty());
    }

    #[test]
    fn find_preedit_and_commit_frames_belong_to_the_editor() {
        use egui::{Event, ImeEvent};
        let ctx = egui::Context::default();
        let id = egui::Id::new("find-ime-test");
        let mut query = String::new();
        let mut frame = |events: Vec<Event>| {
            let mut busy = false;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.memory_mut(|m| m.request_focus(id));
                    busy = find_ime_owns_navigation(ui.ctx(), id);
                    assert_eq!(
                        recent_tab_key_blocked(
                            ui.ctx(),
                            &key_press(egui::Key::P, egui::Modifiers::CTRL | egui::Modifiers::ALT),
                            &crate::terminal_ime::Ownership::default(),
                            Some(id),
                        ),
                        busy
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut query)
                            .id(id)
                            .return_key(None),
                    );
                },
            );
            output.textures_delta.clear();
            busy
        };
        assert!(!frame(vec![]));
        assert!(frame(vec![Event::Ime(ImeEvent::Preedit {
            text: "ni".into(),
            active_range_chars: None,
        })]));
        assert!(frame(vec![search_key(egui::Key::F3, true)]));
        assert!(frame(vec![Event::Ime(ImeEvent::Commit("你".into()))]));
        assert!(!frame(vec![search_key(egui::Key::F3, true)]));
        assert_eq!(query, "你");
    }

    #[test]
    fn find_blurred_preedit_cannot_claim_future_navigation_or_dismiss_find() {
        use egui::{Event, ImeEvent};
        let ctx = egui::Context::default();
        let id = egui::Id::new("find-blur");
        let mut query = "草稿".to_owned();
        let preedit = || {
            Event::Ime(ImeEvent::Preedit {
                text: "迟".into(),
                active_range_chars: None,
            })
        };
        let f3 = FindShortcuts::unbound(&keybindings::KeyBindings::default());
        let mut actions = Vec::new();
        for (focused, events) in [
            (true, vec![]),
            (
                false,
                vec![
                    Event::WindowFocused(false),
                    preedit(),
                    search_key(egui::Key::Escape, true),
                ],
            ),
            (false, vec![preedit()]),
            (true, vec![Event::WindowFocused(true)]),
            (true, vec![search_key(egui::Key::F3, true)]),
        ] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    focused,
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.memory_mut(|m| m.request_focus(id));
                    let busy = find_ime_owns_navigation(ui.ctx(), id);
                    ui.input(|input| {
                        let events =
                            crate::edit_guard::focused_events(&input.events, input.focused);
                        dispatch_search_panel_keys(
                            &events,
                            true,
                            focused && !busy,
                            f3,
                            |key, _, _| {
                                actions.push(key);
                            },
                        );
                    });
                    let edit = egui::TextEdit::singleline(&mut query).id(id);
                    crate::edit_guard::with_focused_events(ui, |ui| edit.show(ui));
                },
            );
            output.textures_delta.clear();
        }
        assert_eq!(query, "草稿");
        assert_eq!(actions, [egui::Key::F3]);
    }

    #[test]
    fn find_control_focus_retains_native_enter_and_escape_still_closes() {
        let events = [
            search_key(egui::Key::Enter, true),
            search_key(egui::Key::F3, true),
            search_key(egui::Key::ArrowUp, true),
            search_key(egui::Key::Escape, true),
        ];
        let mut dispatched = Vec::new();
        let f3 = FindShortcuts::unbound(&keybindings::KeyBindings::default());
        dispatch_search_panel_keys(&events, true, false, f3, |key, _, _| dispatched.push(key));
        assert_eq!(dispatched, [egui::Key::Escape]);
    }

    #[test]
    fn find_query_enter_is_consumed_before_tab_gives_controls_the_remaining_keys() {
        let events = vec![
            search_key(egui::Key::Enter, true),
            search_key(egui::Key::Tab, true),
            search_key(egui::Key::Enter, true),
            search_key(egui::Key::F3, true),
            search_key(egui::Key::ArrowDown, true),
            search_key(egui::Key::Escape, true),
        ];
        let mut widget_events = events.clone();
        let mut dispatched = Vec::new();
        let f3 = FindShortcuts::unbound(&keybindings::KeyBindings::default());
        dispatch_search_panel_keys(&events, true, true, f3, |key, modifiers, _| {
            dispatched.push(key);
            consume_bound_key_event(&mut widget_events, key, modifiers);
        });
        assert_eq!(dispatched, [egui::Key::Enter, egui::Key::Escape]);
        assert_eq!(widget_events, events[1..5]);
    }

    #[test]
    fn search_escape_retires_later_navigation_in_the_same_egui_frame() {
        let ctx = egui::Context::default();
        let (mut state, terminal) = search_event_model();
        let (actions, routed) = search_event_frame(
            &ctx,
            vec![
                search_key(egui::Key::Enter, true),
                search_key(egui::Key::Enter, false),
                search_key(egui::Key::Escape, true),
                search_key(egui::Key::Enter, true),
                search_key(egui::Key::ArrowUp, true),
                search_key(egui::Key::ArrowDown, true),
                egui::Event::Text("after close".into()),
            ],
            &mut state,
            &terminal,
        );
        assert_eq!(actions, vec![egui::Key::Enter, egui::Key::Escape]);
        assert!(!state.is_open);
        assert_eq!(
            state.current_match_index, 1,
            "navigation before Escape remains accepted"
        );
        assert_eq!(state.query, "needle");
        assert_eq!(state.history_nav_index, None);
        assert!(
            routed.is_empty(),
            "the closing frame still belongs to Find, not the PTY"
        );
    }

    #[test]
    fn search_escape_does_not_suppress_the_next_frame_or_a_reopened_find() {
        let ctx = egui::Context::default();
        let (mut state, terminal) = search_event_model();
        let (actions, routed) = search_event_frame(
            &ctx,
            vec![
                search_key(egui::Key::Escape, true),
                search_key(egui::Key::ArrowUp, true),
            ],
            &mut state,
            &terminal,
        );
        assert_eq!(actions, vec![egui::Key::Escape]);
        assert!(routed.is_empty());
        assert_eq!(state.current_match_index, 0);
        assert_eq!(state.query, "needle");

        let fresh = vec![
            egui::Event::Text("echo".into()),
            search_key(egui::Key::Enter, true),
        ];
        let (actions, routed) = search_event_frame(&ctx, fresh.clone(), &mut state, &terminal);
        assert!(actions.is_empty());
        assert_eq!(
            routed, fresh,
            "normal terminal events resume on the next frame"
        );

        state.open();
        let (actions, routed) = search_event_frame(
            &ctx,
            vec![search_key(egui::Key::Enter, true)],
            &mut state,
            &terminal,
        );
        assert_eq!(actions, vec![egui::Key::Enter]);
        assert!(routed.is_empty());
        assert_eq!(
            state.current_match_index, 1,
            "reopening Find starts no stale cancellation latch"
        );
    }

    #[test]
    fn modal_enter_and_escape_are_not_routed_to_the_terminal() {
        let events = vec![
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: Some(egui::Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: Some(egui::Key::Escape),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];

        assert!(routed_terminal_events(&events, true).is_empty());
        assert_eq!(routed_terminal_events(&events, false).len(), 2);
    }

    #[test]
    fn closing_a_modal_does_not_release_the_rest_of_its_input_batch() {
        assert!(terminal_input_blocked_after_commands(true, false, false));
        assert!(terminal_input_blocked_after_commands(false, true, false));
        assert!(terminal_input_blocked_after_commands(false, false, true));
        assert!(!terminal_input_blocked_after_commands(false, false, false));
    }

    #[test]
    fn paste_confirmation_keeps_focus_off_the_pty_when_replace_panel_stays_open() {
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let blocked = should_block_terminal_input(
            false, // search
            false, // settings
            true,  // Find & Replace remains open behind the confirmation
            true,  // paste confirmation owns keyboard focus
            false, // command palette
            false, // block search picker
            false, // history picker
            false, // workflow picker
            false, // no unrelated text editor focus
        );

        assert!(blocked);
        assert!(routed_terminal_events(&[enter], blocked).is_empty());
    }
}
