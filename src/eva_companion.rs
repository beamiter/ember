//! One window-level shared Eva overlay. No terminal bytes or scrollback writes.
use crate::eva_native_trace::{self as native_trace, Metric, Motion};
use crate::eva_task_attention::{self as task_attention, Item as AttentionItem};
use companion_host::{self as host, atlas, Request, RetirementCapability, SharedHost};
use egui::{FontId, RichText, Ui};
use host::{
    conversation_switch::ProjectConversationSwitch,
    provider::{CloudMode, ModelRole},
    work_card::{self, ConversationTransferView, DialogueStatus, ReplyPart},
};
use jterm_core::{
    agent_task::{AgentTask, TaskId},
    agent_workspace::WorkspaceRow,
};
use std::time::Instant;

pub(crate) const CARD_LAYER_ID: &str = "eva-companion-card";
pub(crate) const CONTEXT_EXCERPT_BYTES: usize = 4096;
const FAILED_OUTPUT_SOURCE: &str = "failed-output";

#[derive(Default)]
struct SelectionGrantPending(Option<(host::ContextRef, Option<String>)>);
impl SelectionGrantPending {
    fn begin(&mut self, context: host::ContextRef) {
        self.0 = Some((context, None));
    }
    fn ordinary_send(&mut self, context: &host::ContextRef, turn: &str) {
        if let Some((scope, expected)) = self.0.as_mut().filter(|(scope, _)| scope == context) {
            let _ = scope;
            if expected.is_none() {
                *expected = Some(turn.into());
            }
        }
    }
    fn observe(
        &mut self,
        context: &host::ContextRef,
        turn: Option<&str>,
        expires_ms: Option<u64>,
    ) -> bool {
        let Some((scope, expected)) = &self.0 else {
            return true;
        };
        if scope == context
            && expected
                .as_deref()
                .is_some_and(|expected| Some(expected) == turn)
            && expires_ms.is_some_and(|milliseconds| milliseconds > 0)
        {
            self.0 = None;
            return true;
        }
        false
    }
    fn pending(&self) -> bool {
        self.0.is_some()
    }
    fn clear(&mut self) {
        self.0 = None;
    }
}

fn plan_draft_allowed(dialogue_pending: bool, selection_active: bool) -> bool {
    !dialogue_pending && !selection_active
}

fn is_failed_output(source: &str) -> bool {
    source
        .strip_prefix(FAILED_OUTPUT_SOURCE)
        .is_some_and(|suffix| suffix.starts_with('-'))
}

struct NativeCandidate {
    body: Option<host::Token>,
    clear: bool,
    dialogue: Option<String>,
    notice: Option<String>,
    trace: Option<native_trace::Frame>,
}

struct MemoryEditTarget {
    scope: host::MemoryScope,
    key: String,
    revision: u64,
    expires_at: Option<u64>,
    kind: Option<host::MemoryManagementKind>,
}

type DraftScope = (String, Option<String>, Option<String>);

fn draft_scope(context: &host::ContextRef) -> DraftScope {
    (
        context.pane_id.clone(),
        context.task_id.clone(),
        context.project_id.clone(),
    )
}

#[derive(Default)]
struct DialogueEditorScope {
    revision: u64,
    retry_active: bool,
}

impl DialogueEditorScope {
    fn retire(&mut self, draft: &mut String) {
        // egui saves undo state on the widget ID, separate from the text.
        self.revision = self.revision.saturating_add(1);
        if std::mem::take(&mut self.retry_active) {
            draft.clear();
        }
    }
}

#[cfg(target_os = "linux")]
struct WaylandOwnerRegistration {
    // Release the guest's event queue before the retained winit owner.
    guest: host::wayland_owner::GuestRegistration,
    window: std::sync::Arc<winit::window::Window>,
    retry_at: Option<Instant>,
}

#[cfg(target_os = "linux")]
struct X11OwnerRegistration {
    window: std::sync::Arc<winit::window::Window>,
    xid: u32,
    mapped: bool,
    startup: Option<host::NativeX11Startup>,
}

// Replies are queued before this ready-event wake. A nonzero delay schedules
// one root pass without egui's additional immediate-settle repaint.
fn wake_shared_host(ctx: &egui::Context) {
    ctx.request_repaint_after_for(std::time::Duration::from_millis(1), egui::ViewportId::ROOT);
}

#[derive(PartialEq)]
struct BodyStyle {
    glyph_revision: u64,
    contrast: bool,
    dark: bool,
    scale: u32,
    text: egui::Color32,
}

