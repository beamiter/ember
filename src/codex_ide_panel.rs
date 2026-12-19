//! Native local-project Codex app-server workspace.
use crate::preview_syntax::{
    parse_markdown_blocks, parse_markdown_inlines, tokenize_line_stateful, Language, LineLexState,
    MdBlock, MdInline,
};
use eframe::egui;
use jterm_core::codex_ide::{Approval, Client, Entry, Snapshot};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Default, PartialEq, Eq)]
struct Draft {
    input: String,
    image_draft: String,
    attached_images: Vec<String>,
    pending: Option<Submission>,
    stashed: Vec<Message>,
}

#[derive(Debug, PartialEq, Eq)]
struct Message {
    text: String,
    images: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct Submission {
    revision: u64,
    last_user_id: u64,
    message: Message,
}

impl Draft {
    fn is_empty(&self) -> bool {
        self.input.is_empty()
            && self.image_draft.is_empty()
            && self.attached_images.is_empty()
            && self.pending.is_none()
            && self.stashed.is_empty()
    }

    fn swap_stashed(&mut self) {
        if let Some(mut message) = self.stashed.pop() {
            std::mem::swap(&mut self.input, &mut message.text);
            std::mem::swap(&mut self.attached_images, &mut message.images);
            if !message.text.is_empty() || !message.images.is_empty() {
                self.stashed.insert(0, message);
            }
        }
    }

    // Entry 0 is an optimistic echo. Older user messages can contain the
    // identical prompt, so use the server client's monotonically assigned ids.
    fn observe_send(&mut self, state: &Snapshot) {
        let Some(pending) = &self.pending else { return };
        if pending.revision == state.revision {
            return;
        }
        if state
            .entries
            .iter()
            .any(|entry| entry.kind == "user" && entry.id > pending.last_user_id)
        {
            self.pending = None;
        } else if !state.running {
            if let Some(pending) = self.pending.take() {
                // The core reports interrupted turns as Stopped. Delivery is
                // uncertain, so keep the message out of the composer until
                // review. A successful turn can also omit the user item.
                let interrupted = state.status == "Stopped" && state.thread_id.is_some();
                if !interrupted && state.error.is_none() && state.thread_id.is_some() {
                    return;
                }
                // A cancelled thread/start has no thread and was never sent.
                let restore = !interrupted && self.is_empty();
                self.stashed.push(pending.message);
                if restore {
                    self.swap_stashed();
                }
            }
        }
    }

    fn submit(
        &mut self,
        shown: &Snapshot,
        latest: &Snapshot,
        send: impl FnOnce(&str, Vec<String>) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.pending.is_some()
            || shown.root != latest.root
            || shown.thread_id != latest.thread_id
            || shown.revision != latest.revision
            || !idle(latest)
        {
            return Err("对话状态已变化，请核对后重新发送。".into());
        }
        let root = Path::new(&latest.root);
        let images = self
            .attached_images
            .iter()
            .map(|path| workspace_image(root, path))
            .collect::<Result<_, _>>()?;
        send(&self.input, images)?;
        self.pending = Some(Submission {
            revision: shown.revision,
            last_user_id: shown
                .entries
                .iter()
                .filter(|entry| entry.kind == "user")
                .map(|entry| entry.id)
                .max()
                .unwrap_or(0),
            message: Message {
                text: std::mem::take(&mut self.input),
                images: std::mem::take(&mut self.attached_images),
            },
        });
        Ok(())
    }
}

fn ime_owns_keys(composing: &mut bool, events: &[egui::Event]) -> bool {
    let mut busy = *composing;
    for event in events {
        match event {
            egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                *composing = !text.is_empty();
                busy = true;
            }
            egui::Event::Ime(egui::ImeEvent::Commit(_)) => {
                *composing = false;
                busy = true;
            }
            #[allow(deprecated)]
            egui::Event::Ime(egui::ImeEvent::Disabled) | egui::Event::WindowFocused(false) => {
                *composing = false;
            }
            _ => {}
        }
    }
    busy
}

fn take_command(events: &mut Vec<egui::Event>, target: egui::Key) -> bool {
    let mut pressed = false;
    events.retain(|event| {
        if let egui::Event::Key {
            key,
            pressed: true,
            repeat,
            modifiers,
            ..
        } = event
        {
            if *key == target
                && (modifiers.command || modifiers.ctrl)
                && !modifiers.alt
                && !modifiers.shift
            {
                pressed |= !repeat;
                return false;
            }
        }
        true
    });
    pressed
}

fn panel_command(
    ctx: &egui::Context,
    editor: egui::Id,
    find: egui::Id,
    ime_busy: bool,
) -> Option<egui::Key> {
    if ime_busy || egui::Popup::is_any_open(ctx) || !ctx.input(|i| i.focused) {
        return None;
    }
    if ctx.input_mut(|i| take_command(&mut i.events, egui::Key::F)) {
        ctx.memory_mut(|m| m.request_focus(find));
        return Some(egui::Key::F);
    }
    if ctx.memory(|m| m.has_focus(editor) && m.had_focus_last_frame(editor))
        && ctx.input_mut(|i| take_command(&mut i.events, egui::Key::Enter))
    {
        return Some(egui::Key::Enter);
    }
    ctx.input(|i| {
        i.events.iter().any(|event| {
            matches!(event, egui::Event::Key {
                key: egui::Key::Escape, pressed: true, repeat: false, modifiers, ..
            } if modifiers.is_none())
        })
    })
    .then_some(egui::Key::Escape)
}

fn idle(state: &Snapshot) -> bool {
    state.ready && !state.running && state.approval.is_none() && state.approvals_pending == 0
}

#[derive(Debug)]
struct SearchHit {
    index: usize,
    id: u64,
    // Bounded context also exposes matches inside collapsed tools and long output.
    before: String,
    found: String,
    after: String,
}

impl SearchHit {
    fn find(index: usize, entry: &Entry, pattern: &regex::Regex) -> Option<Self> {
        let (source, found) = [&entry.text, &entry.details]
            .into_iter()
            .chain(&entry.paths)
            .find_map(|text| pattern.find(text).map(|found| (text, found)))?;
        let start = source[..found.start()]
            .char_indices()
            .rev()
            .nth(39)
            .map_or(0, |(index, _)| index);
        let end = source[found.end()..]
            .char_indices()
            .nth(56)
            .map_or(source.len(), |(index, _)| found.end() + index);
        // Keep snippets on the matching line, without adjacent code fences.
        let before = source[start..found.start()]
            .rsplit(['\n', '\r'])
            .next()
            .unwrap_or_default();
        let after = source[found.end()..end]
            .split(['\n', '\r'])
            .next()
            .unwrap_or_default();
        let inline = |s: &str| s.replace(['\n', '\r', '\t'], " ");
        Some(Self {
            index,
            id: entry.id,
            before: inline(before),
            found: inline(found.as_str()),
            after: inline(after),
        })
    }

    fn show(&self, ui: &mut egui::Ui, current: bool) -> egui::Response {
        let mut job = egui::text::LayoutJob::default();
        let font = egui::TextStyle::Body.resolve(ui.style());
        let normal = egui::TextFormat::simple(font, ui.visuals().text_color());
        if current {
            job.append("▶ ", 0.0, normal.clone());
        }
        job.append(&self.before, 0.0, normal.clone());
        let mut mark = normal.clone();
        mark.background = ui.visuals().selection.bg_fill;
        mark.color = ui.visuals().selection.stroke.color;
        job.append(&self.found, 0.0, mark);
        job.append(&self.after, 0.0, normal);
        ui.add(egui::Label::new(job).selectable(true).wrap())
    }
}

#[derive(Debug, Default)]
struct ConversationSearch {
    query: String,
    indexed_query: String,
    pattern: Option<regex::Regex>,
    revision: Option<u64>,
    hits: Vec<SearchHit>,
    current: usize,
    reveal: bool,
}

