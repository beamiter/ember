//! Shared repair controls for Tasks and the modern Workspace inspector.
use super::repair_consent::RepairConsent;
use super::state::TerminalApp;
use super::tasks::TaskSidebarAction;
use crate::agent::TaskId;
use crate::review_text::visible_bounded;
use eframe::egui;
use jterm_core::agent_task::HostedRepairView;

#[derive(Default)]
pub(crate) struct HostedRepairUi {
    target: Option<TaskId>,
    source: Option<TaskId>,
    reviewed_source: Option<TaskId>,
    resolution_requested: bool,
    consent: RepairConsent,
    pub(crate) error: Option<String>,
}
impl HostedRepairUi {
    fn target(&mut self, target: Option<TaskId>) {
        if self.target != target {
            *self = Self {
                target,
                ..Self::default()
            };
        }
    }
    fn sync(
        &mut self,
        view: &HostedRepairView,
        source: Option<&jterm_core::agent_workspace::ConversationId>,
    ) {
        let source_current = self
            .source
            .is_some_and(|id| view.candidates.iter().any(|(task, _)| *task == id));
        if !source_current {
            self.source = None;
            self.reviewed_source = None;
        }
        let apply = view
            .review
            .as_ref()
            .filter(|review| {
                source == Some(&review.evidence.source)
                    && view.can_review
                    && view.pending_operation.is_none()
                    && source_current
                    && self.reviewed_source == self.source
            })
            .map(|r| r.digest.as_str());
        let recovery = view
            .resolution
            .as_ref()
            .filter(|r| {
                self.resolution_requested
                    && view.pending_operation.as_deref() == Some(r.receipt.operation.as_str())
            })
            .map(|r| r.digest.as_str());
        self.consent
            .observe(apply, view.pending_operation.as_deref(), recovery);
        if view.pending_operation.is_none() {
            self.resolution_requested = false;
        }
    }
}
impl TerminalApp {
    pub(crate) fn sync_hosted_repair_ui(&mut self, selected: Option<TaskId>) {
        self.task_sidebar.repair_ui.target(selected);
        if let Some(view) = selected.and_then(|id| self.agent_runtime.hosted_repair_view(id)) {
            let source = self
                .task_sidebar
                .repair_ui
                .source
                .and_then(|id| self.agent_runtime.conversation_id(id));
            self.task_sidebar.repair_ui.sync(&view, source);
        } else {
            self.task_sidebar.repair_ui.consent.clear();
            self.task_sidebar.repair_ui.reviewed_source = None;
            self.task_sidebar.repair_ui.resolution_requested = false;
        }
    }