pub(crate) struct EvaHost {
    runtime: Option<SharedHost>,
    materials: crate::eva_workspace_materials::Materials,
    #[cfg(target_os = "linux")]
    wayland_owner: Option<WaylandOwnerRegistration>,
    #[cfg(target_os = "linux")]
    x11_owner: Option<X11OwnerRegistration>,
    enabled: Option<bool>,
    close_requested: bool,
    close_paused_for_work: bool,
    close_ui_revision: u64,
    close_cancelled: bool,
    cancel_key: host::CancelKeyLease,
    card_cancel_key: host::CancelKeyLease,
    card_preedit: bool,
    force_close: bool,
    terminal_work_confirmed: bool,
    born: Instant,
    reduced_motion: bool,
    high_contrast: bool,
    quiet: bool,
    night: bool,
    memory_retrieval: Vec<host::MemoryScope>,
    memory_retrieval_until: Option<Instant>,
    pose_key: Option<(atlas::Pose, Option<host::TaskStatus>)>,
    visual_token: Option<host::Token>,
    last_frame_at: Instant,
    card: bool,
    card_settings: bool,
    card_focus_chat: bool,
    skin: atlas::Skin,
    motion: atlas::Motion,
    mouse_follow: host::mouse_follow::MouseFollow,
    geometry: Option<host::Rect>,
    focus: Option<bool>,
    input: Option<(bool, bool)>,
    painted_pass: Option<u64>,
    confirmed_body: Option<host::Token>,
    native_candidates: std::collections::BTreeMap<u64, NativeCandidate>,
    trace: native_trace::Trace,
    revision: u64,
    admission_generation: u64,
    work_card_withdrawal: u64,
    plans: host::plan_work_card::PlanWorkCard,
    plan_draft: Option<host::plan_draft::PlanDraft>,
    plan_pane: crate::eva_plan_card::PlanPane,
    task: Option<(String, u64, host::TaskStatus)>,
    anchor: Option<(String, String)>,
    context: Option<host::ContextRef>,
    context_source_revision: u64,
    #[cfg(not(feature = "eva-handoff-recovery"))]
    task_projects: std::collections::HashMap<TaskId, String>,
    attention_items: Vec<AttentionItem>,
    attention_reveal: bool,
    attention_preview: Option<String>,
    attention_review: Option<AttentionItem>,
    attention_open: Option<AttentionItem>,
    project_conversations: std::collections::BTreeMap<String, String>,
    project_conversation_draft: String,
    capture_requested: Option<(host::ContextRef, bool)>,
    selection_request: Option<(String, String, bool)>,
    selection_review: Option<host::SelectionEvidence>,
    selection_once: bool,
    approved_selection: Option<host::SelectionEvidence>,
    conversation_source: Option<host::SelectionEvidence>,
    dialogue_draft: String,
    dialogue_editor_scope: DialogueEditorScope,
    dialogue_keys: crate::ai_chat_panel::ComposerKeys,
    scoped_drafts: std::collections::BTreeMap<DraftScope, String>,
    dialogue_turn: Option<(String, host::ContextRef)>,
    dialogue_save: host::DialogueSave,
    dialogue_text: String,
    earlier_replies: std::collections::VecDeque<String>,
    dialogue_has_private_source: bool,
    dialogue_status: DialogueStatus,
    conversation_requested: Option<host::ContextRef>,
    conversation_id: Option<String>,
    project_switch: ProjectConversationSwitch,
    project_return: Option<host::ContextRef>,
    conversation_paused: bool,
    conversation_selection_until: Option<Instant>,
    selection_grant_pending: SelectionGrantPending,
    conversation_history: Option<(usize, Vec<host::HistorySource>, Vec<String>)>,
    conversation_transfer: ConversationTransferView,
    provider_inspected: Option<u64>,
    provider_notice: Option<&'static str>,
    model_role: ModelRole,
    dialogue_displayed: bool,
    dialogue_display_pending: Option<(String, u64)>,
    /// A proactive notice drawn in this pass; acknowledged once presented.
    notice_display_pending: Option<(String, u64)>,
    /// Local request error, shown until the history view changes.
    history_error: Option<(String, u64)>,
    history_text: Option<(u64, String)>,
    voice_text_error: Option<(String, u64)>,
    memory_entries: Vec<host::MemoryManagementEntry>,
    memory_managed_scope: Option<host::MemoryScope>,
    memory_scope_review: Option<(host::ContextRef, host::MemoryScope, String, String)>,
    task_scopes: Vec<host::TaskScopeInfo>,
    stored_scopes: Vec<host::MemoryScope>,
    next_stored_scope: Option<String>,
    next_task_scope: Option<String>,
    archive_scope_input: String,
    archive_scope_project: bool,
    memory_review: Option<(host::ContextRef, host::MemoryReview)>,
    memory_kind: host::MemoryManagementKind,
    memory_review_kind: Option<host::MemoryManagementKind>,
    memory_typed_pending: Option<(
        host::ContextRef,
        host::MemoryChange,
        host::MemoryManagementKind,
    )>,
    memory_key: String,
    memory_value: String,
    memory_query: String,
    memory_confidence: String,
    memory_half_life_days: String,
    memory_global: bool,
    memory_project: bool,
    memory_paused: bool,
    memory_next: Option<i64>,
    memory_edit_target: Option<MemoryEditTarget>,
    memory_status: String,
    body: host::expressions::LiveBody,
    metrics: crate::eva_glyphs::GridMetrics,
    cache: Option<(BodyStyle, std::sync::Arc<egui::Galley>)>,
    preview_cache: Option<(String, std::sync::Arc<egui::Galley>)>,
    expression: Option<(host::expressions::Playback, Instant)>,
    expression_galley: Option<(
        std::sync::Arc<host::expressions::StageFrame>,
        u32,
        u32,
        std::sync::Arc<egui::Galley>,
    )>,
}
impl Default for EvaHost {
    fn default() -> Self {
        Self {
            runtime: None,
            materials: Default::default(),
            #[cfg(target_os = "linux")]
            wayland_owner: None,
            #[cfg(target_os = "linux")]
            x11_owner: None,
            enabled: None,
            close_requested: false,
            close_paused_for_work: false,
            close_ui_revision: 0,
            close_cancelled: false,
            cancel_key: Default::default(),
            card_cancel_key: Default::default(),
            card_preedit: false,
            force_close: false,
            terminal_work_confirmed: false,
            born: Instant::now(),
            reduced_motion: false,
            high_contrast: false,
            quiet: false,
            night: false,
            memory_retrieval: Vec::new(),
            memory_retrieval_until: None,
            pose_key: None,
            visual_token: None,
            last_frame_at: Instant::now(),
            card: false,
            card_settings: false,
            card_focus_chat: false,
            skin: atlas::Skin::Cat,
            motion: atlas::Motion::Calm,
            mouse_follow: Default::default(),
            geometry: None,
            focus: None,
            input: None,
            painted_pass: None,
            confirmed_body: None,
            native_candidates: Default::default(),
            trace: Default::default(),
            revision: 0,
            admission_generation: 0,
            work_card_withdrawal: 0,
            plans: Default::default(),
            plan_draft: None,
            plan_pane: Default::default(),
            task: None,
            anchor: None,
            context: None,
            context_source_revision: 0,
            #[cfg(not(feature = "eva-handoff-recovery"))]
            task_projects: Default::default(),
            attention_items: Vec::new(),
            attention_reveal: false,
            attention_preview: None,
            attention_review: None,
            attention_open: None,
            project_conversations: Default::default(),
            project_conversation_draft: String::new(),
            capture_requested: None,
            selection_request: None,
            selection_review: None,
            selection_once: false,
            approved_selection: None,
            conversation_source: None,
            dialogue_draft: String::new(),
            dialogue_editor_scope: Default::default(),
            dialogue_keys: Default::default(),
            scoped_drafts: Default::default(),
            dialogue_turn: None,
            dialogue_save: Default::default(),
            dialogue_text: String::new(),
            earlier_replies: Default::default(),
            dialogue_has_private_source: false,
            dialogue_status: DialogueStatus::READY,
            conversation_requested: None,
            conversation_id: None,
            project_switch: Default::default(),
            project_return: None,
            conversation_paused: false,
            conversation_selection_until: None,
            selection_grant_pending: Default::default(),
            conversation_history: None,
            conversation_transfer: Default::default(),
            provider_inspected: None,
            provider_notice: None,
            model_role: ModelRole::Work,
            dialogue_displayed: false,
            dialogue_display_pending: None,
            notice_display_pending: None,
            history_error: None,
            history_text: None,
            voice_text_error: None,
            memory_entries: vec![],
            memory_managed_scope: None,
            memory_scope_review: None,
            task_scopes: vec![],
            stored_scopes: vec![],
            next_stored_scope: None,
            next_task_scope: None,
            archive_scope_input: String::new(),
            archive_scope_project: false,
            memory_review: None,
            memory_kind: host::MemoryManagementKind::Note,
            memory_review_kind: None,
            memory_typed_pending: None,
            memory_key: String::new(),
            memory_value: String::new(),
            memory_query: String::new(),
            memory_confidence: String::new(),
            memory_half_life_days: String::new(),
            memory_global: false,
            memory_project: false,
            memory_paused: false,
            memory_next: None,
            memory_edit_target: None,
            memory_status: String::new(),
            body: Default::default(),
            metrics: Default::default(),
            cache: None,
            preview_cache: None,
            expression: None,
            expression_galley: None,
        }
    }
}
impl EvaHost {
    /// Claim the complete shortcut batch before the terminal encodes it.
    /// X11 can deliver the printable E separately from its modified key event.
    pub(crate) fn route_card_shortcut(
        &mut self,
        ctx: &egui::Context,
        events: &mut Vec<egui::Event>,
        card_owns_keyboard: bool,
        palette_owns_keyboard: bool,
    ) -> bool {
        if !self.enabled() {
            return false;
        }
        if self.expression.is_some() {
            let focused = ctx.input(|input| input.focused);
            let escape = events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::Escape,
                        pressed: true,
                        ..
                    }
                )
            });
            if escape {
                self.card_cancel_key.press(true, false);
            }
            if !focused || escape {
                self.expression = None;
                self.expression_galley = None;
            }
            events.clear();
            ctx.input_mut(|input| {
                input.events.retain(|event| {
                    !matches!(
                        event,
                        egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Ime(_)
                    )
                })
            });
            return !focused || escape;
        }
        let open_before = self.card;
        let popup_open = egui::Popup::is_any_open(ctx);
        let focused = ctx.input(|input| input.focused);
        let card_owns_keyboard = card_owns_keyboard && !palette_owns_keyboard;
        self.card_preedit &= card_owns_keyboard;
        let mut escape_claimed = false;
        events.retain(|event| {
            match event {
                egui::Event::WindowFocused(false) => {
                    self.card_cancel_key.focus_lost();
                    self.card_preedit = false;
                }
                egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) if card_owns_keyboard => {
                    self.card_preedit = !text.is_empty();
                }
                egui::Event::Ime(egui::ImeEvent::Commit(_)) if card_owns_keyboard => {
                    self.card_preedit = false;
                }
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed: true,
                    repeat,
                    modifiers,
                    ..
                } if !palette_owns_keyboard => {
                    match self.card_cancel_key.press(
                        self.card
                            && card_owns_keyboard
                            && !popup_open
                            && !self.card_preedit
                            && modifiers.is_none(),
                        *repeat,
                    ) {
                        host::CancelKeyAction::Cancel => {
                            if self.card_settings {
                                self.show_card_settings(false);
                                self.card_focus_chat = true;
                            } else {
                                self.toggle_card();
                            }
                            escape_claimed = true;
                            return false;
                        }
                        host::CancelKeyAction::Suppress => {
                            escape_claimed = true;
                            return false;
                        }
                        host::CancelKeyAction::Pass => {}
                    }
                }
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed: false,
                    ..
                } if self.card_cancel_key.release(focused) && !palette_owns_keyboard => {
                    escape_claimed = true;
                    return false;
                }
                _ => {}
            }
            true
        });
        if escape_claimed {
            ctx.input_mut(|input| {
                input.events.retain(|event| {
                    !matches!(
                        event,
                        egui::Event::Key {
                            key: egui::Key::Escape,
                            ..
                        }
                    )
                });
            });
        }
        let toggle = !palette_owns_keyboard
            && events.iter().any(|event| {
                matches!(event,
            egui::Event::Key { key: egui::Key::E, pressed: true, repeat: false, modifiers, .. }
                if modifiers.alt && modifiers.shift && !modifiers.ctrl && !modifiers.command)
            });
        if toggle {
            self.toggle_card();
            self.card_focus_chat = self.card;
            let claimed = |event: &egui::Event| {
                matches!(event,
                egui::Event::Key { key: egui::Key::E, modifiers, .. } if modifiers.alt && modifiers.shift)
                    || matches!(event, egui::Event::Text(value) if value == "E" || value == "e")
            };
            events.retain(|event| !claimed(event));
            ctx.input_mut(|input| input.events.retain(|event| !claimed(event)));
        }
        open_before && !self.card
    }

    pub(crate) fn card_owns_input(&self) -> bool {
        self.enabled() && self.card
    }

    pub(crate) fn card_has_preedit(&self) -> bool {
        self.card_preedit
    }

    pub(crate) fn toggle_card(&mut self) {
        self.card = !self.card;
        if !self.card {
            if let Some(runtime) = self.runtime.as_mut() {
                self.materials.cancel(runtime);
            }
            self.trace.close_card();
        }
        self.card_settings = false;
        self.card_focus_chat = false;
        self.card_preedit = false;
        self.attention_reveal = false;
        self.conversation_requested = None;
        self.attention_review = None;
        self.dialogue_keys = Default::default();
    }

    fn show_card_settings(&mut self, settings: bool) {
        if self.card_settings != settings {
            self.card_settings = settings;
            self.card_preedit = false;
            self.dialogue_keys = Default::default();
        }
    }

    pub(crate) fn open_palette_chat(&mut self, reveal_attention: bool) {
        if !self.card {
            self.toggle_card();
        }
        self.show_card_settings(false);
        self.card_focus_chat = true;
        self.attention_reveal |= reveal_attention;
    }

    pub(crate) fn queue_selection_review(&mut self, one_use: bool) -> Result<(), &'static str> {
        if self.dialogue_status.pending() {
            return Err("Finish the current Eva reply before reviewing a selection.");
        }
        let Some(context) = self.context.clone() else {
            return Err("Open Eva in this pane before reviewing a selection.");
        };
        self.capture_requested = Some((context, one_use));
        Ok(())
    }

    pub(crate) fn pause_cloud(&mut self, ctx: &egui::Context) -> Result<(), &'static str> {
        self.runtime(ctx).set_cloud_mode(CloudMode::Local)
    }

    pub(crate) fn begin_trace_draw(&self) {
        self.trace.begin_draw();
    }

    pub(crate) fn trace_topbar(&self, clicked: bool, visible: bool) {
        if !self.card || !self.trace.enabled() {
            return;
        }
        if clicked {
            self.trace.arm(Metric::Click, 1);
            self.trace.arm(Metric::CardOpened, 1);
        }
        if visible {
            self.trace.drawn(Metric::Click, 1);
        }
    }

    pub(crate) fn set_task_attention(
        &mut self,
        rows: Vec<(TaskId, WorkspaceRow)>,
        tasks: &[AgentTask],
    ) {
        #[cfg(not(feature = "eva-handoff-recovery"))]
        self.task_projects
            .retain(|id, _| tasks.iter().any(|task| task.id == *id));
        self.attention_items = task_attention::ordered(
            rows.iter()
                .filter_map(|(id, row)| {
                    #[cfg(feature = "eva-handoff-recovery")]
                    let project = tasks
                        .iter()
                        .find(|task| task.id == *id)
                        .and_then(|task| task.eva_handoff.as_ref())
                        .and_then(|binding| binding.project_id.as_deref());
                    #[cfg(not(feature = "eva-handoff-recovery"))]
                    let project = self.task_projects.get(id).map(String::as_str);
                    task_attention::for_row(row, Some(self.context.as_ref()?), project)
                })
                .collect(),
        );
        self.attention_review = self.attention_review.take().filter(|selected| {
            self.attention_items
                .iter()
                .any(|row| row.same_destination(selected))
        });
        self.attention_preview = self.attention_review.as_ref().and_then(|selected| {
            rows.iter()
                .find(|(id, row)| *id == selected.task_id && row.id == selected.conversation)
                .map(|(_, row)| {
                    let state = row.presentation();
                    [state.task_label, state.validation_label]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · ")
                })
        });
    }

    pub(crate) fn take_attention_open(&mut self) -> Option<AttentionItem> {
        self.attention_open.take()
    }

    /// The next approved agent handoff for the task composer.
    pub(crate) fn take_handoff(&mut self) -> Option<host::AgentHandoff> {
        self.runtime.as_mut()?.take_handoff()
    }
    pub(crate) fn handoff_opened(&mut self, operation_id: &str) {
        if let Some(r) = self.runtime.as_mut() {
            r.handoff_opened(operation_id);
        }
    }
    pub(crate) fn handoff_closed(&mut self, operation_id: &str) {
        if let Some(r) = self.runtime.as_mut() {
            r.handoff_closed(operation_id);
        }
    }
    pub(crate) fn handoff_unavailable(&mut self, operation_id: &str, reason: &str) {
        if let Some(r) = self.runtime.as_mut() {
            r.handoff_unavailable(operation_id, reason);
        }
    }
    pub(crate) fn handoff_created(&mut self, operation_id: &str, task_id: TaskId) {
        if let Some(r) = self.runtime.as_mut() {
            #[cfg(not(feature = "eva-handoff-recovery"))]
            if let Some(project) = r
                .handoffs
                .origin(operation_id)
                .and_then(|context| context.project_id.clone())
            {
                self.task_projects.insert(task_id, project);
            }
            r.handoff_created(operation_id, &task_id.to_string());
        }
    }
    #[cfg(feature = "eva-handoff-recovery")]
    pub(crate) fn handoff_binding(
        &self,
        operation_id: &str,
    ) -> Option<jterm_core::agent_task::EvaTaskBinding> {
        let context = self.runtime.as_ref()?.handoffs.origin(operation_id)?;
        Some(jterm_core::agent_task::EvaTaskBinding {
            operation_id: operation_id.into(),
            origin_host_id: context.host_id.clone(),
            project_id: context.project_id.clone(),
            origin_revision: context.revision,
        })
    }
    /// Report the lifecycle of tasks created from Eva handoffs, as the task
    /// runtime has them. Linked lifecycle changes and fresh native cursors are
    /// sent through the host's coalesced progress channel.
    pub(crate) fn report_agent_tasks(
        &mut self,
        tasks: &jterm_core::agent_task::TaskManager,
        runtime: &jterm_core::agent_task::AgentRuntimeManager,
    ) {
        let Some(r) = self.runtime.as_mut() else {
            return;
        };
        let linked: Vec<String> = r.handoffs.linked_tasks().map(str::to_owned).collect();
        for id in linked {
            if let Some(task) = tasks.tasks().iter().find(|t| t.id.to_string() == id) {
                r.agent_task_status(
                    &id,
                    agent_state(task.status),
                    agent_validation(task.validation.status),
                );
                if let Some(progress) = runtime.hosted_native_task_progress(task.id) {
                    r.agent_task_progress(
                        &id,
                        &progress.runtime_epoch.to_string(),
                        progress.cursor.epoch.get(),
                        progress.cursor.sequence,
                    );
                }
            }
        }
    }

    /// Headline of the newest proactive notice, for the dock indicator.
    pub(crate) fn notice_headline(&self) -> Option<String> {
        let notice = self.runtime.as_ref()?.notices.latest()?;
        Some(host::notice::headline(notice).to_owned())
    }

    pub fn reduced_motion(&mut self, reduced: bool) {
        self.reduced_motion = reduced;
    }
    pub fn configure(&mut self, enabled: bool) {
        self.enabled
            .get_or_insert(enabled || host::shared_mode_requested());
    }
    pub fn mouse_follow_enabled(&self) -> bool {
        self.enabled() && self.mouse_follow.enabled() && self.expression.is_none()
    }

    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or_else(host::shared_mode_requested)
    }
    fn runtime(&mut self, ctx: &egui::Context) -> &mut SharedHost {
        #[cfg(target_os = "linux")]
        let x11_owner = self.x11_owner.as_mut();
        self.runtime.get_or_insert_with(|| {
            let ctx = ctx.clone();
            // Ember can open its own task composer for an approved handoff.
            #[cfg(target_os = "linux")]
            if let Some(owner) = x11_owner {
                if owner.mapped {
                    return SharedHost::from_env_delegating_with_x11(
                        "ember",
                        RetirementCapability::NativePresented,
                        Some(owner.xid),
                        move || wake_shared_host(&ctx),
                    );
                }
                let (host, startup) = SharedHost::from_env_delegating_pending_x11(
                    "ember",
                    RetirementCapability::NativePresented,
                    move || wake_shared_host(&ctx),
                );
                owner.startup = Some(startup);
                return host;
            }
            SharedHost::from_env_delegating(
                "ember",
                RetirementCapability::NativePresented,
                move || wake_shared_host(&ctx),
            )
        })
    }
    pub fn host_id(&mut self, ctx: &egui::Context) -> String {
        self.runtime(ctx).gate.host_id().into()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn configure_native_x11_owner(
        &mut self,
        native_window: Option<u64>,
        window: Option<&std::sync::Arc<winit::window::Window>>,
    ) {
        if std::env::var("EVA_COMPANION_X11_LOSS").as_deref() != Ok("1") {
            return;
        }
        let xid = native_window.and_then(|id| u32::try_from(id).ok());
        let (Some(xid), Some(window)) = (xid.filter(|id| *id != 0), window) else {
            return;
        };
        self.x11_owner = Some(X11OwnerRegistration {
            window: window.clone(),
            xid,
            mapped: false,
            startup: None,
        });
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn observe_native_x11_mapping(&mut self, frame: &eframe::Frame) {
        let Some(owner) = self.x11_owner.as_mut() else {
            return;
        };
        // eframe starts with a hidden window. Winit reports X11 visibility
        // after the server's visibility event for this same window object.
        let Some(window) = frame
            .winit_window()
            .filter(|window| std::sync::Arc::ptr_eq(&owner.window, window))
        else {
            if let Some(runtime) = self.runtime.as_mut() {
                runtime.abandon_native_surface();
            }
            self.x11_owner = None;
            return;
        };
        if !owner.mapped && window.is_visible() == Some(true) {
            owner.mapped = true;
            if let Some(startup) = owner.startup.take() {
                startup.resolve(Some(owner.xid));
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn clear_wayland_owner(&mut self) {
        self.wayland_owner = None;
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn register_wayland_owner(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        use winit::raw_window_handle::{
            HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
        };

        let Some(runtime) = self.runtime.as_mut().filter(|_| !self.close_requested) else {
            self.wayland_owner = None;
            return;
        };
        let Some(challenge) = runtime.wayland_owner_challenge() else {
            self.wayland_owner = None;
            return;
        };
        let Some(window) = frame
            .winit_window()
            .filter(|_| !ctx.input(|input| input.viewport().minimized.unwrap_or(false)))
        else {
            self.wayland_owner = None;
            return;
        };
        let handles = frame.display_handle().ok().zip(frame.window_handle().ok());
        let Some((RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface))) =
            handles.map(|(display, surface)| (display.as_raw(), surface.as_raw()))
        else {
            self.wayland_owner = None;
            return;
        };
        if self
            .wayland_owner
            .as_ref()
            .is_some_and(|owner| !std::sync::Arc::ptr_eq(&owner.window, window))
        {
            self.wayland_owner = None;
        }
        let owner = self
            .wayland_owner
            .get_or_insert_with(|| WaylandOwnerRegistration {
                // The active root frame authorizes the borrowed toplevel and the
                // retained winit window keeps its toolkit display alive.
                guest: unsafe { host::wayland_owner::GuestRegistration::new(display.display) },
                window: window.clone(),
                retry_at: None,
            });
        let now = Instant::now();
        if let Some(retry_at) = owner.retry_at.filter(|at| *at > now) {
            ctx.request_repaint_after(retry_at.saturating_duration_since(now));
            return;
        }
        if !owner.guest.poll_pending() {
            self.wayland_owner = None;
            return;
        }
        // Obtain the current root surface from the toolkit on each marshal.
        if unsafe { owner.guest.register(surface.surface, challenge) }.is_some() {
            let challenge = challenge.to_owned();
            self.wayland_owner = None;
            runtime.wayland_owner_registration_sent(&challenge);
        } else {
            let delay = std::time::Duration::from_millis(30);
            owner.retry_at = Some(now + delay);
            ctx.request_repaint_after(delay);
        }
    }

    /// Start healthy withdrawal; never treat a timeout or IPC receipt as retirement.
    pub fn can_close_now(&mut self) -> bool {
        if !self.enabled() || self.force_close {
            return true;
        }
        let Some(runtime) = self.runtime.as_mut() else {
            return true;
        };
        if !self.close_requested {
            self.close_ui_revision = self.close_ui_revision.saturating_add(1);
            self.close_requested = true;
            runtime.send(Request::Withdraw);
            return false;
        }
        // The negotiated gate binds the current intent to its authoritative
        // retirement token, including any grant that was already in flight.
        runtime.gate.withdrawal_accepted()
    }
    pub fn close_in_progress(&self) -> bool {
        self.close_requested
    }
    pub fn terminal_close_check_required(&self) -> bool {
        !self.terminal_work_confirmed && !self.force_close
    }
    pub fn confirm_terminal_close(&mut self) {
        self.terminal_work_confirmed = true;
    }
    pub fn pause_close_for_work(&mut self) {
        if self.close_requested {
            // Withdrawal may already have cleared/retired the old body. Keep
            // that proof intact, but require a fresh intent to close the GUI.
            self.close_paused_for_work = true;
        }
    }
    pub fn guard_close(&mut self, ctx: &egui::Context, requested: bool) {
        if !self.enabled() {
            return;
        }
        if self.close_requested {
            if let Some(runtime) = self.runtime.as_mut() {
                runtime.poll();
            }
            if self.close_paused_for_work {
                if !requested {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    if self
                        .runtime
                        .as_ref()
                        .is_some_and(|r| r.gate.pending_retirement())
                    {
                        ctx.request_repaint();
                    }
                    return;
                }
                self.close_paused_for_work = false;
                self.close_ui_revision = self.close_ui_revision.saturating_add(1);
            }
            if self.can_close_now() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if self
                    .runtime
                    .as_ref()
                    .is_some_and(|r| r.gate.pending_retirement())
                {
                    ctx.request_repaint();
                }
            }
        } else if requested && !self.can_close_now() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.request_repaint();
        }
    }
    pub fn native_frame_feedback_required(&mut self, pass: u64) -> bool {
        if !self.enabled() {
            return false;
        }
        let Some(r) = self.runtime.as_ref() else {
            return false;
        };
        let body = (self.painted_pass == Some(pass))
            .then(|| r.gate.token().cloned())
            .flatten();
        let needs_body = body.is_some() && body != self.confirmed_body;
        let clear = r.gate.pending_retirement() && r.gate.token().is_none();
        let dialogue = self
            .dialogue_display_pending
            .as_ref()
            .filter(|(_, at)| pass >= *at)
            .map(|(id, _)| id.clone());
        let notice = self
            .notice_display_pending
            .as_ref()
            .filter(|(_, at)| pass >= *at)
            .map(|(id, _)| id.clone());
        let host_feedback = clear || needs_body || dialogue.is_some() || notice.is_some();
        let trace = self.trace.capture();
        if !host_feedback && trace.is_none() {
            return false;
        }
        if self.native_candidates.len() == 64 {
            self.native_candidates.pop_first();
        }
        self.native_candidates.insert(
            pass,
            NativeCandidate {
                body: body.filter(|_| host_feedback),
                clear,
                dialogue,
                notice,
                trace,
            },
        );
        true
    }
    pub(crate) fn keep_window_open(&mut self, ctx: &egui::Context) {
        self.close_ui_revision = self.close_ui_revision.saturating_add(1);
        self.close_requested = false;
        self.close_paused_for_work = false;
        self.force_close = false;
        self.terminal_work_confirmed = false;
        self.close_cancelled = true;
        if let Some(runtime) = self.runtime.as_mut() {
            runtime.cancel_withdrawal();
        }
        // In-flight NativeCandidate clearance and its original token remain.
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        ctx.request_repaint();
    }
    pub fn take_close_cancellation(&mut self) -> bool {
        std::mem::take(&mut self.close_cancelled)
    }
    pub(crate) fn close_dialog_owns_input(&self) -> bool {
        self.close_requested && !self.close_paused_for_work
    }
    pub(crate) fn route_close_escape(
        &mut self,
        event: &egui::Event,
        ctx: &egui::Context,
        focused: bool,
    ) -> bool {
        match event {
            egui::Event::WindowFocused(false) => self.cancel_key.focus_lost(),
            egui::Event::Key {
                key: egui::Key::Escape,
                pressed: true,
                repeat,
                modifiers,
                ..
            } => {
                match self.cancel_key.press(
                    self.close_dialog_owns_input() && modifiers.is_none(),
                    *repeat,
                ) {
                    host::CancelKeyAction::Cancel => {
                        self.keep_window_open(ctx);
                        return true;
                    }
                    host::CancelKeyAction::Suppress => return true,
                    host::CancelKeyAction::Pass => {}
                }
            }
            egui::Event::Key {
                key: egui::Key::Escape,
                pressed: false,
                ..
            } => return self.cancel_key.release(focused),
            egui::Event::Key { pressed: true, .. }
            | egui::Event::PointerButton { pressed: true, .. } => self.cancel_key.other_input(),
            _ => {}
        }
        false
    }
    pub fn presented(&mut self, pass: u64) {
        let Some(candidate) = self.native_candidates.remove(&pass) else {
            return;
        };
        if let Some(trace) = candidate.trace {
            self.trace.presented(pass, trace);
        }
        if let Some(r) = &mut self.runtime {
            if let Some(token) = candidate
                .body
                .filter(|token| r.gate.accepts_callback(token))
            {
                // Later UI draws must not relabel this delayed callback.
                r.body_submitted(pass);
                r.frame_presented(pass);
                self.confirmed_body = Some(token);
            } else if candidate.clear && r.gate.token().is_none() {
                r.frame_presented(pass);
            }
            if let Some(turn_id) = candidate.dialogue {
                if self
                    .dialogue_turn
                    .as_ref()
                    .is_some_and(|(id, _)| id == &turn_id)
                {
                    self.dialogue_display_pending = None;
                    r.send(Request::DialogueDisplayed { turn_id });
                    self.dialogue_displayed = true;
                }
            }
            if let Some(notice_id) = candidate.notice {
                r.notice_displayed(&notice_id);
            }
        }
    }
    pub fn root(
        &mut self,
        ui: &mut Ui,
        force_close_allowed: bool,
        card_rect: Option<egui::Rect>,
        send_on_enter: bool,
    ) {
        ui.ctx()
            .data_mut(|d| d.insert_temp(egui::Id::new("eva-shared-mode-active"), true));
        let pass = ui.ctx().cumulative_pass_nr();
        self.dialogue_display_pending = None;
        self.notice_display_pending = None;
        let runtime = self.runtime(ui.ctx());
        runtime.begin_frame(pass);
        let changed = runtime.poll();
        if runtime.gate.pending_retirement() {
            ui.ctx().request_repaint();
        }
        if changed {
            let generation = self.runtime.as_ref().unwrap().gate.admission_generation();
            if generation != self.admission_generation {
                self.admission_generation = generation;
                self.materials.cancel(self.runtime.as_mut().unwrap());
                self.plans = Default::default();
                self.selection_grant_pending.clear();
                self.plan_pane.withdrawn();
                self.geometry = None;
                self.focus = None;
                self.input = None;
                self.task = None;
                self.memory_managed_scope = None;
                self.memory_scope_review = None;
                self.memory_review = None;
                self.memory_typed_pending = None;
                self.memory_review_kind = None;
                self.selection_review = None;
                self.approved_selection = None;
                self.capture_requested = None;
                self.selection_request = None;
                self.memory_retrieval.clear();
                self.memory_retrieval_until = None;
                self.memory_entries.clear();
                self.memory_edit_target = None;
                self.dialogue_turn = None;
                self.plan_draft = None;
                self.dialogue_save.clear();
                self.dialogue_text.clear();
                self.earlier_replies.clear();
                self.dialogue_display_pending = None;
                self.dialogue_status = DialogueStatus::READY;
                self.conversation_requested = None;
                self.conversation_id = None;
                self.project_switch.clear();
                self.project_switch.observe_context(self.context.as_ref());
                self.project_return = None;
                self.dialogue_editor_scope.retire(&mut self.dialogue_draft);
                self.conversation_history = None;
                if let Some(context) = self.context.clone() {
                    self.runtime
                        .as_mut()
                        .unwrap()
                        .send(Request::ContextObserved { context });
                }
            }
            let gate = &self.runtime.as_ref().unwrap().gate;
            self.quiet = gate.quiet();
            self.night = gate.night();
            self.skin = atlas::Skin::from_key(gate.skin()).unwrap_or(atlas::Skin::Cat);
            self.motion = match gate.motion() {
                "full" => atlas::Motion::Full,
                "static" => atlas::Motion::Static,
                _ => atlas::Motion::Calm,
            };
        }
        self.runtime
            .as_mut()
            .unwrap()
            .history
            .context_changed(self.context.as_ref());
        let runtime = self.runtime.as_mut().unwrap();
        let withdrawal = runtime.work_card_withdrawal_generation();
        if self.work_card_withdrawal != withdrawal {
            self.work_card_withdrawal = withdrawal;
            self.materials.cancel(runtime);
            self.plans = Default::default();
            self.selection_grant_pending.clear();
            self.plan_pane.withdrawn();
            self.selection_review = None;
            self.selection_request = None;
            self.capture_requested = None;
            self.approved_selection = None;
            self.conversation_source = None;
            self.conversation_paused = false;
            self.conversation_selection_until = None;
            self.conversation_history = None;
            self.conversation_transfer.clear();
            self.conversation_id = None;
            self.conversation_requested = None;
            self.project_switch.clear();
            self.project_switch.observe_context(self.context.as_ref());
            self.project_return = None;
            self.dialogue_editor_scope.retire(&mut self.dialogue_draft);
            self.dialogue_turn = None;
            self.plan_draft = None;
            self.dialogue_save.clear();
            self.dialogue_text.clear();
            self.earlier_replies.clear();
            self.dialogue_display_pending = None;
            self.dialogue_status = DialogueStatus::READY;
            self.model_role = ModelRole::Work;
            self.memory_retrieval.clear();
            self.memory_retrieval_until = None;
        }
        self.plans
            .drain(runtime, self.context.as_ref(), Instant::now());
        if let Some(deadline) = self.plans.deadline() {
            ui.ctx()
                .request_repaint_after(deadline.saturating_duration_since(Instant::now()));
        }
        if self.card
            && runtime.gate.provider_controls_supported()
            && runtime.gate.admits_work_card()
            && self.provider_inspected != Some(runtime.gate.admission_generation())
        {
            self.provider_inspected = Some(runtime.gate.admission_generation());
            runtime.inspect_provider();
        }
        if let Some(reply) = runtime.take_conversation_transfer() {
            if self
                .conversation_transfer
                .observe(reply, self.context.as_ref())
            {
                self.selection_review = None;
                self.selection_request = None;
                self.capture_requested = None;
                self.approved_selection = None;
                self.conversation_source = None;
                self.conversation_selection_until = None;
                self.conversation_history = None;
                self.dialogue_turn = None;
                self.plan_draft = None;
                self.dialogue_save.clear();
                self.dialogue_text.clear();
                self.earlier_replies.clear();
                self.dialogue_status = DialogueStatus::READY;
                self.conversation_requested = None;
                self.conversation_id = None;
                self.dialogue_editor_scope.retire(&mut self.dialogue_draft);
                self.memory_retrieval.clear();
                self.memory_retrieval_until = None;
            }
        }
        if self.card && runtime.gate.conversation_supported() {
            if let Some(context) = self
                .context
                .as_ref()
                .filter(|c| Some(*c) != self.conversation_requested.as_ref())
            {
                runtime.send(Request::ConversationControl {
                    context: context.clone(),
                    action: host::ConversationAction::Inspect,
                });
                self.conversation_requested = Some(context.clone());
            }
        }
        if let Some(host::Reply::ConversationContext {
            context,
            conversation_id,
            paused,
            selection_expires_in_ms,
            turn_id,
            used_turn_ids,
            used_turns,
            used_compacted_turn_ids,
            ..
        }) = runtime.take_conversation()
        {
            if self.context.as_ref() == Some(&context) {
                if self
                    .conversation_id
                    .as_deref()
                    .is_some_and(|previous| previous != conversation_id)
                {
                    self.dialogue_editor_scope.retire(&mut self.dialogue_draft);
                    self.dialogue_save.clear();
                    self.dialogue_turn = None;
                    self.plan_draft = None;
                    self.dialogue_text.clear();
                    self.earlier_replies.clear();
                    self.dialogue_status = DialogueStatus::READY;
                    self.conversation_history = None;
                }
                if let Some(turn) = turn_id.as_deref() {
                    self.dialogue_save
                        .confirm_conversation(turn, &context, &conversation_id);
                }
                self.project_switch.acknowledge(&context, &conversation_id);
                self.conversation_id = Some(conversation_id);
                self.conversation_paused = paused;
                if self.selection_grant_pending.observe(
                    &context,
                    turn_id.as_deref(),
                    selection_expires_in_ms,
                ) {
                    self.conversation_selection_until = selection_expires_in_ms
                        .map(|ms| Instant::now() + std::time::Duration::from_millis(ms));
                    if self.conversation_selection_until.is_none() {
                        self.conversation_source = None;
                    }
                }
                if let Some(history) = self.conversation_history.as_mut() {
                    if turn_id.is_none() || paused {
                        *history = Default::default();
                    } else if self.dialogue_turn.as_ref().is_some_and(|(turn, origin)| {
                        turn_id.as_ref() == Some(turn) && origin == &context
                    }) {
                        // SharedHost supplies text only after validating the negotiated turn IDs.
                        *history = (used_turn_ids.len(), used_turns, used_compacted_turn_ids);
                    }
                }
            }
        }
        if let Some((turn, request)) = self.materials.poll(
            self.context.as_ref(),
            self.conversation_id.as_deref(),
            self.runtime.as_mut().unwrap(),
        ) {
            self.dialogue_turn = self.context.clone().map(|context| (turn, context));
            self.dialogue_text.clear();
            self.dialogue_status = DialogueStatus::PREPARING;
            self.dialogue_has_private_source = true;
            self.runtime.as_mut().unwrap().send(request);
        }
        while let Some(host::Reply::Dialogue {
            turn_id,
            context,
            status,
            reply,
        }) = self.runtime.as_mut().unwrap().take_dialogue()
        {
            if self.dialogue_status.pending()
                && self.context.as_ref() == Some(&context)
                && self
                    .dialogue_turn
                    .as_ref()
                    .is_some_and(|(id, origin)| id == &turn_id && origin == &context)
            {
                let plan_reply =
                    self.observe_plan_draft_reply(&context, &turn_id, &status, reply.as_deref());
                if !plan_reply {
                    self.dialogue_save
                        .observe(&turn_id, &context, &status, reply.as_deref());
                }
                self.dialogue_status = DialogueStatus::from_wire(&status);
                if self.dialogue_status.state == work_card::DialogueState::Cancelled {
                    self.trace.arm(Metric::Cancel, 1);
                }
                if reply.is_none() && !self.dialogue_status.pending() {
                    self.conversation_history = None;
                }
                if let Some(reply) = reply.filter(|_| !plan_reply) {
                    self.dialogue_text = reply;
                    self.dialogue_displayed = false;
                }
            }
        }
        while let Some(reply) = self.runtime.as_mut().unwrap().take_context_access() {
            let host::Reply::ContextAccessReview { evidence } = reply else {
                self.materials.reply(reply, self.runtime.as_mut().unwrap());
                continue;
            };
            let expected = self
                .selection_request
                .as_ref()
                .is_some_and(|(source, text, _)| {
                    source == &evidence.source_event_id && text == &evidence.text
                });
            if self.context.as_ref() == Some(&evidence.context) && expected {
                self.selection_once = self
                    .selection_request
                    .take()
                    .is_some_and(|(_, _, once)| once);
                self.selection_review = Some(evidence);
            }
        }
        while let Some(reply) = self.runtime.as_mut().unwrap().take_memory() {
            match reply {
                host::Reply::MemoryScopes { scopes, next_after } => {
                    self.stored_scopes = scopes;
                    self.next_stored_scope = next_after;
                }
                host::Reply::TaskScopes { scopes, next_after } => {
                    self.task_scopes = scopes;
                    self.next_task_scope = next_after;
                }
                host::Reply::MemoryScopeReview {
                    context,
                    scope,
                    review_id,
                    digest,
                } if self.context.as_ref() == Some(&context) => {
                    self.memory_scope_review = Some((context, scope, review_id, digest));
                }
                host::Reply::MemoryTypedReview {
                    context,
                    kind,
                    review,
                } if self.context.as_ref() == Some(&context)
                    && self.memory_typed_pending.as_ref().is_some_and(|pending| {
                        pending.0 == context && pending.1 == review.change && pending.2 == kind
                    }) =>
                {
                    self.memory_typed_pending = None;
                    self.memory_review_kind = Some(kind);
                    self.memory_review = Some((context, review));
                    self.memory_status =
                        "Review the exact kind and change before approving.".into();
                }
                host::Reply::MemoryReview { context, review }
                    if self.context.as_ref() == Some(&context)
                        && self.memory_typed_pending.is_none() =>
                {
                    self.memory_typed_pending = None;
                    self.memory_review_kind = None;
                    self.memory_review = Some((context, review));
                }
                host::Reply::MemoryResult { ref status, .. }
                    if status == "retrieval_scopes_updated" => {}
                host::Reply::MemoryResult { ref status, .. }
                    if status == "scope_or_context_denied" =>
                {
                    self.memory_retrieval.clear();
                    self.memory_retrieval_until = None;
                    self.memory_status =
                        "Memory retrieval permissions could not be updated.".into();
                }
                host::Reply::MemoryResult { review_id, status } => {
                    self.memory_status = status;
                    if self
                        .memory_review
                        .as_ref()
                        .is_some_and(|(_, r)| Some(r.id) == review_id)
                    {
                        self.memory_review = None;
                        self.memory_typed_pending = None;
                        self.memory_review_kind = None;
                    }
                }
                reply => {
                    let Some(page) = work_card::memory_management_page(reply) else {
                        continue;
                    };
                    if self.context.as_ref() == Some(&page.context)
                        && self.current_memory_scope().as_ref() == Some(&page.scope)
                    {
                        self.memory_entries = page.entries;
                        self.memory_next = page.next_before_id;
                        self.memory_paused = page.paused;
                    }
                }
            }
        }
        let focused = ui.input(|i| i.viewport().focused.unwrap_or(false));
        if self.focus != Some(focused) {
            self.focus = Some(focused);
            self.runtime
                .as_mut()
                .unwrap()
                .send(Request::Focus { focused });
        }
        if self.close_requested {
            let mut keep_open = false;
            let title = if self.close_paused_for_work {
                "Window kept open for terminal work"
            } else {
                "Closing this window"
            };
            egui::Window::new(title)
                .id(egui::Id::new((
                    "eva-close-progress",
                    self.close_ui_revision,
                )))
                .collapsible(false)
                .show(ui.ctx(), |ui| {
                    if ui
                        .button(if self.close_paused_for_work {
                            "Keep window open"
                        } else {
                            "Keep window open · Esc"
                        })
                        .clicked()
                    {
                        keep_open = true;
                    }
                    if self.close_paused_for_work {
                        ui.label("Work is still running. Finish it, or keep this window open.");
                        return;
                    }
                    ui.label(
                        "Eva is leaving this window. You can keep it open and continue working.",
                    );
                    ui.label(
                        "Closing before Eva finishes may keep it from appearing in another window.",
                    );
                    if ui
                        .add_enabled(force_close_allowed, egui::Button::new("Close anyway"))
                        .clicked()
                    {
                        self.force_close = true;
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            if keep_open {
                self.keep_window_open(ui.ctx());
            }
        }
        if let Some(rect) = card_rect.filter(|_| self.card) {
            let old_appearance = (self.skin, self.motion);
            let mut open = true;
            egui::Area::new(egui::Id::new(CARD_LAYER_ID))
                .fixed_pos(rect.min)
                .movable(false)
                .constrain_to(rect)
                .order(egui::Order::Middle)
                .show(ui.ctx(), |ui| {
                    ui.set_min_size(rect.size());
                    ui.set_max_size(rect.size());
                    ui.set_clip_rect(rect.intersect(ui.clip_rect()));
                    let background = ui.visuals().window_fill;
                    ui.painter().rect_filled(
                        rect,
                        9.0,
                        egui::Color32::from_rgb(background.r(), background.g(), background.b()),
                    );
                    let inset = 12.0_f32.min(rect.width() / 4.0).min(rect.height() / 4.0);
                    let body = rect.shrink(inset);
                    ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
                        ui.horizontal(|ui| {
                            ui.strong("Eva");
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.button("Close").clicked() {
                                        open = false;
                                    }
                                    let settings =
                                        ui.selectable_label(self.card_settings, "Settings");
                                    if settings.clicked() {
                                        self.show_card_settings(true);
                                        settings.request_focus();
                                    }
                                    let chat = ui.selectable_label(!self.card_settings, "Chat");
                                    if chat.clicked() {
                                        self.show_card_settings(false);
                                        chat.request_focus();
                                    }
                                    if std::mem::take(&mut self.card_focus_chat)
                                        && !self.card_settings
                                    {
                                        chat.request_focus();
                                    }
                                },
                            );
                        });
                        if let Some(owner) = self.runtime.as_ref().unwrap().owner_diagnostics() {
                            ui.label(owner.status());
                        }
                        let scroll_id = if self.card_settings {
                            "eva-settings"
                        } else {
                            "eva-chat"
                        };
                        egui::ScrollArea::vertical()
                            .id_salt(scroll_id)
                            .max_height(ui.available_height())
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    for expression in host::expressions::Expression::ALL {
                                        if ui.button(expression.label()).clicked() {
                                            let motion = if self.reduced_motion {
                                                atlas::Motion::Static
                                            } else if (self.quiet || self.night)
                                                && self.motion == atlas::Motion::Full
                                            {
                                                atlas::Motion::Calm
                                            } else {
                                                self.motion
                                            };
                                            self.expression = Some((
                                                host::expressions::Playback::new(
                                                    expression,
                                                    self.skin,
                                                    motion,
                                                    self.high_contrast,
                                                ),
                                                Instant::now(),
                                            ));
                                        }
                                    }
                                });
                                let mut follow = self.mouse_follow.enabled();
                                if ui.checkbox(&mut follow, "Follow mouse").changed() {
                                    self.mouse_follow.set_enabled(follow);
                                }
                                self.owner_diagnostics_ui(ui);
                                if self.card_settings {
                                    self.settings_ui(ui);
                                } else {
                                    self.chat_ui(ui, pass, send_on_enter);
                                }
                            });
                    });
                });
            if old_appearance != (self.skin, self.motion) {
                self.runtime.as_mut().unwrap().send(Request::Appearance {
                    skin: self.skin.key().into(),
                    motion: match self.motion {
                        atlas::Motion::Full => "full",
                        atlas::Motion::Calm => "calm",
                        atlas::Motion::Static => "static",
                    }
                    .into(),
                });
            }
            if !open {
                self.toggle_card();
            }
        }
        self.expression_ui(ui);
    }

    fn expression_ui(&mut self, ui: &mut Ui) {
        if ui.input(|input| !input.focused || input.viewport().minimized.unwrap_or(false))
            || self.close_requested
        {
            self.expression = None;
            self.expression_galley = None;
        }
        let quiet = self
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.gate.quiet() || runtime.gate.night());
        let limit = if self.reduced_motion || self.motion == atlas::Motion::Static {
            atlas::Motion::Static
        } else if quiet || self.motion == atlas::Motion::Calm {
            atlas::Motion::Calm
        } else {
            atlas::Motion::Full
        };
        let Some((performance, started)) = &mut self.expression else {
            return;
        };
        let elapsed = started.elapsed();
        performance.restrict_motion(limit);
        let rect = ui.ctx().viewport_rect();
        let content = egui::Rect::from_min_max(
            rect.min + egui::vec2(8.0, 52.0),
            egui::pos2(
                (rect.max.x - 8.0).max(rect.min.x + 8.0),
                (rect.max.y - 8.0).max(rect.min.y + 52.0),
            ),
        );
        let Some(frame) = performance.frame_for(elapsed, content.width(), content.height()) else {
            self.expression = None;
            self.expression_galley = None;
            return;
        };
        if let Some(delay) = performance.next_wake(elapsed) {
            crate::session::request_publication_repaint(ui.ctx(), delay);
        }
        let background = egui::Color32::from_rgb(
            frame.background[0],
            frame.background[1],
            frame.background[2],
        );
        let font_size = (content.width() / (frame.cols() as f32 * 0.62))
            .min(content.height() / (frame.height() as f32 * 1.2))
            .max(0.01);
        let mut close = false;
        let pixels_per_point = ui.ctx().pixels_per_point().to_bits();
        egui::Area::new(egui::Id::new("eva-expression-stage"))
            .order(egui::Order::Foreground)
            .fixed_pos(rect.min)
            .movable(false)
            .show(ui.ctx(), |ui| {
                ui.set_min_size(rect.size());
                ui.set_max_size(rect.size());
                ui.set_clip_rect(rect);
                ui.painter().rect_filled(rect, 0.0, background);
                ui.allocate_rect(rect, egui::Sense::click_and_drag());
                if self
                    .expression_galley
                    .as_ref()
                    .is_none_or(|(cached, size, scale, _)| {
                        !std::sync::Arc::ptr_eq(cached, &frame)
                            || *size != font_size.to_bits()
                            || *scale != pixels_per_point
                    })
                {
                    let mut job = egui::text::LayoutJob::default();
                    for (index, row) in frame.rows().enumerate() {
                        if index > 0 {
                            job.append(
                                "\n",
                                0.0,
                                egui::TextFormat {
                                    font_id: FontId::monospace(font_size),
                                    line_height: Some(font_size * 1.2),
                                    ..Default::default()
                                },
                            );
                        }
                        for (run, color) in row {
                            job.append(
                                run,
                                0.0,
                                egui::TextFormat {
                                    font_id: FontId::monospace(font_size),
                                    line_height: Some(font_size * 1.2),
                                    color: egui::Color32::from_rgb(color[0], color[1], color[2]),
                                    ..Default::default()
                                },
                            );
                        }
                    }
                    let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
                    self.expression_galley =
                        Some((frame.clone(), font_size.to_bits(), pixels_per_point, galley));
                }
                let galley = self.expression_galley.as_ref().unwrap().3.clone();
                let origin = content.center() - galley.size() / 2.0;
                ui.painter().galley(origin, galley, egui::Color32::WHITE);
                ui.scope_builder(
                    egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(
                        rect.min + egui::vec2(16.0, 12.0),
                        egui::vec2(160.0, 32.0),
                    )),
                    |ui| {
                        close = ui.button("Close · Esc").clicked();
                    },
                );
            });
        if close {
            self.expression = None;
            self.expression_galley = None;
        }
    }

    fn owner_diagnostics_ui(&mut self, ui: &mut Ui) {
        let focused = ui.input(|input| input.focused) && !self.card_preedit;
        let runtime = self.runtime.as_mut().unwrap();
        let Some(owner) = runtime.owner_diagnostics() else {
            return;
        };
        let locate = ui
            .collapsing("Previous Eva window", |ui| {
                if let Some(location) = owner.location_text() {
                    ui.label(location);
                }
                owner.locator_available()
                    && ui
                        .add_enabled(
                            focused && owner.can_locate(),
                            egui::Button::new("Locate previous window"),
                        )
                        .clicked()
            })
            .body_returned
            .unwrap_or(false);
        if locate {
            if let Err(reason) = runtime.locate_previous_owner() {
                ui.label(reason);
            }
        }
    }

    fn chat_ui(&mut self, ui: &mut Ui, pass: u64, send_on_enter: bool) {
        let runtime = self.runtime.as_ref().unwrap();
        if runtime.owner_diagnostics().is_none() {
            ui.label(runtime.gate.status());
        }
        // Proactive notice (negotiated only). Its offer is a label; nothing here runs it.
        if let Some(notice) = self.runtime.as_ref().unwrap().notices.latest().cloned() {
            ui.group(|ui| {
                let shown = ui.label(host::notice::card_text(&notice));
                if shown.rect.intersects(ui.clip_rect()) {
                    self.notice_display_pending = Some((notice.notice_id.clone(), pass));
                }
                if ui.button("Dismiss notice").clicked() {
                    self.runtime
                        .as_mut()
                        .unwrap()
                        .dismiss_notice(&notice.notice_id);
                }
            });
        }
        // Eva's proposals (negotiated only): the exact change is shown and
        // nothing happens unless the user approves it here.
        if let Some(proposal) = self.runtime.as_ref().unwrap().proposals.latest().cloned() {
            ui.group(|ui| {
                ui.label(host::proposal::card_text(&proposal));
                ui.horizontal(|ui| {
                    let standalone = !self.plans.manages_proposal(&proposal.proposal_id)
                        && !self
                            .runtime
                            .as_ref()
                            .unwrap()
                            .proposals
                            .is_plan_bound(&proposal.proposal_id);
                    if ui
                        .add_enabled(standalone, egui::Button::new("Approve"))
                        .clicked()
                    {
                        self.runtime
                            .as_mut()
                            .unwrap()
                            .approve_proposal(&proposal.proposal_id);
                    }
                    if ui.button("Decline").clicked() {
                        self.runtime
                            .as_mut()
                            .unwrap()
                            .decline_proposal(&proposal.proposal_id);
                    }
                });
            });
        }
        let can_watch = self.runtime.as_ref().unwrap().gate.proposals_supported()
            && self.context.as_ref().is_some_and(|c| c.task_id.is_some());
        if ui
            .add_enabled(
                can_watch,
                egui::Button::new("Tell me when this task finishes"),
            )
            .clicked()
        {
            if let Some(context) = self.context.clone() {
                if let Err(reason) = self.runtime.as_mut().unwrap().watch_task(&context) {
                    self.runtime
                        .as_mut()
                        .unwrap()
                        .proposals
                        .local_status(reason);
                }
            }
        }
        for goal in self.runtime.as_ref().unwrap().proposals.goals().to_vec() {
            ui.horizontal(|ui| {
                ui.label(host::proposal::goal_line(&goal));
                if ui.button("Stop").clicked() {
                    self.runtime.as_mut().unwrap().cancel_goal(&goal.goal_id);
                }
            });
        }
        let proposal_status = self.runtime.as_ref().unwrap().proposals.status().to_owned();
        if !proposal_status.is_empty() {
            ui.label(proposal_status);
        }
        if let Some((_, _, status)) = &self.task {
            ui.label(format!("Accompanying task: {status:?}"));
        }
        ui.separator();
        self.project_switch_ui(ui);
        self.conversation_ui(ui);
        self.task_attention_ui(ui);
        self.plans_ui(ui);
        self.proactivity_ui(ui);
        self.provider_ui(ui, false);
        self.materials.ui(
            ui,
            self.context.as_ref(),
            self.conversation_id.as_deref(),
            self.dialogue_status.pending(),
            self.runtime.as_mut().unwrap(),
        );
        let composer = self.dialogue_composer(ui, send_on_enter);
        let status = ui.label(self.dialogue_status.text);
        if self.dialogue_status.state == work_card::DialogueState::Cancelled
            && ui.clip_rect().contains_rect(status.rect)
        {
            self.trace.drawn(Metric::Cancel, 1);
        }
        if self.dialogue_draft.is_empty()
            && !self.card_preedit
            && self.capture_requested.is_none()
            && self.selection_request.is_none()
            && self.selection_review.is_none()
            && self.approved_selection.is_none()
        {
            if let Some(input) = self.failed_message_input() {
                if ui.button("Edit and resend").clicked() {
                    self.dialogue_draft = input.to_owned();
                    self.dialogue_editor_scope.retry_active = true;
                    composer.request_focus();
                    ui.ctx().request_repaint();
                }
            }
        }
        self.dialogue_replies(ui, pass);
        self.history_sources_ui(ui);
        ui.collapsing("Conversation history · read-only", |ui| {
            self.history_ui(ui)
        });
    }

    fn settings_ui(&mut self, ui: &mut Ui) {
        ui.heading("Appearance");
        if let Some(error) = self.runtime.as_ref().unwrap().gate.operation_error() {
            ui.label(error.to_string());
        }
        ui.checkbox(&mut self.high_contrast, "High contrast glyphs");
        let comfort_before = (self.quiet, self.night);
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.quiet, "Quiet hours");
            ui.checkbox(&mut self.night, "Night skin");
        });
        if comfort_before != (self.quiet, self.night) {
            self.runtime.as_mut().unwrap().send(Request::Comfort {
                quiet: self.quiet,
                night: self.night,
            });
        }
        ui.horizontal_wrapped(|ui| {
            for (label, mode) in [
                ("Follow me", host::Presence::FollowMe),
                ("Stay here", host::Presence::StayHere),
                ("Hide", host::Presence::Hidden),
            ] {
                if ui.button(label).clicked() {
                    self.runtime
                        .as_mut()
                        .unwrap()
                        .send(Request::Presence { mode });
                }
            }
            if ui.button("Recall").clicked() {
                self.runtime.as_mut().unwrap().send(Request::Recall);
            }
        });
        egui::ComboBox::from_label("Skin")
            .selected_text(self.skin.name())
            .show_ui(ui, |ui| {
                for skin in atlas::Skin::ALL {
                    ui.selectable_value(&mut self.skin, skin, skin.name());
                }
            });
        ui.horizontal_wrapped(|ui| {
            ui.label("Motion");
            for (label, motion) in [
                ("Full", atlas::Motion::Full),
                ("Calm", atlas::Motion::Calm),
                ("Static", atlas::Motion::Static),
            ] {
                ui.selectable_value(&mut self.motion, motion, label);
            }
        });
        let key = format!(
            "{:?}:{}:{}:{}",
            self.skin,
            self.high_contrast,
            ui.visuals().dark_mode,
            ui.ctx().pixels_per_point().to_bits()
        );
        if self
            .preview_cache
            .as_ref()
            .is_none_or(|(old, _)| old != &key)
        {
            let mut request = atlas::Request::new(self.skin, atlas::Pose::Idle);
            request.motion = atlas::Motion::Static;
            if let Some(frame) = atlas::sample(request) {
                let sketch = crate::eva_glyphs::shape(ui, &frame, self.skin, self.high_contrast);
                self.preview_cache = Some((key, sketch));
            }
        }
        if let Some((_, galley)) = &self.preview_cache {
            ui.small("Skin preview");
            let (_, rect) = ui.allocate_space(galley.size());
            ui.painter()
                .galley(rect.min, galley.clone(), egui::Color32::WHITE);
        }
        ui.collapsing("Exact original character sketch", |ui| {
            ui.label(RichText::new(self.skin.original_sketch()).monospace());
        });
        self.provider_ui(ui, true);
        egui::CollapsingHeader::new("Memory review")
            .id_salt("Memory · inspect and explicitly review changes")
            .show(ui, |ui| self.memory_ui(ui));
    }

    pub fn take_capture_request(&mut self) -> Option<bool> {
        let (origin, one_use) = self.capture_requested.take()?;
        (self.context.as_ref() == Some(&origin)).then_some(one_use)
    }

    fn failed_message_input(&self) -> Option<&str> {
        let (turn, origin) = self.dialogue_turn.as_ref()?;
        let current = self.context.as_ref().filter(|current| *current == origin)?;
        if self.dialogue_status.pending() {
            return None;
        }
        self.dialogue_save.editable_failure_input_in(
            turn,
            current,
            self.conversation_id.as_deref()?,
        )
    }

    fn dialogue_composer(&mut self, ui: &mut Ui, enter_sends: bool) -> egui::Response {
        let newline_modifiers = if enter_sends || ui.input(|input| input.modifiers.shift) {
            egui::Modifiers::SHIFT
        } else {
            egui::Modifiers::NONE
        };
        let composer = ui.add(
            egui::TextEdit::multiline(&mut self.dialogue_draft)
                .id(egui::Id::new((
                    "eva-composer",
                    self.dialogue_editor_scope.revision,
                )))
                .desired_width(f32::INFINITY)
                .desired_rows(2)
                .char_limit(4000)
                .hint_text(if enter_sends {
                    "Ask Eva · Enter to send"
                } else {
                    "Ask Eva · Ctrl+Enter to send"
                })
                .return_key(egui::KeyboardShortcut::new(
                    newline_modifiers,
                    egui::Key::Enter,
                )),
        );
        if ui.clip_rect().contains_rect(composer.rect) {
            self.trace.drawn(Metric::CardOpened, 1);
        }
        if self.dialogue_draft.is_empty() && self.dialogue_editor_scope.retry_active {
            self.dialogue_editor_scope.retry_active = false;
            if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), composer.id) {
                state.clear_undoer();
                state.store(ui.ctx(), composer.id);
            }
        }
        let focused = composer.has_focus();
        let key_send = ui.input(|input| {
            self.dialogue_keys
                .submit(&input.events, focused, enter_sends)
        });
        let can_send = !self.dialogue_draft.trim().is_empty() && !self.dialogue_status.pending();
        ui.horizontal_wrapped(|ui| {
            let label = if self.approved_selection.is_some() {
                "Send and analyse"
            } else {
                "Send to Eva"
            };
            let clicked = ui.add_enabled(can_send, egui::Button::new(label)).clicked();
            if can_send && (clicked || key_send) {
                self.submit_dialogue();
            }
            if ui
                .add_enabled(
                    self.dialogue_status.pending(),
                    egui::Button::new("Cancel reply"),
                )
                .clicked()
            {
                if let Some((turn_id, context)) = &self.dialogue_turn {
                    if let Some(draft) = self.plan_draft.as_mut() {
                        draft.cancel(context, turn_id);
                    }
                    self.conversation_history = None;
                    self.runtime
                        .as_mut()
                        .unwrap()
                        .send(Request::DialogueCancel {
                            turn_id: turn_id.clone(),
                        });
                }
            }
        });
        composer
    }

    fn dialogue_replies(&mut self, ui: &mut Ui, pass: u64) {
        let latest = self.dialogue_turn.as_ref().filter(|(turn, origin)| {
            !self
                .plan_draft
                .as_ref()
                .is_some_and(|draft| draft.matches(origin, turn))
                && !self.dialogue_text.is_empty()
                && self
                    .context
                    .as_ref()
                    .is_some_and(|context| draft_scope(context) == draft_scope(origin))
        });
        if latest.is_none() && self.earlier_replies.is_empty() {
            return;
        }
        let go_to_latest = !self.earlier_replies.is_empty()
            && latest.is_some()
            && ui.button("Go to latest reply").clicked();
        egui::ScrollArea::vertical()
            .id_salt("eva-reading")
            .max_height((ui.ctx().viewport_rect().height() / 3.0).clamp(100.0, 320.0))
            .show(ui, |ui| {
                for (index, reply) in self.earlier_replies.iter().enumerate() {
                    ui.push_id(("previous", index), |ui| render_reply(ui, reply));
                    ui.separator();
                }
                if let Some((turn, _)) = latest {
                    let visible = ui
                        .push_id(turn, |ui| render_reply(ui, &self.dialogue_text))
                        .inner;
                    if visible && !self.dialogue_displayed {
                        self.dialogue_display_pending = Some((turn.clone(), pass));
                    }
                    if go_to_latest {
                        ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                    }
                }
            });
    }
    fn history_sources_ui(&self, ui: &mut Ui) {
        let Some((count, entries, compacted)) = self
            .conversation_history
            .as_ref()
            .filter(|(count, _, compacted)| *count > 0 || !compacted.is_empty())
        else {
            return;
        };
        if !compacted.is_empty() {
            ui.label(format!("Earlier exchanges compacted: {}", compacted.len()));
        }
        if entries.is_empty() && compacted.is_empty() {
            ui.label(format!("Earlier exchanges used: {count}"));
        } else if let Some((turn, _)) = &self.dialogue_turn {
            egui::CollapsingHeader::new(format!(
                "Earlier exchanges used ({})",
                count + compacted.len()
            ))
            .id_salt(("eva-earlier-exchanges", turn))
            .show(ui, |ui| {
                for id in compacted {
                    ui.label("Compacted exchange");
                    ui.add(egui::Label::new(id.as_str()).selectable(true));
                }
                for (index, entry) in entries.iter().enumerate() {
                    if index != 0 {
                        ui.separator();
                    }
                    ui.label(RichText::new(format!("Exchange {}", index + 1)).strong());
                    ui.label("You");
                    ui.add(egui::Label::new(entry.user.as_str()).selectable(true));
                    ui.label("Eva");
                    ui.add(egui::Label::new(entry.assistant.as_str()).selectable(true));
                }
            });
        }
    }

    fn submit_dialogue(&mut self) {
        let Some(context) = self.context.clone() else {
            return;
        };
        if self.dialogue_editor_scope.retry_active && self.failed_message_input().is_none() {
            self.dialogue_editor_scope.retire(&mut self.dialogue_draft);
            return;
        }
        let turn_id = uuid::Uuid::new_v4().to_string();
        let runtime = self.runtime.as_mut().expect("work card runtime");
        self.materials.cancel(runtime);
        let request = runtime.provider_card.dialogue(
            self.model_role,
            turn_id.clone(),
            context.clone(),
            self.dialogue_draft.clone(),
            self.approved_selection
                .clone()
                .filter(|evidence| evidence.context == context),
        );
        match request {
            Ok(request) => {
                if !self.dialogue_has_private_source
                    && !self.dialogue_text.is_empty()
                    && self
                        .dialogue_turn
                        .as_ref()
                        .is_some_and(|(_, origin)| origin == &context)
                {
                    if self.earlier_replies.len() == 8 {
                        self.earlier_replies.pop_front();
                    }
                    self.earlier_replies
                        .push_back(std::mem::take(&mut self.dialogue_text));
                }
                self.dialogue_has_private_source = self.approved_selection.is_some()
                    || self.conversation_selection_until.is_some()
                    || !self.memory_retrieval.is_empty()
                    || !runtime.gate.conversation_supported();
                self.selection_grant_pending
                    .ordinary_send(&context, &turn_id);
                runtime.send(Request::ContextObserved {
                    context: context.clone(),
                });
                runtime.send(request);
                self.dialogue_save
                    .begin(&turn_id, &context, &self.dialogue_draft);
                if let Some(conversation) = self.conversation_id.as_deref() {
                    self.dialogue_save
                        .confirm_conversation(&turn_id, &context, conversation);
                }
                self.dialogue_draft.clear();
                self.dialogue_editor_scope.retry_active = false;
                self.approved_selection = None;
                self.conversation_transfer.clear();
                self.model_role = ModelRole::Work;
                self.dialogue_turn = Some((turn_id, context));
                self.conversation_history = Some(Default::default());
                self.dialogue_text.clear();
                self.dialogue_status = DialogueStatus::PREPARING;
            }
            Err(reason) => {
                self.dialogue_status =
                    DialogueStatus::new(work_card::DialogueState::NeedsYou, reason)
            }
        }
    }

    fn provider_ui(&mut self, ui: &mut Ui, settings: bool) {
        let runtime = self.runtime.as_mut().expect("work card runtime");
        if !runtime.gate.provider_controls_supported() {
            self.model_role = ModelRole::Work;
            return;
        }
        let Some(view) = runtime.provider_card.view().cloned() else {
            return;
        };
        if view.mode == CloudMode::Local
            || !view
                .models
                .iter()
                .any(|model| model.role == self.model_role)
        {
            self.model_role = ModelRole::Work;
        }
        if !settings {
            if view.mode != CloudMode::Local && view.models.len() > 1 {
                egui::ComboBox::from_label("Model for this message")
                    .selected_text(work_card::role_label(self.model_role))
                    .show_ui(ui, |ui| {
                        for model in &view.models {
                            ui.selectable_value(
                                &mut self.model_role,
                                model.role,
                                work_card::model_label(model),
                            );
                        }
                    });
            }
            return;
        }
        ui.collapsing("Model and connection", |ui| {
            ui.label(work_card::provider_summary(&view));
            let mut mode = view.mode;
            egui::ComboBox::from_id_salt("eva-cloud-mode")
                .selected_text(work_card::mode_label(mode))
                .show_ui(ui, |ui| {
                    for option in [CloudMode::Local, CloudMode::OnDemand, CloudMode::Limited] {
                        if option <= view.maximum_mode {
                            ui.selectable_value(&mut mode, option, work_card::mode_label(option));
                        }
                    }
                });
            if mode != view.mode {
                self.provider_notice = runtime.set_cloud_mode(mode).err();
            }
            if ui.button("Check credential locally").clicked() {
                self.provider_notice = runtime.check_provider(self.model_role, false).err();
            }
            let checking = runtime
                .provider_card
                .test()
                .is_some_and(|result| result.phase == host::provider::ConnectionPhase::Checking);
            let cap = view.connection_test_limit_micro_usd as f64 / 1_000_000.;
            if ui
                .add_enabled(
                    !checking && view.mode != CloudMode::Local,
                    egui::Button::new(format!("Test cloud connection · up to ${cap:.2}")),
                )
                .clicked()
            {
                self.provider_notice = runtime.check_provider(self.model_role, true).err();
            }
            if let Some(result) = runtime.provider_card.test() {
                ui.label(work_card::connection_summary(result));
            }
            if let Some(notice) = self.provider_notice {
                ui.label(notice);
            }
        });
    }
    pub fn captured_selection(&mut self, text: Option<String>, one_use: bool) {
        let Some(text) = text.filter(|text| !text.is_empty()) else {
            self.dialogue_status = DialogueStatus::new(
                host::work_card::DialogueState::NeedsYou,
                "Select the terminal text you want to review.",
            );
            return;
        };
        if text.len() > CONTEXT_EXCERPT_BYTES {
            self.dialogue_status = DialogueStatus::new(
                host::work_card::DialogueState::NeedsYou,
                "Select a smaller excerpt of up to 4096 bytes.",
            );
            return;
        }
        if let Some(context) = self.context.clone() {
            self.request_selection_review(context, text, "selection", one_use);
        }
    }

    pub(crate) fn review_failed_output(
        &mut self,
        pane_id: &str,
        excerpt: &str,
    ) -> Result<(), &'static str> {
        if !self.enabled()
            || !self
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime.gate.admits_work_card())
        {
            return Err("Eva must be available in this pane to review a failure.");
        }
        let Some(context) = self
            .context
            .clone()
            .filter(|context| context.pane_id == pane_id)
        else {
            return Err("The source pane changed. Review the failed block again in its terminal.");
        };
        if self.dialogue_status.pending() {
            return Err("Finish the current Eva reply before reviewing a failure.");
        }
        if self.capture_requested.is_some()
            || self.selection_request.is_some()
            || self.selection_review.is_some()
            || self.approved_selection.is_some()
            || self.conversation_selection_until.is_some()
        {
            return Err("Finish or discard the current shared context before reviewing a failure.");
        }
        if jterm_core::redact::redact_secrets(excerpt) != excerpt {
            return Err("Choose a separate excerpt without credentials.");
        }
        let text = crate::review_text::visible_multiline_bounded(excerpt, CONTEXT_EXCERPT_BYTES);
        self.open_palette_chat(false);
        self.attention_reveal = false;
        self.request_selection_review(context, text, FAILED_OUTPUT_SOURCE, true);
        Ok(())
    }

    fn request_selection_review(
        &mut self,
        context: host::ContextRef,
        text: String,
        source: &str,
        one_use: bool,
    ) {
        if self.conversation_selection_until.is_some() || self.selection_grant_pending.pending() {
            self.conversation_control(host::ConversationAction::RevokeSelection);
        }
        let source_event_id = format!("{source}-{}", uuid::Uuid::new_v4());
        self.selection_request = Some((source_event_id.clone(), text.clone(), one_use));
        self.selection_review = None;
        self.approved_selection = None;
        self.conversation_source = None;
        self.conversation_selection_until = None;
        self.runtime
            .as_mut()
            .unwrap()
            .send(Request::ContextAccessRequested {
                context,
                text,
                source_event_id,
                captured_at_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
            });
    }

    fn conversation_control(&mut self, action: host::ConversationAction) {
        let Some(context) = self.context.clone() else {
            return;
        };
        self.runtime
            .as_mut()
            .unwrap()
            .send(Request::ConversationControl {
                context: context.clone(),
                action,
            });
        use host::ConversationAction::*;
        if action != Inspect {
            self.conversation_transfer.clear();
            self.model_role = ModelRole::Work;
        }
        if matches!(action, New | Clear | RevokeSelection) {
            self.selection_grant_pending.clear();
        }
        if matches!(action, New | Clear | Pause | RevokeSelection) {
            self.materials.cancel(self.runtime.as_mut().unwrap());
            self.selection_review = None;
            self.selection_request = None;
            self.capture_requested = None;
            self.approved_selection = None;
            self.conversation_source = None;
            self.conversation_selection_until = None;
            self.conversation_history = None;
        }
        if matches!(action, New | Clear) {
            self.conversation_id = None;
            self.conversation_requested = None;
            self.dialogue_editor_scope.retire(&mut self.dialogue_draft);
            if !self.memory_retrieval.is_empty() {
                self.send_memory_retrieval(context, Vec::new());
            }
            self.dialogue_turn = None;
            self.plan_draft = None;
            self.dialogue_save.clear();
            self.dialogue_text.clear();
            self.earlier_replies.clear();
            self.dialogue_display_pending = None;
            self.dialogue_status = DialogueStatus::READY;
        }
        if action == New {
            self.dialogue_draft.clear();
        }
    }

    fn project_switch_ui(&mut self, ui: &mut Ui) {
        let now = Instant::now();
        self.project_switch.expire(now);
        if let Some(deadline) = self.project_switch.return_deadline() {
            ui.ctx()
                .request_repaint_after(deadline.saturating_duration_since(now));
        }
        if let Some(status) = self.project_switch.status() {
            ui.label(status);
        }
        let Some(context) = self.context.clone().filter(|context| {
            self.runtime.as_ref().is_some_and(|runtime| {
                runtime.gate.admits_work_card() && runtime.gate.conversation_supported()
            }) && self.project_switch.previous(context).is_some()
        }) else {
            return;
        };
        let ready = ui.input(|input| input.focused)
            && !self.dialogue_status.pending()
            && !self.card_preedit;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    ready,
                    egui::Button::new("Return to the original Eva conversation"),
                )
                .clicked()
            {
                self.project_return = self.project_switch.begin_return(&context);
            }
            if ui
                .add_enabled(
                    ready,
                    egui::Button::new("Start a new Eva conversation here"),
                )
                .clicked()
                && self.project_switch.start_here(&context)
            {
                let draft = (!self.dialogue_editor_scope.retry_active)
                    .then(|| std::mem::take(&mut self.dialogue_draft));
                self.conversation_control(host::ConversationAction::New);
                if let Some(draft) = draft {
                    self.dialogue_draft = draft;
                }
            }
        });
    }

    pub(crate) fn take_project_return(&mut self) -> Option<host::ContextRef> {
        self.project_return.take()
    }

    pub(crate) fn project_return_is_bound(&self, origin: &host::ContextRef) -> bool {
        self.runtime.as_ref().is_some_and(|runtime| {
            runtime.gate.admits_work_card() && runtime.gate.host_id() == origin.host_id
        }) && origin
            .project_id
            .as_ref()
            .is_some_and(|project| self.project_conversations.get(&origin.pane_id) == Some(project))
    }

    pub(crate) fn project_return_unavailable(&mut self) {
        self.project_switch.unavailable();
    }

    fn conversation_ui(&mut self, ui: &mut Ui) {
        use host::ConversationAction::*;
        let supported = self.runtime.as_ref().unwrap().gate.conversation_supported();
        let reuse_selection = self
            .conversation_selection_until
            .is_some_and(|expires| expires > Instant::now())
            || self.selection_grant_pending.pending();
        ui.collapsing("Conversation sources", |ui| {
            if let Some(context) = &self.context {
                if let Some(project) = &context.project_id {
                    ui.label(format!("Project · {project}"));
                }
                if context.task_id.is_some() {
                    ui.label("Current task");
                }
            }
            if let Some(context) = self.context.clone().filter(|_| {
                self.runtime
                    .as_ref()
                    .is_some_and(|runtime| runtime.gate.admits_work_card())
            }) {
                self.memory_retrieval_ui(ui, &context);
            }
            if supported {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("New conversation").clicked() {
                        self.conversation_control(New);
                    }
                    let (label, action) = if self.conversation_paused {
                        ("Resume earlier messages", Resume)
                    } else {
                        ("Pause earlier messages", Pause)
                    };
                    if ui.button(label).clicked() {
                        self.conversation_control(action);
                    }
                    if ui.button("Clear earlier messages").clicked() {
                        self.conversation_control(Clear);
                    }
                });
            }
        });
        if self
            .runtime
            .as_ref()
            .unwrap()
            .gate
            .conversation_transfer_supported()
        {
            self.conversation_transfer_ui(ui);
        }
        if ui
            .add_enabled(
                !self.dialogue_status.pending(),
                egui::Button::new("Review selected terminal text"),
            )
            .clicked()
        {
            let _ = self.queue_selection_review(false);
        }
        if self
            .selection_request
            .as_ref()
            .is_some_and(|(source, _, _)| is_failed_output(source))
        {
            ui.horizontal_wrapped(|ui| {
                ui.label("Preparing the failure excerpt for review");
                if ui.button("Discard").clicked() {
                    self.selection_request = None;
                }
            });
        }
        if let Some(evidence) = self.selection_review.clone() {
            let label = if is_failed_output(&evidence.source_event_id) {
                "Failed command excerpt"
            } else {
                "Selected terminal text"
            };
            ui.label(format!("{label} · {} bytes", evidence.text.len()));
            ui.label(&evidence.text);
            let mut share = None;
            ui.horizontal_wrapped(|ui| {
                if ui.button("Share once").clicked() {
                    share = Some(false);
                }
                if !self.selection_once
                    && ui
                        .add_enabled(
                            supported && !self.conversation_paused,
                            egui::Button::new("Use in this conversation for 30 minutes"),
                        )
                        .clicked()
                {
                    share = Some(true);
                }
                if ui.button("Discard").clicked() {
                    self.selection_review = None;
                    self.approved_selection = None;
                }
            });
            if let Some(ongoing) = share {
                let context = evidence.context.clone();
                let consent_id = evidence.consent_id.clone();
                let request = if ongoing {
                    Request::ConversationSelectionGrant {
                        context,
                        consent_id,
                    }
                } else {
                    Request::ContextAccessGranted {
                        context,
                        consent_id,
                    }
                };
                if ongoing {
                    self.selection_grant_pending.begin(evidence.context.clone());
                }
                self.runtime.as_mut().unwrap().send(request);
                if ongoing {
                    self.conversation_source = Some(evidence.clone());
                }
                self.approved_selection = Some(evidence);
                self.selection_review = None;
            }
        }
        if reuse_selection {
            ui.horizontal_wrapped(|ui| {
                ui.label("Selected text is included in follow-up messages.");
                if ui.button("Stop sharing selected text").clicked() {
                    self.conversation_control(RevokeSelection);
                }
            });
        } else if let Some(source) = &self.approved_selection {
            ui.label(if is_failed_output(&source.source_event_id) {
                "Failed command excerpt will be shared with the next message."
            } else {
                "Selected text will be shared with the next message."
            });
        }
        if let Some(source) = self.approved_selection.as_ref().or(self
            .conversation_source
            .as_ref()
            .filter(|_| reuse_selection))
        {
            let label = if is_failed_output(&source.source_event_id) {
                "Failed command excerpt"
            } else {
                "Selected text"
            };
            ui.collapsing(format!("{label} · {} bytes", source.text.len()), |ui| {
                ui.label(&source.text);
            });
        }
    }

    fn send_memory_retrieval(&mut self, context: host::ContextRef, scopes: Vec<host::MemoryScope>) {
        self.memory_retrieval = scopes.clone();
        self.memory_retrieval_until =
            (!scopes.is_empty()).then(|| Instant::now() + std::time::Duration::from_secs(30 * 60));
        self.runtime
            .as_mut()
            .expect("work card runtime")
            .send(Request::MemoryUse { context, scopes });
    }

    fn proactivity_ui(&mut self, ui: &mut Ui) {
        use host::{ProactivityAction::*, ProactivityStatus::*};
        let (Some(context), Some(runtime)) = (self.context.as_ref(), self.runtime.as_mut()) else {
            return;
        };
        let Some(view) = runtime.proactivity(context).cloned() else {
            return;
        };
        ui.collapsing("Eva suggestions", |ui| {
            let available = !matches!(view.status, DesktopUnusable | StaleContext);
            let (label, action) = if view.focus_remaining_ms.is_some() {
                ("End focus", EndFocus)
            } else {
                ("Focus for two hours", FocusTwoHours)
            };
            if ui
                .add_enabled(available, egui::Button::new(label))
                .clicked()
            {
                let _ = runtime.control_proactivity(context, action);
            }
            let (label, action) = if view.task_remaining_ms.is_some() {
                ("Resume suggestions for this task", ResumeTask)
            } else {
                ("Pause suggestions for this task", PauseTask)
            };
            if ui
                .add_enabled(available && view.task_available, egui::Button::new(label))
                .clicked()
            {
                let _ = runtime.control_proactivity(context, action);
            }
            if view.status == LimitReached {
                ui.label("Resume suggestions for another task first.");
            }
        });
    }

    fn task_attention_ui(&mut self, ui: &mut Ui) {
        let count = self.attention_items.len();
        let reveal = std::mem::take(&mut self.attention_reveal);
        let attention = egui::CollapsingHeader::new(format!("Needs you · {count}"))
            .id_salt("eva-needs-you")
            .open(reveal.then_some(true))
            .show(ui, |ui| {
                for item in &self.attention_items {
                    let selected = self
                        .attention_review
                        .as_ref()
                        .is_some_and(|selected| item.same_destination(selected));
                    if ui
                        .selectable_label(
                            selected,
                            format!("{} · {}", item.title, item.reason.label()),
                        )
                        .clicked()
                    {
                        self.attention_review = (!selected).then(|| item.clone());
                    }
                    if selected {
                        ui.indent(&item.conversation.0, |ui| {
                            if let Some(preview) = &self.attention_preview {
                                ui.label(preview);
                            }
                            if ui.button("Open original task").clicked() {
                                self.attention_open = Some(item.clone());
                            }
                        });
                    }
                }
            });
        if reveal {
            attention
                .header_response
                .scroll_to_me(Some(egui::Align::TOP));
        }
        if ui.clip_rect().contains_rect(attention.header_response.rect) {
            self.trace.drawn(Metric::LocalFact, count as u64);
        }
    }

    fn plans_ui(&mut self, ui: &mut Ui) {
        let Some(context) = self.context.clone() else {
            return;
        };
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        if !host::plan_work_card::PlanWorkCard::enabled(runtime) {
            return;
        }
        if context.project_id.is_none() {
            ui.collapsing("Project plans", |ui| {
                ui.label("Set this pane's shared project scope in Continue in another window.");
            });
            return;
        }
        let Some(view) = self.plans.view(runtime, &context) else {
            return;
        };
        let can_generate = plan_draft_allowed(
            self.dialogue_status.pending(),
            self.capture_requested.is_some()
                || self.selection_request.is_some()
                || self.selection_review.is_some()
                || self.approved_selection.is_some()
                || self.selection_grant_pending.pending()
                || self.conversation_source.is_some()
                || self
                    .conversation_selection_until
                    .is_some_and(|until| until > Instant::now()),
        );
        let preview = self
            .plan_draft
            .as_ref()
            .and_then(|draft| draft.view(&context));
        if let Some(action) = self
            .plan_pane
            .show(ui, &context, &view, preview, can_generate)
        {
            let result = self.plans.begin(
                self.runtime.as_mut().expect("plan runtime"),
                context.clone(),
                action,
            );
            self.plan_pane.outcome(result);
            ui.ctx().request_repaint();
        }
        if let Some(goal) = self.plan_pane.take_draft_goal(&context) {
            let result = self.request_plan_draft(&context, &goal);
            self.plan_pane.outcome(result);
            ui.ctx().request_repaint();
        }
    }

    fn observe_plan_draft_reply(
        &mut self,
        context: &host::ContextRef,
        turn: &str,
        status: &str,
        reply: Option<&str>,
    ) -> bool {
        if self.context.as_ref() != Some(context)
            || !self
                .dialogue_turn
                .as_ref()
                .is_some_and(|(id, scope)| id == turn && scope == context)
            || !self
                .plan_draft
                .as_ref()
                .is_some_and(|draft| draft.matches(context, turn))
        {
            return false;
        }
        self.dialogue_save.clear();
        if !DialogueStatus::from_wire(status).pending() {
            if let Some(draft) = self.plan_draft.as_mut() {
                draft.finish(
                    context,
                    turn,
                    reply,
                    jterm_core::review_input::contains_noncontrol_visual_spoofing,
                );
                if let Some(view) = draft.view(context) {
                    self.dialogue_text = view.status.into();
                }
            }
        }
        true
    }

    fn request_plan_draft(&mut self, context: &host::ContextRef, goal: &str) -> Result<(), String> {
        if self.context.as_ref() != Some(context) || context.project_id.is_none() {
            return Err("Choose the current project scope before drafting a plan.".into());
        }
        if !plan_draft_allowed(
            self.dialogue_status.pending(),
            self.capture_requested.is_some()
                || self.selection_request.is_some()
                || self.selection_review.is_some()
                || self.approved_selection.is_some()
                || self.selection_grant_pending.pending()
                || self.conversation_source.is_some()
                || self
                    .conversation_selection_until
                    .is_some_and(|until| until > Instant::now()),
        ) {
            return Err(
                "Finish the current reply and revoke active selection reuse before drafting."
                    .into(),
            );
        }
        let prompt = host::plan_draft::prompt(
            goal,
            jterm_core::review_input::contains_noncontrol_visual_spoofing,
        )?;
        let turn = uuid::Uuid::new_v4().to_string();
        let runtime = self.runtime.as_mut().ok_or("Eva is unavailable.")?;
        if !runtime.gate.admits_work_card()
            || !runtime.gate.conversation_supported()
            || self
                .plans
                .view(runtime, context)
                .is_none_or(|view| !view.loaded)
        {
            return Err("Load the current project plans before drafting.".into());
        }
        let request = runtime.provider_card.dialogue(
            ModelRole::default(),
            turn.clone(),
            context.clone(),
            prompt,
            None,
        )?;
        self.materials.cancel(runtime);
        self.plan_draft = Some(host::plan_draft::PlanDraft::pending(
            context.clone(),
            turn.clone(),
        ));
        self.dialogue_save.clear();
        self.dialogue_turn = Some((turn, context.clone()));
        self.dialogue_text.clear();
        self.dialogue_displayed = false;
        self.dialogue_status = DialogueStatus::PREPARING;
        // Draft replies belong exclusively to the typed plan preview, not to
        // ordinary dialogue Save/display receipts or earlier-reply retention.
        self.dialogue_has_private_source = true;
        self.dialogue_display_pending = None;
        runtime.send(request);
        Ok(())
    }

    fn memory_retrieval_ui(&mut self, ui: &mut Ui, context: &host::ContextRef) {
        if self
            .memory_retrieval_until
            .is_some_and(|until| until <= Instant::now())
        {
            self.memory_retrieval.clear();
            self.memory_retrieval_until = None;
        }
        ui.label("Reuse approved memories for 30 minutes");
        let allowed = [
            (
                "Current task",
                context.task_id.clone().map(host::MemoryScope::Task),
            ),
            (
                "Current project",
                context.project_id.clone().map(host::MemoryScope::Project),
            ),
            ("Global", Some(host::MemoryScope::Global)),
        ];
        let mut scopes = self.memory_retrieval.clone();
        ui.horizontal_wrapped(|ui| {
            for (label, scope) in allowed
                .into_iter()
                .filter_map(|(label, scope)| scope.map(|scope| (label, scope)))
            {
                let mut selected = scopes.contains(&scope);
                if ui.checkbox(&mut selected, label).changed() {
                    scopes.retain(|old| old != &scope);
                    if selected {
                        scopes.push(scope);
                    }
                }
            }
            if ui
                .add_enabled(
                    !scopes.is_empty(),
                    egui::Button::new("Pause memory retrieval"),
                )
                .clicked()
            {
                scopes.clear();
            }
        });
        if scopes != self.memory_retrieval {
            self.send_memory_retrieval(context.clone(), scopes);
        }
    }

    fn conversation_transfer_ui(&mut self, ui: &mut Ui) {
        let Some(context) = self.context.clone() else {
            return;
        };
        ui.collapsing("Continue in another window", |ui| {
            ui.label("Use the same project ID in both windows. Selection and memory permissions stay with the original source.");
            if context.task_id.is_some() {
                ui.label("Set the project in a pane without a task.");
            }
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.project_conversation_draft)
                    .hint_text("Shared project ID").char_limit(128));
                let project = self.project_conversation_draft.trim();
                if ui.add_enabled(
                    context.task_id.is_none()
                        && !self.dialogue_status.pending()
                        && (project.is_empty() || host::valid_scope(&host::MemoryScope::Project(project.into()))),
                    egui::Button::new("Use project scope"),
                ).clicked() {
                    if project.is_empty() {
                        self.project_conversations.remove(&context.pane_id);
                    } else {
                        if self.project_conversations.len() >= 32
                            && !self.project_conversations.contains_key(&context.pane_id)
                        {
                            self.project_conversations.pop_first();
                        }
                        self.project_conversations.insert(context.pane_id.clone(), project.into());
                    }
                    ui.ctx().request_repaint();
                }
            });
            let runtime = self.runtime.as_mut().unwrap();
            if ui.add_enabled(!self.dialogue_status.pending(), egui::Button::new("Create one-use code")).clicked() {
                runtime.send(Request::ConversationTransferExport { context: context.clone() });
            }
            if let Some(code) = self.conversation_transfer.code() {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Copy code").clicked() {
                        ui.ctx().copy_text(code.to_owned());
                    }
                    if ui.button("Revoke code").clicked() {
                        runtime.send(Request::ConversationTransferRevoke { context: context.clone() });
                    }
                });
            }
            let mut input = self.conversation_transfer.input().to_owned();
            if ui.add(egui::TextEdit::singleline(&mut input).hint_text("Paste a code").password(true).char_limit(128)).changed() {
                self.conversation_transfer.set_input(&input);
            }
            if ui.add_enabled(
                self.conversation_transfer.can_import() && !self.dialogue_status.pending(),
                egui::Button::new("Continue here"),
            ).clicked() {
                if let Some(request) = self.conversation_transfer.import(context.clone()) {
                    runtime.send(request);
                }
            }
            if !self.conversation_transfer.status().is_empty() {
                ui.label(self.conversation_transfer.status());
            }
        });
    }

    pub(crate) fn selected_material_task(
        &mut self,
        id: Option<jterm_core::agent_workspace::ConversationId>,
    ) {
        if let Some(runtime) = self.runtime.as_mut() {
            self.materials.selected(id, runtime);
        }
    }
    pub(crate) fn review_workspace_materials(
        &mut self,
        ctx: &egui::Context,
        row: &WorkspaceRow,
        revision: u64,
    ) {
        let Some(context) = self.context.clone() else {
            self.materials.notice = "Connect Eva and choose the saved project first.".into();
            return;
        };
        self.card = true;
        self.card_settings = false;
        if let Some(runtime) = self.runtime.as_mut() {
            self.materials.begin(
                context,
                row.id.clone(),
                row.cwd.clone(),
                revision,
                ctx,
                runtime,
            );
        }
    }

    pub fn observe_context(
        &mut self,
        ctx: &egui::Context,
        pane_id: String,
        task_id: Option<String>,
        revision: u64,
    ) {
        let project_id = self.project_conversations.get(&pane_id).cloned();
        let mut context = host::ContextRef {
            host_id: self.runtime(ctx).gate.host_id().into(),
            pane_id,
            task_id,
            project_id,
            revision: revision.max(1),
        };
        if self.context_source_revision != revision
            || self
                .context
                .as_ref()
                .is_none_or(|previous| draft_scope(previous) != draft_scope(&context))
        {
            self.dialogue_editor_scope.retire(&mut self.dialogue_draft);
            self.conversation_id = None;
            self.conversation_requested = None;
            self.dialogue_turn = None;
            self.plan_draft = None;
            self.dialogue_save.clear();
            self.dialogue_text.clear();
            self.dialogue_display_pending = None;
            self.dialogue_status = DialogueStatus::READY;
            self.materials.cancel(self.runtime.as_mut().unwrap());
            self.context_source_revision = revision;
            context.revision = self.context.as_ref().map_or(context.revision, |previous| {
                previous.revision.saturating_add(1).max(context.revision)
            });
            let scope = draft_scope(&context);
            if let Some(previous) = self
                .context
                .as_ref()
                .map(draft_scope)
                .filter(|old| old != &scope)
            {
                let draft = std::mem::take(&mut self.dialogue_draft);
                if !draft.is_empty() {
                    if self.scoped_drafts.len() >= 32 {
                        self.scoped_drafts.pop_first();
                    }
                    self.scoped_drafts.insert(previous, draft);
                }
                self.dialogue_draft = self.scoped_drafts.remove(&scope).unwrap_or_default();
            }
            self.plans = Default::default();
            self.selection_grant_pending.clear();
            self.plan_pane.scope_changed(Some(&context));
            self.context = Some(context.clone());
            self.project_switch.observe_context(Some(&context));
            self.attention_review = None;
            self.earlier_replies.clear();
            self.memory_retrieval.clear();
            self.memory_retrieval_until = None;
            self.memory_review = None;
            self.memory_typed_pending = None;
            self.memory_review_kind = None;
            self.memory_managed_scope = None;
            self.memory_scope_review = None;
            self.selection_review = None;
            self.selection_request = None;
            self.capture_requested = None;
            self.approved_selection = None;
            self.conversation_source = None;
            self.conversation_paused = false;
            self.conversation_selection_until = None;
            self.conversation_history = None;
            self.conversation_transfer.clear();
            self.model_role = ModelRole::Work;
            self.memory_entries.clear();
            self.runtime(ctx).send(Request::ContextObserved { context });
        }
    }

    pub(crate) fn needs_local_material_observation(&self) -> bool {
        self.card && self.materials.needs_local_observation()
    }

    pub(crate) fn observe_local_material_directory(&mut self, local: Option<(String, i32)>) {
        self.materials.observe_local(local);
    }
    /// Static, explicitly requested history. No avatar; loading never moves focus.
    fn history_ui(&mut self, ui: &mut Ui) {
        let Self {
            runtime,
            context,
            history_error,
            history_text,
            ..
        } = self;
        let Some(runtime) = runtime.as_mut() else {
            return;
        };
        let mut scope = runtime.history.scope();
        egui::ComboBox::from_label("History scope")
            .selected_text(host::history::scope_label(scope))
            .show_ui(ui, |ui| {
                for option in host::history::SCOPES {
                    ui.selectable_value(&mut scope, option, host::history::scope_label(option));
                }
            });
        runtime.history.set_scope(scope);
        ui.label("Eva dialogue only. Terminal output and voice transcripts are never included.");
        let (load, older) = ui
            .horizontal(|ui| {
                (
                    ui.add_enabled(
                        !runtime.history.pending(),
                        egui::Button::new("Load history"),
                    )
                    .clicked(),
                    ui.add_enabled(runtime.history.can_load_older(), egui::Button::new("Older"))
                        .clicked(),
                )
            })
            .inner;
        if load || older {
            let result = match context.clone() {
                Some(context) => {
                    runtime.send(Request::ContextObserved {
                        context: context.clone(),
                    });
                    runtime.request_history(&context, older)
                }
                None => Err("Focus a terminal pane first."),
            };
            *history_error = result
                .err()
                .map(|message| (message.to_owned(), runtime.history.revision()));
        }
        let revision = runtime.history.revision();
        match history_error.as_ref().filter(|(_, at)| *at == revision) {
            Some((message, _)) => {
                ui.label(message.as_str());
            }
            None if runtime.history.status().is_empty() => {
                ui.label("Nothing is loaded until you choose Load history.");
            }
            None => {
                ui.label(runtime.history.status());
            }
        }
        if history_text.as_ref().is_none_or(|(at, _)| *at != revision) {
            *history_text = Some((revision, runtime.history.text(context.as_ref())));
        }
        if let Some((_, text)) = history_text.as_ref().filter(|(_, t)| !t.is_empty()) {
            egui::ScrollArea::vertical()
                .id_salt("eva-history")
                .max_height(320.0)
                .show(ui, |ui| {
                    ui.label(text.as_str());
                });
        }
    }
    fn current_memory_scope(&self) -> Option<host::MemoryScope> {
        self.memory_managed_scope.clone().or_else(|| {
            if self.memory_project {
                self.context
                    .as_ref()
                    .and_then(|context| context.project_id.clone())
                    .map(host::MemoryScope::Project)
            } else if self.memory_global {
                Some(host::MemoryScope::Global)
            } else {
                self.context
                    .as_ref()
                    .and_then(|c| c.task_id.clone())
                    .map(host::MemoryScope::Task)
            }
        })
    }
    fn memory_ui(&mut self, ui: &mut Ui) {
        let Some(context) = self.context.clone() else {
            ui.label("No current context");
            return;
        };
        ui.collapsing("Manage archived task/project memory (never model retrieval)",|ui|{
            ui.horizontal(|ui|{
                if ui.button("Discover task scopes").clicked(){self.runtime.as_mut().unwrap().send(Request::TaskScopes{after:None});}
                if ui.add_enabled(self.next_task_scope.is_some(),egui::Button::new("More scopes")).clicked(){self.runtime.as_mut().unwrap().send(Request::TaskScopes{after:self.next_task_scope.clone()});}
            });
            ui.horizontal(|ui|{
                if ui.button("Discover stored memory scopes").clicked(){self.runtime.as_mut().unwrap().send(Request::MemoryScopes{after:None});}
                if ui.add_enabled(self.next_stored_scope.is_some(),egui::Button::new("More stored scopes")).clicked(){self.runtime.as_mut().unwrap().send(Request::MemoryScopes{after:self.next_stored_scope.clone()});}
            });
            for scope in self.stored_scopes.clone(){
                ui.horizontal(|ui|{
                    ui.label(format!("Stored {scope:?}"));
                    if ui.button("Review stored scope access").clicked(){self.runtime.as_mut().unwrap().send(Request::MemoryScopeReviewRequested{context:context.clone(),scope});}
                });
            }
            for item in self.task_scopes.clone(){
                ui.label(format!("Task {} · owner {}",item.task_id,item.owner_host_id));
                ui.horizontal(|ui|{
                    if ui.button("Review task access").clicked(){self.runtime.as_mut().unwrap().send(Request::MemoryScopeReviewRequested{context:context.clone(),scope:host::MemoryScope::Task(item.task_id.clone())});}
                    if let Some(project)=&item.project_id {if ui.button("Review project access").clicked(){self.runtime.as_mut().unwrap().send(Request::MemoryScopeReviewRequested{context:context.clone(),scope:host::MemoryScope::Project(project.clone())});}}
                });
            }
            ui.horizontal(|ui|{ui.label("Exact archived scope ID");ui.add(egui::TextEdit::singleline(&mut self.archive_scope_input).char_limit(128));ui.checkbox(&mut self.archive_scope_project,"Project (otherwise task)");});
            if ui.button("Review this archived scope").clicked(){let id=self.archive_scope_input.trim().to_owned();let scope=if self.archive_scope_project{host::MemoryScope::Project(id)}else{host::MemoryScope::Task(id)};self.runtime.as_mut().unwrap().send(Request::MemoryScopeReviewRequested{context:context.clone(),scope});}
            if let Some((origin,scope,review_id,digest))=self.memory_scope_review.clone(){
                ui.label(format!("Management-only access: {scope:?}"));ui.small(format!("Digest {digest}"));
                ui.label("Allows inspection/edit/deletion only. Does not adopt the task or allow model retrieval.");
                if ui.add_enabled(origin==context,egui::Button::new("Approve exact management scope")).clicked(){
                    self.runtime.as_mut().unwrap().send(Request::MemoryScopeApprove{context:origin.clone(),review_id,digest});
                    self.memory_managed_scope=Some(scope.clone());self.memory_scope_review=None;self.memory_entries.clear();self.memory_review=None;self.memory_typed_pending=None;self.memory_review_kind=None;self.memory_edit_target=None;
                    self.runtime.as_mut().unwrap().send(Request::MemoryList{context:origin,scope,query:String::new(),before_id:None});
                }
                if ui.button("Dismiss scope review").clicked(){self.memory_scope_review=None;}
            }
        });
        if let Some(scope) = self.memory_managed_scope.clone() {
            ui.label(format!("Managing archived scope: {scope:?}"));
            if ui.button("Return to current task/global scope").clicked() {
                self.memory_managed_scope = None;
                self.memory_entries.clear();
                self.memory_review = None;
                self.memory_typed_pending = None;
                self.memory_review_kind = None;
                self.memory_edit_target = None;
            }
        }
        if ui
            .add_enabled(
                self.memory_managed_scope.is_none() && context.project_id.is_some(),
                egui::Checkbox::new(&mut self.memory_project, "Current project scope"),
            )
            .changed()
        {
            self.memory_global = false;
            self.memory_entries.clear();
            self.memory_review = None;
            self.memory_typed_pending = None;
            self.memory_review_kind = None;
            self.memory_edit_target = None;
        }
        if ui
            .checkbox(
                &mut self.memory_global,
                "Global scope (shared across projects)",
            )
            .changed()
        {
            self.memory_project = false;
            self.memory_entries.clear();
            self.memory_review = None;
            self.memory_typed_pending = None;
            self.memory_review_kind = None;
            self.memory_edit_target = None;
        }
        let scope = self.current_memory_scope();
        let exchange = self.dialogue_save.turn_id().map(str::to_owned);
        if ui
            .add_enabled(
                exchange.is_some() && scope.is_some(),
                egui::Button::new("Review saving this exchange"),
            )
            .clicked()
        {
            if let (Some(turn), Some(scope)) = (exchange, scope.clone()) {
                match self.dialogue_save.proposal(&turn, &context, scope) {
                    Ok(change) => {
                        self.memory_review = None;
                        self.memory_typed_pending = None;
                        self.memory_review_kind = None;
                        self.runtime.as_mut().unwrap().send(Request::MemoryPropose {
                            context: context.clone(),
                            change,
                        });
                        self.memory_status =
                            "Review the full exchange and scope. Nothing has been saved yet."
                                .into();
                    }
                    Err(reason) => self.memory_status = reason.into(),
                }
            }
        }
        // Eva's spoken replies stay only briefly in Eva's memory. The
        // coordinator verifies the text against the recorded reply; the normal
        // review still decides whether anything is saved.
        let (voice_pending, voice_status, voice_revision) = {
            let runtime = self.runtime.as_ref().unwrap();
            (
                runtime.voice_text.pending(),
                runtime.voice_text.status().to_owned(),
                runtime.voice_text.revision(),
            )
        };
        let (review_voice, forget_voice) = ui
            .horizontal_wrapped(|ui| {
                (
                    ui.add_enabled(
                        scope.is_some() && !voice_pending,
                        egui::Button::new("Review saving Eva's last spoken reply"),
                    )
                    .clicked(),
                    ui.add_enabled(
                        !voice_pending,
                        egui::Button::new("Forget Eva's retained spoken text"),
                    )
                    .clicked(),
                )
            })
            .inner;
        let result = if review_voice {
            scope.clone().map(|scope| {
                self.memory_review = None;
                self.memory_typed_pending = None;
                self.memory_review_kind = None;
                self.runtime
                    .as_mut()
                    .unwrap()
                    .request_voice_text_review(&context, scope)
            })
        } else if forget_voice {
            Some(self.runtime.as_mut().unwrap().forget_voice_text(&context))
        } else {
            None
        };
        if let Some(Err(reason)) = result {
            self.voice_text_error = Some((reason.into(), voice_revision));
        }
        let current = self.runtime.as_ref().unwrap().voice_text.revision();
        ui.label(match &self.voice_text_error {
            Some((message, at)) if *at == current => message.clone(),
            _ if voice_status.is_empty() || current != voice_revision => {
                let status = self.runtime.as_ref().unwrap().voice_text.status();
                if status.is_empty() {
                    "Eva keeps recent spoken replies only briefly in memory. Nothing is saved unless you review it here.".to_owned()
                } else {
                    status.to_owned()
                }
            }
            _ => voice_status,
        });
        ui.label(if self.memory_managed_scope.is_some() {
            "Archived management only: changes below use the exact reviewed scope above, never model retrieval."
        } else if self.memory_project {
            "Current project changes require explicit review below."
        } else if self.memory_global {
            "Global changes require explicit review below."
        } else {
            "Current task only. Choose Global explicitly if no task is active."
        });
        if ui
            .checkbox(&mut self.memory_paused, "Pause memory")
            .changed()
        {
            self.runtime.as_mut().unwrap().send(Request::MemoryPause {
                paused: self.memory_paused,
            });
        }
        let search_label = ui.label("Search");
        ui.add(egui::TextEdit::singleline(&mut self.memory_query).desired_width(f32::INFINITY))
            .labelled_by(search_label.id);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Inspect").clicked() {
                if let Some(scope) = scope.clone() {
                    self.runtime.as_mut().unwrap().send(Request::MemoryList {
                        context: context.clone(),
                        scope,
                        query: self.memory_query.clone(),
                        before_id: None,
                    });
                }
            }
            if ui
                .add_enabled(self.memory_next.is_some(), egui::Button::new("Next"))
                .clicked()
            {
                if let Some(scope) = scope.clone() {
                    self.runtime.as_mut().unwrap().send(Request::MemoryList {
                        context: context.clone(),
                        scope,
                        query: self.memory_query.clone(),
                        before_id: self.memory_next,
                    });
                }
            }
        });
        let confidence_label = ui.label("Confidence 0–1000 (empty clears)");
        ui.add(egui::TextEdit::singleline(&mut self.memory_confidence).char_limit(4))
            .labelled_by(confidence_label.id);
        let half_life_label = ui.label("Confidence half-life in days (optional)");
        ui.add(egui::TextEdit::singleline(&mut self.memory_half_life_days).char_limit(12))
            .labelled_by(half_life_label.id);
        for row in self.memory_entries.clone() {
            let entry = &row.entry;
            ui.label(format!("{} = {}", entry.key, entry.value));
            ui.small(format!(
                "Scope {:?} · revision {} · consent {}",
                entry.scope, entry.revision, entry.consent_status
            ));
            for line in work_card::memory_detail_lines(&row) {
                ui.small(line);
            }
            let runtime = self.runtime.as_mut().expect("memory card runtime");
            if self
                .plans
                .can_open_memory_report_source(runtime, &context, &row)
                && ui.button("Open report source").clicked()
            {
                if let Err(reason) =
                    self.plans
                        .open_memory_report_source(runtime, &context, &row, Instant::now())
                {
                    self.memory_status = reason;
                }
            }
            if let Some(source) = self
                .plans
                .memory_report_source_view(runtime, &context, &row)
            {
                if !source.status.is_empty() {
                    ui.small(&source.status);
                }
                if let Some(text) = source.text.as_deref() {
                    egui::ScrollArea::vertical()
                        .id_salt(("eva-memory-report-source", entry.id))
                        .max_height(220.0)
                        .show(ui, |ui| {
                            ui.monospace(text);
                        });
                }
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("Edit draft").clicked() {
                    self.memory_key = entry.key.clone();
                    self.memory_value = entry.value.clone();
                    self.memory_kind = row
                        .metadata
                        .as_ref()
                        .map_or(host::MemoryManagementKind::Note, |metadata| metadata.kind);
                    self.memory_edit_target = Some(MemoryEditTarget {
                        scope: entry.scope.clone(),
                        key: entry.key.clone(),
                        revision: entry.revision,
                        expires_at: entry.expires_at,
                        kind: row.metadata.as_ref().map(|metadata| metadata.kind),
                    });
                }
                if ui
                    .add_enabled(
                        self.runtime
                            .as_ref()
                            .unwrap()
                            .gate
                            .memory_confidence_supported(),
                        egui::Button::new("Review confidence"),
                    )
                    .clicked()
                {
                    match work_card::memory_confidence_change(
                        entry,
                        &self.memory_confidence,
                        &self.memory_half_life_days,
                    ) {
                        Ok(change) => {
                            self.memory_review = None;
                            self.memory_typed_pending = None;
                            self.memory_review_kind = None;
                            self.runtime.as_mut().unwrap().send(Request::MemoryPropose {
                                context: context.clone(),
                                change,
                            });
                        }
                        Err(reason) => self.memory_status = reason.into(),
                    }
                }
                if ui.button("Review deletion").clicked() {
                    self.memory_review = None;
                    self.memory_typed_pending = None;
                    self.memory_review_kind = None;
                    self.runtime.as_mut().unwrap().send(Request::MemoryPropose {
                        context: context.clone(),
                        change: host::MemoryChange::Delete {
                            id: entry.id,
                            expected_revision: entry.revision,
                        },
                    });
                }
            });
        }
        ui.horizontal(|ui| {
            ui.label("Key");
            ui.text_edit_singleline(&mut self.memory_key);
        });
        let memory_text_label = ui.label("Memory text");
        ui.add(
            egui::TextEdit::multiline(&mut self.memory_value)
                .desired_rows(2)
                .char_limit(4000),
        )
        .labelled_by(memory_text_label.id);
        ui.label("Memory kind");
        let typed_supported = self.runtime.as_ref().unwrap().gate.memory_typed_supported();
        ui.add_enabled_ui(typed_supported && self.memory_edit_target.is_none(), |ui| {
            egui::ComboBox::from_id_salt("eva-memory-kind")
                .selected_text(work_card::memory_kind_label(self.memory_kind))
                .show_ui(ui, |ui| {
                    for kind in [
                        host::MemoryManagementKind::Note,
                        host::MemoryManagementKind::Preference,
                        host::MemoryManagementKind::ProjectKnowledge,
                        host::MemoryManagementKind::Experience,
                        host::MemoryManagementKind::Procedure,
                    ] {
                        ui.selectable_value(
                            &mut self.memory_kind,
                            kind,
                            work_card::memory_kind_label(kind),
                        );
                    }
                });
        });
        ui.horizontal_wrapped(|ui| {
            if ui.button("Review save").clicked() {
                if let Some(scope) = scope.clone() {
                    let target = self.memory_edit_target.as_ref();
                    if target
                        .is_some_and(|entry| entry.scope != scope || entry.key != self.memory_key)
                    {
                        self.memory_status =
                            "Choose Edit draft on the memory you want to correct.".into();
                        return;
                    }
                    let change = host::MemoryChange::Put {
                        scope,
                        key: self.memory_key.clone(),
                        value: self.memory_value.clone(),
                        source_event_id: format!("manual-{}", uuid::Uuid::new_v4()),
                        expected_revision: target.map(|entry| entry.revision),
                        expires_at: target.and_then(|entry| entry.expires_at),
                    };
                    let kind = target
                        .and_then(|entry| entry.kind)
                        .unwrap_or(self.memory_kind);
                    if target.is_some_and(|entry| entry.kind.is_none())
                        && kind != host::MemoryManagementKind::Note
                    {
                        self.memory_status =
                            "Refresh the memory metadata before editing its kind.".into();
                        return;
                    }
                    self.memory_review = None;
                    self.memory_typed_pending = None;
                    self.memory_review_kind = None;
                    if kind == host::MemoryManagementKind::Note {
                        self.runtime.as_mut().unwrap().send(Request::MemoryPropose {
                            context: context.clone(),
                            change,
                        });
                    } else if typed_supported {
                        self.memory_typed_pending = Some((context.clone(), change.clone(), kind));
                        self.runtime
                            .as_mut()
                            .unwrap()
                            .send(Request::MemoryProposeTyped {
                                context: context.clone(),
                                change,
                                kind,
                            });
                    } else {
                        self.memory_status =
                            "Update the Eva coordinator to save typed memories.".into();
                    }
                }
            }
            if ui.button("Review clear scope").clicked() {
                self.memory_review = None;
                self.memory_typed_pending = None;
                self.memory_review_kind = None;
                if let Some(scope) = scope {
                    self.runtime.as_mut().unwrap().send(Request::MemoryPropose {
                        context: context.clone(),
                        change: host::MemoryChange::Clear { scope },
                    });
                }
            }
        });
        if let Some((origin, review)) = self.memory_review.clone() {
            ui.separator();
            ui.label("Review exact change (not saved yet)");
            ui.label(match self.memory_review_kind {
                Some(kind) => work_card::typed_memory_review_text(kind, &review),
                None => work_card::memory_review_text(&review),
            });
            ui.small(format!("Digest {}", review.digest));
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        origin == context,
                        egui::Button::new("Approve this exact change"),
                    )
                    .clicked()
                {
                    self.runtime.as_mut().unwrap().send(Request::MemoryApprove {
                        context: origin,
                        review_id: review.id,
                        digest: review.digest,
                    });
                    self.memory_review = None;
                    self.memory_typed_pending = None;
                    self.memory_review_kind = None;
                }
                if ui.button("Cancel change").clicked() {
                    self.runtime.as_mut().unwrap().send(Request::MemoryCancel {
                        review_id: review.id,
                    });
                    self.memory_review = None;
                    self.memory_typed_pending = None;
                    self.memory_review_kind = None;
                }
            });
        }
        ui.label(&self.memory_status);
    }
    pub fn observe_task(
        &mut self,
        ctx: &egui::Context,
        task_id: String,
        revision: u64,
        status: host::TaskStatus,
    ) {
        let fact = (task_id, revision, status);
        if self.task.as_ref() != Some(&fact) {
            self.task = Some(fact.clone());
            self.runtime(ctx).send(Request::TaskObservation {
                task_id: fact.0,
                context_revision: fact.1,
                status: fact.2,
            });
        }
    }
    pub fn draw(
        &mut self,
        ui: &mut Ui,
        surface: Option<(String, String, egui::Rect)>,
        interactive: bool,
    ) {
        let pass = ui.ctx().cumulative_pass_nr();
        if self.expression.is_some() {
            self.mouse_follow.park();
            self.pose_key = None;
            self.visual_token = None;
            self.body.clear();
            self.cache = None;
            return;
        }
        if self.painted_pass == Some(pass) {
            return;
        }
        let anchor = surface
            .as_ref()
            .map(|(session, block, _)| (session.clone(), block.clone()));
        let anchor_changed = self.anchor != anchor;
        if anchor_changed {
            self.anchor = anchor;
            self.pose_key = None;
            self.body.clear();
            self.cache = None;
        }
        let safe = surface.map(|(_, _, rect)| rect);
        let selecting = ui.input(|i| i.pointer.any_down());
        let active = !interactive
            || self.card_preedit
            || ui.input(|i| {
                !i.keys_down.is_empty()
                    || i.events.iter().any(|e| {
                        matches!(
                            e,
                            egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Ime(_)
                        )
                    })
            });
        if self.input != Some((active, selecting)) {
            self.input = Some((active, selecting));
            self.runtime(ui.ctx())
                .send(Request::Input { active, selecting });
        }
        // Never obscure composer, selection, IME, approvals, or uncertain space.
        let safe = crate::eva_glyphs::protected_region(safe, active, selecting);
        if safe.is_some() && self.metrics.refresh(ui) {
            self.cache = None;
        }
        let mut grid = safe.and_then(|r| self.metrics.grid_for(r));
        let safe = safe.filter(|r| grid.is_some() || crate::eva_glyphs::label_fits(*r));
        let geometry = safe.map(|r| host::Rect {
            x: r.min.x as f64,
            y: r.min.y as f64,
            width: r.width() as f64,
            height: r.height() as f64,
        });
        let pointer = ui.input(|i| i.pointer.hover_pos().filter(|_| i.focused));
        self.mouse_follow
            .observe(pointer.map(|p| (p.x as f64, p.y as f64)));
        let walk = geometry.filter(|area| self.mouse_follow.inside(*area));
        if walk.is_some() {
            if grid == Some(host::expressions::BodyGrid::Full) {
                grid = Some(host::expressions::BodyGrid::Compact);
            }
        } else {
            self.mouse_follow.park();
        }
        // Keep the last advertised rect until the new offer is sent. A lost
        // anchor must publish empty candidates to revoke its old eligibility.
        if anchor_changed || geometry != self.geometry {
            self.geometry = geometry;
            self.revision += 1;
            let viewport = ui.clip_rect();
            let revision = self.revision;
            self.runtime(ui.ctx()).send(Request::Geometry {
                revision,
                viewport: host::Rect {
                    x: viewport.min.x as f64,
                    y: viewport.min.y as f64,
                    width: viewport.width() as f64,
                    height: viewport.height() as f64,
                },
                candidates: geometry.into_iter().collect(),
                exclusions: vec![],
            });
        }
        let Some(safe) = safe else {
            self.visual_token = None;
            self.pose_key = None;
            self.body.clear();
            self.cache = None;
            return;
        };
        let runtime = self.runtime(ui.ctx());
        let Some(token) = runtime.gate.token().cloned() else {
            self.mouse_follow.park();
            self.visual_token = None;
            self.pose_key = None;
            self.body.clear();
            self.cache = None;
            return;
        };
        let work_pose = runtime.gate.work_pose();
        let local_calm_idle = runtime.gate.local_calm_idle();
        let known_pose = atlas::Pose::from_key(runtime.gate.pose());
        let quiet_motion = runtime.gate.quiet() || runtime.gate.night();
        if self.visual_token.as_ref() != Some(&token) {
            self.visual_token = Some(token.clone());
            self.pose_key = None;
        }
        let body_id = egui::Id::new((
            "eva-companion-body",
            token.boot_id,
            token.incarnation,
            token.epoch,
        ));
        let Some(pose) = known_pose else {
            self.pose_key = None;
            self.body.clear();
            self.cache = None;
            return;
        };
        let pose_clock_key = Some((pose, work_pose));
        let now = Instant::now();
        if self.pose_key != pose_clock_key
            || now.duration_since(self.last_frame_at) > std::time::Duration::from_secs(30)
        {
            self.born = now;
            self.pose_key = pose_clock_key;
        }
        self.last_frame_at = now;
        let mut request = atlas::Request::new(self.skin, pose);
        request.motion = if self.motion == atlas::Motion::Full && quiet_motion {
            atlas::Motion::Calm
        } else {
            self.motion
        };
        request.reduced_motion = self.reduced_motion;
        request.elapsed_ms = self.born.elapsed().as_millis() as u64;
        let visible_motion = if self.reduced_motion || self.motion == atlas::Motion::Static {
            Motion::Static
        } else {
            Motion::Animated
        };
        let Some(grid) = grid else {
            self.body.clear();
            self.cache = None;
            // Below the miniature glyph envelope only text can fit.
            if crate::eva_glyphs::label_fits(safe) {
                ui.painter().with_clip_rect(safe).text(
                    safe.right_bottom(),
                    egui::Align2::RIGHT_BOTTOM,
                    format!(
                        "Eva · {}",
                        work_pose
                            .map(host::expressions::work_label)
                            .unwrap_or(pose.key())
                    ),
                    FontId::monospace(11.0),
                    ui.visuals().text_color(),
                );
                self.runtime(ui.ctx()).body_submitted(pass);
                self.painted_pass = Some(pass);
                self.trace.body_drawn(visible_motion, pose.key(), 0);
            }
            return;
        };
        self.body
            .update_grid(request, work_pose, grid, local_calm_idle);
        let Some(frame) = self.body.frame() else {
            return;
        };
        let style = BodyStyle {
            glyph_revision: self.body.glyph_revision(),
            contrast: self.high_contrast,
            dark: ui.visuals().dark_mode,
            scale: ui.ctx().pixels_per_point().to_bits(),
            text: ui.visuals().text_color(),
        };
        if self
            .cache
            .as_ref()
            .is_none_or(|(cached, _)| cached != &style)
        {
            let galley = crate::eva_glyphs::shape(ui, frame, self.skin, self.high_contrast);
            self.cache = Some((style, galley));
        }
        let galley = self.cache.as_ref().unwrap().1.clone();
        if let Some(area) = walk {
            let motion = if self.reduced_motion {
                atlas::Motion::Static
            } else {
                request.motion
            };
            let size = galley.size();
            let Some(actor) =
                self.mouse_follow
                    .step(now, area, (size.x as f64, size.y as f64), motion)
            else {
                return;
            };
            // No interact() or tooltip here: terminal links and drag selection
            // must work even if the pointer crosses Eva while she catches up.
            let rect = egui::Rect::from_min_size(egui::pos2(actor.x as f32, actor.y as f32), size);
            if crate::eva_glyphs::paint(ui, rect, galley).is_none() {
                return;
            }
            if let Some(at) = self.mouse_follow.deadline() {
                crate::session::request_publication_repaint(
                    ui.ctx(),
                    at.saturating_duration_since(now),
                );
            }
        } else {
            let Some(rect) = crate::eva_glyphs::paint(ui, safe, galley) else {
                return;
            };
            let label = host::expressions::display_label(frame);
            let response = ui
                .interact(rect, body_id, egui::Sense::click())
                .on_hover_text(label);
            response
                .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
            if response.clicked() {
                self.card = true;
            }
        }
        let index = frame.frame_index;
        let next = frame.next_frame_in_ms;
        self.runtime(ui.ctx()).body_submitted(pass);
        self.painted_pass = Some(pass);
        self.trace.body_drawn(visible_motion, pose.key(), index);
        if let Some(ms) = next {
            crate::session::request_publication_repaint(
                ui.ctx(),
                std::time::Duration::from_millis(ms),
            );
        }
    }
}