impl ConversationSearch {
    fn refresh(&mut self, state: &Snapshot) {
        let query = self.query.trim();
        if query.is_empty() {
            if self.pattern.is_some() {
                self.indexed_query.clear();
                self.pattern = None;
                self.hits.clear();
                self.current = 0;
                self.reveal = false;
            }
            return;
        }
        let changed = self.indexed_query != query;
        if !changed && self.revision == Some(state.revision) {
            return;
        }
        if changed {
            self.indexed_query = query.to_owned();
            self.pattern = regex::RegexBuilder::new(&regex::escape(query))
                .case_insensitive(true)
                .build()
                .ok();
        }
        self.revision = Some(state.revision);
        let previous = self.hits.get(self.current).map(|hit| hit.id);
        self.hits.clear();
        if let Some(pattern) = &self.pattern {
            self.hits.extend(
                state
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(index, entry)| SearchHit::find(index, entry, pattern)),
            );
        }
        // Prepending older turns changes positions. Live deltas can add or
        // remove a hit without changing the identity of the selected message.
        let next = if changed {
            0
        } else {
            self.hits
                .iter()
                .position(|hit| Some(hit.id) == previous)
                .unwrap_or_else(|| self.current.min(self.hits.len().saturating_sub(1)))
        };
        self.reveal |=
            changed || next != self.current || self.hits.get(next).map(|hit| hit.id) != previous;
        self.current = next;
    }

    fn step(&mut self, backwards: bool) {
        let len = self.hits.len();
        if len != 0 {
            self.current = (self.current + if backwards { len - 1 } else { 1 }) % len;
            self.reveal = true;
        }
    }

    fn controls(
        &mut self,
        ui: &mut egui::Ui,
        state: &Snapshot,
        id: egui::Id,
        ime_busy: bool,
        reading: &mut ConversationReading,
    ) {
        ui.horizontal_wrapped(|ui| {
            let editor = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .id(id)
                    .return_key(None)
                    .char_limit(512)
                    .desired_width(220.0)
                    .hint_text("搜索当前对话内容 (Ctrl+F)"),
            ).on_hover_text("在已加载的消息、操作详情和路径中查找。Enter 下一条，Shift+Enter 上一条。");
            self.refresh(state);
            let active = !self.query.trim().is_empty();
            let any = !self.hits.is_empty();
            if active {
                let keyboard = editor.has_focus() && !ime_busy && !egui::Popup::is_any_open(ui.ctx());
                let key = |shift| keyboard && ui.input(|input| input.events.iter().any(|event| {
                    matches!(event, egui::Event::Key {
                        key: egui::Key::Enter, pressed: true, modifiers, ..
                    } if modifiers.shift == shift && !modifiers.ctrl && !modifiers.alt && !modifiers.command)
                }));
                let prev = key(true);
                let next = key(false);
                if ui.add_enabled(any, egui::Button::new("上一条")).clicked() || prev {
                    self.step(true);
                }
                if ui.add_enabled(any, egui::Button::new("下一条")).clicked() || next {
                    self.step(false);
                }
                let ordinal = if any { self.current + 1 } else { 0 };
                ui.label(format!("{ordinal} / {} 条消息", self.hits.len()));
                if ui.button("清空").clicked() {
                    *self = Self::default();
                }
            } else {
                let (prev, next) = reading.neighbors();
                for (label, target) in [("上一问", prev), ("下一问", next)] {
                    if ui.add_enabled(target.is_some(), egui::Button::new(label))
                        .on_hover_text("在已加载的提问之间跳转")
                        .clicked()
                    {
                        reading.jump(target);
                    }
                }
            }
            if !active || reading.unseen {
                let latest = if reading.unseen {
                    egui::Button::new("有新内容 ↓").selected(true)
                } else {
                    egui::Button::new("回到最新")
                };
                if ui.add_enabled(reading.paused() || reading.unseen, latest)
                    .on_hover_text("回到最新消息并自动跟随输出")
                    .clicked()
                {
                    *self = Self::default();
                    reading.jump(None);
                }
            }
        });
    }
}

#[derive(Debug, Default)]
struct ConversationReading {
    // Share the published snapshot so equal-length edits can be detected
    // without copying the entire streaming response on each revision.
    last: Option<Arc<Snapshot>>,
    unseen: bool,
    away: bool,
    offset: f32,
    selected: Option<u64>,
    reveal: bool,
    // Positions in the unfiltered transcript, measured during normal layout.
    questions: Vec<(u64, f32)>,
    first: Option<u64>,
    anchor: Option<(u64, f32)>,
}

impl ConversationReading {
    fn paused(&self) -> bool {
        self.away || self.selected.is_some()
    }

    fn observe(&mut self, state: &Arc<Snapshot>, filtering: bool) {
        // The optimistic echo (id 0) can disappear on a rejected submission.
        fn confirmed_tail(snapshot: &Snapshot) -> Option<&Entry> {
            snapshot.entries.iter().rfind(|entry| entry.id != 0)
        }
        if let Some(old) = &self.last {
            if old.revision == state.revision {
                return;
            }
            if (filtering || self.paused())
                && confirmed_tail(state).is_some_and(|tail| {
                    confirmed_tail(old).is_none_or(|prev| {
                        prev.id != tail.id
                            || prev.text != tail.text
                            || prev.details != tail.details
                            || prev.paths != tail.paths
                    })
                })
            {
                self.unseen = true;
            }
        }
        self.last = Some(Arc::clone(state));
    }

    fn neighbors(&self) -> (Option<u64>, Option<u64>) {
        let questions = &self.questions;
        if let Some(i) = self
            .selected
            .and_then(|selected| questions.iter().position(|q| q.0 == selected))
        {
            return (
                i.checked_sub(1).map(|j| questions[j].0),
                questions.get(i + 1).map(|q| q.0),
            );
        }
        if !self.away {
            return (questions.last().map(|q| q.0), None);
        }
        // A wheel scroll leaves the cursor between questions. Allow a pixel
        // for fractional font metrics when the header is exactly at the top.
        let prev = questions.iter().rfind(|q| q.1 < self.offset - 1.0);
        let next = questions.iter().find(|q| q.1 > self.offset + 1.0);
        (prev.map(|q| q.0), next.map(|q| q.0))
    }

    fn jump(&mut self, question: Option<u64>) {
        self.selected = question;
        self.reveal = true;
    }

    fn show(
        &mut self,
        ui: &mut egui::Ui,
        epoch: u64,
        entries: &[Entry],
        search: &mut ConversationSearch,
        mut draw: impl FnMut(&mut egui::Ui, &Entry, bool, bool),
    ) {
        let filtering = !search.query.trim().is_empty();
        let reveal_hit = std::mem::take(&mut search.reveal);
        let jump = !filtering && std::mem::take(&mut self.reveal);
        let first = entries.first().map(|entry| entry.id);
        let restore = !filtering && !jump && self.paused() && first != self.first;
        let mut anchor = None;
        if !filtering {
            self.questions.clear();
        }
        // Search has its own scroll position and disclosure state. Disable
        // animation for transcript jumps so streaming cannot chase the target.
        let output = egui::ScrollArea::vertical()
            .id_salt(("codex-native-messages", epoch, filtering))
            .auto_shrink([false, false])
            .stick_to_bottom(!filtering && !self.paused())
            .animated(filtering)
            .show_viewport(ui, |ui, viewport| {
                if filtering && search.hits.is_empty() {
                    ui.weak("已加载的消息中没有匹配内容。");
                }
                let count = if filtering {
                    search.hits.len()
                } else {
                    entries.len()
                };
                for row in 0..count {
                    let hit = search.hits.get(row);
                    let entry = &entries[hit.map_or(row, |h| h.index)];
                    let selected = !filtering && self.selected == Some(entry.id);
                    if !filtering {
                        let y = ui.next_widget_position().y - ui.max_rect().top();
                        if entry.kind == "user" && entry.id != 0 {
                            self.questions.push((entry.id, y));
                        }
                        if y <= viewport.top() {
                            anchor = Some((entry.id, y));
                        }
                        if jump && selected {
                            ui.scroll_with_delta(egui::vec2(0.0, viewport.top() - y));
                        } else if restore {
                            if let Some((_, before)) = self.anchor.filter(|a| a.0 == entry.id) {
                                ui.scroll_with_delta(egui::vec2(0.0, before - y));
                            }
                        }
                    }
                    ui.push_id((epoch, filtering, entry.id), |ui| {
                        if let Some(hit) = hit {
                            let current = search.current == row;
                            let label = hit.show(ui, current);
                            if current && reveal_hit {
                                label.scroll_to_me(Some(egui::Align::Min));
                            }
                        }
                        draw(ui, entry, selected, filtering);
                    });
                }
                if jump && self.selected.is_none() {
                    ui.scroll_to_cursor(Some(egui::Align::Max));
                }
            });
        if !filtering {
            let offset = output.state.offset.y;
            if (!jump && !restore && (offset - self.offset).abs() > 0.5)
                || self
                    .selected
                    .is_some_and(|id| !self.questions.iter().any(|q| q.0 == id))
            {
                self.selected = None;
            }
            self.first = first;
            self.anchor = anchor;
            self.offset = offset;
            self.away = offset < output.content_size.y - output.inner_rect.height();
            if !self.paused() {
                self.unseen = false;
            }
        }
    }
}

