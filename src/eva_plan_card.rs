//! Native egui presentation over the shared project-plan authority.
use companion_host::{
    plan_draft::PlanDraftView,
    plan_work_card::{Action, DraftTask, Review, View},
    ContextRef,
};
use egui::{RichText, Ui};

fn repair_button(
    ui: &mut Ui,
    context: &ContextRef,
    review: &Review,
    enabled: bool,
) -> egui::Response {
    ui.push_id(
        (
            "plan-repair",
            serde_json::to_string(&(context, review)).expect("plan repair review"),
        ),
        |ui| ui.add_enabled(enabled, egui::Button::new("Prepare repair proposal")),
    )
    .inner
}

const ROLES: [(&str, &str); 6] = [
    ("architect", "Architect"),
    ("research", "Research"),
    ("coding", "Coding"),
    ("testing", "Testing"),
    ("review", "Review"),
    ("optimization", "Optimization"),
];

pub(crate) struct PlanPane {
    scope: Option<ContextRef>,
    selected_plan: Option<String>,
    selected_report: Option<String>,
    selected_node: Option<String>,
    selected_proposal: Option<String>,
    saved_seen: Option<String>,
    last_status: String,
    retirement_key: Option<(String, String)>,
    confirm_retirement: bool,
    retention_key: Option<(String, String, String)>,
    confirm_retention: bool,
    release_key: Option<(String, String, String)>,
    confirm_release: bool,
    task_id: String,
    role: String,
    goal: String,
    dependencies: String,
    draft: Vec<DraftTask>,
    draft_goal: String,
    draft_request: Option<(ContextRef, String)>,
    destination: String,
    claim_code: String,
    recovery_code: String,
    report_recovery_code: String,
    error: Option<String>,
}
impl Default for PlanPane {
    fn default() -> Self {
        Self {
            scope: None,
            selected_plan: None,
            selected_report: None,
            selected_node: None,
            selected_proposal: None,
            saved_seen: None,
            last_status: String::new(),
            retirement_key: None,
            confirm_retirement: false,
            retention_key: None,
            confirm_retention: false,
            release_key: None,
            confirm_release: false,
            task_id: String::new(),
            role: "coding".into(),
            goal: String::new(),
            dependencies: String::new(),
            draft: Vec::new(),
            draft_goal: String::new(),
            draft_request: None,
            destination: String::new(),
            claim_code: String::new(),
            recovery_code: String::new(),
            report_recovery_code: String::new(),
            error: None,
        }
    }
}
fn input(ui: &mut Ui, title: &str, value: &mut String, multiline: bool, limit: usize) {
    let label = ui.label(title);
    let edit = if multiline {
        egui::TextEdit::multiline(value).desired_rows(2)
    } else {
        egui::TextEdit::singleline(value)
    };
    ui.add(
        edit.desired_width(f32::INFINITY)
            .hint_text(title)
            .char_limit(limit),
    )
    .labelled_by(label.id);
}
fn data(ui: &mut Ui, value: &impl serde::Serialize) {
    let text = serde_json::to_string_pretty(value).expect("plan presentation");
    ui.add(
        egui::Label::new(RichText::new(text).monospace())
            .wrap()
            .selectable(true),
    );
}

fn preparation_idle(pending: bool, binding_present: bool, binding_prepared: bool) -> bool {
    !pending && (!binding_present || binding_prepared)
}

