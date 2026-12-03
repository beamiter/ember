//! Saved owner material validation runs on a worker before preview and send.
use companion_host::{self as host, ContextRef, Request, SharedHost, WorkspaceContextPacket};
use jterm_core::agent_workspace::{
    ConversationId, WorkspaceClient, WorkspaceCommand as Command, WorkspaceEvent, WorkspaceReply,
};
use std::sync::mpsc::{self, Receiver};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Source {
    pub id: ConversationId,
    pub cwd: String,
    pub revision: u64,
    pub project: String,
    pub incarnation: String,
    pub mission_revision: u64,
}

struct Checked {
    source: Source,
    packet: WorkspaceContextPacket,
}

struct Pending {
    context: ContextRef,
    submit: bool,
    receiver: Receiver<Result<Checked, String>>,
}

#[derive(Default)]
pub(crate) struct Materials {
    selected: Option<ConversationId>,
    in_flight: Arc<AtomicBool>,
    source: Option<Source>,
    review: Option<host::workspace_review::Review>,
    pending: Option<Pending>,
    question: String,
    pub notice: String,
}
impl Materials {
    pub fn selected(&mut self, selected: Option<ConversationId>, host: &mut SharedHost) {
        if self.selected != selected {
            self.cancel(host);
            self.selected = selected;
        }
    }
    pub fn cancel(&mut self, host: &mut SharedHost) {
        if let Some(review) = self.review.take() {
            if host.gate.admits_work_card() {
                host.send(review.cancel());
            }
        }
        self.pending = None;
        self.source = None;
        self.question.clear();
    }
    pub fn begin(
        &mut self,
        context: ContextRef,
        id: ConversationId,
        cwd: String,
        revision: u64,
        ctx: &egui::Context,
        host: &mut SharedHost,
    ) {
        if self.in_flight.load(Ordering::Acquire) {
            self.notice = "Wait for Workspace to finish checking the current materials.".into();
            return;
        }
        self.cancel(host);
        let Some(project) = context.project_id.clone() else {
            self.notice = "Choose this task's saved Mission as Eva's project first.".into();
            return;
        };
        if !host.gate.workspace_context_supported() {
            self.notice = "Update the Eva coordinator to review saved materials.".into();
            return;
        }
        if revision == 0 {
            self.notice = "Save the task context before reviewing it with Eva.".into();
            return;
        }
        self.selected = Some(id.clone());
        self.notice = "Checking saved project materials…".into();
        self.start(
            context,
            Source {
                id,
                cwd,
                revision,
                project,
                incarnation: String::new(),
                mission_revision: 0,
            },
            false,
            ctx,
        );
    }
    fn start(&mut self, context: ContextRef, source: Source, submit: bool, ctx: &egui::Context) {
        if self.in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        let in_flight = Arc::clone(&self.in_flight);
        let (tx, rx) = mpsc::sync_channel(1);
        let wake = ctx.clone();
        std::thread::spawn(move || {
            let result = checked(source);
            let _ = tx.send(result);
            in_flight.store(false, Ordering::Release);
            wake.request_repaint();
        });
        self.pending = Some(Pending {
            context,
            submit,
            receiver: rx,
        });
    }
    pub fn poll(
        &mut self,
        context: Option<&ContextRef>,
        host: &mut SharedHost,
    ) -> Option<(String, Request)> {
        if !host.gate.admits_work_card()
            || self
                .review
                .as_ref()
                .is_some_and(|r| Some(r.context()) != context || Instant::now() >= r.deadline())
        {
            self.cancel(host);
        }
        let result = self
            .pending
            .as_ref()
            .and_then(|pending| match pending.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(
                    "Workspace material validation stopped. Review again.".into(),
                )),
            });
        let result = result.map(|result| {
            let pending = self.pending.take().unwrap();
            (pending.context, pending.submit, result)
        });
        if let Some((origin, submit, result)) = result {
            if Some(&origin) != context {
                self.cancel(host);
                return None;
            }
            match result {
                Ok(checked) if self.selected.as_ref() == Some(&checked.source.id) => {
                    if submit {
                        let valid = self.source.as_ref() == Some(&checked.source)
                            && self
                                .review
                                .as_ref()
                                .is_some_and(|r| r.packet() == &checked.packet);
                        if !valid {
                            self.cancel(host);
                            self.notice = "Project materials changed. Review again.".into();
                            return None;
                        }
                        let review = self.review.take().unwrap();
                        let id = uuid::Uuid::new_v4().to_string();
                        let text = std::mem::take(&mut self.question);
                        match review.submit(id.clone(), text) {
                            Ok(request) => {
                                self.source = None;
                                self.notice.clear();
                                return Some((id, request));
                            }
                            Err(error) => self.notice = error,
                        }
                    } else {
                        match host::workspace_review::Review::begin(
                            checked.packet,
                            origin,
                            Instant::now(),
                        ) {
                            Ok((review, request)) => {
                                self.source = Some(checked.source);
                                self.review = Some(review);
                                host.send(request);
                                self.notice =
                                    "Review the exact saved materials before sending.".into();
                            }
                            Err(error) => self.notice = error,
                        }
                    }
                }
                Ok(_) => self.notice = "The selected task changed. Review again.".into(),
                Err(error) => {
                    self.cancel(host);
                    self.notice = error;
                }
            }
        }
        None
    }
    pub fn reply(&mut self, reply: host::Reply, host: &mut SharedHost) {
        if let Some(review) = self.review.as_mut() {
            match review.advance(reply) {
                Ok(Some(request)) => host.send(request),
                Ok(None) => {}
                Err(reason) => {
                    self.cancel(host);
                    self.notice = reason.into();
                }
            }
        }
    }
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        context: Option<&ContextRef>,
        blocked: bool,
        host: &mut SharedHost,
    ) {
        if !self.notice.is_empty() {
            ui.label(&self.notice);
        }
        if self.in_flight.load(Ordering::Acquire) {
            ui.spinner();
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        let Some(review) = self.review.as_ref() else {
            return;
        };
        let packet = review.packet();
        ui.group(|ui| {
            ui.strong("Review saved project materials");
            egui::ScrollArea::vertical()
                .id_salt("eva-workspace-materials")
                .max_height(240.0)
                .show(ui, |ui| {
                    ui.label(format!(
                        "Project {}\nConversation {} · revision {}",
                        packet.project_id, packet.conversation, packet.revision
                    ));
                    for (label, text) in [
                        ("Goal", &packet.goal),
                        ("Completed", &packet.completed),
                        ("Remaining", &packet.remaining),
                        ("Constraints", &packet.constraints),
                    ] {
                        ui.strong(label);
                        ui.add(egui::Label::new(text).selectable(true).wrap());
                    }
                    for item in &packet.materials {
                        ui.strong(format!("{} · {:?}", item.label, item.kind));
                        if let Some(s) = &item.source {
                            ui.label(format!(
                                "Source {} / {} · revision {}",
                                s.conversation, s.event_id, s.revision
                            ));
                        }
                        if item.truncated {
                            ui.weak("Saved excerpt is truncated.");
                        }
                        ui.add(egui::Label::new(&item.text).selectable(true).wrap());
                    }
                });
            ui.label("Question about these materials");
            ui.add(egui::TextEdit::multiline(&mut self.question).desired_rows(3));
        });
        let ready = context.is_some_and(|c| review.ready(c, review.packet_id(), Instant::now()))
            && self.pending.is_none()
            && !blocked
            && !self.question.trim().is_empty()
            && self.question.len() <= 8192;
        if ui
            .add_enabled(ready, egui::Button::new("Send reviewed materials"))
            .clicked()
        {
            if let (Some(context), Some(source)) = (context.cloned(), self.source.clone()) {
                self.start(context, source, true, ui.ctx());
            }
        }
        if ui.button("Cancel material review").clicked() {
            self.cancel(host);
        }
    }
}
fn request(client: &mut WorkspaceClient, command: Command) -> Result<WorkspaceReply, String> {
    let id = client.send(command)?;
    let deadline = Instant::now() + Duration::from_secs(18);
    while Instant::now() < deadline {
        for WorkspaceEvent::Reply { request_id, result } in client.poll() {
            if request_id == id {
                return result;
            }
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    Err("Workspace did not confirm the materials. Review again.".into())
}
fn checked(mut source: Source) -> Result<Checked, String> {
    let mut client = WorkspaceClient::new();
    let WorkspaceReply::Native { snapshot, .. } = request(
        &mut client,
        Command::InspectNative {
            id: source.id.clone(),
        },
    )?
    else {
        return Err("Select a saved native task first.".into());
    };
    if snapshot.ownership_locked
        || snapshot.row().cwd != source.cwd
        || (!source.incarnation.is_empty() && snapshot.incarnation != source.incarnation)
    {
        return Err("The selected task run changed.".into());
    }
    let WorkspaceReply::Mission { mission, .. } = request(
        &mut client,
        Command::ReadMission {
            id: source.project.clone(),
        },
    )?
    else {
        return Err("Choose the task's saved Mission as Eva's project.".into());
    };
    if source.mission_revision > 0 && source.mission_revision != mission.revision {
        return Err("The saved project changed. Review again.".into());
    }
    source.incarnation = snapshot.incarnation;
    source.mission_revision = mission.revision;
    let WorkspaceReply::Context { context } = request(
        &mut client,
        Command::ReadReviewedContext {
            id: source.id.clone(),
            expected_revision: source.revision,
            expected_cwd: source.cwd.clone(),
            expected_mission: source.project.clone(),
            expected_mission_revision: source.mission_revision,
            expected_incarnation: source.incarnation.clone(),
        },
    )?
    else {
        return Err("Workspace did not return the reviewed context.".into());
    };
    let packet = project_packet(context, &source.project)?;
    Ok(Checked { source, packet })
}
fn project_packet(
    context: jterm_core::agent_workspace::WorkspaceContext,
    project: &str,
) -> Result<WorkspaceContextPacket, String> {
    let mut value = serde_json::to_value(context).map_err(|_| "Invalid material projection")?;
    value["schema_version"] = serde_json::json!(1);
    value["project_id"] = serde_json::json!(project);
    let packet: WorkspaceContextPacket = serde_json::from_value(value)
        .map_err(|_| "The saved material source cannot be represented exactly")?;
    if !packet.valid() {
        return Err("The saved materials exceed Eva's exact review limits.".into());
    }
    Ok(packet)
}
#[cfg(test)]
mod tests {
    use super::*;
    use jterm_core::agent_workspace::{
        MaterialKind, WorkspaceContext, WorkspaceMaterial, WorkspaceMaterialSource,
    };
    #[test]
    fn projection_preserves_full_saved_packet_and_opaque_source_identifiers() {
        let conversation =
            ConversationId(r#"jterm:task:v1:["host","ember:/tmp/config.toml","123"]"#.into());
        let mut context = WorkspaceContext::empty(conversation.clone());
        context.revision = 9007199254740993;
        context.materials.push(WorkspaceMaterial {
            id: "material".into(),
            label: String::new(),
            kind: MaterialKind::Log,
            text: "中".repeat(21845) + "x",
            source: Some(WorkspaceMaterialSource {
                conversation: conversation.clone(),
                event_id: "output/event 中文".into(),
                revision: "revision/source 中文".into(),
            }),
            truncated: true,
        });
        let packet = project_packet(context.clone(), "mission:review").unwrap();
        assert_eq!(packet.revision, context.revision);
        assert_eq!(packet.conversation, conversation.0);
        assert_eq!(packet.materials[0].text, context.materials[0].text);
        assert_eq!(packet.materials[0].text.len(), 65536);
        assert!(packet.materials[0].truncated);
        assert_eq!(
            packet.materials[0].source.as_ref().unwrap().event_id,
            "output/event 中文"
        );
        context.materials[0].text.push('x');
        assert!(project_packet(context, "mission:review").is_err());
    }
}
