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

/// Keep the single-line editor's accessibility text in the same coordinate
/// system as its selection, including when egui splits long rows into runs.
pub(crate) fn query_widget(edit: egui::TextEdit<'_>) -> impl egui::Widget + '_ {
    move |ui: &mut egui::Ui| show_query(ui, edit).response.response
}

pub(crate) fn show_query(
    ui: &mut egui::Ui,
    edit: egui::TextEdit<'_>,
) -> egui::text_edit::TextEditOutput {
    let output = edit.show(ui);
    sync_query_text(&output);
    output
}

fn sync_query_text(output: &egui::text_edit::TextEditOutput) {
    use egui::accesskit::Role;

    let galley = &output.galley;
    let [row] = galley.rows.as_slice() else {
        return;
    };
    let text = galley.text();
    let ctx = &output.response.ctx;
    let id = output.response.id;
    if galley.elided
        || text.is_ascii()
        || ctx.accesskit_node_builder(id, |node| node.role()) != Some(Role::TextInput)
        || row.glyphs.iter().map(|glyph| glyph.chr).eq(text.chars())
        || row.glyphs.len() != text.chars().count()
    {
        return;
    }

    // epaint can assign the cluster's first scalar to several glyphs, so
    // e.g. a star followed by VS16 reads back as two stars. Use the text
    // from this exact layout, leaving its cached glyphs and metrics intact.
    let mut accessible = (**galley).clone();
    let row = std::sync::Arc::make_mut(&mut accessible.rows[0].row);
    for (glyph, ch) in row.glyphs.iter_mut().zip(text.chars()) {
        glyph.chr = ch;
    }
    egui::text_selection::accesskit_text::update_accesskit_for_text_widget(
        ctx,
        id,
        output.cursor_range,
        Role::TextInput,
        egui::emath::TSTransform::from_translation(output.galley_pos.to_vec2()),
        &accessible,
    );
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

#[cfg(test)]
mod tests {
    use egui::accesskit::Role;

    #[test]
    fn query_text_runs_keep_original_scalars_and_caret_across_chunk_boundaries() {
        for prefix in [0, 253, 254, 255, 509] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut text = format!("{}*️⃣/✈️/👩🏽‍💻/🇨🇳", "a".repeat(prefix));
            let id = egui::Id::new("test-query");
            let mut frame = ctx.run_ui(Default::default(), |ui| {
                ui.memory_mut(|memory| memory.request_focus(id));
                ui.add(super::query_widget(
                    egui::TextEdit::singleline(&mut text).id(id),
                ));
            });
            frame.textures_delta.clear();
            let nodes = frame.platform_output.accesskit_update.unwrap().nodes;
            let node = |target| &nodes.iter().find(|(id, _)| *id == target).unwrap().1;
            let parent = node(id.accesskit_id());
            assert_eq!(parent.role(), Role::TextInput);
            let selection = parent.text_selection().unwrap();
            assert_eq!(selection.anchor, selection.focus);
            let mut actual = String::new();
            for &child in parent.children() {
                let run = node(child);
                assert_eq!(run.role(), Role::TextRun);
                let value = run.value().unwrap();
                let lengths: Vec<_> = value.chars().map(|ch| ch.len_utf8() as u8).collect();
                assert_eq!(run.character_lengths(), lengths);
                assert_eq!(run.character_positions().unwrap().len(), lengths.len());
                assert_eq!(run.character_widths().unwrap().len(), lengths.len());
                actual.push_str(value);
            }
            assert_eq!(actual, text);
            let end = selection.focus;
            assert_eq!(Some(&end.node), parent.children().last());
            assert_eq!(
                end.character_index,
                node(end.node).character_lengths().len()
            );
        }
    }

    #[test]
    fn query_accessibility_keeps_password_text_masked() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut secret = String::from("hidden*️⃣");
        let mut frame = ctx.run_ui(Default::default(), |ui| {
            ui.add(super::query_widget(
                egui::TextEdit::singleline(&mut secret).password(true),
            ));
        });
        frame.textures_delta.clear();
        let nodes = frame.platform_output.accesskit_update.unwrap().nodes;
        assert!(nodes.iter().any(|(_, n)| n.role() == Role::PasswordInput));
        let runs: String = nodes
            .iter()
            .filter(|(_, n)| n.role() == Role::TextRun)
            .filter_map(|(_, n)| n.value())
            .collect();
        assert_eq!(runs, "•".repeat(secret.chars().count()));
    }
}