fn render_reply(ui: &mut Ui, reply: &str) -> bool {
    let mut visible = false;
    for (index, part) in work_card::reply_parts(reply).into_iter().enumerate() {
        match part {
            ReplyPart::Text(text) => {
                visible |= ui.label(text).rect.intersects(ui.clip_rect());
            }
            ReplyPart::Code(code) => {
                ui.push_id(index, |ui| {
                    if ui.button("Copy code").clicked() {
                        ui.ctx().copy_text(code.to_owned());
                    }
                    let disclosure = egui::CollapsingHeader::new("Code block")
                        .default_open(code.lines().count() <= 8)
                        .show(ui, |ui| ui.label(RichText::new(code).monospace()));
                    visible |= disclosure
                        .body_response
                        .is_some_and(|response| response.rect.intersects(ui.clip_rect()));
                });
            }
        }
    }
    visible
}

fn agent_state(status: jterm_core::agent_task::TaskStatus) -> host::AgentTaskState {
    use jterm_core::agent_task::TaskStatus as T;
    match status {
        T::Created => host::AgentTaskState::Created,
        T::Starting => host::AgentTaskState::Starting,
        T::Working => host::AgentTaskState::Working,
        T::WaitingForApproval => host::AgentTaskState::WaitingForApproval,
        T::WaitingForHuman => host::AgentTaskState::WaitingForHuman,
        T::ReadyForReview => host::AgentTaskState::ReadyForReview,
        T::Completed => host::AgentTaskState::Completed,
        T::Failed => host::AgentTaskState::Failed,
        T::Cancelled => host::AgentTaskState::Cancelled,
        T::Archived => host::AgentTaskState::Archived,
    }
}