// The app-server publishes a canonical project root. None is the project's
// unsent new-thread slot, never a fallback for a missing historical thread.
type Conversation = (String, Option<String>);

#[derive(Debug, Default)]
pub(crate) struct Panel {
    pub(crate) open: bool,
    root: String,
    thread_filter: String,
    owner: Option<Conversation>,
    draft: Draft,
    parked: HashMap<Conversation, Draft>,
    search: ConversationSearch,
    reading: ConversationReading,
    editor_epoch: u64,
    composing: bool,
    pending_revision: Option<u64>,
    client: Option<Client>,
    error: Option<String>,
}

impl Panel {
    pub(crate) fn open(&mut self, root: Option<String>) {
        if let Some(root) = root {
            self.root = root;
        }
        self.open = true;
    }

    pub(crate) fn close_panel(&mut self) {
        self.close();
    }

    pub(crate) fn preview_owner(&self) -> Option<String> {
        if !self.open {
            return None;
        }
        self.client
            .as_ref()
            .map(|client| format!("codex-ide:{}", client.snapshot().root))
    }

    fn close(&mut self) {
        self.disconnect();
        self.open = false;
    }

    fn disconnect(&mut self) {
        self.client = None;
        self.pending_revision = None;
        self.switch_owner(None);
        self.thread_filter.clear();
        self.error = None;
    }

    fn switch_owner(&mut self, next: Option<Conversation>) {
        if let Some(previous) = self.owner.take() {
            // A disconnect before confirmation leaves delivery uncertain.
            // Make recovery explicit and never retry the request automatically.
            if let Some(pending) = self.draft.pending.take() {
                self.draft.stashed.push(pending.message);
            }
            if !self.draft.is_empty() {
                self.parked
                    .insert(previous, std::mem::take(&mut self.draft));
            }
        }
        self.draft = next
            .as_ref()
            .and_then(|key| self.parked.remove(key))
            .unwrap_or_default();
        self.owner = next;
        self.search = ConversationSearch::default();
        self.reading = ConversationReading::default();
        self.error = None;
        self.composing = false;
        // TextEdit caches focus, undo and cursor state independently of its buffer.
        self.editor_epoch = self.editor_epoch.wrapping_add(1);
    }

    /// Switch only on an observed app-server identity, never on the click
    /// that requested it. A refused resume leaves the old draft in place.
    fn sync_snapshot(&mut self, state: &Snapshot) -> bool {
        if self.pending_revision != Some(state.revision) {
            self.pending_revision = None;
        }
        let changed = !self
            .owner
            .as_ref()
            .is_some_and(|(root, id)| root == &state.root && id == &state.thread_id);
        if changed {
            // thread/start assigns a real id before turn/start can fail.
            let created = self.owner.as_ref().is_some_and(|(root, id)| {
                root == &state.root && id.is_none() && state.thread_id.is_some()
            });
            let pending = created.then(|| self.draft.pending.take()).flatten();
            self.switch_owner(Some((state.root.clone(), state.thread_id.clone())));
            self.draft.pending = pending;
        }
        self.draft.observe_send(state);
        changed
    }

    fn accept(&mut self, result: Result<(), String>) {
        self.error = result.err();
    }

    fn launch(&mut self) {
        let trimmed = self.root.trim().to_owned();
        self.root = trimmed;
        match Client::launch(Path::new(&self.root)) {
            Ok(client) => {
                self.root = client.snapshot().root.clone();
                self.client = Some(client);
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui) -> Option<(String, String, PathBuf)> {
        let mut close = false;
        let mut reconnect = false;
        ui.horizontal(|ui| {
            ui.heading("Codex IDE");
            ui.label("本地项目");
            close = ui.button("关闭并返回终端").clicked();
        });
        if close {
            self.close();
            return None;
        }
        if self.client.is_none() {
            ui.label("启动后，Codex 可在所选本机项目中修改文件（workspace-write）；需要批准的操作将先询问（on-request）。");
        }
        let mut trigger_launch = false;
        ui.horizontal(|ui| {
            ui.label("项目目录");
            let root_edit = ui.add_enabled(
                self.client.is_none(),
                egui::TextEdit::singleline(&mut self.root)
                    .desired_width(360.0)
                    .hint_text("/绝对路径/项目"),
            );
            if self.client.is_none() {
                if root_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    trigger_launch = true;
                }
                if ui.button("启动 Codex").clicked() {
                    trigger_launch = true;
                }
            } else if ui.button("断开").clicked() {
                self.disconnect();
            }
        });
        if trigger_launch {
            self.launch();
        }
        let Some(state) = self.client.as_ref().map(Client::snapshot) else {
            ui.label("选择本地项目目录并启动 Codex。项目会话使用独立 app-server。");
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            return None;
        };
        let changed_owner = self.sync_snapshot(&state);
        let client = self.client.as_ref().expect("snapshot from this client");
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(if state.running {
                80
            } else {
                250
            }));

        let mut request = None;
        let idle = idle(&state) && self.pending_revision.is_none() && !changed_owner;
        let disconnected = !state.ready && !state.running && state.error.is_some();

        ui.horizontal_wrapped(|ui| {
            ui.label(&state.status);
            if let Some(summary) = &state.token_summary {
                ui.weak(format!("· {summary}"));
            }
            if ui
                .add_enabled(idle, egui::Button::new("刷新"))
                .on_hover_text("刷新项目历史对话")
                .clicked()
            {
                request = Some(client.refresh_threads());
            }
            if ui.add_enabled(idle, egui::Button::new("新对话")).clicked() {
                request = Some(client.new_thread());
            }
            if let Some(active_id) = state.thread_id.as_deref() {
                if ui
                    .add_enabled(idle && self.draft.is_empty(), egui::Button::new("归档"))
                    .on_hover_text("归档当前历史对话")
                    .on_disabled_hover_text(
                        "请等待操作结束，并先处理此对话的草稿、暂存消息和附件。",
                    )
                    .clicked()
                {
                    request = Some(client.archive_thread(active_id));
                }
            }
            if ui
                .add_enabled(state.running, egui::Button::new("中断"))
                .on_hover_text("中断当前回合（Esc）")
                .clicked()
            {
                request = Some(client.interrupt());
            }
            if disconnected && ui.button("重连").clicked() {
                reconnect = true;
            }
            if state.has_more_turns
                && ui
                    .add_enabled(idle, egui::Button::new("加载更早记录"))
                    .clicked()
            {
                request = Some(client.load_older_turns());
            }
        });

        let find_id = ui.make_persistent_id(("codex-native-find", self.editor_epoch));
        let ime_busy = ui.input(|input| ime_owns_keys(&mut self.composing, &input.events));
        let editor_id = ui.make_persistent_id(("codex-native-compose", self.editor_epoch));
        let command = panel_command(ui.ctx(), editor_id, find_id, ime_busy);
        if command == Some(egui::Key::Escape) {
            if !self.search.query.is_empty() || ui.memory(|m| m.had_focus_last_frame(find_id)) {
                self.search = ConversationSearch::default();
            } else if state.running {
                request = Some(client.interrupt());
            }
        }

        if let Some(summary) = &state.reasoning_summary {
            ui.label(
                egui::RichText::new(format!("思考中 · {summary}"))
                    .italics()
                    .weak(),
            );
        }
        if let Some(error) = state.error.as_ref().or(self.error.as_ref()) {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if let Some(plan) = &state.active_plan {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.strong("当前计划");
                ui.add(egui::Label::new(plan).wrap().selectable(true));
            });
        }