fn valid_recovery_code(code: &str) -> bool {
    code.len() == 32
        && code
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
impl PlanPane {
    pub fn scope_changed(&mut self, current: Option<&ContextRef>) {
        let same_origin = self.scope.as_ref().zip(current).is_some_and(|(old, new)| {
            old.host_id == new.host_id
                && old.pane_id == new.pane_id
                && old.project_id == new.project_id
        });
        if !same_origin {
            *self = Self {
                scope: current.cloned(),
                ..Default::default()
            };
        } else if self.scope.as_ref() != current {
            self.withdrawn();
            self.scope = current.cloned();
        }
    }
    /// Keep the user's unsent draft in its pane, while review controls require
    /// fresh acknowledgement after a withdrawal or context revision change.
    pub fn withdrawn(&mut self) {
        self.draft_request = None;
        self.selected_report = None;
        self.selected_node = None;
        self.selected_proposal = None;
        self.retirement_key = None;
        self.confirm_retirement = false;
        self.retention_key = None;
        self.confirm_retention = false;
        self.release_key = None;
        self.confirm_release = false;
        self.destination.clear();
        self.claim_code.clear();
        self.recovery_code.clear();
        self.report_recovery_code.clear();
        self.error = None;
    }
    pub fn outcome(&mut self, result: Result<(), String>) {
        self.error = result.err();
    }
    fn add_task(&mut self) {
        self.draft.push(DraftTask {
            id: self.task_id.trim().into(),
            role: self.role.clone(),
            description: self.goal.clone(),
            dependencies: self
                .dependencies
                .split(|character: char| character == ',' || character.is_whitespace())
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect(),
        });
        self.task_id.clear();
        self.goal.clear();
        self.dependencies.clear();
        self.role = "coding".into();
    }

    fn sync_release_consent(&mut self, view: &View) {
        let key = view
            .retained_reports
            .as_ref()
            .filter(|reports| reports.release_supported && reports.loaded)
            .and_then(|reports| {
                reports.release_approval.as_ref().filter(|approval| {
                    self.selected_report.as_ref() == Some(&approval.plan_id)
                        && reports.rows.iter().any(|row| {
                            row.plan_id == approval.plan_id
                                && row.report_digest == approval.report_digest
                        })
                })
            })
            .map(|approval| {
                (
                    approval.plan_id.clone(),
                    approval.report_digest.clone(),
                    approval.release_digest.clone(),
                )
            });
        if self.release_key != key {
            self.release_key = key;
            self.confirm_release = false;
        }
    }
    fn prepare_node_action(&self, context: &ContextRef, view: &View) -> Option<Action> {
        if self.scope.as_ref() != Some(context)
            || !view.preparation_supported
            || !view.loaded
            || !preparation_idle(
                view.pending,
                view.binding.is_some(),
                view.binding
                    .as_ref()
                    .is_some_and(|binding| binding.prepared),
            )
        {
            return None;
        }
        let review = view
            .review
            .as_ref()
            .filter(|review| self.selected_plan.as_ref() == Some(&review.plan_id))?;
        let node = self.selected_node.as_ref().filter(|id| {
            review
                .nodes
                .iter()
                .any(|node| &node.node_id == *id && node.state == "ready")
        })?;
        Some(Action::PrepareNode {
            plan_id: review.plan_id.clone(),
            node_id: node.clone(),
        })
    }

    fn repair_action(&self, context: &ContextRef, view: &View, node_id: &str) -> Option<Action> {
        if self.scope.as_ref() != Some(context)
            || !view.loaded
            || view.pending
            || !view.repair_supported
        {
            return None;
        }
        let review = view
            .review
            .as_ref()
            .filter(|review| self.selected_plan.as_ref() == Some(&review.plan_id))?;
        let node = review.nodes.iter().find(|node| node.node_id == node_id)?;
        review
            .can_propose_repair(node)
            .then(|| Action::ProposeRepair {
                plan_id: review.plan_id.clone(),
                node_id: node_id.into(),
            })
    }

    pub fn take_draft_goal(&mut self, context: &ContextRef) -> Option<String> {
        self.draft_request
            .take()
            .filter(|(scope, _)| scope == context)
            .map(|(_, goal)| goal)
    }
    fn load_eva_draft(
        &mut self,
        context: &ContextRef,
        preview: &PlanDraftView,
    ) -> Result<(), String> {
        if self.scope.as_ref() != Some(context) || preview.pending || preview.tasks.is_empty() {
            return Err("Review the current completed Eva draft first.".into());
        }
        let mut combined = self.draft.clone();
        combined.extend(preview.tasks.iter().cloned());
        if combined.len() > 32
            || combined
                .iter()
                .map(|task| &task.id)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != combined.len()
        {
            return Err("Loaded rows must keep unique task IDs and at most 32 tasks.".into());
        }
        let encoded =
            serde_json::to_vec(&serde_json::json!({"schema_version":1,"tasks":&combined}))
                .map_err(|_| "The combined unsaved plan cannot be encoded.")?;
        if encoded.len() > 16 * 1024 {
            return Err("The combined unsaved plan exceeds 16 KiB.".into());
        }
        // Preserve unfinished user-authored dependencies. Full graph validation
        // belongs to the user's existing explicit Save action, not Load.
        self.draft = combined;
        Ok(())
    }
    pub fn show(
        &mut self,
        ui: &mut Ui,
        context: &ContextRef,
        view: &View,
        preview: Option<&PlanDraftView>,
        can_generate: bool,
    ) -> Option<Action> {
        self.scope_changed(Some(context));
        if view
            .retained_reports
            .as_ref()
            .is_none_or(|reports| !reports.recovery_supported)
        {
            self.report_recovery_code.clear();
        }
        if view.plan_recovery.is_none() {
            self.recovery_code.clear();
        }
        let retention_key = view
            .report_retention
            .as_ref()
            .filter(|retention| {
                retention.can_preview
                    && self.selected_plan.as_ref() == Some(&retention.plan_id)
                    && view
                        .review
                        .as_ref()
                        .is_some_and(|review| review.plan_id == retention.plan_id)
            })
            .and_then(|retention| {
                retention.approval.as_ref().map(|approval| {
                    (
                        retention.plan_id.clone(),
                        approval.report_digest.clone(),
                        approval.retention_digest.clone(),
                    )
                })
            });
        if self.retention_key != retention_key {
            self.retention_key = retention_key;
            self.confirm_retention = false;
        }
        if view.retained_reports.as_ref().is_none_or(|reports| {
            reports.loaded
                && self
                    .selected_report
                    .as_ref()
                    .is_some_and(|id| !reports.rows.iter().any(|row| &row.plan_id == id))
        }) {
            self.selected_report = None;
        }
        self.sync_release_consent(view);
        if view.status == "Plan claimed. Review it in this pane." && self.last_status != view.status
        {
            self.claim_code.clear();
        }
        self.last_status = view.status.clone();
        if view.saved_plan.is_some() && self.saved_seen != view.saved_plan {
            self.saved_seen = view.saved_plan.clone();
            self.selected_plan = view.saved_plan.clone();
            if view.status == "Plan saved." {
                self.draft.clear();
                self.task_id.clear();
                self.goal.clear();
                self.dependencies.clear();
                self.role = "coding".into();
            }
            self.withdrawn();
        }
        let mut action = None;
        egui::CollapsingHeader::new("Project plans")
            .id_salt("eva-project-plans")
            .show(ui, |ui| {
                ui.label(format!("Project {}", view.project_id));
                let idle = !view.pending && view.binding.is_none();
                if ui
                    .add_enabled(idle, egui::Button::new("Refresh plans"))
                    .clicked()
                {
                    action = Some(Action::Catalog);
                }
                if !view.status.is_empty() {
                    ui.label(&view.status);
                }
                if let Some(error) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                if let Some(reports) = &view.retained_reports {
                    egui::CollapsingHeader::new("Retained reports")
                        .id_salt((
                            "eva-retained-reports",
                            &context.host_id,
                            &context.pane_id,
                            &context.project_id,
                            &context.task_id,
                            context.revision,
                        ))
                        .show(ui, |ui| {
                            if ui
                                .add_enabled(
                                    !view.pending,
                                    egui::Button::new("Load retained reports"),
                                )
                                .clicked()
                            {
                                action = Some(Action::ListReports);
                            }
                            let selected = self
                                .selected_report
                                .as_ref()
                                .and_then(|id| reports.rows.iter().find(|row| &row.plan_id == id));
                            let selected_label = selected.map_or_else(
                                || "Choose a retained report".into(),
                                |row| {
                                    if row.available {
                                        row.plan_id.clone()
                                    } else {
                                        format!("{} · unavailable", row.plan_id)
                                    }
                                },
                            );
                            ui.add_enabled_ui(!view.pending && reports.loaded, |ui| {
                                egui::ComboBox::from_label("Retained plan report")
                                    .selected_text(selected_label)
                                    .width(240.)
                                    .show_ui(ui, |ui| {
                                        for row in &reports.rows {
                                            ui.selectable_value(
                                                &mut self.selected_report,
                                                Some(row.plan_id.clone()),
                                                if row.available {
                                                    row.plan_id.clone()
                                                } else {
                                                    format!("{} · unavailable", row.plan_id)
                                                },
                                            );
                                        }
                                    });
                            });
                            self.sync_release_consent(view);
                            let readable = self.selected_report.as_ref().filter(|id| {
                                reports
                                    .rows
                                    .iter()
                                    .any(|row| &row.plan_id == *id && row.available)
                            });
                            if ui
                                .add_enabled(
                                    !view.pending && reports.loaded && readable.is_some(),
                                    egui::Button::new("Read retained report"),
                                )
                                .clicked()
                            {
                                action = Some(Action::ReadReport {
                                    plan_id: readable.expect("available report").clone(),
                                });
                            }
                            if reports.release_supported {
                                let selected = self.selected_report.as_ref().filter(|id| {
                                    reports.rows.iter().any(|row| &row.plan_id == *id)
                                });
                                if ui
                                    .add_enabled(
                                        !view.pending && reports.loaded && selected.is_some(),
                                        egui::Button::new("Preview access release"),
                                    )
                                    .clicked()
                                {
                                    action = Some(Action::PreviewReportRelease {
                                        plan_id: selected.expect("selected report").clone(),
                                    });
                                }
                                if let Some(approval) =
                                    reports.release_approval.as_ref().filter(|approval| {
                                        self.release_key.as_ref()
                                            == Some(&(
                                                approval.plan_id.clone(),
                                                approval.report_digest.clone(),
                                                approval.release_digest.clone(),
                                            ))
                                    })
                                {
                                    ui.label("Report SHA-256");
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&approval.report_digest).monospace(),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                    ui.add_enabled_ui(!view.pending, |ui| {
                                        ui.checkbox(
                                            &mut self.confirm_release,
                                            "Confirm release of report access",
                                        );
                                    });
                                    if ui
                                        .add_enabled(
                                            !view.pending && self.confirm_release,
                                            egui::Button::new("Release access"),
                                        )
                                        .clicked()
                                    {
                                        self.confirm_release = false;
                                        action = Some(Action::ReleaseReport {
                                            plan_id: approval.plan_id.clone(),
                                            release_digest: approval.release_digest.clone(),
                                        });
                                    }
                                }
                            }
                            if reports.recovery_supported {
                                egui::CollapsingHeader::new("Report access recovery")
                                    .id_salt((
                                        "eva-report-access-recovery",
                                        &context.host_id,
                                        &context.pane_id,
                                        &context.project_id,
                                        context.revision,
                                    ))
                                    .show(ui, |ui| {
                                        ui.label(
                                            "Use this code after the original window disconnects.",
                                        );
                                        let selected = self.selected_report.as_ref().filter(|id| {
                                            reports.rows.iter().any(|row| &row.plan_id == *id)
                                        });
                                        if ui
                                            .add_enabled(
                                                !view.pending
                                                    && reports.loaded
                                                    && selected.is_some(),
                                                egui::Button::new("Create report recovery code"),
                                            )
                                            .clicked()
                                        {
                                            action = Some(Action::ExportReportRecovery {
                                                plan_id: selected.expect("selected report").clone(),
                                            });
                                        }
                                        if let Some(offer) =
                                            reports.recovery_offer.as_ref().filter(|offer| {
                                                self.selected_report.as_ref()
                                                    == Some(&offer.plan_id)
                                                    && reports.rows.iter().any(|row| {
                                                        row.plan_id == offer.plan_id
                                                            && row.report_digest
                                                                == offer.report_digest
                                                    })
                                            })
                                        {
                                            ui.label("Saved report access recovery code");
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&offer.code).monospace(),
                                                )
                                                .selectable(true),
                                            );
                                            if ui
                                                .add_enabled(
                                                    !view.pending,
                                                    egui::Button::new(
                                                        "Cancel report recovery code",
                                                    ),
                                                )
                                                .clicked()
                                            {
                                                action = Some(Action::CancelReportRecovery {
                                                    plan_id: offer.plan_id.clone(),
                                                });
                                            }
                                        }
                                        ui.add_enabled_ui(!view.pending, |ui| {
                                            input(
                                                ui,
                                                "Report access recovery code",
                                                &mut self.report_recovery_code,
                                                false,
                                                32,
                                            );
                                        });
                                        if ui
                                            .add_enabled(
                                                !view.pending
                                                    && context.project_id.is_some()
                                                    && valid_recovery_code(
                                                        &self.report_recovery_code,
                                                    ),
                                                egui::Button::new("Recover report access"),
                                            )
                                            .clicked()
                                        {
                                            action = Some(Action::ClaimReportRecovery {
                                                code: self.report_recovery_code.clone(),
                                            });
                                        }
                                    });
                            }
                            if reports.loaded
                                && reports.rows.is_empty()
                                && reports.status.is_empty()
                            {
                                ui.label("No retained reports in this pane.");
                            } else if !reports.status.is_empty() {
                                ui.label(&reports.status);
                            }
                            if let Some(report) = &reports.report {
                                if let Some(digest) = &report.procedure_digest {
                                    if ui
                                        .add_enabled(
                                            !view.pending
                                                && self.selected_report.as_ref()
                                                    == Some(&report.plan_id)
                                                && reports.rows.iter().any(|row| {
                                                    row.plan_id == report.plan_id && row.available
                                                }),
                                            egui::Button::new("Review as Procedure"),
                                        )
                                        .clicked()
                                    {
                                        action = Some(Action::ReviewReportProcedure {
                                            plan_id: report.plan_id.clone(),
                                            report_digest: digest.clone(),
                                        });
                                    }
                                    ui.label("Review first; Remember separately.");
                                }
                                let title = ui.label(format!("Report {}", report.plan_id));
                                egui::ScrollArea::vertical()
                                    .id_salt(("eva-retained-report-text", &report.plan_id))
                                    .max_height(320.)
                                    .show(ui, |ui| {
                                        // An immutable &str is egui's read-only TextBuffer.
                                        let mut text = report.text.as_ref();
                                        ui.add_enabled(
                                            !view.pending,
                                            egui::TextEdit::multiline(&mut text)
                                                .font(egui::TextStyle::Monospace)
                                                .desired_rows(10)
                                                .desired_width(f32::INFINITY),
                                        )
                                        .labelled_by(title.id);
                                    });
                            }
                        });
                }
                let selected_label = self
                    .selected_plan
                    .as_ref()
                    .and_then(|id| view.rows.iter().find(|row| &row.plan_id == id))
                    .map(|row| format!("{} · {}", row.label, row.state))
                    .unwrap_or_else(|| "Choose a plan".into());
                let previous = self.selected_plan.clone();
                ui.add_enabled_ui(idle, |ui| {
                    egui::ComboBox::from_label("Saved plan")
                        .selected_text(selected_label)
                        .width(240.)
                        .show_ui(ui, |ui| {
                            for row in &view.rows {
                                ui.selectable_value(
                                    &mut self.selected_plan,
                                    Some(row.plan_id.clone()),
                                    format!("{} · {}", row.label, row.state),
                                );
                            }
                        });
                });
                if self.selected_plan != previous {
                    self.selected_node = None;
                    self.selected_proposal = None;
                    self.confirm_retirement = false;
                    self.confirm_retention = false;
                }
                if let Some(row) = self
                    .selected_plan
                    .as_ref()
                    .and_then(|id| view.rows.iter().find(|row| &row.plan_id == id))
                {
                    ui.small(&row.plan_id);
                    if let Some(counts) = &row.counts {
                        ui.label(format!(
                            "{} nodes · {} ready · {} completed · {} unknown",
                            row.node_count, counts.ready, counts.completed, counts.unknown
                        ));
                    }
                    if let Some(detail) = &row.detail {
                        ui.label(detail);
                    }
                    if ui
                        .add_enabled(idle, egui::Button::new("Review plan"))
                        .clicked()
                    {
                        action = Some(Action::Review {
                            plan_id: row.plan_id.clone(),
                        });
                    }
                } else if view.loaded && view.rows.is_empty() {
                    ui.label("No plans saved in this pane.");
                }
                if let Some(review) = view
                    .review
                    .as_ref()
                    .filter(|review| self.selected_plan.as_deref() == Some(review.plan_id.as_str()))
                {
                    ui.collapsing("Reviewed graph and execution evidence", |ui| {
                        data(ui, &review.graph);
                        for node in &review.nodes {
                            ui.push_id(&node.node_id, |ui| {
                                egui::CollapsingHeader::new(format!(
                                    "{} · {}",
                                    node.node_id, node.state
                                ))
                                .show(ui, |ui| data(ui, node));
                                if let Some(label) = review.prepared_goal_label(node) {
                                    ui.label(label);
                                }
                                if let Some(failure) = review.repair_failure(node) {
                                    ui.label(format!(
                                        "Validation attempt {} failed (exit {})",
                                        failure.validation_attempt, failure.exit_code
                                    ));
                                }
                                if view.repair_supported && review.can_propose_repair(node) {
                                    let repair = self.repair_action(context, view, &node.node_id);
                                    if repair_button(ui, context, review, repair.is_some())
                                        .clicked()
                                    {
                                        action = repair;
                                    }
                                }
                            });
                        }
                    });
                    let ready: Vec<_> = review
                        .nodes
                        .iter()
                        .filter(|node| node.state == "ready")
                        .collect();
                    if self
                        .selected_node
                        .as_ref()
                        .is_some_and(|id| !ready.iter().any(|node| &node.node_id == id))
                    {
                        self.selected_node = None;
                    }
                    if self.selected_proposal.as_ref().is_some_and(|id| {
                        !view
                            .proposals
                            .iter()
                            .any(|proposal| &proposal.proposal_id == id)
                    }) {
                        self.selected_proposal = None;
                    }
                    let prepare_idle = preparation_idle(
                        view.pending,
                        view.binding.is_some(),
                        view.binding
                            .as_ref()
                            .is_some_and(|binding| binding.prepared),
                    );
                    ui.add_enabled_ui(prepare_idle, |ui| {
                        egui::ComboBox::from_label("Ready plan node")
                            .selected_text(
                                self.selected_node
                                    .as_deref()
                                    .unwrap_or("Choose a ready node"),
                            )
                            .show_ui(ui, |ui| {
                                for node in &ready {
                                    ui.selectable_value(
                                        &mut self.selected_node,
                                        Some(node.node_id.clone()),
                                        &node.node_id,
                                    );
                                }
                            });
                        let selected = self.selected_proposal.as_ref().and_then(|id| {
                            view.proposals
                                .iter()
                                .find(|proposal| &proposal.proposal_id == id)
                        });
                        ui.add_enabled_ui(idle, |ui| {
                            egui::ComboBox::from_label("Eva task suggestion")
                                .selected_text(
                                    selected.map_or("Choose a task suggestion", |proposal| {
                                        proposal.title.as_str()
                                    }),
                                )
                                .show_ui(ui, |ui| {
                                    for proposal in &view.proposals {
                                        ui.selectable_value(
                                            &mut self.selected_proposal,
                                            Some(proposal.proposal_id.clone()),
                                            &proposal.title,
                                        );
                                    }
                                });
                        });
                    });
                    if view.preparation_supported {
                        let prepare = self.prepare_node_action(context, view);
                        if ui
                            .add_enabled(prepare.is_some(), egui::Button::new("Prepare task draft"))
                            .clicked()
                        {
                            action = prepare;
                        }
                    }
                    let proposal = self.selected_proposal.as_ref().and_then(|id| {
                        view.proposals
                            .iter()
                            .find(|proposal| &proposal.proposal_id == id)
                    });
                    if let Some(proposal) = proposal {
                        ui.add(egui::Label::new(&proposal.text).wrap().selectable(true));
                    }
                    if ui
                        .add_enabled(
                            idle && self.selected_node.is_some() && proposal.is_some(),
                            egui::Button::new("Bind suggestion"),
                        )
                        .clicked()
                    {
                        let proposal = proposal.expect("selected suggestion");
                        action = Some(Action::Bind {
                            plan_id: review.plan_id.clone(),
                            node_id: self.selected_node.clone().expect("selected node"),
                            proposal_id: proposal.proposal_id.clone(),
                            proposal_digest: proposal.digest.clone(),
                        });
                    }
                    let key = review
                        .retirement_digest
                        .as_ref()
                        .map(|digest| (review.plan_id.clone(), digest.clone()));
                    if self.retirement_key != key {
                        self.retirement_key = key;
                        self.confirm_retirement = false;
                    }
                    if let Some(digest) = &review.retirement_digest {
                        ui.add_enabled_ui(idle, |ui| {
                            ui.checkbox(
                                &mut self.confirm_retirement,
                                "Confirm retirement of reviewed plan",
                            );
                        });
                        if ui
                            .add_enabled(
                                idle && self.confirm_retirement,
                                egui::Button::new("Retire plan"),
                            )
                            .clicked()
                        {
                            self.confirm_retirement = false;
                            action = Some(Action::Retire {
                                plan_id: review.plan_id.clone(),
                                digest: digest.clone(),
                            });
                        }
                    }
                    if let Some(retention) = view
                        .report_retention
                        .as_ref()
                        .filter(|retention| retention.plan_id == review.plan_id)
                    {
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add_enabled(
                                    idle && retention.can_seal,
                                    egui::Button::new("Seal report"),
                                )
                                .clicked()
                            {
                                action = Some(Action::SealReport {
                                    plan_id: retention.plan_id.clone(),
                                });
                            }
                            if ui
                                .add_enabled(
                                    idle && retention.can_preview,
                                    egui::Button::new("Preview report retention"),
                                )
                                .clicked()
                            {
                                action = Some(Action::PreviewReportRetention {
                                    plan_id: retention.plan_id.clone(),
                                });
                            }
                        });
                        if let Some(approval) = &retention.approval {
                            ui.label("Report SHA-256");
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&approval.report_digest).monospace(),
                                )
                                .wrap()
                                .selectable(true),
                            );
                            ui.add_enabled_ui(idle && retention.can_preview, |ui| {
                                ui.checkbox(
                                    &mut self.confirm_retention,
                                    "Confirm report retention",
                                );
                            });
                            let current = self.retention_key.as_ref()
                                == Some(&(
                                    retention.plan_id.clone(),
                                    approval.report_digest.clone(),
                                    approval.retention_digest.clone(),
                                ));
                            if ui
                                .add_enabled(
                                    idle && retention.can_preview
                                        && current
                                        && self.confirm_retention,
                                    egui::Button::new("Retire and retain report"),
                                )
                                .clicked()
                            {
                                self.confirm_retention = false;
                                action = Some(Action::RetireRetainingReport {
                                    plan_id: retention.plan_id.clone(),
                                    retention_digest: approval.retention_digest.clone(),
                                });
                            }
                        }
                    }
                }
                if let Some(binding) = &view.binding {
                    ui.group(|ui| {
                        ui.label(format!(
                            "Bound to {} · {}",
                            binding.plan_id, binding.node_id
                        ));
                        ui.add(egui::Label::new(&binding.text).wrap().selectable(true));
                        if ui
                            .add_enabled(
                                !view.pending,
                                egui::Button::new("Approve task for this node"),
                            )
                            .clicked()
                        {
                            action = Some(Action::Approve {
                                selection_id: binding.selection_id.clone(),
                            });
                        }
                    });
                }
                if let Some(recovery) = &view.plan_recovery {
                    egui::CollapsingHeader::new("Plan recovery")
                        .id_salt((
                            "eva-plan-recovery",
                            &context.host_id,
                            &context.pane_id,
                            &context.project_id,
                            context.revision,
                        ))
                        .show(ui, |ui| {
                            ui.label("Use this code after the owning pane disconnects.");
                            let reviewed = view.review.as_ref().filter(|review| {
                                self.selected_plan.as_ref() == Some(&review.plan_id)
                            });
                            if ui
                                .add_enabled(
                                    !view.pending && reviewed.is_some(),
                                    egui::Button::new("Create recovery code"),
                                )
                                .clicked()
                            {
                                action = Some(Action::ExportRecovery {
                                    plan_id: reviewed.expect("selected review").plan_id.clone(),
                                });
                            }
                            if let Some(offer) = recovery.offer.as_ref().filter(|offer| {
                                reviewed.is_some_and(|review| review.plan_id == offer.plan_id)
                            }) {
                                ui.label("Saved recovery code");
                                ui.add(
                                    egui::Label::new(RichText::new(&offer.code).monospace())
                                        .selectable(true),
                                );
                                if ui
                                    .add_enabled(
                                        !view.pending,
                                        egui::Button::new("Cancel recovery code"),
                                    )
                                    .clicked()
                                {
                                    action = Some(Action::CancelRecovery {
                                        plan_id: offer.plan_id.clone(),
                                    });
                                }
                            }
                            ui.add_enabled_ui(!view.pending, |ui| {
                                input(ui, "Recovery code", &mut self.recovery_code, false, 32);
                            });
                            if ui
                                .add_enabled(
                                    !view.pending
                                        && context.project_id.is_some()
                                        && valid_recovery_code(&self.recovery_code),
                                    egui::Button::new("Recover plan"),
                                )
                                .clicked()
                            {
                                action = Some(Action::ClaimRecovery {
                                    code: self.recovery_code.clone(),
                                });
                            }
                        });
                }
                ui.collapsing("Transfer plan control", |ui| {
                    ui.label("Plan receiver address");
                    if ui.button("Copy plan receiver address").clicked() {
                        ui.ctx().copy_text(view.receiver_address.clone());
                    }
                    ui.add(
                        egui::Label::new(&view.receiver_address)
                            .wrap()
                            .selectable(true),
                    );
                    ui.add_enabled_ui(idle, |ui| {
                        input(
                            ui,
                            "Destination pane address",
                            &mut self.destination,
                            true,
                            2048,
                        );
                        let reviewed = view.review.as_ref().filter(|review| {
                            self.selected_plan.as_deref() == Some(review.plan_id.as_str())
                        });
                        if ui
                            .add_enabled(
                                reviewed.is_some() && !self.destination.trim().is_empty(),
                                egui::Button::new("Create plan transfer code"),
                            )
                            .clicked()
                        {
                            action = Some(Action::Export {
                                plan_id: reviewed.expect("reviewed plan").plan_id.clone(),
                                receiver_address: self.destination.clone(),
                            });
                        }
                        if let Some(offer) = view.transfer.as_ref().filter(|offer| {
                            reviewed.is_some_and(|review| review.plan_id == offer.plan_id)
                        }) {
                            ui.label("Plan transfer offer code");
                            ui.add(egui::Label::new(&offer.code).selectable(true));
                            if ui.button("Copy plan transfer code").clicked() {
                                ui.ctx().copy_text(offer.code.clone());
                            }
                        }
                        input(ui, "Plan transfer code", &mut self.claim_code, false, 128);
                        if ui
                            .add_enabled(
                                !self.claim_code.trim().is_empty(),
                                egui::Button::new("Claim plan"),
                            )
                            .clicked()
                        {
                            action = Some(Action::Claim {
                                code: self.claim_code.trim().into(),
                            });
                        }
                    });
                });
                ui.collapsing("Draft with Eva", |ui| {
                    input(ui, "Plan goal", &mut self.draft_goal, true, 4096);
                    if ui
                        .add_enabled(
                            idle && view.loaded
                                && can_generate
                                && !self.draft_goal.trim().is_empty(),
                            egui::Button::new("Generate dependency draft"),
                        )
                        .clicked()
                    {
                        self.draft_request = Some((context.clone(), self.draft_goal.clone()));
                    }
                    if let Some(preview) = preview {
                        ui.label(preview.status);
                        for task in &preview.tasks {
                            data(ui, task);
                        }
                        if ui
                            .add_enabled(
                                idle && !preview.pending && !preview.tasks.is_empty(),
                                egui::Button::new("Load Eva draft into unsaved plan"),
                            )
                            .clicked()
                        {
                            self.error = self.load_eva_draft(context, preview).err();
                        }
                    }
                    ui.label(if can_generate {
                        "Generate a preview, Load task rows, then explicitly Save plan."
                    } else {
                        "Finish the current reply or stop sharing selected text before drafting."
                    });
                });
                ui.collapsing("Author a plan", |ui| {
                    ui.add_enabled_ui(idle, |ui| {
                        input(ui, "Plan task ID", &mut self.task_id, false, 128);
                        egui::ComboBox::from_label("Plan task role")
                            .selected_text(
                                ROLES
                                    .iter()
                                    .find(|(role, _)| *role == self.role)
                                    .map_or("Coding", |(_, label)| *label),
                            )
                            .show_ui(ui, |ui| {
                                for (role, label) in ROLES {
                                    ui.selectable_value(&mut self.role, role.into(), label);
                                }
                            });
                        input(ui, "Plan task goal", &mut self.goal, true, 4096);
                        input(ui, "Plan dependencies", &mut self.dependencies, false, 4096);
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add_enabled(
                                    self.draft.len() < 32
                                        && !self.task_id.trim().is_empty()
                                        && !self.goal.trim().is_empty(),
                                    egui::Button::new("Add task"),
                                )
                                .clicked()
                            {
                                self.add_task();
                            }
                            if ui
                                .add_enabled(
                                    !self.draft.is_empty(),
                                    egui::Button::new("Remove last task"),
                                )
                                .clicked()
                            {
                                self.draft.pop();
                            }
                            let unfinished = !self.task_id.trim().is_empty()
                                || !self.goal.trim().is_empty()
                                || !self.dependencies.trim().is_empty();
                            if ui
                                .add_enabled(
                                    !self.draft.is_empty() && !unfinished,
                                    egui::Button::new("Save plan"),
                                )
                                .clicked()
                            {
                                action = Some(Action::Create {
                                    tasks: self.draft.clone(),
                                });
                            }
                        });
                        for task in &self.draft {
                            let suffix = if task.dependencies.is_empty() {
                                String::new()
                            } else {
                                format!(" · depends on {}", task.dependencies.join(", "))
                            };
                            ui.label(format!(
                                "{} · {} · {}{suffix}",
                                task.id, task.role, task.description
                            ));
                        }
                    });
                });
            });
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn context(project: &str, revision: u64) -> ContextRef {
        ContextRef {
            host_id: "host".into(),
            pane_id: "pane".into(),
            task_id: None,
            project_id: Some(project.into()),
            revision,
        }
    }
    #[test]
    fn draft_stays_in_its_project_and_confirmation_retires_on_revision_change() {
        let mut pane = PlanPane::default();
        pane.scope_changed(Some(&context("alpha", 1)));
        pane.task_id = "build".into();
        pane.goal = "Review the build".into();
        pane.dependencies = "prepare, prepare".into();
        pane.add_task();
        assert_eq!(pane.draft[0].dependencies, ["prepare", "prepare"]);
        pane.confirm_retirement = true;
        pane.confirm_retention = true;
        pane.confirm_release = true;
        pane.recovery_code = "a".repeat(32);
        pane.report_recovery_code = "b".repeat(32);
        pane.release_key = Some(("old plan".into(), "a".repeat(64), "b".repeat(64)));
        pane.retention_key = Some(("old plan".into(), "a".repeat(64), "b".repeat(64)));
        pane.destination = "old destination".into();
        pane.scope_changed(Some(&context("alpha", 2)));
        assert_eq!(pane.draft.len(), 1);
        assert!(!pane.confirm_retirement);
        assert!(!pane.confirm_retention && pane.retention_key.is_none());
        assert!(!pane.confirm_release && pane.release_key.is_none());
        assert!(pane.recovery_code.is_empty());
        assert!(pane.report_recovery_code.is_empty());
        assert!(pane.destination.is_empty());
        pane.scope_changed(Some(&context("beta", 3)));
        assert!(pane.draft.is_empty());
        assert_eq!(pane.role, "coding");
    }
    #[test]
    fn eva_dependency_preview_requires_explicit_scoped_load_and_preserves_user_rows() {
        let context = context("project", 1);
        let mut pane = PlanPane::default();
        pane.scope_changed(Some(&context));
        let mut generated =
            companion_host::plan_draft::PlanDraft::pending(context.clone(), "draft-turn".into());
        assert!(pane
            .load_eva_draft(&context, generated.view(&context).unwrap())
            .is_err());
        let raw = r#"{"tasks":[{"id":"inspect","role":"research","description":"Inspect source evidence","dependencies":[]}]}"#;
        generated.finish(
            &context,
            "draft-turn",
            Some(raw),
            jterm_core::review_input::contains_noncontrol_visual_spoofing,
        );
        assert!(
            pane.draft.is_empty(),
            "generation must not load or save rows"
        );
        pane.draft.push(DraftTask {
            id: "manual".into(),
            role: "coding".into(),
            description: "Keep authored work".into(),
            dependencies: vec!["future-manual-step".into()],
        });
        pane.task_id = "in-progress".into();
        pane.goal = "Keep editing".into();
        pane.dependencies = "manual".into();
        pane.load_eva_draft(&context, generated.view(&context).unwrap())
            .unwrap();
        assert_eq!(pane.draft[0].id, "manual");
        assert_eq!(pane.draft[0].dependencies, ["future-manual-step"]);
        assert_eq!(pane.draft[1].id, "inspect");
        assert_eq!(pane.task_id, "in-progress");
        assert_eq!(pane.goal, "Keep editing");
        assert_eq!(pane.dependencies, "manual");
        assert!(pane.saved_seen.is_none());
        assert!(pane.selected_plan.is_none());
        assert!(
            pane.load_eva_draft(&context, generated.view(&context).unwrap())
                .is_err(),
            "colliding IDs cannot be appended"
        );
        pane.draft_request = Some((context.clone(), "Goal".into()));
        let changed = ContextRef {
            revision: 2,
            ..context.clone()
        };
        assert!(pane.take_draft_goal(&changed).is_none());
        pane.scope_changed(Some(&changed));
        assert!(generated.view(&changed).is_none());
        assert!(pane
            .load_eva_draft(&context, generated.view(&context).unwrap())
            .is_err());
    }
    #[test]
    fn ready_node_preparation_emits_only_the_capability_gated_scoped_request() {
        use companion_host::plan_work_card::Review;
        let context = context("alpha", 1);
        let mut pane = PlanPane::default();
        pane.scope_changed(Some(&context));
        pane.selected_plan = Some("plan-one".into());
        pane.selected_node = Some("inspect".into());
        let node = serde_json::from_value(serde_json::json!({"node_id":"inspect","state":"ready",
            "operation_id":null,"proof":null}))
        .unwrap();
        let mut view = View {
            project_id: "alpha".into(),
            rows: vec![],
            loaded: true,
            pending: false,
            preparation_supported: true,
            repair_supported: true,
            status: String::new(),
            saved_plan: None,
            review: Some(Review {
                plan_id: "plan-one".into(),
                graph: serde_json::json!({}),
                nodes: vec![node],
                prepared_goal_checks: vec![],
                repair_failures: None,
                retirement_digest: None,
            }),
            proposals: vec![],
            binding: None,
            receiver_address: String::new(),
            transfer: None,
            plan_recovery: None,
            retained_reports: None,
            report_retention: None,
        };
        assert!(
            matches!(pane.prepare_node_action(&context, &view), Some(Action::PrepareNode { plan_id, node_id })
            if plan_id == "plan-one" && node_id == "inspect")
        );
        assert!(pane.draft.is_empty());
        assert!(pane.saved_seen.is_none());
        view.pending = true;
        assert!(pane.prepare_node_action(&context, &view).is_none());
        view.pending = false;
        view.preparation_supported = false;
        assert!(pane.prepare_node_action(&context, &view).is_none());
        view.preparation_supported = true;
        let stale = ContextRef {
            revision: 2,
            ..context.clone()
        };
        assert!(pane.prepare_node_action(&stale, &view).is_none());
        view.review.as_mut().unwrap().nodes[0].state = "blocked".into();
        assert!(pane.prepare_node_action(&context, &view).is_none());
        assert!(
            preparation_idle(false, true, true),
            "only private prepared drafts may be replaced"
        );
        assert!(
            !preparation_idle(false, true, false),
            "ordinary reviewed bindings stay intact"
        );
        assert!(
            !preparation_idle(true, true, true),
            "approval and replacement wait for confirmation"
        );
    }
    #[test]
    fn repair_requires_current_review_capability_and_explicit_separate_action() {
        use companion_host::plan_work_card::Review;
        let context = context("alpha", 1);
        let mut pane = PlanPane::default();
        pane.scope_changed(Some(&context));
        pane.selected_plan = Some("plan-one".into());
        pane.selected_node = Some("inspect".into());
        let node = serde_json::from_value(serde_json::json!({"node_id":"inspect","state":"ready",
            "operation_id":null,"proof":null}))
        .unwrap();
        let mut view = View {
            project_id: "alpha".into(),
            rows: vec![],
            loaded: true,
            pending: false,
            preparation_supported: true,
            repair_supported: true,
            status: String::new(),
            saved_plan: None,
            review: Some(Review {
                plan_id: "plan-one".into(),
                graph: serde_json::json!({}),
                nodes: vec![node],
                prepared_goal_checks: vec![],
                repair_failures: None,
                retirement_digest: None,
            }),
            proposals: vec![],
            binding: None,
            receiver_address: String::new(),
            transfer: None,
            plan_recovery: None,
            retained_reports: None,
            report_retention: None,
        };
        assert!(pane.repair_action(&context, &view, "inspect").is_none());
        let node = &mut view.review.as_mut().unwrap().nodes[0];
        node.state = "failed".into();
        node.operation_id = Some("operation".into());
        node.proof = Some(companion_host::PlanOperationProof {
            origin: context.clone(),
            task_id: Some("task".into()),
            owner_state: "running".into(),
            report_revision: 1,
            receipt: None,
        });
        assert!(
            matches!(pane.repair_action(&context, &view, "inspect"), Some(Action::ProposeRepair { plan_id, node_id }) if plan_id == "plan-one" && node_id == "inspect")
        );
        assert!(pane.draft.is_empty() && pane.saved_seen.is_none() && view.binding.is_none());
        assert!(pane
            .repair_action(
                &ContextRef {
                    revision: 2,
                    ..context.clone()
                },
                &view,
                "inspect"
            )
            .is_none());
        assert!(pane.repair_action(&context, &view, "other").is_none());
        view.pending = true;
        assert!(pane.repair_action(&context, &view, "inspect").is_none());
        view.pending = false;
        view.repair_supported = false;
        assert!(pane.repair_action(&context, &view, "inspect").is_none());
        view.repair_supported = true;
        pane.selected_plan = Some("other-plan".into());
        assert!(pane.repair_action(&context, &view, "inspect").is_none());
    }
    #[test]
    fn repair_pointer_release_cannot_retarget_a_new_validation_attempt() {
        let context = context("project", 1);
        let node = companion_host::PlanNodeView {
            node_id: "verify".into(),
            operation_id: Some("operation".into()),
            state: "failed".into(),
            proof: Some(companion_host::PlanOperationProof {
                origin: context.clone(),
                task_id: Some("task".into()),
                owner_state: "running".into(),
                report_revision: 1,
                receipt: None,
            }),
        };
        let mut first = Review { plan_id: "plan".into(), graph: serde_json::json!({}), nodes: vec![node], prepared_goal_checks: vec![], retirement_digest: None,
            repair_failures: Some(serde_json::from_value(serde_json::json!([{
                "node_id":"verify","operation_id":"operation","repair_digest":"a".repeat(64),"validation_attempt":1,"exit_code":7
            }])).unwrap()),
        };
        assert!(first.can_propose_repair(&first.nodes[0]));
        let second = {
            let mut next = first.clone();
            let failure = &mut next.repair_failures.as_mut().unwrap()[0];
            failure.validation_attempt = 2;
            failure.repair_digest = "b".repeat(64);
            next
        };
        let ctx = egui::Context::default();
        let frame = |review: &Review, events| {
            let mut response = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    response = Some(repair_button(ui, &context, review, true));
                },
            );
            output.textures_delta.clear();
            response.unwrap()
        };
        let position = frame(&first, vec![]).rect.center();
        let pointer = |pressed| {
            vec![
                egui::Event::PointerMoved(position),
                egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        assert!(!frame(&first, pointer(true)).clicked());
        assert!(!frame(&second, pointer(false)).clicked());
        assert!(!frame(&second, pointer(true)).clicked());
        assert!(frame(&second, pointer(false)).clicked());
        first.repair_failures = None;
        assert!(!frame(&second, pointer(true)).clicked());
        assert!(
            !frame(&first, pointer(false)).clicked(),
            "capability fallback cannot inherit a pressed stronger control"
        );
    }
}