    pub(crate) fn render_hosted_repair(&mut self, ui: &mut egui::Ui, target: TaskId) {
        let Some(view) = self.agent_runtime.hosted_repair_view(target) else {
            return;
        };
        if !view.can_review
            && view.pending_operation.is_none()
            && view.receipt.is_none()
            && view.error.is_none()
        {
            return;
        }
        let source = self
            .task_sidebar
            .repair_ui
            .source
            .and_then(|id| self.agent_runtime.conversation_id(id));
        let state = &mut self.task_sidebar.repair_ui;
        state.target(Some(target));
        state.sync(&view, source);
        let mut action = None;
        ui.push_id(("hosted_repair", target), |ui| {
            ui.separator();
            ui.strong("Reviewed repair");
            if view.busy { ui.spinner(); }
            if let Some(error) = view.error.as_ref().or(state.error.as_ref()) {
                ui.colored_label(ui.visuals().error_fg_color, visible_bounded(error, 4096));
            }
            if let Some(operation) = &view.pending_operation {
                ui.label("Repair outcome unconfirmed. Inspect recovery before making further changes.");
                ui.weak(visible_bounded(operation, 160));
                if ui.add_enabled(!view.busy, egui::Button::new("Review repair recovery")).clicked() {
                    state.consent.clear(); state.resolution_requested = true; state.error = None;
                    action = Some(TaskSidebarAction::ReviewHostedRepairResolution(target));
                    return;
                }
                if state.resolution_requested {
                    if let Some(review) = view.resolution.as_ref().filter(|review| view.pending_operation.as_deref() == Some(review.receipt.operation.as_str())) {
                        let outcome = serde_json::to_value(&review.outcome).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
                        match outcome.as_str() {
                            "applied" => { ui.label("Verified repair postimage is present."); }
                            "not_applied" => { ui.label("Verified original worktree is untouched."); }
                            _ => { ui.label("Recovery evidence is unavailable. Review again before confirming."); return; }
                        }
                        ui.monospace(visible_bounded(&review.observed_head, 128));
                        ui.weak(visible_bounded(&review.observed_fingerprint, 160));
                        ui.add_enabled_ui(!view.busy, |ui| { ui.checkbox(&mut state.consent.recovery_checked, "I reviewed this recovery outcome"); });
                        if ui.add_enabled(!view.busy && state.consent.recovery_checked, egui::Button::new("Confirm repair recovery")).clicked() {
                            action = Some(TaskSidebarAction::ResolveHostedRepair(target, review.digest.clone()));
                            state.consent.clear(); state.resolution_requested = false;
                        }
                    }
                }
            } else if view.can_review {
                let before = state.source;
                let selected = state.source.and_then(|id| view.candidates.iter().find(|(task, _)| *task == id)).map(|(_, title)| visible_bounded(title, 180)).unwrap_or_else(|| "Choose an accepted repair task".into());
                egui::ComboBox::from_id_salt("repair_source").selected_text(selected).show_ui(ui, |ui| {
                    for (id, title) in &view.candidates {
                        ui.selectable_value(&mut state.source, Some(*id), visible_bounded(title, 180));
                    }
                });
                if state.source != before { state.consent.clear(); state.reviewed_source = None; }
                if ui.add_enabled(!view.busy && state.source.is_some(), egui::Button::new("Review selected repair")).clicked() {
                    state.consent.clear(); state.reviewed_source = state.source; state.error = None;
                    action = state.source.map(|source| TaskSidebarAction::ReviewHostedRepair(target, source));
                    return;
                }
                if state.reviewed_source.is_some() && state.reviewed_source == state.source {
                    if let Some(review) = view.review.as_ref().filter(|review| state.consent.matches_apply(&review.digest)) {
                        ui.label("This transfers only the reviewed repair. It does not run validation or accept this task.");
                        ui.monospace(format!("{} → {}", visible_bounded(&review.evidence.target_head, 80), visible_bounded(&review.evidence.repair_head, 80)));
                        // The host already bounds a complete diff to 128 KiB.
                        // Allow visible escaping without silently hiding its tail.
                        let display_budget = review.diff.len().saturating_mul(8).max(128);
                        egui::ScrollArea::vertical().id_salt("repair_diff").max_height(220.0).show(ui, |ui| {
                            ui.monospace(visible_bounded(&review.diff, display_budget));
                        });
                        ui.add_enabled_ui(!view.busy, |ui| { ui.checkbox(&mut state.consent.apply_checked, "I reviewed this exact repair diff"); });
                        if ui.add_enabled(!view.busy && state.consent.apply_checked, egui::Button::new("Apply reviewed repair")).clicked() {
                            action = Some(TaskSidebarAction::ApplyHostedRepair(target, review.digest.clone()));
                            state.consent.clear(); state.reviewed_source = None;
                        }
                    }
                }
            }
            if let Some(receipt) = &view.receipt {
                ui.weak(if receipt.applied { "Repair applied. Run fresh validation and accept separately." }
                    else if receipt.resolved_unapplied { "Recovery confirmed the untouched worktree. No repair was applied." }
                    else { "Recorded repair outcome remains unconfirmed." });
            }
        });
        if let Some(action) = action {
            self.task_sidebar.pending_action = Some(action);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(candidates: Vec<(TaskId, String)>) -> HostedRepairView {
        HostedRepairView {
            can_review: true,
            candidates,
            review: None,
            pending_operation: None,
            resolution: None,
            receipt: None,
            busy: false,
            error: None,
        }
    }

    #[test]
    fn a_single_candidate_never_becomes_implicit_consent() {
        let mut state = HostedRepairUi::default();
        state.sync(&view(vec![(TaskId::new(), "Accepted repair".into())]), None);
        assert!(state.source.is_none());
        assert!(state.reviewed_source.is_none());
        assert!(!state.consent.apply_checked);
    }

    #[test]
    fn switching_targets_retires_source_and_recovery_consent() {
        let mut state = HostedRepairUi::default();
        state.target(Some(TaskId::new()));
        state.source = Some(TaskId::new());
        state.reviewed_source = state.source;
        state.resolution_requested = true;
        state.consent.apply_checked = true;
        state.consent.recovery_checked = true;
        state.target(Some(TaskId::new()));
        assert!(state.source.is_none());
        assert!(state.reviewed_source.is_none());
        assert!(!state.resolution_requested);
        assert!(!state.consent.apply_checked && !state.consent.recovery_checked);
    }

    #[test]
    fn a_retired_candidate_cannot_keep_its_staged_review() {
        let mut state = HostedRepairUi::default();
        state.source = Some(TaskId::new());
        state.reviewed_source = state.source;
        state.consent.apply_checked = true;
        state.sync(&view(Vec::new()), None);
        assert!(state.source.is_none());
        assert!(state.reviewed_source.is_none());
        assert!(!state.consent.apply_checked);
    }
}