        ui.add_enabled_ui(idle, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.thread_filter)
                        .desired_width(140.0)
                        .hint_text("筛选历史…"),
                );
                let query = self.thread_filter.trim().to_lowercase();
                let selected = state
                    .threads
                    .iter()
                    .find(|thread| state.thread_id.as_deref() == Some(thread.id.as_str()))
                    .map_or("新对话 / 最近对话", |thread| thread.title.as_str());
                egui::ComboBox::from_id_salt("codex-native-thread-list")
                    .selected_text(selected)
                    .width(260.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(state.thread_id.is_none(), "新对话")
                            .clicked()
                        {
                            request = Some(client.new_thread());
                        }
                        for thread in &state.threads {
                            if !query.is_empty()
                                && !thread.title.to_lowercase().contains(&query)
                                && !thread.id.to_lowercase().contains(&query)
                            {
                                continue;
                            }
                            if ui
                                .selectable_label(
                                    state.thread_id.as_deref() == Some(thread.id.as_str()),
                                    &thread.title,
                                )
                                .on_hover_text(&thread.id)
                                .clicked()
                            {
                                request = Some(client.resume(&thread.id));
                            }
                        }
                    });

                if !state.models.is_empty() {
                    let active_model = state
                        .selected_model
                        .as_deref()
                        .and_then(|id| state.models.iter().find(|m| m.id == id))
                        .unwrap_or(&state.models[0]);
                    egui::ComboBox::from_id_salt("codex-native-model")
                        .selected_text(&active_model.label)
                        .width(150.0)
                        .show_ui(ui, |ui| {
                            for model in &state.models {
                                if ui
                                    .selectable_label(model.id == active_model.id, &model.label)
                                    .clicked()
                                {
                                    let effort = model
                                        .default_effort
                                        .clone()
                                        .or_else(|| state.selected_effort.clone());
                                    request =
                                        Some(client.set_model(Some(model.id.clone()), effort));
                                }
                            }
                        });
                    if !active_model.efforts.is_empty() {
                        let active_effort = state
                            .selected_effort
                            .as_deref()
                            .filter(|e| active_model.efforts.iter().any(|c| c == e))
                            .or(active_model.default_effort.as_deref())
                            .unwrap_or(&active_model.efforts[0]);
                        egui::ComboBox::from_id_salt("codex-native-effort")
                            .selected_text(format!("推理：{active_effort}"))
                            .width(110.0)
                            .show_ui(ui, |ui| {
                                for effort in &active_model.efforts {
                                    if ui
                                        .selectable_label(effort == active_effort, effort)
                                        .clicked()
                                    {
                                        request = Some(client.set_model(
                                            Some(active_model.id.clone()),
                                            Some(effort.clone()),
                                        ));
                                    }
                                }
                            });
                    }
                }
            });
        });
        ui.separator();

        let mut preview = None;
        let root_path = PathBuf::from(&state.root);
        let owner = format!("codex-ide:{}", state.root);
        self.reading
            .observe(&state, !self.search.query.trim().is_empty());
        self.search
            .controls(ui, &state, find_id, ime_busy, &mut self.reading);
        // On a first send the app-server assigns the thread asynchronously.
        // Do not let early keystrokes land in the project's empty draft slot.
        let editable = !changed_owner
            && self.pending_revision.is_none()
            && request.is_none()
            && state.ready
            && (state.thread_id.is_some() || !state.running);
        let can_submit = editable
            && idle
            && !self.draft.input.trim().is_empty()
            && !ime_busy
            && command != Some(egui::Key::F);

        // Bottom-up layout reserves exact space for composer & approval card, giving all
        // remaining vertical height to the scrollable conversation with zero clipping.
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            let mut trigger_send = can_submit && command == Some(egui::Key::Enter);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(can_submit, egui::Button::new("发送"))
                    .clicked()
                {
                    trigger_send = true;
                }
                if !self.draft.stashed.is_empty()
                    && ui
                        .add_enabled(editable && !trigger_send, egui::Button::new("切换暂存草稿"))
                        .on_hover_text(
                            "切换会保留当前文本和附件，不会自动发送。未确认的消息可能已送达，重发前请核对对话。",
                        )
                        .clicked()
                {
                    self.draft.swap_stashed();
                }
                ui.add_enabled(
                    editable,
                    egui::TextEdit::singleline(&mut self.draft.image_draft)
                        .id_salt(("codex-native-image", self.editor_epoch))
                        .desired_width(180.0)
                        .hint_text("附图相对路径 (如 ui.png)"),
                );
                if ui
                    .add_enabled(
                        editable
                            && !self.draft.image_draft.trim().is_empty()
                            && self.draft.attached_images.len() < 8,
                        egui::Button::new("附加图片"),
                    )
                    .clicked()
                {
                    match workspace_image(&root_path, &self.draft.image_draft) {
                        Ok(full) => {
                            if !self.draft.attached_images.contains(&full) {
                                self.draft.attached_images.push(full);
                            }
                            self.draft.image_draft.clear();
                            self.error = None;
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
                ui.weak("Ctrl+Enter 发送 · Esc 中断");
            });
            if !self.draft.attached_images.is_empty() {
                let mut remove_idx = None;
                ui.horizontal_wrapped(|ui| {
                    for (idx, path) in self.draft.attached_images.iter().enumerate() {
                        let name = path.rsplit('/').next().unwrap_or(path);
                        if ui
                            .add_enabled(editable, egui::Button::new(format!("▧ {name} ×")).small())
                            .on_hover_text(path)
                            .clicked()
                        {
                            remove_idx = Some(idx);
                        }
                    }
                });
                if let Some(idx) = remove_idx {
                    self.draft.attached_images.remove(idx);
                }
            }
            // A long follow-up must leave room for the approval card.
            let rows = self.draft.input.lines().take(5).count().max(3);
            let height = (ui.text_style_height(&egui::TextStyle::Body) * rows as f32 + 10.0)
                .clamp(64.0, 110.0);
            bottom_scroll(
                ui,
                ("codex-native-compose-scroll", self.editor_epoch),
                height,
                |ui| {
                    ui.add_enabled(
                        editable,
                        egui::TextEdit::multiline(&mut self.draft.input)
                            .id(editor_id)
                            .desired_rows(3)
                            .desired_width(f32::INFINITY)
                            .hint_text("向 Codex 发送任务，支持中文和多行（Ctrl+Enter 发送）"),
                    );
                },
            );
            if trigger_send {
                let result = self
                    .draft
                    .submit(&state, &client.snapshot(), |text, images| {
                        client.send_with_images(text, images)
                    });
                request = Some(result);
            }
            ui.separator();

            if let Some(approval) = &state.approval {
                egui::Frame::group(ui.style())
                    .stroke(egui::Stroke::new(
                        1.2,
                        egui::Color32::from_rgb(203, 155, 66),
                    ))
                    .show(ui, |ui| {
                        let pending = state.approvals_pending.max(1);
                        // A pointer press on a previous approval cannot carry
                        // over to the next token when a stream updates the card.
                        ui.push_id(("codex-native-decision", approval.token), |ui| {
                            ui.horizontal(|ui| {
                                if ui
                                    .button(
                                        egui::RichText::new("仅允许这一次")
                                            .strong()
                                            .color(egui::Color32::from_rgb(74, 222, 128)),
                                    )
                                    .clicked()
                                {
                                    request = Some(client.decide(approval.token, true));
                                }
                                if ui
                                    .button(
                                        egui::RichText::new("拒绝")
                                            .color(egui::Color32::from_rgb(248, 113, 113)),
                                    )
                                    .clicked()
                                {
                                    request = Some(client.decide(approval.token, false));
                                }
                            })
                        });
                        let height = (ui.available_height() * 0.45).clamp(36.0, 130.0);
                        bottom_scroll(
                            ui,
                            ("codex-native-approval", approval.token),
                            height,
                            |ui| {
                                render_diff_or_mono(ui, &format_approval(approval));
                            },
                        );
                        ui.strong(if pending > 1 {
                            format!("需要批准 · {} (1 / {pending})", approval.kind)
                        } else {
                            format!("需要批准 · {}", approval.kind)
                        });
                    });
            }

            let available = ui.available_rect_before_wrap();
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(available)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
                |ui| {
                    self.reading.show(
                        ui,
                        self.editor_epoch,
                        &state.entries,
                        &mut self.search,
                        |ui, entry, selected, filtering| {
                            if entry.kind == "activity" {
                                egui::CollapsingHeader::new(&entry.text)
                                    .id_salt(entry.id)
                                    .default_open(filtering)
                                    .show(ui, |ui| {
                                        render_diff_or_mono(ui, &entry.details);
                                        file_buttons(
                                            ui,
                                            &root_path,
                                            &entry.paths,
                                            &entry.details,
                                            &mut preview,
                                        );
                                    });
                            } else {
                                ui.horizontal(|ui| {
                                    ui.strong(match entry.kind.as_str() {
                                        "user" if selected => "▶ 你",
                                        "user" => "你",
                                        "assistant" if entry.item_type == "plan" => "Codex · 计划",
                                        "assistant" => "Codex",
                                        _ => "状态",
                                    });
                                    if entry.kind == "assistant"
                                        && ui.small_button("复制").clicked()
                                    {
                                        ui.ctx().copy_text(entry.text.clone());
                                    }
                                });
                                if entry.kind == "assistant" {
                                    render_markdown(ui, &entry.text);
                                } else {
                                    ui.add(egui::Label::new(&entry.text).selectable(true).wrap());
                                }
                                file_buttons(
                                    ui,
                                    &root_path,
                                    &entry.paths,
                                    &entry.text,
                                    &mut preview,
                                );
                                ui.add_space(10.0);
                            }
                        },
                    );
                },
            );
        });

        if let Some(result) = request {
            if result.is_ok() {
                self.pending_revision = Some(state.revision);
                ui.ctx().request_repaint();
            }
            self.accept(result);
        }
        if reconnect {
            self.disconnect();
            self.launch();
        }
        preview.map(|target| (owner, target, root_path))
    }
}