fn agent_validation(status: jterm_core::agent_task::TaskValidationStatus) -> host::AgentValidation {
    use jterm_core::agent_task::TaskValidationStatus as V;
    match status {
        V::NotRun => host::AgentValidation::NotRun,
        V::Running => host::AgentValidation::Running,
        V::Passed => host::AgentValidation::Passed,
        V::Failed => host::AgentValidation::Failed,
        V::Inconclusive => host::AgentValidation::Inconclusive,
        V::Cancelled => host::AgentValidation::Cancelled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn egui_deadline_delay(
        remaining: std::time::Duration,
        compensate: bool,
    ) -> (std::time::Duration, std::time::Duration) {
        let ctx = egui::Context::default();
        let mut prediction = std::time::Duration::ZERO;
        let mut delay = std::time::Duration::ZERO;
        // Drain the initial viewport's repaint requests before inspecting the
        // same scheduling path used by the native host.
        for pass in 0..4 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(pass as f64),
                    predicted_dt: 0.016,
                    ..Default::default()
                },
                |ui| {
                    if pass == 3 {
                        prediction = ui.input(|input| {
                            std::time::Duration::try_from_secs_f32(input.predicted_dt).unwrap()
                        });
                        if compensate {
                            crate::session::request_publication_repaint(ui.ctx(), remaining);
                        } else {
                            ui.ctx().request_repaint_after(remaining);
                        }
                    }
                },
            );
            delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            output.textures_delta.clear();
        }
        (delay, prediction)
    }

    #[test]
    fn ready_ipc_wake_has_no_extra_settle_pass() {
        use std::time::Duration;
        let delay_after_ready_wake = |immediate: bool| {
            let ctx = egui::Context::default();
            for pass in 0..4 {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        time: Some(pass as f64),
                        ..Default::default()
                    },
                    |_| {},
                );
                output.textures_delta.clear();
            }
            if immediate {
                ctx.request_repaint();
            } else {
                wake_shared_host(&ctx);
            }
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(4.0),
                    ..Default::default()
                },
                |_| {},
            );
            let delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            output.textures_delta.clear();
            delay
        };
        assert_eq!(delay_after_ready_wake(true), Duration::ZERO);
        assert_eq!(delay_after_ready_wake(false), Duration::MAX);
    }

    #[test]
    fn resident_glyph_cache_key_ignores_label_only_updates() {
        let mut body = host::expressions::LiveBody::default();
        let mut request = atlas::Request::new(atlas::Skin::Cat, atlas::Pose::Idle);
        request.motion = atlas::Motion::Calm;
        let style = |glyph_revision| BodyStyle {
            glyph_revision,
            contrast: false,
            dark: true,
            scale: 1.0f32.to_bits(),
            text: egui::Color32::WHITE,
        };
        body.update_resident(request, None);
        let initial_style = style(body.glyph_revision());
        let initial_label = body.frame().unwrap().accessible_label.clone();
        request.pose = atlas::Pose::Blink;
        assert!(body.update_resident(request, None));
        assert_ne!(initial_label, body.frame().unwrap().accessible_label);
        assert!(
            initial_style == style(body.glyph_revision()),
            "same pixels retain their galley"
        );
        request.elapsed_ms = 300;
        assert!(body.update_resident(request, None));
        assert!(
            initial_style != style(body.glyph_revision()),
            "closed eyes invalidate the galley"
        );
        let mut high_contrast = style(body.glyph_revision());
        high_contrast.contrast = true;
        assert!(high_contrast != style(body.glyph_revision()));
    }

    #[test]
    fn eva_exact_deadlines_do_not_repeat_unchanged_frames_before_the_boundary() {
        use std::time::Duration;
        for remaining in [
            Duration::ZERO,
            Duration::from_millis(1),
            Duration::from_millis(15),
            Duration::from_millis(16),
            Duration::from_millis(17),
            Duration::from_secs(1),
        ] {
            let (early, prediction) = egui_deadline_delay(remaining, false);
            let (compensated, _) = egui_deadline_delay(remaining, true);
            assert_eq!(early, remaining.saturating_sub(prediction));
            assert!(compensated >= remaining + Duration::from_millis(1));
        }

        let mut body = host::expressions::LiveBody::default();
        let mut request = atlas::Request::new(atlas::Skin::Cat, atlas::Pose::Idle);
        request.motion = atlas::Motion::Full;
        assert!(body.update_compact(request, None));
        let boundary = body.frame().unwrap().next_frame_in_ms.unwrap();
        request.elapsed_ms = boundary - 1;
        assert!(!body.update_compact(request, None));
        let remaining = Duration::from_millis(body.frame().unwrap().next_frame_in_ms.unwrap());
        assert_eq!(remaining, Duration::from_millis(1));
        assert_eq!(egui_deadline_delay(remaining, false).0, Duration::ZERO);
        assert!(
            !body.update_compact(request, None),
            "an early repaint still holds the same body"
        );
        assert!(egui_deadline_delay(remaining, true).0 >= remaining);
        request.elapsed_ms = boundary;
        assert!(body.update_compact(request, None));

        let show = host::expressions::Playback::new(
            host::expressions::Expression::Happy,
            atlas::Skin::Cat,
            atlas::Motion::Static,
            false,
        );
        let final_hold = show.duration() - Duration::from_millis(1);
        let remaining = show.next_wake(final_hold).unwrap();
        assert_eq!(egui_deadline_delay(remaining, false).0, Duration::ZERO);
        assert!(egui_deadline_delay(remaining, true).0 >= remaining);
        assert!(
            show.next_wake(show.duration()).is_none(),
            "expiry never rearms the stage"
        );
    }

    #[test]
    fn expression_stage_small_windows_fit_below_close_and_reuse_glyphs() {
        for (width, height) in [(220.0, 160.0), (400.0, 300.0), (900.0, 640.0)] {
            let ctx = egui::Context::default();
            let mut eva = EvaHost {
                expression: Some((
                    host::expressions::Playback::new(
                        host::expressions::Expression::Happy,
                        atlas::Skin::Cat,
                        atlas::Motion::Static,
                        false,
                    ),
                    Instant::now(),
                )),
                ..Default::default()
            };
            let input = || egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                focused: true,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input(), |ui| eva.expression_ui(ui));
            output.textures_delta.clear();
            let first = eva
                .expression_galley
                .as_ref()
                .expect("stage paints")
                .3
                .clone();
            assert!(first.size().x <= width - 16.0 + 1.0);
            assert!(first.size().y <= height - 60.0 + 1.0);
            let mut output = ctx.run_ui(input(), |ui| eva.expression_ui(ui));
            output.textures_delta.clear();
            assert!(std::sync::Arc::ptr_eq(
                &first,
                &eva.expression_galley.as_ref().unwrap().3
            ));
            eva.reduced_motion(true);
            let mut output = ctx.run_ui(input(), |ui| eva.expression_ui(ui));
            output.textures_delta.clear();
            assert!(eva.expression.is_some());
        }
    }

    #[test]
    fn project_memory_uses_only_the_current_project_and_preserves_reviewed_management() {
        let mut eva = EvaHost {
            context: Some(host::ContextRef {
                host_id: "host".into(),
                pane_id: "pane".into(),
                task_id: Some("task".into()),
                project_id: Some("alpha".into()),
                revision: 1,
            }),
            memory_project: true,
            ..EvaHost::default()
        };
        assert_eq!(
            eva.current_memory_scope(),
            Some(host::MemoryScope::Project("alpha".into()))
        );
        eva.context.as_mut().unwrap().project_id = Some("beta".into());
        assert_eq!(
            eva.current_memory_scope(),
            Some(host::MemoryScope::Project("beta".into()))
        );
        eva.context.as_mut().unwrap().project_id = None;
        assert_eq!(eva.current_memory_scope(), None);
        eva.memory_managed_scope = Some(host::MemoryScope::Project("reviewed".into()));
        assert_eq!(
            eva.current_memory_scope(),
            Some(host::MemoryScope::Project("reviewed".into()))
        );
        eva.memory_managed_scope = None;
        eva.memory_project = false;
        assert_eq!(
            eva.current_memory_scope(),
            Some(host::MemoryScope::Task("task".into()))
        );
    }

    #[test]
    fn retry_input_is_exact_and_scope_retirement_preserves_an_independent_draft() {
        let context = host::ContextRef {
            host_id: "host".into(),
            pane_id: "pane".into(),
            task_id: None,
            project_id: Some("project".into()),
            revision: 4,
        };
        let mut eva = EvaHost {
            context: Some(context.clone()),
            dialogue_turn: Some(("turn".into(), context.clone())),
            conversation_id: Some("conversation".into()),
            dialogue_status: DialogueStatus::from_wire("provider_Timeout"),
            ..EvaHost::default()
        };
        eva.dialogue_save
            .begin("turn", &context, "Original question");
        eva.dialogue_save
            .confirm_conversation("turn", &context, "conversation");
        eva.dialogue_save
            .observe("turn", &context, "provider_Timeout", None);
        assert_eq!(eva.failed_message_input(), Some("Original question"));
        eva.dialogue_draft = "Independent draft".into();
        eva.dialogue_editor_scope.retire(&mut eva.dialogue_draft);
        assert_eq!(eva.dialogue_draft, "Independent draft");
        eva.dialogue_draft = eva.failed_message_input().unwrap().to_owned();
        eva.dialogue_editor_scope.retry_active = true;
        let previous_revision = eva.dialogue_editor_scope.revision;
        eva.context.as_mut().unwrap().revision += 1;
        assert_eq!(eva.failed_message_input(), None);
        eva.dialogue_editor_scope.retire(&mut eva.dialogue_draft);
        assert!(eva.dialogue_draft.is_empty());
        assert!(eva.dialogue_editor_scope.revision > previous_revision);
    }

    #[test]
    fn card_shortcut_claims_printable_text_before_shell_input() {
        let ctx = egui::Context::default();
        let mut host = EvaHost::default();
        host.configure(true);
        let mut events = vec![
            egui::Event::Key {
                key: egui::Key::E,
                physical_key: Some(egui::Key::E),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::ALT | egui::Modifiers::SHIFT,
            },
            egui::Event::Text("E".into()),
            egui::Event::Text("unrelated".into()),
        ];
        host.route_card_shortcut(&ctx, &mut events, false, false);
        assert!(host.card_owns_input());
        assert!(host.card_focus_chat);
        assert_eq!(events, vec![egui::Event::Text("unrelated".into())]);
        assert!(host.runtime.is_none());
    }

    #[test]
    fn card_escape_leaves_terminal_and_ime_owned_gestures_alone() {
        let ctx = egui::Context::default();
        ctx.input_mut(|input| input.focused = true);
        let mut host = EvaHost::default();
        host.configure(true);
        host.toggle_card();
        let escape = |pressed| egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: Some(egui::Key::Escape),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut terminal = vec![escape(true)];
        assert!(!host.route_card_shortcut(&ctx, &mut terminal, false, false));
        assert_eq!(terminal, vec![escape(true)]);

        let preedit = egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "字".into(),
            active_range_chars: None,
        });
        let mut composition = vec![preedit.clone(), escape(true)];
        assert!(!host.route_card_shortcut(&ctx, &mut composition, true, false));
        assert_eq!(composition, vec![preedit, escape(true)]);
        let mut commit = vec![egui::Event::Ime(egui::ImeEvent::Commit("字".into()))];
        assert!(!host.route_card_shortcut(&ctx, &mut commit, true, false));

        host.dialogue_draft = "Preserved draft".into();
        host.earlier_replies.push_back("Read reply".into());
        host.show_card_settings(true);
        let mut repeat = escape(true);
        if let egui::Event::Key { repeat, .. } = &mut repeat {
            *repeat = true;
        }
        let mut back = vec![escape(true), repeat, escape(false)];
        assert!(!host.route_card_shortcut(&ctx, &mut back, true, false));
        assert!(back.is_empty());
        assert!(host.card_owns_input() && !host.card_settings && host.card_focus_chat);
        assert_eq!(host.dialogue_draft, "Preserved draft");
        assert_eq!(host.earlier_replies.front().unwrap(), "Read reply");

        let mut close = vec![escape(true), escape(false)];
        assert!(host.route_card_shortcut(&ctx, &mut close, true, false));
        assert!(close.is_empty());
        assert!(!host.card_owns_input());
    }

    #[test]
    fn open_palette_keeps_compact_card_settings_and_their_draft() {
        let ctx = egui::Context::default();
        ctx.input_mut(|input| input.focused = true);
        let mut host = EvaHost::default();
        host.configure(true);
        host.toggle_card();
        host.show_card_settings(true);
        host.dialogue_draft = "Preserved draft".into();
        let escape = |pressed| egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: Some(egui::Key::Escape),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut events = vec![escape(true), escape(false)];
        assert!(!host.route_card_shortcut(&ctx, &mut events, true, true));
        assert_eq!(events, vec![escape(true), escape(false)]);
        assert!(host.card_owns_input() && host.card_settings);
        assert_eq!(host.dialogue_draft, "Preserved draft");
        assert!(!host.route_card_shortcut(&ctx, &mut events, true, false));
        assert!(events.is_empty());
        assert!(host.card_owns_input() && !host.card_settings);
    }

    #[test]
    fn palette_selection_capture_stays_with_its_original_context() {
        let mut host = EvaHost::default();
        host.context = Some(host::ContextRef {
            host_id: "ember-review".into(),
            pane_id: "pane-one".into(),
            task_id: None,
            project_id: Some("review-project".into()),
            revision: 1,
        });
        host.queue_selection_review(true).unwrap();
        assert_eq!(host.take_capture_request(), Some(true));

        host.queue_selection_review(true).unwrap();
        host.context.as_mut().unwrap().revision += 1;
        assert_eq!(host.take_capture_request(), None);
    }

    #[test]
    fn shared_mode_is_latched_until_window_restart() {
        let mut host = EvaHost::default();
        host.configure(true);
        host.configure(false);
        assert!(host.enabled());
        assert!(host.runtime.is_none());
    }
    #[test]
    fn settings_default_to_shared_and_preserve_explicit_disable() {
        let default = crate::config::Config::default();
        assert!(default.eva_companion_enabled);
        let omitted: crate::config::Config = toml::from_str("").unwrap();
        assert!(omitted.eva_companion_enabled);
        let mut enabled = default;
        enabled.eva_companion_enabled = false;
        let serialized = toml::to_string(&enabled).unwrap();
        let decoded: crate::config::Config = toml::from_str(&serialized).unwrap();
        assert!(!decoded.eva_companion_enabled);
    }
    // Native ordering is exercised by tools/native-feedback-harness and the
    // family X11 matrix; searching source text for a submit hook cannot prove it.
    #[test]
    fn dependency_draft_blocks_implicit_selection_and_pending_dialogue_before_runtime_access() {
        let context = host::ContextRef {
            host_id: "host".into(),
            pane_id: "pane".into(),
            task_id: None,
            project_id: Some("mission:reviewed".into()),
            revision: 1,
        };
        let mut eva = EvaHost {
            context: Some(context.clone()),
            ..Default::default()
        };
        eva.conversation_selection_until =
            Some(Instant::now() + std::time::Duration::from_secs(60));
        assert!(eva
            .request_plan_draft(&context, "Inspect the build")
            .is_err());
        assert!(eva.runtime.is_none());
        eva.conversation_selection_until = None;
        eva.dialogue_status = DialogueStatus::PREPARING;
        assert!(eva
            .request_plan_draft(&context, "Inspect the build")
            .is_err());
        assert!(eva.runtime.is_none());
        assert!(!plan_draft_allowed(false, true));
        assert!(!plan_draft_allowed(true, false));
        assert!(plan_draft_allowed(false, false));
    }
    #[test]
    fn dependency_draft_observer_binds_exact_context_turn_and_ignores_late_cancelled_results() {
        let context = host::ContextRef {
            host_id: "host".into(),
            pane_id: "pane".into(),
            task_id: None,
            project_id: Some("mission:reviewed".into()),
            revision: 1,
        };
        let mut eva = EvaHost {
            context: Some(context.clone()),
            dialogue_turn: Some(("draft-turn".into(), context.clone())),
            plan_draft: Some(host::plan_draft::PlanDraft::pending(
                context.clone(),
                "draft-turn".into(),
            )),
            ..Default::default()
        };
        let raw = r#"{"tasks":[{"id":"inspect","role":"research","description":"Inspect source evidence","dependencies":[]}]}"#;
        let stale = host::ContextRef {
            revision: 2,
            ..context.clone()
        };
        eva.observe_plan_draft_reply(&stale, "draft-turn", "generated", Some(raw));
        eva.observe_plan_draft_reply(&context, "other-turn", "generated", Some(raw));
        eva.observe_plan_draft_reply(&context, "draft-turn", "generating", None);
        assert!(
            eva.plan_draft
                .as_ref()
                .unwrap()
                .view(&context)
                .unwrap()
                .pending
        );
        eva.observe_plan_draft_reply(&context, "draft-turn", "generated", Some(raw));
        assert_eq!(
            eva.plan_draft
                .as_ref()
                .unwrap()
                .view(&context)
                .unwrap()
                .tasks[0]
                .id,
            "inspect"
        );
        assert!(eva.plan_pane.take_draft_goal(&context).is_none());
        assert!(!eva.dialogue_text.contains("\"tasks\""));
        assert!(eva.dialogue_save.turn_id().is_none());
        eva.plan_draft = Some(host::plan_draft::PlanDraft::pending(
            context.clone(),
            "draft-turn".into(),
        ));
        eva.plan_draft
            .as_mut()
            .unwrap()
            .cancel(&context, "draft-turn");
        eva.observe_plan_draft_reply(&context, "draft-turn", "generated", Some(raw));
        assert!(eva
            .plan_draft
            .as_ref()
            .unwrap()
            .view(&context)
            .unwrap()
            .tasks
            .is_empty());
        assert!(
            eva.runtime.is_none(),
            "observing a draft cannot dispatch or save anything"
        );
    }
    #[test]
    fn dependency_draft_selection_pending_survives_delayed_unrelated_acknowledgements() {
        let context = host::ContextRef {
            host_id: "host".into(),
            pane_id: "pane".into(),
            task_id: None,
            project_id: Some("project".into()),
            revision: 1,
        };
        let mut pending = SelectionGrantPending::default();
        pending.begin(context.clone());
        assert!(!pending.observe(&context, None, Some(500)));
        assert!(!pending.observe(&context, Some("older"), None));
        pending.ordinary_send(&context, "first-ordinary");
        pending.ordinary_send(&context, "later-ordinary");
        for (turn, expiry) in [
            (None, None),
            (Some("older"), Some(500)),
            (Some("later-ordinary"), Some(500)),
            (Some("first-ordinary"), None),
        ] {
            assert!(!pending.observe(&context, turn, expiry));
            assert!(pending.pending());
        }
        let other = host::ContextRef {
            revision: 2,
            ..context.clone()
        };
        assert!(!pending.observe(&other, Some("first-ordinary"), Some(500)));
        assert!(pending.observe(&context, Some("first-ordinary"), Some(500)));
        assert!(!pending.pending());
        pending.begin(context.clone());
        pending.clear();
        assert!(
            !pending.pending(),
            "explicit FIFO revocation retires the pending grant"
        );
    }
}
