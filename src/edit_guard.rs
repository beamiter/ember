//! Keep in-progress IME drafts and unfocused input out of actions that
//! dispatch commands, copy results or type into a terminal.

/// The editor, IME tracker and shortcuts must agree on which events belong
/// to the field. Keep focus transitions themselves so they can end composition.
pub(crate) fn focused_events(
    events: &[egui::Event],
    focused: bool,
) -> std::borrow::Cow<'_, [egui::Event]> {
    use std::borrow::Cow;
    let Some(first) = events.iter().find_map(|event| match event {
        egui::Event::WindowFocused(next) => Some(*next),
        _ => None,
    }) else {
        return Cow::Borrowed(if focused { events } else { &[] });
    };
    // The frame flag describes the end of the batch. Preserve edits before
    // a blur and after a focus gain, even if both occur during one frame.
    let mut active = !first;
    let mut kept = None;
    for (index, event) in events.iter().enumerate() {
        if let egui::Event::WindowFocused(next) = event {
            active = *next;
        } else if !active {
            // Avoid copying large valid pastes on ordinary focus changes.
            kept.get_or_insert_with(|| events[..index].to_vec());
            continue;
        }
        if let Some(kept) = &mut kept {
            kept.push(event.clone());
        }
    }
    kept.map_or(Cow::Borrowed(events), Cow::Owned)
}

/// egui retains a TextEdit's focus across window blur. Leave its caret and
/// selection intact. Other widgets still see their original event stream.
pub(crate) fn with_focused_events<T>(
    ui: &mut egui::Ui,
    draw: impl FnOnce(&mut egui::Ui) -> T,
) -> T {
    let saved = ui.input_mut(|input| {
        let kept = focused_events(&input.events, input.focused);
        if kept.len() == input.events.len() {
            return None;
        }
        let kept = kept.into_owned();
        Some(std::mem::replace(&mut input.events, kept))
    });
    let output = draw(ui);
    if let Some(events) = saved {
        ui.input_mut(|input| input.events = events);
    }
    output
}

/// Use the exact event stream that TextEdit consumed when deciding whether
/// the value is still a draft, including after focus moves to another field.
pub(crate) fn field(
    ui: &mut egui::Ui,
    draw: impl FnOnce(&mut egui::Ui) -> egui::Response,
) -> (egui::Response, bool) {
    with_focused_events(ui, |ui| {
        let response = draw(ui);
        let draft = composing(ui.ctx(), &response);
        (response, draft)
    })
}

/// Return the last known draft state before the editor paints this frame.
pub(crate) fn has_preedit(ctx: &egui::Context, id: egui::Id) -> bool {
    ctx.data(|data| {
        data.get_temp::<bool>(id.with("picker-preedit"))
            .unwrap_or_default()
    })
}

// egui writes preedit text into the buffer. Moving focus or disabling
// the IME can leave that text in place. Keep the guard on the field until
// a commit, cancellation or an explicit edit actually changes the buffer.
fn composing(ctx: &egui::Context, field: &egui::Response) -> bool {
    if !field.changed() {
        return has_preedit(ctx, field.id);
    }
    let composing = ctx.input(|input| {
        input
            .events
            .iter()
            .rev()
            .find_map(|event| match event {
                egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => Some(!text.is_empty()),
                egui::Event::Ime(egui::ImeEvent::Commit(_))
                | egui::Event::Paste(_)
                | egui::Event::Text(_)
                | egui::Event::Cut => Some(false),
                _ => None,
            })
            .unwrap_or_default()
    });
    if composing {
        ctx.data_mut(|data| data.insert_temp(field.id.with("picker-preedit"), true));
    } else {
        clear(ctx, field.id);
    }
    composing
}

/// An explicit reset replaces the field independently of TextEdit events.
pub(crate) fn clear(ctx: &egui::Context, id: egui::Id) {
    ctx.data_mut(|data| data.remove::<bool>(id.with("picker-preedit")));
}

// Reject the entire batch on a focus transition, and any delayed input
// arriving in a later unfocused frame. Consume these requests, never replay.
pub(crate) fn window_focused(ctx: &egui::Context) -> bool {
    ctx.input(|input| {
        input.focused
            && !input
                .events
                .iter()
                .any(|event| matches!(event, egui::Event::WindowFocused(false)))
    })
}