/// ScrollArea starts at the top-left of its parent even in a bottom-up
/// layout. Reserve a strip at the bottom before laying out scrollable content.
fn bottom_scroll(
    ui: &mut egui::Ui,
    id: impl egui::AsIdSalt,
    height: f32,
    body: impl FnOnce(&mut egui::Ui),
) {
    let size = egui::vec2(
        ui.available_width(),
        height.min(ui.available_height()).max(0.0),
    );
    ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Min), |ui| {
        egui::ScrollArea::vertical()
            .id_salt(id)
            .min_scrolled_height(0.0)
            .auto_shrink([false, false])
            .show(ui, body);
    });
}

fn inline_layout_job(ui: &egui::Ui, text: &str, prefix: Option<&str>) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let body_font = egui::TextStyle::Body.resolve(ui.style());
    let mono_font = egui::TextStyle::Monospace.resolve(ui.style());
    let base_color = ui.visuals().text_color();
    let strong_color = ui.visuals().strong_text_color();
    let light = !ui.visuals().dark_mode;
    let code_bg = if light {
        egui::Color32::from_rgb(226, 232, 240)
    } else {
        egui::Color32::from_rgb(30, 41, 59)
    };
    let code_fg = if light {
        egui::Color32::from_rgb(15, 118, 110)
    } else {
        egui::Color32::from_rgb(125, 207, 255)
    };
    if let Some(p) = prefix {
        job.append(
            p,
            0.0,
            egui::TextFormat::simple(body_font.clone(), strong_color),
        );
    }
    for span in parse_markdown_inlines(text) {
        match span {
            MdInline::Plain(s) => {
                job.append(
                    &s,
                    0.0,
                    egui::TextFormat::simple(body_font.clone(), base_color),
                );
            }
            MdInline::Bold(s) => {
                job.append(
                    &s,
                    0.0,
                    egui::TextFormat::simple(body_font.clone(), strong_color),
                );
            }
            MdInline::Italic(s) => {
                let mut fmt = egui::TextFormat::simple(body_font.clone(), base_color);
                fmt.italics = true;
                job.append(&s, 0.0, fmt);
            }
            MdInline::Code(s) => {
                let mut fmt = egui::TextFormat::simple(mono_font.clone(), code_fg);
                fmt.background = code_bg;
                job.append(&format!(" {s} "), 0.0, fmt);
            }
            MdInline::Strike(s) => {
                let mut fmt =
                    egui::TextFormat::simple(body_font.clone(), ui.visuals().weak_text_color());
                fmt.strikethrough = egui::Stroke::new(1.0, ui.visuals().weak_text_color());
                job.append(&s, 0.0, fmt);
            }
        }
    }
    job
}

fn highlight_code_job(ui: &egui::Ui, code: &str, lang: Language) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let mono_font = egui::TextStyle::Monospace.resolve(ui.style());
    let base_color = ui.visuals().text_color();
    let light = !ui.visuals().dark_mode;
    if lang == Language::Plain || code.len() > 64 * 1024 {
        job.append(code, 0.0, egui::TextFormat::simple(mono_font, base_color));
        return job;
    }
    let mut state = LineLexState::default();
    for (idx, line) in code.lines().enumerate() {
        if idx > 0 {
            job.append(
                "\n",
                0.0,
                egui::TextFormat::simple(mono_font.clone(), base_color),
            );
        }
        let spans = tokenize_line_stateful(line, lang, &mut state);
        let mut cursor = 0usize;
        for span in spans {
            if span.range.start > cursor {
                job.append(
                    &line[cursor..span.range.start],
                    0.0,
                    egui::TextFormat::simple(mono_font.clone(), base_color),
                );
            }
            let [r, g, b] = span.kind.rgb_for_theme(light);
            job.append(
                &line[span.range.clone()],
                0.0,
                egui::TextFormat::simple(mono_font.clone(), egui::Color32::from_rgb(r, g, b)),
            );
            cursor = span.range.end;
        }
        if cursor < line.len() {
            job.append(
                &line[cursor..],
                0.0,
                egui::TextFormat::simple(mono_font.clone(), base_color),
            );
        }
    }
    job
}

fn render_markdown(ui: &mut egui::Ui, source: &str) {
    let blocks = parse_markdown_blocks(source);
    if blocks.is_empty() {
        ui.add(egui::Label::new(source).selectable(true).wrap());
        return;
    }
    for block in blocks {
        match block {
            MdBlock::Heading { level, text } => {
                let size = match level {
                    1 => 18.0,
                    2 => 16.0,
                    _ => 14.5,
                };
                ui.add(
                    egui::Label::new(egui::RichText::new(text).strong().size(size))
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Paragraph(text) => {
                ui.add(
                    egui::Label::new(inline_layout_job(ui, &text, None))
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Bullet(text) => {
                ui.add(
                    egui::Label::new(inline_layout_job(ui, &text, Some("• ")))
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Task { checked, text } => {
                let prefix = if checked { "☑ " } else { "☐ " };
                ui.add(
                    egui::Label::new(inline_layout_job(ui, &text, Some(prefix)))
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Ordered { marker, text } => {
                let prefix = format!("{marker} ");
                ui.add(
                    egui::Label::new(inline_layout_job(ui, &text, Some(&prefix)))
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Quote(text) => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.add(
                        egui::Label::new(inline_layout_job(ui, &text, None))
                            .selectable(true)
                            .wrap(),
                    );
                });
            }
            MdBlock::Code { lang, code } => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.weak(if lang.is_empty() { "code" } else { &lang });
                        if ui.small_button("复制代码").clicked() {
                            ui.ctx().copy_text(code.clone());
                        }
                    });
                    let detected = Language::from_fence_tag(&lang).unwrap_or(Language::Plain);
                    ui.add(
                        egui::Label::new(highlight_code_job(ui, &code, detected))
                            .selectable(true)
                            .wrap(),
                    );
                });
            }
            MdBlock::Table { headers, rows } => {
                let mut lines = Vec::with_capacity(rows.len() + 2);
                lines.push(headers.join(" | "));
                lines.push(
                    headers
                        .iter()
                        .map(|_| "---")
                        .collect::<Vec<_>>()
                        .join(" | "),
                );
                for row in rows {
                    lines.push(row.join(" | "));
                }
                ui.add(
                    egui::Label::new(egui::RichText::new(lines.join("\n")).monospace())
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Rule => {
                ui.separator();
            }
        }
    }
}

fn format_approval(approval: &Approval) -> String {
    let mut parts = Vec::new();
    if !approval.summary.is_empty() {
        parts.push(approval.summary.clone());
    }
    if !approval.cwd.is_empty() {
        parts.push(format!("目录：{}", approval.cwd));
    }
    if !approval.command.is_empty() {
        parts.push(format!("$ {}", approval.command));
    }
    if !approval.diff.is_empty() {
        parts.push(approval.diff.clone());
    }
    if parts.is_empty() {
        approval.text.clone()
    } else {
        parts.join("\n\n")
    }
}

fn render_diff_or_mono(ui: &mut egui::Ui, text: &str) {
    let looks_diff = text.lines().any(|l| {
        l.starts_with("--- ")
            || l.starts_with("@@")
            || (l.starts_with('+') && !l.starts_with("+++"))
    });
    if !looks_diff {
        ui.add(
            egui::Label::new(egui::RichText::new(text).monospace())
                .selectable(true)
                .wrap(),
        );
        return;
    }
    let mut job = egui::text::LayoutJob::default();
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let base_color = ui.visuals().text_color();
    for (idx, line) in text.lines().enumerate() {
        if idx > 0 {
            job.append(
                "\n",
                0.0,
                egui::TextFormat::simple(font_id.clone(), base_color),
            );
        }
        let color = if line.starts_with("+++ ") || line.starts_with("--- ") {
            ui.visuals().strong_text_color()
        } else if line.starts_with("@@") {
            egui::Color32::from_rgb(96, 165, 250)
        } else if line.starts_with('+') && !line.starts_with("+++") {
            egui::Color32::from_rgb(74, 222, 128)
        } else if line.starts_with('-') && !line.starts_with("---") {
            egui::Color32::from_rgb(248, 113, 113)
        } else {
            base_color
        };
        job.append(line, 0.0, egui::TextFormat::simple(font_id.clone(), color));
    }
    ui.add(egui::Label::new(job).selectable(true).wrap());
}

fn confine_workspace_target(root: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('~') || trimmed.chars().any(char::is_control) {
        return None;
    }
    let (clean, line, col) = crate::codex_conversation::strip_line_col(trimmed);
    let candidate = Path::new(clean);
    let relative = if candidate.is_absolute() {
        candidate.strip_prefix(root).ok()?
    } else {
        candidate
    };
    let mut normalized = PathBuf::new();
    for comp in relative.components() {
        match comp {
            Component::Normal(part) if part != ".git" => normalized.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if normalized.as_os_str().is_empty() {
        return None;
    }
    let mut out = normalized.to_string_lossy().into_owned();
    if let Some(line) = line {
        out.push_str(&format!(":{line}"));
        if let Some(col) = col {
            out.push_str(&format!(":{col}"));
        }
    }
    Some(out)
}

// Resolve again on submission. A parked image can disappear or be
// replaced by a symlink while another thread or project is active.
fn workspace_image(root: &Path, raw: &str) -> Result<String, String> {
    let outside = || "图片必须位于当前项目目录内。".to_string();
    // The protocol trims attachment paths. Refuse ambiguous input instead
    // of silently attaching a different file with the trimmed name.
    if raw.trim() != raw {
        return Err("图片路径首尾不能包含空白字符。".into());
    }
    let relative = confine_workspace_target(root, raw).ok_or_else(outside)?;
    let file = root
        .join(relative)
        .canonicalize()
        .map_err(|_| "无法读取图片，请检查路径。")?;
    let path = file.to_str().ok_or_else(outside)?;
    if !file.is_file() || confine_workspace_target(root, path).is_none() {
        return Err(outside());
    }
    let ext = file
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if !matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif"
    ) {
        return Err("仅支持附加 PNG/JPEG/WebP/GIF 图片。".into());
    }
    Ok(path.to_owned())
}

fn is_image_path(path: &str) -> bool {
    let (clean, _, _) = crate::codex_conversation::strip_line_col(path);
    clean
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .is_some_and(|ext| {
            matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico" | "tiff"
            )
        })
}

fn file_buttons(
    ui: &mut egui::Ui,
    root: &Path,
    paths: &[String],
    text: &str,
    preview: &mut Option<String>,
) {
    let mut targets = std::collections::HashSet::new();
    let mut chips = Vec::new();
    for raw in paths {
        if let Some(safe) = confine_workspace_target(root, raw) {
            if targets.insert(safe.clone()) {
                chips.push(safe);
            }
        }
    }
    for link in crate::codex_conversation::links(text) {
        if let Some(safe) = confine_workspace_target(root, &link.target) {
            if targets.insert(safe.clone()) {
                chips.push(safe);
            }
        }
    }
    if chips.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        for safe in chips.into_iter().take(16) {
            let short = safe.rsplit('/').next().unwrap_or(&safe);
            let prefix = if is_image_path(&safe) { "▧" } else { "↗" };
            if ui
                .small_button(format!("{prefix} {short}"))
                .on_hover_text(&safe)
                .clicked()
            {
                *preview = Some(safe);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(root: &str, thread: Option<&str>) -> Snapshot {
        Snapshot {
            root: root.into(),
            thread_id: thread.map(str::to_owned),
            ready: true,
            ..Snapshot::default()
        }
    }

    fn message(id: u64, text: &str) -> Entry {
        Entry {
            id,
            kind: "assistant".into(),
            item_type: "agentMessage".into(),
            text: text.into(),
            details: String::new(),
            status: String::new(),
            paths: vec![],
        }
    }

    #[test]
    fn content_search_counts_messages_not_occurrences_or_approvals() {
        let mut state = snapshot("/project", Some("one"));
        let mut tool = message(9, "操作");
        tool.kind = "activity".into();
        tool.details = "运行 中文.Ä 并检查结果".into();
        tool.paths.push("中文.ä.txt".into());
        state.entries = vec![
            message(4, "中文.ä 中文.Ä"),
            message(5, "中文xä"),
            tool,
            Entry {
                paths: vec!["src/中文.Ä.txt".into()],
                ..message(12, "路径")
            },
        ];
        state.status = "中文.Ä".into();
        state.approval = Some(Approval {
            token: 5,
            kind: "command".into(),
            text: "中文.Ä".into(),
            summary: String::new(),
            cwd: state.root.clone(),
            command: String::new(),
            diff: String::new(),
            paths: vec![],
        });
        let mut search = ConversationSearch {
            query: " 中文.ä ".into(),
            ..Default::default()
        };
        search.refresh(&state);
        assert_eq!(
            search.hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
            [4, 9, 12]
        );
        assert_eq!(search.hits[1].found, "中文.Ä");
        assert_eq!(search.hits[2].before, "src/");
        assert!(!idle(&state));
        search.step(true);
        assert_eq!(search.current, 2);
        search.step(false);
        assert_eq!(search.current, 0);
        search.query = "missing".into();
        search.refresh(&state);
        search.step(true);
        assert!(search.hits.is_empty());
        search.query.clear();
        search.refresh(&state);
        assert!(search.pattern.is_none());
        assert_eq!(state.entries.len(), 4);
        assert_eq!(state.approval.unwrap().token, 5);
    }

    #[test]
    fn compose_and_approval_scrollers_reserve_room_above_the_bottom_toolbar() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(620.0, 520.0),
                )),
                ..Default::default()
            },
            |ui| {
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.label("发送");
                    for height in [64.0, 130.0] {
                        let bottom = ui.available_rect_before_wrap().bottom();
                        bottom_scroll(ui, height as u32, height, |ui| {
                            let viewport = ui.max_rect();
                            assert!((viewport.top() - (bottom - height)).abs() < 2.0);
                            ui.label("Long text\n".repeat(60));
                        });
                        assert!(ui.available_rect_before_wrap().bottom() <= bottom - height + 1.0);
                    }
                    assert!(ui.available_height() > 200.0);
                });
            },
        );
        output.textures_delta.clear();
    }

    #[test]
    fn code_snippet_stays_on_the_matching_line() {
        let entry = message(1, "```rust\r\nfn cache_key() {}\r\n```");
        let pattern = regex::Regex::new("cache_key").unwrap();
        let hit = SearchHit::find(0, &entry, &pattern).unwrap();
        assert_eq!(hit.before, "fn ");
        assert_eq!(hit.after, "() {}");
    }

    #[test]
    fn content_search_follows_the_same_message_during_streaming_and_pagination() {
        let mut state = snapshot("/project", Some("one"));
        state.entries = vec![message(1, "tag a"), message(2, "tag b")];
        let mut search = ConversationSearch {
            query: "TAG".into(),
            ..Default::default()
        };
        search.refresh(&state);
        search.step(false);
        state.entries.insert(0, message(3, "older tag"));
        state.revision += 1;
        search.refresh(&state);
        assert_eq!(search.current, 2);
        assert_eq!(search.hits[search.current].id, 2);
        search.reveal = false;
        state.running = true;
        state.entries.push(message(4, "tag c"));
        state.revision += 1;
        search.refresh(&state);
        assert!(!search.reveal, "no forced scroll on a new matching message");
        assert_eq!(search.hits[search.current].id, 2);
        state.entries[2].text = "replaced".into();
        state.revision += 1;
        search.refresh(&state);
        assert_eq!(search.hits[search.current].id, 4);
        assert!(search.reveal);
    }

    #[test]
    fn reading_history_tracks_questions_and_restores_the_live_tail() {
        let mut panel = Panel::default();
        let mut state = Arc::new(snapshot("/project", Some("one")));
        let question = |id| Entry {
            kind: "user".into(),
            ..message(id, "question")
        };
        Arc::make_mut(&mut state).entries = vec![
            question(11),
            message(12, "first"),
            question(2),
            message(3, "second"),
            question(4),
            message(5, "third"),
        ];
        let ctx = egui::Context::default();
        let frame = |panel: &mut Panel, state: &Arc<Snapshot>, wheel: f32| {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(500.0, 170.0),
                )),
                ..Default::default()
            };
            if wheel != 0.0 {
                input
                    .events
                    .push(egui::Event::PointerMoved(egui::pos2(30.0, 30.0)));
                input.events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, wheel),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            ctx.run_ui(input, |ui| {
                panel.search.refresh(state);
                panel.reading.observe(state, !panel.search.query.is_empty());
                panel
                    .reading
                    .show(ui, 0, &state.entries, &mut panel.search, |ui, _, _, _| {
                        ui.allocate_space(egui::vec2(90.0, 64.0));
                    });
            })
            .textures_delta
            .clear();
        };
        frame(&mut panel, &state, 0.0);
        let latest = panel.reading.offset;
        assert!(latest > 0.0 && !panel.reading.paused());
        assert_eq!(panel.reading.neighbors(), (Some(4), None));
        // Even the last question can be selected when it already fits onscreen.
        panel.reading.jump(Some(4));
        frame(&mut panel, &state, 0.0);
        assert_eq!(panel.reading.neighbors(), (Some(2), None));
        panel.reading.jump(Some(2));
        frame(&mut panel, &state, 0.0);
        frame(&mut panel, &state, 0.0);
        let middle = panel.reading.offset;
        assert!(middle > 0.0 && middle < latest);
        assert_eq!(panel.reading.neighbors(), (Some(11), Some(4)));

        panel.search.query = "first".into();
        let page = Arc::make_mut(&mut state);
        page.entries.insert(0, question(15));
        page.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert!(!panel.reading.unseen);
        panel.search.query.clear();
        frame(&mut panel, &state, 0.0);
        let restored = panel.reading.offset;
        assert!(restored > middle);
        assert_eq!(restored, panel.reading.questions[2].1);
        assert_eq!(panel.reading.neighbors(), (Some(11), Some(4)));

        let stream = Arc::make_mut(&mut state);
        stream.entries.last_mut().unwrap().text = "delta".into();
        stream.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert!(panel.reading.unseen);
        assert_eq!(panel.reading.offset, restored);
        panel.reading.jump(None);
        frame(&mut panel, &state, 0.0);
        assert!(!panel.reading.paused() && !panel.reading.unseen);
        frame(&mut panel, &state, 4.0);
        assert!(panel.reading.away);
        let before = panel.reading.offset;
        let stream = Arc::make_mut(&mut state);
        stream.entries.push(message(6, "more"));
        stream.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert_eq!(panel.reading.offset, before);
        assert!(panel.reading.unseen);
        panel.reading.jump(None);
        frame(&mut panel, &state, 0.0);
        assert!(!panel.reading.paused() && !panel.reading.unseen);
        assert!(panel.reading.offset > latest);

        // Pending echoes cannot be jumped to or announce new output.
        let pending = Arc::make_mut(&mut state);
        pending.entries.push(question(0));
        pending.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert_eq!(panel.reading.neighbors(), (Some(4), None));
        let before_search = panel.reading.offset;
        panel.search.query = "first".into();
        frame(&mut panel, &state, 0.0);
        let reject = Arc::make_mut(&mut state);
        reject.entries.pop();
        reject.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert!(!panel.reading.unseen);
        let reply = Arc::make_mut(&mut state);
        reply.entries.extend([question(7), message(8, "answer")]);
        reply.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert!(panel.reading.unseen);
        assert_eq!(panel.reading.offset, before_search);
        panel.search.query.clear();
        frame(&mut panel, &state, 0.0);
        assert!(!panel.reading.paused() && !panel.reading.unseen);
        assert!(panel.reading.offset > before_search);
        assert_eq!(panel.reading.neighbors(), (Some(7), None));
    }

    #[test]
    fn changing_thread_or_root_restores_only_its_own_draft_and_attachments() {
        let mut panel = Panel::default();
        let mut first = snapshot("/alpha", Some("same-id"));
        panel.sync_snapshot(&first);
        panel.draft.input = "draft alpha".into();
        panel.draft.image_draft = "next.png".into();
        panel.draft.attached_images.push("/alpha/a.png".into());
        panel.search.query = "private search".into();
        panel.reading.jump(Some(42));
        panel.reading.unseen = true;
        let epoch = panel.editor_epoch;
        panel.pending_revision = Some(first.revision);
        assert!(!panel.sync_snapshot(&first));
        assert!(panel.pending_revision.is_some());
        first.revision += 1;
        first.error = Some("resume failed".into());
        assert!(!panel.sync_snapshot(&first));
        assert!(panel.pending_revision.is_none());
        assert_eq!(panel.editor_epoch, epoch);
        assert_eq!(panel.search.query, "private search");
        assert_eq!(panel.reading.selected, Some(42));
        let other = snapshot("/alpha", Some("other"));
        let new = snapshot("/alpha", None);
        let beta = snapshot("/beta", Some("same-id"));
        for (state, text) in [(&other, "other"), (&new, "new"), (&beta, "beta")] {
            assert!(panel.sync_snapshot(state));
            assert!(panel.draft.is_empty());
            assert!(panel.search.query.is_empty());
            assert!(!panel.reading.paused() && !panel.reading.unseen);
            panel.draft.input = text.into();
        }
        panel.disconnect();
        assert!(panel.draft.is_empty());
        panel.sync_snapshot(&first);
        assert_ne!(panel.editor_epoch, epoch);
        assert_eq!(panel.draft.input, "draft alpha");
        assert_eq!(panel.draft.image_draft, "next.png");
        assert_eq!(panel.draft.attached_images, ["/alpha/a.png"]);
        for (state, text) in [(&other, "other"), (&new, "new"), (&beta, "beta")] {
            panel.sync_snapshot(state);
            assert_eq!(panel.draft.input, text);
            assert!(panel.draft.attached_images.is_empty());
        }
    }

    #[test]
    fn failed_or_stale_submission_keeps_the_text_and_cannot_send_to_another_owner() {
        let shown = snapshot("/alpha", Some("one"));
        let mut draft = Draft {
            input: "hello".into(),
            ..Default::default()
        };
        for latest in [
            snapshot("/alpha", Some("two")),
            snapshot("/beta", Some("one")),
            Snapshot {
                running: true,
                ..shown.clone()
            },
            Snapshot {
                approvals_pending: 1,
                ..shown.clone()
            },
            Snapshot {
                revision: 3,
                ..shown.clone()
            },
        ] {
            assert!(draft
                .submit(&shown, &latest, |_, _| panic!("stale send"))
                .is_err());
            assert_eq!(draft.input, "hello");
        }
        assert!(draft
            .submit(&shown, &shown, |_, _| Err("busy".into()))
            .is_err());
        assert_eq!(draft.input, "hello");
        draft
            .submit(&shown, &shown, |text, images| {
                assert_eq!(text, "hello");
                assert!(images.is_empty());
                Ok(())
            })
            .unwrap();
        assert!(draft.input.is_empty());
        assert!(
            !draft.is_empty(),
            "unconfirmed submissions prevent archiving"
        );
    }

    #[test]
    fn cancelled_thread_start_restores_the_unsent_draft_without_an_error() {
        let mut state = snapshot("/project", None);
        let mut draft = Draft {
            input: "未发出的首条消息".into(),
            ..Default::default()
        };
        draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        state.running = true;
        state.revision += 1;
        draft.observe_send(&state);
        assert!(draft.input.is_empty());
        state.running = false;
        state.revision += 1;
        draft.observe_send(&state);
        assert_eq!(draft.input, "未发出的首条消息");
        assert!(draft.pending.is_none());
    }

    #[test]
    fn interrupted_turn_without_confirmation_keeps_text_and_images_for_manual_review() {
        for followup in [false, true] {
            let mut state = snapshot("/project", Some("one"));
            let mut draft = Draft {
                pending: Some(Submission {
                    revision: state.revision,
                    last_user_id: 4,
                    message: Message {
                        text: "original".into(),
                        images: vec!["/project/original.png".into()],
                    },
                }),
                ..Default::default()
            };
            state.running = true;
            state.revision += 1;
            for id in [4, 0] {
                state.entries.push(Entry {
                    kind: "user".into(),
                    ..message(id, "original")
                });
            }
            draft.observe_send(&state);
            assert!(draft.pending.is_some());
            if followup {
                draft.input = "new draft".into();
                draft.attached_images.push("/project/new.png".into());
            }
            state.running = false;
            state.status = "Stopped".into();
            state.entries.pop();
            state.revision += 1;
            draft.observe_send(&state);
            draft.observe_send(&state);
            assert!(draft.pending.is_none());
            assert_eq!(draft.stashed.len(), 1);
            assert!(!draft.is_empty(), "unconfirmed messages block archiving");
            if followup {
                assert_eq!(draft.input, "new draft");
                assert_eq!(draft.attached_images, ["/project/new.png"]);
            } else {
                assert!(draft.input.is_empty() && draft.attached_images.is_empty());
            }
            draft.swap_stashed();
            assert_eq!(draft.input, "original");
            assert_eq!(draft.attached_images, ["/project/original.png"]);
            if followup {
                draft.swap_stashed();
                assert_eq!(draft.input, "new draft");
                assert_eq!(draft.attached_images, ["/project/new.png"]);
            }
        }
    }

    #[test]
    fn interrupted_turn_with_confirmed_user_never_offers_a_duplicate() {
        let mut state = snapshot("/project", Some("one"));
        let mut draft = Draft {
            input: "sent".into(),
            ..Default::default()
        };
        draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        state.revision += 1;
        state.status = "Stopped".into();
        state.entries.push(Entry {
            kind: "user".into(),
            ..message(5, "sent")
        });
        draft.observe_send(&state);
        assert!(draft.is_empty());
    }

    #[test]
    fn successful_turn_without_user_echo_does_not_create_a_recovery_draft() {
        let mut state = snapshot("/project", Some("one"));
        let mut draft = Draft {
            input: "sent".into(),
            ..Default::default()
        };
        draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        state.revision += 1;
        state.status = "Ready".into();
        state.entries.push(message(5, "reply"));
        draft.observe_send(&state);
        assert!(draft.is_empty());
    }

    #[test]
    fn ime_and_find_focus_take_priority_over_submit() {
        use egui::{Event, ImeEvent, Key, Modifiers};
        let ctx = egui::Context::default();
        let editor = egui::Id::new("editor");
        let find = egui::Id::new("find");
        let ctrl = |key| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::CTRL,
        };
        let mut composing = false;
        let mut search = ConversationSearch::default();
        let state = snapshot("/project", Some("one"));
        let mut draft = String::new();
        let mut frame = |mut events: Vec<Event>, focus| {
            for key in [Key::Enter, Key::F] {
                events.push(Event::Key {
                    key,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: Modifiers::CTRL,
                });
            }
            let mut command = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    if let Some(id) = focus {
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                    let busy = ui.input(|i| ime_owns_keys(&mut composing, &i.events));
                    command = panel_command(ui.ctx(), editor, find, busy);
                    search.controls(ui, &state, find, busy, &mut ConversationReading::default());
                    ui.add(egui::TextEdit::multiline(&mut draft).id(editor));
                },
            );
            output.textures_delta.clear();
            command
        };
        assert_eq!(frame(vec![ctrl(Key::Enter)], Some(editor)), None);
        assert_eq!(frame(vec![ctrl(Key::Enter)], None), Some(Key::Enter));
        let preedit = ImeEvent::Preedit {
            text: "ni".into(),
            active_range_chars: None,
        };
        assert_eq!(frame(vec![Event::Ime(preedit), ctrl(Key::F)], None), None);
        assert_eq!(frame(vec![ctrl(Key::Enter)], None), None);
        assert_eq!(
            frame(
                vec![Event::Ime(ImeEvent::Commit("你".into())), ctrl(Key::Enter)],
                None
            ),
            None
        );
        assert_eq!(
            frame(vec![ctrl(Key::Enter), ctrl(Key::F)], None),
            Some(Key::F)
        );
        assert_eq!(frame(vec![ctrl(Key::Enter)], None), None);
    }

    #[test]
    fn rejected_first_turn_restores_original_message_after_thread_assignment() {
        let mut panel = Panel::default();
        let mut state = snapshot("/project", None);
        panel.sync_snapshot(&state);
        panel.draft.pending = Some(Submission {
            revision: state.revision,
            last_user_id: 0,
            message: Message {
                text: "original".into(),
                images: vec!["/project/sample.png".into()],
            },
        });
        state.thread_id = Some("assigned".into());
        state.running = true;
        state.revision += 1;
        state.entries.push(Entry {
            kind: "user".into(),
            ..message(0, "original")
        });
        panel.sync_snapshot(&state);
        assert!(panel.draft.pending.is_some());
        state.running = false;
        state.revision += 1;
        state.error = Some("turn/start rejected".into());
        state.entries.clear();
        panel.sync_snapshot(&state);
        assert_eq!(panel.draft.input, "original");
        assert_eq!(panel.draft.attached_images, ["/project/sample.png"]);
        panel.sync_snapshot(&snapshot("/project", None));
        assert!(panel.draft.is_empty());
        panel.sync_snapshot(&state);
        assert_eq!(panel.draft.input, "original");
    }

    #[test]
    fn late_rejection_never_overwrites_a_followup_or_replays_an_accepted_message() {
        let mut state = snapshot("/project", Some("one"));
        let user = |id| Entry {
            kind: "user".into(),
            ..message(id, "repeated prompt")
        };
        state.entries.push(user(4));
        let mut draft = Draft {
            input: "repeated prompt".into(),
            ..Default::default()
        };
        draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        draft.input = "new draft".into();
        draft.attached_images.push("/project/new.png".into());
        state.revision += 1;
        state.error = Some("rejected".into());
        draft.observe_send(&state);
        assert_eq!(draft.input, "new draft");
        draft.swap_stashed();
        assert_eq!(draft.input, "repeated prompt");
        assert!(draft.attached_images.is_empty());
        draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        state.revision += 1;
        state.entries.push(user(5));
        draft.observe_send(&state);
        assert!(draft.pending.is_none());
        draft.swap_stashed();
        assert_eq!(draft.input, "new draft");
        assert_eq!(draft.attached_images, ["/project/new.png"]);
        assert!(draft.stashed.is_empty());
    }

    #[test]
    fn restored_image_is_rechecked_if_it_becomes_an_external_symlink() {
        use std::fs;
        let base = std::env::temp_dir().join(format!("ember-ide-{}", uuid::Uuid::new_v4()));
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let image = root.join("image.png");
        fs::write(&image, b"test").unwrap();
        for ambiguous in ["image.png ", " image.png", "image.png\u{3000}"] {
            assert!(workspace_image(&root, ambiguous).is_err());
        }
        let mut draft = Draft {
            input: "task".into(),
            attached_images: vec![workspace_image(&root, "image.png").unwrap()],
            ..Default::default()
        };
        fs::remove_file(&image).unwrap();
        let external = base.join("other.png");
        fs::write(&external, b"other").unwrap();
        std::os::unix::fs::symlink(&external, &image).unwrap();
        let state = snapshot(root.to_str().unwrap(), None);
        let result = draft.submit(&state, &state, |_, _| panic!("external image sent"));
        fs::remove_dir_all(base).unwrap();
        assert!(result.is_err());
        assert_eq!(draft.input, "task");
        assert_eq!(draft.attached_images.len(), 1);
    }

    #[test]
    fn opening_a_project_requires_an_explicit_launch_and_close_retains_the_draft() {
        let mut panel = Panel::default();
        panel.open(Some("/tmp/project".into()));
        assert!(panel.open);
        assert!(panel.client.is_none());
        assert_eq!(panel.root, "/tmp/project");
        let a = snapshot("/tmp/project", None);
        panel.sync_snapshot(&a);
        panel.draft.input = "中文任务\n保留第二行".into();
        panel.close();
        assert!(!panel.open);
        assert!(panel.client.is_none());
        panel.open(Some("/tmp/other".into()));
        assert_eq!(panel.root, "/tmp/other");
        panel.sync_snapshot(&snapshot("/tmp/other", None));
        assert!(panel.draft.is_empty());
        panel.sync_snapshot(&a);
        assert_eq!(panel.draft.input, "中文任务\n保留第二行");
    }

    #[test]
    fn failed_actions_remain_visible_until_a_successful_action() {
        let mut panel = Panel::default();
        panel.accept(Err("Codex unavailable".into()));
        assert_eq!(panel.error.as_deref(), Some("Codex unavailable"));
        panel.accept(Ok(()));
        assert!(panel.error.is_none());
    }

    #[test]
    fn preview_targets_stay_confined_to_the_project_root() {
        let root = Path::new("/work/project");
        assert_eq!(
            confine_workspace_target(root, "src/main.rs:12:4").as_deref(),
            Some("src/main.rs:12:4")
        );
        assert_eq!(
            confine_workspace_target(root, "/work/project/images/a.png").as_deref(),
            Some("images/a.png")
        );
        for bad in [
            "../secret.txt",
            "/etc/passwd",
            "~/.ssh/id_rsa",
            ".git/config",
            "/work/other/a.rs",
        ] {
            assert!(confine_workspace_target(root, bad).is_none(), "{bad}");
        }
    }
}
