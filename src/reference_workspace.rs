//! Native adapter for the shared reconstruction contract.
//!
//! This module owns chrome only. The live PTY, projection, IME and reading
//! anchors continue to belong to the existing terminal renderer and session.
use crate::glass_shell::{self as shell, color, BoundedPanel as _};
use crate::reference_conversation_ui::icon;
use crate::{
    app::state::{ReferenceInspectorRequest, ReferenceInspectorTab, TerminalApp},
    config, sidebar, theme,
};
use egui::{Color32, FontId, RichText, Stroke};
use jterm_core::{reference_conversation as conversation, reference_icons::Icon};

pub(crate) fn rgb(value: [u8; 3]) -> Color32 {
    shell::paint_color(value)
}

/// Reuse the shipped native identities, decoded once per egui context.
fn product_identity(ui: &egui::Ui, rect: egui::Rect, product: &str) {
    let key = egui::Id::new(("reference-product-identity", product));
    let cached = ui
        .ctx()
        .data(|data| data.get_temp::<egui::TextureHandle>(key));
    let texture = cached.or_else(|| {
        let png = jterm_core::reference_identity::png(product)?;
        let pixels = image::load_from_memory(png).ok()?.into_rgba8();
        let size = [pixels.width() as usize, pixels.height() as usize];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, pixels.as_raw());
        let texture = ui
            .ctx()
            .load_texture(product, image, egui::TextureOptions::LINEAR);
        ui.ctx()
            .data_mut(|data| data.insert_temp(key, texture.clone()));
        Some(texture)
    });
    if let Some(texture) = texture {
        ui.painter().image(
            texture.id(),
            rect,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    }
}

/// A small native mesh keeps the light canvas continuous without adding layers
/// over text or moving any terminal cells.
pub(crate) fn paint_canvas_background(painter: &egui::Painter, rect: egui::Rect) {
    shell::paint_panel(painter, rect, shell::token::CENTER);
}

/// A compact inspector occupies a bounded overlay surface, never another
/// terminal/session or a second copy of its widgets.
pub(crate) fn show_inspector_drawer<R>(
    root: &mut egui::Ui,
    rect: egui::Rect,
    id: &'static str,
    frame: egui::Frame,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let ctx = root.ctx().clone();
    crate::ui::remember_reference_chrome_scope(
        &ctx,
        egui::Id::new(id).with("input-scope"),
        rect,
        false,
    );
    egui::Area::new(egui::Id::new(id))
        // This is modeless chrome: existing dialogs and popup menus retain
        // their normal ability to appear in front of it.
        .order(egui::Order::Middle)
        .fixed_pos(rect.min)
        .movable(false)
        .constrain_to(ctx.viewport_rect())
        .show(&ctx, |ui| {
            ui.set_min_size(rect.size());
            ui.set_max_size(rect.size());
            ui.set_clip_rect(rect.intersect(ui.clip_rect()));
            shell::paint_panel(ui.painter(), rect, shell::token::INSPECTOR);
            frame
                .show(ui, |ui| {
                    ui.set_min_height(ui.available_height());
                    shell::bounded_ui(ui, contents)
                })
                .inner
        })
}

pub(crate) use crate::ui::remember_inspector_control;

fn inspector_button(ui: &mut egui::Ui, enabled: bool, label: &str) -> egui::Response {
    let response = ui.add_enabled(enabled, egui::Button::new(label));
    remember_inspector_control(ui, &response);
    response
}

fn inspector_copy_button(
    ui: &mut egui::Ui,
    enabled: bool,
    key: &str,
    idle_label: &str,
) -> egui::Response {
    let id = egui::Id::new(("reference-inspector-copied", key));
    let now = std::time::Instant::now();
    let active = ui.ctx().data(|data| {
        data.get_temp::<std::time::Instant>(id)
            .is_some_and(|until| until > now)
    });
    let response = if active {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(200));
        ui.add_enabled(
            enabled,
            egui::Button::new(RichText::new("Copied ✓").color(Color32::from_rgb(132, 232, 168)))
                .fill(Color32::from_rgba_unmultiplied(46, 160, 96, 42))
                .stroke(Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(88, 210, 134, 120),
                )),
        )
    } else {
        ui.add_enabled(enabled, egui::Button::new(idle_label))
    };
    remember_inspector_control(ui, &response);
    if response.clicked() {
        let expires = now + std::time::Duration::from_millis(1600);
        ui.ctx().data_mut(|data| data.insert_temp(id, expires));
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(200));
    }
    response
}

/// Inspector copies use exactly the same bounded, redacted text as the view.
/// A private tab must not reveal its title-derived directory through a tooltip
/// or clipboard action on a different chrome surface.
fn inspector_context_text(text: &str, private: bool, redact: bool, max_bytes: usize) -> String {
    if private {
        return "Hidden for private tab".into();
    }
    let text = if redact {
        jterm_core::redact::redact_secrets(text)
    } else {
        text.to_owned()
    };
    jterm_core::review_input::safe_multiline_display(&text, max_bytes)
}

fn command_outcome(record: &crate::terminal::CommandRecord) -> String {
    if record.state == crate::terminal::CommandState::Running {
        return "Running".into();
    }
    if !record.complete {
        return "At prompt · not completed".into();
    }
    let mut outcome = record
        .exit_code
        .map(|code| format!("Exit {code}"))
        .unwrap_or_else(|| "Finished · exit not reported".into());
    if let Some(duration) = record.duration_ms {
        outcome.push_str(&format!(" · {duration} ms"));
    }
    outcome
}

fn local_shell_owns_foreground(session: &crate::session::Session) -> bool {
    // A direct SSH command session can own its PTY under its own PID, but its
    // OSC directory describes the remote host. It has no local shell route.
    session.purpose == crate::session::SessionPurpose::Interactive
        && session.shell.shell_program().is_some()
        && session.shell_owns_foreground_pty()
}

/// A terminal report can outlive SSH and therefore name a remote namespace
/// even after the local shell regains its PTY. Only the shell process supplies
/// local authority, and the visible target must agree with that evidence.
fn verified_local_directory(
    reported: Option<&str>,
    process_cwd: Option<&str>,
) -> Option<std::path::PathBuf> {
    let local = crate::bottom_bar::local_files_path(process_cwd)?;
    if reported.is_some_and(|reported| std::path::Path::new(reported) != local.as_path()) {
        return None;
    }
    Some(local)
}

fn verified_session_directory(session: &crate::session::Session) -> Option<std::path::PathBuf> {
    if !local_shell_owns_foreground(session) {
        return None;
    }
    let process = jterm_core::process::process_cwd(session.get_shell_pid());
    let reported = session.terminal.lock().current_working_dir.clone();
    verified_local_directory(reported.as_deref(), process.as_deref())
}

#[cfg(test)]
fn workspace_identity(
    private: bool,
    reported_cwd: Option<&str>,
    process_cwd: Option<&str>,
    local_foreground: bool,
    session_label: &str,
    redact: bool,
) -> (String, String) {
    if private {
        return ("Private workspace".into(), "Private workspace".into());
    }
    let directory = if local_foreground {
        process_cwd
            .map(|cwd| (cwd, "Local shell directory"))
            .or_else(|| reported_cwd.map(|cwd| (cwd, "Shell-reported directory")))
    } else {
        // A remote/direct command's local client cwd is not its workspace.
        reported_cwd.map(|cwd| (cwd, "Shell-reported directory"))
    };
    if let Some((directory, source)) =
        directory.filter(|(cwd, _)| std::path::Path::new(cwd).is_absolute())
    {
        let name = std::path::Path::new(directory)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(directory);
        (
            jterm_core::review_input::safe_inline_display(
                &inspector_context_text(name, false, redact, 256),
                256,
            ),
            format!(
                "{source}: {}",
                inspector_context_text(directory, false, redact, 4096)
            ),
        )
    } else {
        let label = jterm_core::review_input::safe_inline_display(
            &inspector_context_text(session_label, false, redact, 256),
            256,
        );
        (
            label.clone(),
            format!("Active session: {label}\nDirectory not reported"),
        )
    }
}

fn window_control_button(glyph: &str) -> egui::Button<'static> {
    // Keep pointer and AccessKit clicks, but never let terminal Space/Enter
    // activate a window command through egui's keyboard focus.
    egui::Button::new(RichText::new(glyph).size(16.0))
        .sense(egui::Sense::CLICK)
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::NONE)
        .corner_radius(shell::CONTROL_RADIUS)
}

/// Paint the optional identity only when its measured glyph bounds fit before
/// the actual right-hand controls. UI text and mode labels scale independently
/// of the fixed icon hit areas, so width heuristics are insufficient here.
fn paint_topbar_title(
    ui: &egui::Ui,
    titlebar_height: f32,
    scale: f32,
    right: f32,
) -> Option<egui::Rect> {
    let color = shell::rgba(shell::token::TEXT);
    let galley =
        ui.painter()
            .layout_no_wrap("Ember".into(), FontId::proportional(16.0 * scale), color);
    let rect = egui::Rect::from_min_size(
        egui::pos2(132.0, (titlebar_height - galley.size().y) * 0.5),
        galley.size(),
    );
    if rect.right() > right {
        return None;
    }
    ui.painter().galley(rect.min, galley, color);
    Some(rect)
}

fn header_action(ui: &mut egui::Ui, kind: Icon, label: &str) -> egui::Response {
    let response = ui
        .push_id(("reference-header-action", label), |ui| {
            let size = shell::HEADER_ACTION_SIZE;
            ui.spacing_mut().interact_size = egui::vec2(shell::HEADER_ACTION_SIZE, size);
            ui.spacing_mut().button_padding = egui::Vec2::ZERO;
            let visuals = ui.visuals_mut();
            visuals.widgets.inactive.bg_fill = shell::rgba(shell::token::BUTTON);
            visuals.widgets.inactive.weak_bg_fill = shell::rgba(shell::token::BUTTON);
            visuals.widgets.inactive.bg_stroke =
                Stroke::new(1.0, shell::rgba(shell::token::BORDER));
            visuals.widgets.hovered.bg_fill = shell::rgba(shell::token::BUTTON_HOVER);
            visuals.widgets.hovered.weak_bg_fill = shell::rgba(shell::token::BUTTON_HOVER);
            visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, shell::rgba(shell::token::BORDER));
            visuals.widgets.active.bg_fill = shell::rgba(shell::token::ACCENT_TOP);
            visuals.widgets.active.weak_bg_fill = shell::rgba(shell::token::ACCENT_TOP);
            visuals.widgets.active.bg_stroke = Stroke::new(1.0, rgb(color::ACCENT));
            ui.add_sized(
                [shell::HEADER_ACTION_SIZE, size],
                egui::Button::new("").corner_radius(shell::CONTROL_RADIUS),
            )
        })
        .inner;
    icon(
        ui,
        egui::Rect::from_center_size(response.rect.center(), egui::Vec2::splat(14.0)),
        kind,
        rgb(color::CANVAS_MUTED),
    );
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect,
            shell::CONTROL_RADIUS,
            Stroke::new(1.0, rgb(color::ACCENT)),
            egui::StrokeKind::Inside,
        );
        let id = response.id;
        ui.ctx()
            .data_mut(|data| data.insert_temp(egui::Id::new("block-action-focus"), id));
    }
    response.on_hover_text(label)
}

pub(crate) fn chrome_style(ui: &mut egui::Ui, scale: f32) {
    let style = ui.style_mut();
    style.visuals = theme::workspace_visuals();
    style.visuals.override_text_color = Some(rgb(color::CHROME_TEXT));
    style.visuals.panel_fill = Color32::TRANSPARENT;
    style.visuals.disabled_alpha = 1.0;
    style.visuals.window_fill = rgb(color::INSPECTOR_CARD);
    style.visuals.selection.bg_fill = rgb(color::NAVIGATION_SELECTED);
    style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, rgb(color::DARK_BORDER));
    style.visuals.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
    style.visuals.widgets.hovered.weak_bg_fill = rgb(color::NAVIGATION_SELECTED);
    style.spacing.item_spacing = egui::vec2(shell::METADATA_GAP, 4.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    style.spacing.interact_size.y = 28.0;
    for font in style.text_styles.values_mut() {
        *font = FontId::proportional(10.0 * scale);
    }
}

impl TerminalApp {
    pub(crate) fn palette_directory_copy(&self) -> Option<String> {
        if self.reference_private_title() {
            return None;
        }
        let session = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())?;
        let reported = session.terminal.lock().current_working_dir.clone();
        let directory = reported.or_else(|| {
            (session.purpose == crate::session::SessionPurpose::Interactive
                && session.shell.shell_program().is_some())
            .then(|| jterm_core::process::process_cwd(session.get_shell_pid()))
            .flatten()
        })?;
        if directory.is_empty()
            || directory.len() > 4096
            || !std::path::Path::new(&directory).is_absolute()
            || crate::review_text::contains_spoofing_or_replacement(&directory)
            || directory.chars().any(char::is_control)
        {
            return None;
        }
        Some(inspector_context_text(
            &directory,
            false,
            self.config.ai_redact_secrets,
            4096,
        ))
    }

    fn reference_private_title(&self) -> bool {
        self.tabs.flags(self.tabs.active_index()).private_title
    }

    pub(crate) fn observe_reference_shell(&self, ctx: &egui::Context) {
        let size = ctx.viewport_rect().size();
        let state = format!(
            "presentation={} logical={}x{} dpr={}",
            self.config.effective_terminal_mode().label(),
            size.x,
            size.y,
            ctx.pixels_per_point()
        );
        let key = egui::Id::new("reference-shell-observation");
        let changed = ctx.data_mut(|data| {
            if data.get_temp::<String>(key).as_ref() == Some(&state) {
                false
            } else {
                data.insert_temp(key, state.clone());
                true
            }
        });
        if changed {
            log::info!(target: "ember::reference_workspace", "REFERENCE_SHELL_STATE {state}");
        }
        static TRACE_INSPECTOR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *TRACE_INSPECTOR
            .get_or_init(|| std::env::var_os("JTERM_REFERENCE_INSPECTOR_TRACE").is_some())
        {
            // Opt-in chrome metadata, not native widget geometry or PTY text.
            // Pixel captures independently verify actual allocation/placement.
            let layout = self.reference_layout(ctx);
            let observation = format!(
                "shown={} drawer={} tab={:?} center_x={} center_width={} composer_width={}",
                self.reference_inspector_visible(ctx),
                self.reference_inspector_drawer_rect(ctx).is_some(),
                self.reference_selected_inspector_tab(),
                layout.center.x,
                layout.center.width,
                layout.composer.width,
            );
            let key = egui::Id::new("reference-inspector-observation");
            let changed = ctx.data_mut(|data| {
                if data.get_temp::<String>(key).as_ref() == Some(&observation) {
                    false
                } else {
                    data.insert_temp(key, observation.clone());
                    true
                }
            });
            if changed {
                log::info!(target: "ember::reference_workspace", "REFERENCE_INSPECTOR_STATE {observation}");
            }
        }
    }

    pub(crate) fn active_file_preview_is_open(&self) -> bool {
        #[cfg(unix)]
        if let Some(owner) = self.codex_ide_panel.preview_owner() {
            return self.local_preview_panel.is_visible_for(&owner);
        }
        self.session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .is_some_and(|session| {
                self.local_preview_panel
                    .is_visible_for(&session.metadata.session_id)
            })
    }

    fn reference_navigation_docked(&self, width: f32, requested: bool) -> bool {
        let alternate = self.reference_inspector.alternate_owner == Some(self.active_session_epoch)
            && !self.codex_ide_open()
            && !self.ai_chat_panel.is_open
            && self.agent_sessions.workspace_task.is_none()
            && self.sidebar.view != sidebar::SidebarView::Tasks;
        shell::dock_navigation(width, alternate, requested)
    }

    pub(crate) fn reference_layout(&self, ctx: &egui::Context) -> shell::Layout {
        if let Some(layout) = self.reference_eva_dock(ctx) {
            return layout;
        }
        let size = ctx.viewport_rect().size();
        let mut layout =
            shell::Layout::with_sidebar_widths(size.x, size.y, self.reference_sidebar_widths());
        if !self.reference_navigation_docked(size.x, self.sidebar.visible) {
            layout = layout.without_navigation();
        }
        if !self.reference_inspector.open && !self.active_file_preview_is_open() {
            layout = layout.without_inspector();
        }
        layout.with_chrome_font_size(self.config.effective_ui_font_size())
    }

    pub(crate) fn reference_eva_dock(&self, ctx: &egui::Context) -> Option<shell::Layout> {
        if !self.organism.eva.card_owns_input() || self.layout().panes().len() > 1 {
            return None;
        }
        let size = ctx.viewport_rect().size();
        let mut widths = self.reference_sidebar_widths();
        widths.inspector = Some(
            widths
                .inspector
                .filter(|width| width.is_finite())
                .unwrap_or(360.0)
                .clamp(320.0, 420.0),
        );
        let mut layout = shell::Layout::with_sidebar_widths(size.x, size.y, widths);
        if !self.reference_navigation_docked(size.x, self.sidebar.visible) {
            layout = layout.without_navigation();
        }
        let layout = layout.with_chrome_font_size(self.config.effective_ui_font_size());
        let inspector = layout.inspector?;
        let content = shell::terminal_content_rect(
            egui::Rect::from_min_size(
                egui::pos2(layout.center.x, layout.center.y),
                egui::vec2(layout.center.width, layout.center.height),
            ),
            layout.header.height,
            layout.inspector.is_some(),
        );
        let (columns, _) = self.renderer.grid_dimensions(content.size());
        (inspector.width >= 320.0 && columns >= 80).then_some(layout)
    }

    pub(crate) fn eva_card_owns_terminal_input(&self, ctx: &egui::Context) -> bool {
        if !self.organism.eva.card_owns_input() {
            return false;
        }
        let Some(panel) = self
            .reference_eva_dock(ctx)
            .and_then(|layout| layout.inspector)
        else {
            return true;
        };
        let rect = egui::Rect::from_min_size(
            ctx.viewport_rect().min + egui::vec2(panel.x, panel.y),
            egui::vec2(panel.width, panel.height),
        );
        self.eva_card_has_keyboard_focus(ctx)
            || egui::Popup::is_any_open(ctx)
            || ctx.input(|input| {
                input.events.iter().any(|event| matches!(
                    event, egui::Event::PointerButton { pos, pressed: true, .. } if rect.contains(*pos)
                ))
            })
    }

    pub(crate) fn eva_card_has_keyboard_focus(&self, ctx: &egui::Context) -> bool {
        let layer = egui::LayerId::new(
            egui::Order::Middle,
            egui::Id::new(crate::eva_companion::CARD_LAYER_ID),
        );
        ctx.memory(|memory| memory.focused())
            .and_then(|id| ctx.read_response(id))
            .is_some_and(|response| response.layer_id == layer)
    }

    fn reference_sidebar_widths(&self) -> shell::SidebarWidths {
        self.reference_inspector
            .sidebar_resize
            .preview_widths()
            .unwrap_or(shell::SidebarWidths {
                navigation: self.config.sidebar_width,
                inspector: self.config.inspector_width,
            })
    }

    /// Run before terminal pointer routing. Resize handles never request text
    /// focus, and own the complete press/drag/release even outside their gap.
    pub(crate) fn handle_reference_sidebar_resize(
        &mut self,
        ctx: &egui::Context,
        enabled: bool,
    ) -> bool {
        let layout = self.reference_layout(ctx);
        let drawer = self.reference_inspector_drawer_rect(ctx);
        let mut widths = self.reference_sidebar_widths();
        let outcome = self.reference_inspector.sidebar_resize.interact(
            ctx,
            layout,
            drawer,
            &mut widths,
            enabled,
        );
        if outcome.persist {
            // A hot reload may update the opposite preference during a long
            // pointer gesture. Commit only the field this grip actually edits.
            match outcome.edited_edge {
                Some(shell::SidebarEdge::Navigation) => {
                    self.config.sidebar_width = widths.navigation
                }
                Some(shell::SidebarEdge::Inspector) => {
                    self.config.inspector_width = widths.inspector
                }
                None => return outcome.pointer_claimed,
            }
            self.schedule_config_save();
        }
        outcome.pointer_claimed
    }

    pub(crate) fn reference_navigation_is_compact(&self, ctx: &egui::Context) -> bool {
        let size = ctx.viewport_rect().size();
        !self.reference_navigation_docked(size.x, true)
            || shell::Layout::with_sidebar_widths(size.x, size.y, self.reference_sidebar_widths())
                .navigation
                .is_none()
    }

    pub(crate) fn reference_navigation_drawer_rect(
        &self,
        ctx: &egui::Context,
    ) -> Option<egui::Rect> {
        if !self.reference_inspector.navigation_drawer || !self.reference_navigation_is_compact(ctx)
        {
            return None;
        }
        let screen = ctx.viewport_rect();
        let layout = self.reference_layout(ctx);
        let left = layout.rail.x + layout.rail.width;
        let width = self
            .reference_sidebar_widths()
            .navigation
            .filter(|width| width.is_finite())
            .unwrap_or(shell::NAVIGATION_WIDTH)
            .clamp(shell::NAVIGATION_MIN_WIDTH, shell::NAVIGATION_MAX_WIDTH)
            .min((screen.right() - left - 24.0).max(0.0));
        crate::navigation_drawer::geometry(screen, left, layout.center.y, width)
    }

    pub(crate) fn reference_navigation_visible(&self, ctx: &egui::Context) -> bool {
        (self.sidebar.visible && self.reference_layout(ctx).navigation.is_some())
            || self.reference_navigation_drawer_rect(ctx).is_some()
    }

    /// Call only after an explicit navigation has successfully entered its canvas.
    pub(crate) fn reference_navigation_entered_canvas(&mut self, ctx: &egui::Context) {
        if std::mem::take(&mut self.reference_inspector.navigation_drawer) {
            crate::ui::remember_reference_chrome_scope(
                ctx,
                egui::Id::new("reference-navigation-drawer-input"),
                ctx.viewport_rect(),
                true,
            );
            ctx.request_repaint();
        }
    }

    pub(crate) fn toggle_reference_navigation_drawer(&mut self, ctx: &egui::Context) -> bool {
        if !self.reference_navigation_is_compact(ctx) {
            return false;
        }
        self.reference_inspector.navigation_drawer = !self.reference_inspector.navigation_drawer;
        // This is chrome only: provider/task/selection state is untouched.
        crate::ui::remember_reference_chrome_scope(
            ctx,
            egui::Id::new("reference-navigation-drawer-input"),
            ctx.viewport_rect(),
            true,
        );
        ctx.request_repaint();
        true
    }

    pub(crate) fn render_reference_navigation_scrim(&mut self, root: &mut egui::Ui) {
        let Some(rect) = self.reference_navigation_drawer_rect(root.ctx()) else {
            return;
        };
        let screen = root.ctx().viewport_rect();
        let cover = egui::Rect::from_min_max(egui::pos2(rect.right(), rect.top()), screen.max);
        crate::ui::remember_reference_chrome_scope(
            root.ctx(),
            egui::Id::new("reference-navigation-drawer-input"),
            cover,
            true,
        );
        let response = egui::Area::new(egui::Id::new("reference-navigation-dismiss"))
            .order(egui::Order::Middle)
            .fixed_pos(cover.min)
            .movable(false)
            .show(root.ctx(), |ui| {
                ui.set_min_size(cover.size());
                ui.set_max_size(cover.size());
                ui.painter()
                    .rect_filled(cover, 0.0, Color32::from_rgba_unmultiplied(2, 4, 9, 48));
                ui.allocate_rect(cover, egui::Sense::click())
            });
        if response.inner.clicked() {
            self.reference_inspector.navigation_drawer = false;
            self.return_focus_to_terminal(root.ctx());
            root.ctx().request_repaint();
        }
    }

    pub(crate) fn reference_inspector_drawer_rect(
        &self,
        ctx: &egui::Context,
    ) -> Option<egui::Rect> {
        let drawer_requested = self.active_file_preview_is_open()
            || (self.reference_inspector.open && self.reference_inspector.narrow_drawer);
        if self.reference_navigation_drawer_rect(ctx).is_some() || !drawer_requested {
            return None;
        }
        let screen = ctx.viewport_rect();
        let layout = self.reference_layout(ctx);
        if layout.inspector.is_some() {
            return None;
        }
        let width = self.reference_sidebar_widths().inspector().min(
            (screen.width()
                - layout.rail.width
                - shell::token::OUTER_LEFT
                - shell::token::OUTER_RIGHT)
                .max(0.0),
        );
        let rect = egui::Rect::from_min_max(
            egui::pos2(
                screen.right() - shell::token::OUTER_RIGHT - width,
                screen.top() + layout.center.y,
            ),
            egui::pos2(
                screen.right() - shell::token::OUTER_RIGHT,
                screen.bottom() - shell::token::SHORT_BOTTOM_GAP,
            ),
        );
        rect.is_positive().then_some(rect)
    }

    pub(crate) fn reference_inspector_drawer_owns_pointer(&self, ctx: &egui::Context) -> bool {
        self.reference_inspector_drawer_rect(ctx)
            .is_some_and(|rect| {
                ctx.input(|input| {
                    input
                        .pointer
                        .interact_pos()
                        .or(input.pointer.hover_pos())
                        .is_some_and(|pos| rect.contains(pos))
                        || input.events.iter().any(|event| {
                            matches!(event, egui::Event::PointerButton { pos, .. } if rect.contains(*pos))
                        })
                })
            })
    }

    pub(crate) fn reference_inspector_visible(&self, ctx: &egui::Context) -> bool {
        if self.reference_navigation_drawer_rect(ctx).is_some()
            || self.reference_eva_dock(ctx).is_some()
        {
            return false;
        }
        self.reference_layout(ctx).inspector.is_some()
            || self.reference_inspector_drawer_rect(ctx).is_some()
    }

    pub(crate) fn reference_file_preview_rect(&self, ctx: &egui::Context) -> Option<egui::Rect> {
        if !self.active_file_preview_is_open() || !self.reference_inspector_visible(ctx) {
            return None;
        }
        self.reference_inspector_drawer_rect(ctx).or_else(|| {
            let panel = self.reference_layout(ctx).inspector?;
            Some(egui::Rect::from_min_size(
                ctx.viewport_rect().min + egui::vec2(panel.x, panel.y),
                egui::vec2(panel.width, panel.height),
            ))
        })
    }

    pub(crate) fn reference_open_inspector(&mut self, ctx: &egui::Context) {
        self.reference_inspector.navigation_drawer = false;
        self.reference_inspector.open = true;
        let screen = ctx.viewport_rect();
        if shell::Layout::for_size(screen.width(), screen.height())
            .inspector
            .is_none()
        {
            self.reference_inspector.narrow_drawer = true;
        }
    }

    pub(crate) fn reference_selected_inspector_tab(&self) -> ReferenceInspectorTab {
        if self.sidebar.view == sidebar::SidebarView::Files {
            ReferenceInspectorTab::Files
        } else if self.workspace_inspector_active() {
            match self.reference_inspector.selected_tab {
                ReferenceInspectorTab::Agent => ReferenceInspectorTab::Run,
                ReferenceInspectorTab::Files => ReferenceInspectorTab::Changes,
                tab => tab,
            }
        } else if self.reference_inspector.selected_tab == ReferenceInspectorTab::Files {
            ReferenceInspectorTab::Agent
        } else {
            self.reference_inspector.selected_tab
        }
    }

    pub(crate) fn reference_select_inspector_tab(&mut self, tab: ReferenceInspectorTab) {
        let previous_view = self.sidebar.view;
        self.reference_inspector.selected_tab = tab;
        match tab {
            ReferenceInspectorTab::Files => {
                self.sidebar.view = sidebar::SidebarView::Files;
                self.sidebar.visible = true;
            }
            ReferenceInspectorTab::Agent if self.sidebar.view == sidebar::SidebarView::Files => {
                self.sidebar.view = sidebar::SidebarView::Tasks;
            }
            ReferenceInspectorTab::Context if self.sidebar.view == sidebar::SidebarView::Files => {
                self.sidebar.view = sidebar::SidebarView::Sessions;
            }
            ReferenceInspectorTab::Changes | ReferenceInspectorTab::Run
                if self.sidebar.view == sidebar::SidebarView::Files =>
            {
                self.sidebar.view = sidebar::SidebarView::Sessions;
            }
            _ => {}
        }
        self.reference_save_sidebar_view(previous_view);
    }

    fn reference_save_sidebar_view(&mut self, previous_view: sidebar::SidebarView) {
        if self.sidebar.view != previous_view {
            self.config.sidebar_view = self.sidebar.view;
            self.schedule_config_save();
            if self.sidebar.view == sidebar::SidebarView::Files {
                if let Some(error) = self.sidebar.refresh() {
                    self.set_status_for(
                        format!("Files refresh failed: {error}"),
                        std::time::Duration::from_secs(5),
                    );
                }
            }
        }
    }

    pub(crate) fn reference_request_inspector_tab(
        &mut self,
        tab: ReferenceInspectorTab,
        ctx: &egui::Context,
    ) {
        // A Files/Agent transition must not allocate both right panels in the
        // click frame. Keep the existing owner until the next frame begins.
        self.reference_inspector.pending = Some(ReferenceInspectorRequest::Tab(tab));
        self.return_focus_to_terminal(ctx);
        ctx.request_repaint();
    }

    pub(crate) fn reference_request_sidebar_view(
        &mut self,
        view: sidebar::SidebarView,
        ctx: &egui::Context,
    ) {
        self.sidebar.note_files_user_intent();
        self.reference_inspector.pending = Some(ReferenceInspectorRequest::Navigation(view));
        self.return_focus_to_terminal(ctx);
        ctx.request_repaint();
    }

    fn render_reference_inspector_toggle(&mut self, ui: &mut egui::Ui, rect: egui::Rect) {
        let shown = self.reference_inspector_visible(ui.ctx());
        let label = if shown {
            "Hide right sidebar"
        } else {
            "Show right sidebar"
        };
        let response = ui
            .push_id("reference-inspector-toggle", |ui| {
                ui.put(
                    rect,
                    egui::Button::new("")
                        .selected(shown)
                        .fill(if shown {
                            rgb(color::NAVIGATION_SELECTED)
                        } else {
                            Color32::TRANSPARENT
                        })
                        .stroke(Stroke::new(1.0, rgb(color::DARK_BORDER)))
                        .corner_radius(shell::CONTROL_RADIUS),
                )
            })
            .inner
            .on_hover_text(label);
        icon(
            ui,
            egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(14.0)),
            Icon::PanelRight,
            rgb(if shown {
                color::CHROME_TEXT
            } else {
                color::CHROME_MUTED
            }),
        );
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::Button, true, shown, label)
        });
        remember_inspector_control(ui, &response);
        if response.clicked() {
            if shown {
                if self.active_file_preview_is_open() {
                    self.local_preview_panel.close();
                }
                self.reference_inspector.open = false;
                self.reference_inspector.narrow_drawer = false;
            } else {
                self.reference_open_inspector(ui.ctx());
            }
            // No session/terminal/input reset: the normal resize path detects
            // the changed center width and retains its own reading anchor.
            self.return_focus_to_terminal(ui.ctx());
            ui.ctx().request_repaint();
        }
    }

    pub(crate) fn render_reference_topbar(&mut self, root: &mut egui::Ui) {
        if !self.reference_navigation_is_compact(root.ctx()) {
            self.reference_inspector.navigation_drawer = false;
        }
        if let Some(request) = self.reference_inspector.pending.take() {
            match request {
                ReferenceInspectorRequest::Tab(tab) => {
                    self.reference_select_inspector_tab(tab);
                    self.reference_open_inspector(root.ctx());
                }
                ReferenceInspectorRequest::Navigation(view) => {
                    let previous = self.sidebar.view;
                    self.sidebar.visible = true;
                    self.sidebar.view = view;
                    if view == sidebar::SidebarView::Files {
                        self.reference_inspector.selected_tab = ReferenceInspectorTab::Files;
                        self.reference_open_inspector(root.ctx());
                    } else if self.reference_inspector.selected_tab == ReferenceInspectorTab::Files
                    {
                        self.reference_inspector.selected_tab = ReferenceInspectorTab::Agent;
                    }
                    self.reference_save_sidebar_view(previous);
                }
                ReferenceInspectorRequest::RevealPaneDirectory(session_id) => {
                    self.reveal_files_at_session_cwd(&session_id, root.ctx());
                }
                ReferenceInspectorRequest::RevealSessionDirectory {
                    session_id,
                    directory,
                } => {
                    let index = self.session_manager.index_of(&session_id);
                    let verified = index.and_then(|index| {
                        (index == self.session_manager.active_index()
                            && self
                                .tabs
                                .tab_of_session(index)
                                .is_some_and(|tab| !self.tabs.flags(tab).private_title))
                        .then(|| {
                            self.session_manager
                                .sessions()
                                .get(index)
                                .and_then(verified_session_directory)
                        })
                        .flatten()
                    });
                    if verified.as_ref() == Some(&directory) {
                        let previous = self.sidebar.view;
                        // Browse the already verified process path, rather
                        // than rereading an asynchronously changing OSC cache.
                        self.reveal_files_at_local_directory(directory);
                        if self.sidebar.view == sidebar::SidebarView::Files {
                            self.reference_inspector.selected_tab = ReferenceInspectorTab::Files;
                            self.reference_open_inspector(root.ctx());
                        }
                        self.reference_save_sidebar_view(previous);
                    } else {
                        self.set_status("The visible directory no longer matches the focused local shell. Use Files to choose a local or remote location.");
                    }
                }
            }
        }
        let scale = self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE;
        let layout = self.reference_layout(root.ctx());
        for (rect, fill) in [
            (Some(layout.rail), shell::token::RAIL),
            (layout.navigation, shell::token::NAVIGATION),
            (Some(layout.center), shell::token::CENTER),
            (layout.inspector, shell::token::INSPECTOR),
        ] {
            if let Some(r) = rect {
                shell::paint_panel(
                    root.painter(),
                    egui::Rect::from_min_size(egui::pos2(r.x, r.y), egui::vec2(r.width, r.height)),
                    fill,
                );
            }
        }
        egui::Panel::top("reference-titlebar")
            .exact_size(layout.titlebar.height)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(shell::rgba(shell::token::TOP))
                    .inner_margin(0.0),
            )
            .show_bounded(root, |ui| {
                chrome_style(ui, scale);
                let bounds = ui.max_rect();
                // egui may route a button click and the background drag to
                // different IDs. Wait for real movement before asking the WM
                // to drag, so a control press cannot steal its own release.
                let drag = ui.interact(
                    bounds,
                    ui.id().with("window-drag"),
                    egui::Sense::click_and_drag(),
                );
                if drag.drag_started() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                for (i, glyph, tip) in [
                    (0, "×", "Close window"),
                    (1, "−", "Minimize window"),
                    (2, "□", "Maximize or restore window"),
                ] {
                    let r = egui::Rect::from_min_size(
                        egui::pos2(8.0 + i as f32 * 29.0, (layout.titlebar.height - 28.0) * 0.5),
                        egui::vec2(28.0, 28.0),
                    );
                    let btn_resp = ui
                        .push_id(("reference-window-control", i), |ui| {
                            if i == 0 {
                                let visuals = ui.visuals_mut();
                                visuals.widgets.hovered.weak_bg_fill =
                                    Color32::from_rgba_unmultiplied(220, 68, 68, 210);
                                visuals.widgets.hovered.bg_fill =
                                    Color32::from_rgba_unmultiplied(220, 68, 68, 210);
                                visuals.widgets.active.weak_bg_fill =
                                    Color32::from_rgba_unmultiplied(192, 48, 48, 235);
                                visuals.widgets.active.bg_fill =
                                    Color32::from_rgba_unmultiplied(192, 48, 48, 235);
                            } else {
                                let visuals = ui.visuals_mut();
                                visuals.widgets.hovered.weak_bg_fill =
                                    shell::rgba(shell::token::BUTTON_HOVER);
                                visuals.widgets.hovered.bg_fill =
                                    shell::rgba(shell::token::BUTTON_HOVER);
                            }
                            ui.put(r, window_control_button(glyph))
                        })
                        .inner
                        .on_hover_text(tip);
                    if btn_resp.clicked() {
                        match i {
                            0 => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                            1 => ui
                                .ctx()
                                .send_viewport_cmd(egui::ViewportCommand::Minimized(true)),
                            _ => {
                                let v = ui.input(|i| i.viewport().maximized.unwrap_or(false));
                                ui.ctx()
                                    .send_viewport_cmd(egui::ViewportCommand::Maximized(!v));
                            }
                        }
                    }
                }
                let mode_width = shell::MODE_CONTROL_MIN_WIDTH * scale.max(1.0);
                let eva_reserve = if self.organism.eva.enabled() {
                    shell::EVA_CONTROL_RESERVE
                } else {
                    0.0
                };
                let settings_left = bounds.right() - 8.0 - 32.0 - 6.0 - 32.0 - eva_reserve;
                let row_left = settings_left - 8.0 - 4.0 * mode_width - 3.0 * 4.0;
                let mode_left = if row_left >= 104.0 {
                    row_left
                } else {
                    settings_left - 8.0 - 32.0
                };
                let identity_right = mode_left - 12.0;
                let brand = egui::Rect::from_min_size(
                    egui::pos2(104.0, (layout.titlebar.height - 20.0) * 0.5),
                    egui::vec2(20.0, 20.0),
                );
                if bounds.width() > 470.0 && brand.right() <= identity_right {
                    product_identity(ui, brand, "ember");
                }
                let search_left = if bounds.width() > 700.0 {
                    paint_topbar_title(ui, layout.titlebar.height, scale, identity_right)
                        .map_or(132.0, |rect| rect.right() + 20.0)
                } else {
                    132.0
                };
                let button_h = shell::chrome_control_height(self.config.effective_ui_font_size());
                let control_top = (layout.titlebar.height - button_h) * 0.5;
                let toggle_w = 32.0;
                let toggle = egui::Rect::from_min_size(
                    egui::pos2(bounds.right() - 8.0 - toggle_w, control_top),
                    egui::vec2(toggle_w, button_h),
                );
                self.render_reference_inspector_toggle(ui, toggle);
                if self.organism.eva.enabled() {
                    let dock = toggle.translate(egui::vec2(-toggle_w - 6.0, 0.0));
                    let notice = self.organism.eva.notice_headline();
                    let hover = match &notice {
                        Some(headline) => format!("Eva notice: {headline} · Alt+Shift+E"),
                        None => "Eva companion · Alt+Shift+E".to_owned(),
                    };
                    let response = ui
                        .put(
                            dock,
                            egui::Button::new("")
                                .fill(shell::rgba(shell::token::BUTTON))
                                .stroke(Stroke::new(1.0, shell::rgba(shell::token::BORDER)))
                                .corner_radius(shell::CONTROL_RADIUS),
                        )
                        .on_hover_text(hover);
                    if response.clicked() {
                        self.organism.eva.toggle_card();
                    }
                    if self.organism.eva.card_owns_input() {
                        ui.painter().rect_filled(
                            dock.shrink(1.0),
                            shell::CONTROL_RADIUS,
                            ui.visuals().selection.bg_fill,
                        );
                    }
                    ui.painter().with_clip_rect(dock).text(
                        dock.center(),
                        egui::Align2::CENTER_CENTER,
                        if notice.is_some() { "Eva •" } else { "Eva" },
                        FontId::proportional(10.0 * scale),
                        shell::rgba(shell::token::TEXT),
                    );
                    self.organism
                        .eva
                        .trace_topbar(response.clicked(), ui.clip_rect().contains_rect(dock));
                }
                let settings = toggle.translate(egui::vec2(-toggle_w - 6.0 - eva_reserve, 0.0));
                let response = ui.put(
                    settings,
                    egui::Button::new("")
                        .fill(shell::rgba(shell::token::BUTTON))
                        .stroke(Stroke::new(1.0, shell::rgba(shell::token::BORDER)))
                        .corner_radius(shell::CONTROL_RADIUS),
                );
                icon(
                    ui,
                    egui::Rect::from_center_size(settings.center(), egui::Vec2::splat(14.0)),
                    Icon::Settings,
                    shell::rgba(shell::token::TEXT),
                );
                if response.on_hover_text("Settings").clicked() {
                    self.config_panel.open(&self.config);
                }
                let mode_padding = ui.spacing().button_padding;
                if bounds.width() <= 1000.0 {
                    ui.spacing_mut().button_padding.x = 6.0;
                }
                let mut requested_mode = None;
                let active = self.config.effective_terminal_mode();
                if row_left >= 104.0 {
                    for (i, mode) in config::TerminalMode::PRESENTATIONS.into_iter().enumerate() {
                        let label = mode.label();
                        let tip = match mode {
                            config::TerminalMode::Shell => {
                                "Shell — classic raw terminal stream without block overlays"
                            }
                            config::TerminalMode::Block | config::TerminalMode::Normal => {
                                "Block — boxed command cards with a docked prompt composer"
                            }
                            config::TerminalMode::Unified => {
                                "Unified — continuous full-bleed terminal with subtle semantic command rails, outcome pills, and block navigation"
                            }
                            config::TerminalMode::Chat => {
                                "Chat — conversation transcript with a docked live shell"
                            }
                        };
                        let r = egui::Rect::from_min_size(
                            egui::pos2(row_left + i as f32 * (mode_width + 4.0), control_top),
                            egui::vec2(mode_width, button_h),
                        );
                        let selected = mode == active;
                        let mut button = egui::Button::new(
                            RichText::new(label)
                                .size(12.0 * scale)
                                .color(shell::rgba(shell::token::TEXT)),
                        )
                        .truncate()
                        .stroke(Stroke::new(
                            1.0,
                            if selected {
                                shell::rgba(shell::token::ACCENT_TOP)
                            } else {
                                shell::rgba(shell::token::BORDER)
                            },
                        ))
                        .corner_radius(shell::CONTROL_RADIUS);
                        if selected {
                            button = button.fill(shell::rgba(shell::MODE_SELECTED));
                        }
                        let response = ui.put(r, button).on_hover_text(tip);
                        if response.clicked() && !selected {
                            requested_mode = Some(mode);
                        }
                    }
                } else {
                    let bounds = egui::Rect::from_min_size(
                        egui::pos2(settings.left() - 8.0 - 32.0, control_top),
                        egui::vec2(32.0, button_h),
                    );
                    let mode = ui
                        .put(
                            bounds,
                            egui::Button::new("")
                                .fill(shell::rgba(shell::token::ACCENT_TOP))
                                .corner_radius(shell::CONTROL_RADIUS),
                        )
                        .on_hover_text(format!("Terminal presentation · {}", active.label()));
                    mode.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::WidgetType::Button,
                            true,
                            "Terminal presentation",
                        )
                    });
                    icon(
                        ui,
                        egui::Rect::from_center_size(mode.rect.center(), egui::Vec2::splat(18.0)),
                        Icon::Terminal,
                        shell::rgba(shell::token::TEXT),
                    );
                    let popup = egui::Popup::menu(&mode)
                        .style(crate::theme::configure_popup_style)
                        .show(|ui| {
                            for value in config::TerminalMode::PRESENTATIONS {
                                let label = value.label();
                                let selected = value == active;
                                if ui.selectable_label(selected, label).clicked() && !selected {
                                    requested_mode = Some(value);
                                    ui.close();
                                }
                            }
                        })
                        .is_some();
                    crate::ui::remember_reference_chrome_scope(
                        ui.ctx(),
                        mode.id.with("mode-overflow"),
                        mode.rect,
                        popup,
                    );
                }
                if let Some(mode) = requested_mode {
                    self.tabs.set_active_presentation(mode);
                    self.schedule_session_save();
                    self.sync_tab_presentation();
                    self.clear_block_selection();
                    self.return_focus_to_terminal(ui.ctx());
                    ui.ctx().request_repaint();
                }
                ui.spacing_mut().button_padding = mode_padding;
                let search_right = mode_left - 12.0;
                let space = search_right - search_left;
                if space >= 280.0 * scale.max(1.0) {
                    let width = (bounds.width() - 560.0).clamp(280.0, 440.0).min(space);
                    let r = egui::Rect::from_min_size(
                        egui::pos2(
                            ((bounds.width() - width) * 0.5)
                                .min(search_right - width)
                                .max(search_left),
                            control_top,
                        ),
                        egui::vec2(width, button_h),
                    );
                    let shortcut = self
                        .keybindings
                        .pretty_bindings_for("command_palette:toggle")
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "Unbound".into());
                    if ui
                        .put(
                            r,
                            egui::Button::new("")
                                .fill(Color32::from_rgb(14, 22, 37))
                                .stroke(Stroke::new(1.0, shell::rgba(shell::token::BORDER)))
                                .corner_radius(shell::CONTROL_RADIUS),
                        )
                        .on_hover_text(format!(
                            "Search commands, files and tools\nOpen command launcher: {shortcut}"
                        ))
                        .clicked()
                    {
                        self.open_command_palette(ui.ctx());
                    }
                    icon(
                        ui,
                        egui::Rect::from_center_size(
                            r.left_center() + egui::vec2(16.0, 0.0),
                            egui::vec2(16.0, 16.0),
                        ),
                        Icon::Search,
                        shell::rgba(shell::token::TEXT),
                    );
                    let shortcut_galley = (scale <= 1.0).then(|| {
                        ui.painter().layout_no_wrap(
                            shortcut,
                            FontId::monospace(11.0 * scale),
                            shell::rgba(shell::token::TEXT),
                        )
                    });
                    let caption_right =
                        shortcut_galley.as_ref().map_or(r.right() - 8.0, |galley| {
                            r.right() - 12.0 - galley.size().x - 20.0
                        });
                    let caption = egui::Rect::from_min_max(
                        egui::pos2(r.left() + 32.0, r.top() + 4.0),
                        egui::pos2(caption_right.max(r.left() + 32.0), r.bottom() - 4.0),
                    );
                    ui.painter().with_clip_rect(caption).text(
                        r.left_center() + egui::vec2(32.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        if caption.width() < 234.0 * scale {
                            "Search"
                        } else {
                            "Search commands, files, sessions…"
                        },
                        FontId::proportional(12.0 * scale),
                        shell::rgba(shell::token::MUTED_TEXT),
                    );
                    if let Some(galley) = shortcut_galley {
                        let pill_w = galley.size().x + 10.0;
                        let pill_h = (galley.size().y + 4.0).min(r.height() - 6.0);
                        let pill_rect = egui::Rect::from_min_size(
                            egui::pos2(r.right() - 7.0 - pill_w, r.center().y - pill_h * 0.5),
                            egui::vec2(pill_w, pill_h),
                        );
                        let painter = ui.painter().with_clip_rect(r.shrink(2.0));
                        painter.rect_filled(
                            pill_rect,
                            4.0,
                            Color32::from_rgba_unmultiplied(255, 255, 255, 16),
                        );
                        painter.rect_stroke(
                            pill_rect,
                            4.0,
                            Stroke::new(1.0, shell::rgba(shell::token::BORDER)),
                            egui::StrokeKind::Inside,
                        );
                        let position = egui::pos2(
                            pill_rect.center().x - galley.size().x * 0.5,
                            pill_rect.center().y - galley.size().y * 0.5,
                        );
                        painter.galley(position, galley, shell::rgba(shell::token::TEXT));
                    }
                } else if space >= 32.0 {
                    let r = egui::Rect::from_min_size(
                        egui::pos2(search_right - 32.0, control_top),
                        egui::vec2(32.0, button_h),
                    );
                    let button = ui.put(
                        r,
                        egui::Button::new("").fill(shell::rgba(shell::token::BUTTON)),
                    );
                    icon(
                        ui,
                        egui::Rect::from_center_size(r.center(), egui::Vec2::splat(16.0)),
                        Icon::Search,
                        shell::rgba(shell::token::TEXT),
                    );
                    if button.on_hover_text("Command palette").clicked() {
                        self.open_command_palette(ui.ctx());
                    }
                }
            });
    }

    pub(crate) fn render_reference_optional_controls(&mut self, root: &mut egui::Ui) {
        let status = root.ctx().data_mut(|data| {
            data.get_temp::<bool>(egui::Id::new("reference:status"))
                .unwrap_or(false)
        });
        let shell_updates = root.ctx().data_mut(|data| {
            data.get_temp::<bool>(egui::Id::new("reference:shell-updates"))
                .unwrap_or(false)
        });
        if status {
            self.render_bottom_bar(root);
        }
        if shell_updates && self.render_jsh_notice(root) {
            self.install_or_update_jsh();
        }
    }

    pub(crate) fn render_reference_rail(&mut self, root: &mut egui::Ui) {
        let scale = self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE;
        let layout = self.reference_layout(root.ctx());
        egui::Panel::left("reference-rail")
            .exact_size(layout.rail.width + shell::token::OUTER_LEFT)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::NONE.inner_margin(egui::Margin {
                left: 10,
                right: 6,
                top: 6,
                bottom: 6,
            }))
            .show_bounded(root, |ui| {
                chrome_style(ui, scale);
                let nav_visible = self.reference_navigation_visible(ui.ctx());
                let entries = conversation::RAIL_NAVIGATION
                    .iter()
                    .copied()
                    .chain(cfg!(unix).then_some(("codex-ide", "打开或关闭本地 Codex 原生工作区")));
                for (key, hint) in entries {
                    let hint = if key == "workspace" {
                        if nav_visible {
                            "Hide left sidebar"
                        } else {
                            "Show left sidebar"
                        }
                    } else {
                        hint
                    };
                    let kind = if key == "codex-ide" {
                        Icon::Conversation
                    } else if key == "workspace" {
                        Icon::Grid
                    } else {
                        Icon::from_key(key)
                    };
                    let view = match key {
                        "folder" => sidebar::SidebarView::Files,
                        "agent" => sidebar::SidebarView::Tasks,
                        _ => sidebar::SidebarView::Sessions,
                    };
                    let selected = match key {
                        "workspace" => {
                            nav_visible && self.sidebar.view == sidebar::SidebarView::Sessions
                        }
                        "folder" => {
                            self.sidebar.visible && self.sidebar.view == sidebar::SidebarView::Files
                        }
                        "agent" => {
                            self.sidebar.visible && self.sidebar.view == sidebar::SidebarView::Tasks
                        }
                        "search" => self.command_palette.is_open,
                        #[cfg(unix)]
                        "codex-ide" => self.codex_ide_panel.open,
                        _ => false,
                    };
                    let size = shell::SELECTED_RAIL_SIZE;
                    let response = ui.add_sized(
                        [size, size],
                        egui::Button::new("")
                            .fill(if selected {
                                shell::rgba(shell::token::SELECTED_NAV)
                            } else {
                                Color32::TRANSPARENT
                            })
                            .stroke(if selected {
                                Stroke::new(1.0, shell::rgba(shell::token::BORDER))
                            } else {
                                Stroke::NONE
                            })
                            .corner_radius(shell::CONTROL_RADIUS),
                    );
                    if selected {
                        let bar = egui::Rect::from_min_max(
                            egui::pos2(response.rect.left() + 1.0, response.rect.top() + 5.0),
                            egui::pos2(response.rect.left() + 3.5, response.rect.bottom() - 5.0),
                        );
                        ui.painter().rect_filled(bar, 2.0, rgb(color::ACCENT));
                    }
                    icon(
                        ui,
                        egui::Rect::from_center_size(
                            response.rect.center(),
                            egui::Vec2::splat(14.0),
                        ),
                        kind,
                        if selected {
                            shell::rgba(shell::token::TEXT)
                        } else {
                            shell::rgba(shell::token::MUTED_TEXT)
                        },
                    );
                    if response.on_hover_text(hint).clicked() {
                        if key == "workspace" {
                            self.dispatch_command(
                                ui.ctx(),
                                crate::keybindings::Command::SidebarToggle,
                            );
                        } else if key == "codex-ide" {
                            #[cfg(unix)]
                            self.toggle_reference_codex_ide(ui.ctx());
                        } else if key == "search" {
                            self.open_command_palette(ui.ctx());
                        } else {
                            self.reference_request_sidebar_view(view, ui.ctx());
                        }
                    }
                    ui.add_space(4.0);
                }
            });
    }

    #[cfg(unix)]
    fn toggle_reference_codex_ide(&mut self, ctx: &egui::Context) {
        if self.codex_ide_panel.open {
            self.codex_ide_panel.close_panel();
        } else {
            self.show_reference_codex_ide(ctx);
        }
    }

    #[cfg(unix)]
    pub(crate) fn show_reference_codex_ide(&mut self, ctx: &egui::Context) {
        if !self.codex_ide_panel.open {
            let root = if self.reference_private_title() {
                // None would keep the previously selected project in the field.
                Some(String::new())
            } else {
                let session = self.session_manager.get_active_session_mut();
                verified_session_directory(session).map(|path| path.display().to_string())
            };
            self.codex_ide_panel.open(root);
        }
        self.reference_navigation_entered_canvas(ctx);
    }

    pub(crate) fn set_agent_workspace_enabled(&mut self, ctx: &egui::Context, enabled: bool) {
        self.agent_sessions.workspace_scroll.toggled(enabled);
        self.config.agent_workspace_enabled = enabled;
        self.config_panel.sync_from_config(&self.config);
        self.schedule_config_save();
        self.return_focus_to_terminal(ctx);
        ctx.request_repaint();
    }

    pub(crate) fn render_reference_navigation(&mut self, ui: &mut egui::Ui) -> bool {
        chrome_style(
            ui,
            self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE,
        );
        let scale = self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE;
        for font in ui.style_mut().text_styles.values_mut() {
            font.size = 12.0 * scale;
        }
        let enabled = self.config.agent_workspace_enabled;
        let mut menu_ids = Vec::new();
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(
                    enabled,
                    if enabled {
                        "▾ Agent Workspace"
                    } else {
                        "▸ Agent Workspace"
                    },
                )
                .on_hover_text(
                    "Collapse the conversation list; background work and drafts continue",
                )
                .clicked()
            {
                self.set_agent_workspace_enabled(ui.ctx(), !enabled);
            }
            let new_menu = ui.menu_button("New", |ui| {
                if ui
                    .button(jterm_core::agent_workspace::WorkspaceAction::NewTerminal.label())
                    .clicked()
                {
                    #[cfg(unix)]
                    if !self.codex_ide_panel.close_panel() {
                        ui.close();
                        return;
                    }
                    self.ai_chat_panel.close();
                    self.agent_sessions.workspace_task = None;
                    if self.new_tab().is_some() {
                        self.reference_navigation_entered_canvas(ui.ctx());
                    }
                    ui.close();
                }
                if enabled
                    && ui
                        .button(jterm_core::agent_workspace::WorkspaceAction::NewApiChat.label())
                        .clicked()
                {
                    #[cfg(unix)]
                    if !self.codex_ide_panel.close_panel() {
                        ui.close();
                        return;
                    }
                    self.agent_sessions.workspace_task = None;
                    self.ai_chat_panel.open_workspace_chat(None, &self.config);
                    self.reference_navigation_entered_canvas(ui.ctx());
                    ui.close();
                }
                if ui
                    .add_enabled(
                        self.config.experimental_task_sidebar,
                        egui::Button::new(
                            jterm_core::agent_workspace::WorkspaceAction::NewTask.label(),
                        ),
                    )
                    .clicked()
                {
                    self.open_task_composer();
                    ui.close();
                }
            });
            menu_ids.push(egui::Popup::default_response_id(&new_menu.response));
            let more_menu = ui.menu_button("More", |ui| {
                if ui.button("Overview and queue").clicked() {
                    self.reference_request_inspector_tab(ReferenceInspectorTab::Run, ui.ctx());
                    ui.close();
                }
                if ui.button("Task dashboard").clicked() {
                    self.open_tasks_view();
                    ui.close();
                }
                if ui.button("Project files").clicked() {
                    self.reference_request_sidebar_view(sidebar::SidebarView::Files, ui.ctx());
                    ui.close();
                }
                if ui.button("Session details").clicked() {
                    self.open_agent_sessions();
                    ui.close();
                }
                if ui.button("Remote Workspace").clicked() {
                    self.agent_sessions.remote.open = true;
                    ui.close();
                }
            });
            menu_ids.push(egui::Popup::default_response_id(&more_menu.response));
        });
        self.agent_sessions.workspace_menu_ids = menu_ids;
        false
    }

    pub(crate) fn render_reference_fixture_recent(&mut self, ui: &mut egui::Ui) {
        let scale = self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE;
        let max_height = (ui.ctx().viewport_rect().bottom()
            - shell::NAVIGATION_STATUS_HEIGHT
            - 136.0
            - ui.cursor().top()
            - 8.0)
            .max(shell::RECENT_ROW_HEIGHT);
        egui::ScrollArea::vertical()
            .id_salt("reference-recent-fixture")
            .max_height(max_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for entry in conversation::fixture_recent_entries() {
                    let row_width = ui.available_width();
                    let time = ui.painter().layout_no_wrap(
                        entry.time.clone(),
                        FontId::proportional(9.0 * scale),
                        rgb(color::CHROME_MUTED),
                    );
                    let title_width =
                        (row_width - 28.0 - 7.0 - time.size().x - shell::METADATA_GAP).max(1.0);
                    let mut title_job = egui::text::LayoutJob::simple(
                        entry.title.clone(),
                        FontId::proportional(10.0 * scale),
                        rgb(color::CHROME_TEXT),
                        title_width,
                    );
                    title_job.wrap.max_rows = 1;
                    title_job.wrap.break_anywhere = true;
                    let title = ui.painter().layout_job(title_job);
                    let mut detail_job = egui::text::LayoutJob::simple(
                        entry.detail.clone(),
                        FontId::proportional(9.0 * scale),
                        rgb(color::CHROME_MUTED),
                        (row_width - 35.0).max(1.0),
                    );
                    detail_job.wrap.max_rows = 1;
                    detail_job.wrap.break_anywhere = true;
                    let detail = ui.painter().layout_job(detail_job);
                    let gap = 2.0 * scale;
                    let group_height = title.size().y + gap + detail.size().y;
                    let height = if scale <= 1.0 {
                        shell::RECENT_ROW_HEIGHT
                    } else {
                        shell::RECENT_ROW_HEIGHT.max(group_height + 6.0)
                    };
                    let (rect, response) =
                        ui.allocate_exact_size(egui::vec2(row_width, height), egui::Sense::hover());
                    if entry.selected {
                        ui.painter()
                            .rect_filled(rect, 6, rgb(color::NAVIGATION_SELECTED));
                    }
                    icon(
                        ui,
                        egui::Rect::from_center_size(
                            egui::pos2(rect.left() + 13.0, rect.center().y),
                            egui::vec2(14.0, 14.0),
                        ),
                        Icon::from_key(entry.icon_key),
                        rgb(color::CHROME_MUTED),
                    );
                    let left = rect.left() + 28.0;
                    let title_top = rect.center().y - group_height * 0.5;
                    let detail_top = title_top + title.size().y + gap;
                    let time_top = title_top + (title.size().y - time.size().y) * 0.5;
                    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
                    painter.galley(egui::pos2(left, title_top), title, rgb(color::CHROME_TEXT));
                    painter.galley(
                        egui::pos2(left, detail_top),
                        detail,
                        rgb(color::CHROME_MUTED),
                    );
                    painter.galley(
                        egui::pos2(rect.right() - 7.0 - time.size().x, time_top),
                        time,
                        rgb(color::CHROME_MUTED),
                    );
                    response.on_hover_text(format!("{}\n{}", entry.title, entry.detail));
                }
            });
    }

    pub(crate) fn render_reference_spaces(&mut self, ui: &mut egui::Ui) {
        // The sample destinations have no live navigation action.
        if !conversation::fixture_enabled() || !self.config.agent_workspace_enabled {
            return;
        }
        let scale = self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE;
        let row_height = shell::SPACES_ROW_HEIGHT.max(24.0 * scale + 4.0);
        let height = 16.0 * scale + shell::METADATA_GAP + 4.0 * row_height;
        // Fill the spare navigation space before Spaces, keeping recent tabs
        // near the top and product destinations above the session footer.
        ui.add_space((ui.clip_rect().bottom() - height - ui.cursor().top()).max(16.0));
        ui.label(
            RichText::new("SPACES")
                .size(8.0 * scale)
                .color(rgb(color::CHROME_MUTED)),
        );
        ui.spacing_mut().item_spacing.y = 0.0;
        for (name, detail) in conversation::SPACES {
            let (row, response) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), row_height),
                egui::Sense::hover(),
            );
            let badge = egui::Rect::from_center_size(
                egui::pos2(row.left() + 11.0, row.center().y),
                egui::Vec2::splat(jterm_core::reference_identity::SPACE_ICON_SIZE),
            );
            product_identity(ui, badge, name);
            let painter = ui.painter().with_clip_rect(row.intersect(ui.clip_rect()));
            painter.text(
                egui::pos2(row.left() + 30.0, row.center().y - 6.0 * scale),
                egui::Align2::LEFT_CENTER,
                name,
                FontId::proportional(10.0 * scale),
                rgb(color::CHROME_TEXT),
            );
            painter.text(
                egui::pos2(row.left() + 30.0, row.center().y + 6.0 * scale),
                egui::Align2::LEFT_CENTER,
                detail,
                FontId::proportional(8.0 * scale),
                rgb(color::CHROME_MUTED),
            );
            response.on_hover_text(format!(
                "{name} · {detail}\nOpening sibling applications is unavailable"
            ));
        }
    }

    pub(crate) fn render_reference_status(&mut self, ui: &mut egui::Ui, rect: egui::Rect) {
        let scale = self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE;
        ui.painter().hline(
            rect.x_range(),
            rect.top(),
            Stroke::new(1.0, shell::rgba(shell::token::BORDER)),
        );
        let settings = egui::Rect::from_center_size(
            rect.right_center() - egui::vec2(14.0, 0.0),
            egui::vec2(28.0, 28.0),
        );
        if self.config.effective_ui_font_size() <= 24.0 {
            ui.painter().circle_filled(
                rect.left_center() + egui::vec2(8.0, 0.0),
                4.0,
                shell::rgba(shell::token::MUTED_TEXT),
            );
            let text = egui::Rect::from_min_max(
                rect.min + egui::vec2(26.0, 0.0),
                egui::pos2(
                    (settings.left() - 6.0).max(rect.left() + 26.0),
                    rect.bottom(),
                ),
            );
            ui.painter()
                .with_clip_rect(text.intersect(ui.clip_rect()))
                .text(
                    text.left_center(),
                    egui::Align2::LEFT_CENTER,
                    "Local session",
                    FontId::proportional(9.0 * scale),
                    shell::rgba(shell::token::MUTED_TEXT),
                );
        }
        let settings = settings.intersect(rect);
        let response = ui.interact(
            settings,
            egui::Id::new("reference-navigation-status-settings"),
            egui::Sense::click(),
        );
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Settings"));
        if response.hovered() || response.has_focus() {
            ui.painter().rect_filled(
                settings,
                shell::CONTROL_RADIUS,
                shell::rgba(shell::token::BUTTON_HOVER),
            );
        }
        if response.has_focus() {
            ui.painter().rect_stroke(
                settings,
                shell::CONTROL_RADIUS,
                Stroke::new(1.0, rgb(color::ACCENT)),
                egui::StrokeKind::Inside,
            );
        }
        icon(
            ui,
            egui::Rect::from_center_size(settings.center(), egui::Vec2::splat(14.0)),
            Icon::Settings,
            shell::rgba(shell::token::TEXT),
        );
        if response.on_hover_text("Settings").clicked() {
            self.config_panel.open(&self.config);
        }
    }

    pub(crate) fn render_reference_files_navigation(&mut self, root: &mut egui::Ui) {
        if self.sidebar.view != sidebar::SidebarView::Files
            || !self.reference_navigation_visible(root.ctx())
        {
            return;
        }
        let drawer = self.reference_navigation_drawer_rect(root.ctx());
        let width = self
            .reference_layout(root.ctx())
            .navigation
            .map_or_else(|| drawer.map_or(0.0, |r| r.width()), |r| r.width);
        let frame = egui::Frame::NONE.inner_margin(egui::Margin {
            left: 10,
            right: 10,
            top: 10,
            bottom: shell::token::NAVIGATION_BOTTOM_GAP as i8,
        });
        let mut render = |ui: &mut egui::Ui| {
            let bounds = ui.available_rect_before_wrap();
            let status = egui::Rect::from_min_max(
                egui::pos2(
                    bounds.left(),
                    (bounds.bottom() - shell::NAVIGATION_STATUS_HEIGHT).max(bounds.top()),
                ),
                bounds.max,
            );
            let body =
                egui::Rect::from_min_max(bounds.min, egui::pos2(bounds.right(), status.top()));
            crate::navigation_drawer::body(ui, body, |ui| {
                let was_expanded = self.config.agent_workspace_enabled;
                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt("reference-navigation-scroll")
                    .min_scrolled_height(0.0)
                    .max_height(body.height())
                    .auto_shrink([false, false]);
                if let Some(offset) = self
                    .agent_sessions
                    .workspace_scroll
                    .restore_offset(was_expanded)
                {
                    scroll = scroll.vertical_scroll_offset(offset);
                }
                let output = scroll.show(ui, |ui| {
                    self.render_reference_navigation(ui);
                    self.render_workspace_sessions(ui);
                    self.render_reference_spaces(ui);
                });
                self.agent_sessions.workspace_scroll.record(
                    was_expanded,
                    self.config.agent_workspace_enabled,
                    output.state.offset.y,
                );
            });
            self.render_reference_status(ui, status);
        };
        if let Some(rect) = drawer {
            show_inspector_drawer(
                root,
                rect,
                "reference-navigation-drawer",
                frame,
                &mut render,
            );
        } else {
            egui::Panel::left("reference-files-navigation")
                .exact_size(width)
                .resizable(false)
                .show_separator_line(false)
                .frame(frame)
                .show_bounded(root, &mut render);
        }
    }

    pub(crate) fn render_reference_inspector(&mut self, root: &mut egui::Ui) {
        self.render_workspace_remote(root.ctx());
        let show_preview = self.active_file_preview_is_open();
        if !self.reference_inspector_visible(root.ctx())
            || (self.sidebar.view == sidebar::SidebarView::Files && !show_preview)
        {
            return;
        }
        let frame = egui::Frame::NONE.inner_margin(egui::Margin {
            left: 2 + shell::token::INSPECTOR_GAP as i8,
            right: 10 + shell::token::OUTER_RIGHT as i8,
            top: 10,
            bottom: shell::token::MAIN_BOTTOM_GAP as i8,
        });
        if let Some(rect) = self.reference_inspector_drawer_rect(root.ctx()) {
            let response =
                show_inspector_drawer(root, rect, "reference-inspector-drawer", frame, |ui| {
                    self.render_reference_inspector_page(ui, show_preview);
                });
            self.font_zoom.register(
                response.response.rect,
                response.response.layer_id,
                crate::font_zoom::FontGroup::Ui,
            );
            self.font_zoom
                .identify_inspector_drawer(response.response.layer_id);
        } else {
            egui::Panel::right("reference-inspector")
                .exact_size(
                    self.reference_layout(root.ctx())
                        .inspector
                        .map_or(shell::INSPECTOR_WIDTH, |rect| rect.width)
                        + shell::token::INSPECTOR_GAP
                        + shell::token::OUTER_RIGHT,
                )
                .resizable(false)
                .show_separator_line(false)
                .frame(frame)
                .show_bounded(root, |ui| {
                    self.render_reference_inspector_page(ui, show_preview)
                });
        }
    }

    fn render_reference_inspector_page(&mut self, ui: &mut egui::Ui, show_preview: bool) {
        if show_preview {
            chrome_style(
                ui,
                self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE,
            );
            if self.local_preview_panel.show(ui) {
                self.return_focus_to_terminal(ui.ctx());
                ui.ctx().request_repaint();
            }
        } else {
            self.render_reference_inspector_contents(ui);
        }
    }

    fn render_reference_inspector_contents(&mut self, ui: &mut egui::Ui) {
        // Explicit global Ui identity preserves the same tab widgets and
        // per-tab scroll state when a dock becomes a compact drawer.
        ui.scope_builder(
            egui::UiBuilder::new().id(egui::Id::new("reference-inspector-body")),
            |ui| {
                chrome_style(
                    ui,
                    self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE,
                );
                let tab = self.reference_selected_inspector_tab();
                let tabs = if self.workspace_inspector_active()
                    || matches!(
                        tab,
                        ReferenceInspectorTab::Changes | ReferenceInspectorTab::Run
                    ) {
                    [
                        (ReferenceInspectorTab::Changes, "Changes"),
                        (ReferenceInspectorTab::Context, "Context"),
                        (ReferenceInspectorTab::Run, "Run"),
                    ]
                } else {
                    [
                        (ReferenceInspectorTab::Agent, "Agent"),
                        (ReferenceInspectorTab::Context, "Context"),
                        (ReferenceInspectorTab::Files, "Files"),
                    ]
                };
                ui.horizontal_wrapped(|ui| {
                    ui.visuals_mut().selection.bg_fill = shell::rgba(shell::token::SELECTED_NAV);
                    ui.visuals_mut().selection.stroke =
                        Stroke::new(1.0, shell::rgba(shell::token::BORDER));
                    for (candidate, label) in tabs {
                        let response = ui.add_sized(
                            [shell::INSPECTOR_TAB_WIDTH, 26.0],
                            egui::Button::selectable(tab == candidate, label)
                                .corner_radius(shell::CONTROL_RADIUS),
                        );
                        remember_inspector_control(ui, &response);
                        if response.clicked() {
                            self.reference_request_inspector_tab(candidate, ui.ctx());
                        }
                    }
                });
                ui.add_space(10.0);
                let evidence = self.agent_sessions.tools.selected_hit.as_ref().map(|hit| {
                    (
                        hit.row.id.0.clone(),
                        hit.anchor.event_id.clone(),
                        hit.anchor.revision.clone(),
                    )
                });
                let conversation = self.workspace_selected_row().map(|row| row.id);
                egui::ScrollArea::vertical()
                    .id_salt(("reference-inspector-scroll", tab, conversation, evidence))
                    .show(ui, |ui| {
                        if self.workspace_inspector_active()
                            || matches!(
                                tab,
                                ReferenceInspectorTab::Changes | ReferenceInspectorTab::Run
                            )
                        {
                            self.render_workspace_inspector(ui, tab);
                        } else if tab == ReferenceInspectorTab::Context {
                            self.render_reference_context(ui);
                        } else {
                            self.render_reference_agent(ui);
                        }
                    });
            },
        );
    }

    fn render_reference_context(&mut self, ui: &mut egui::Ui) {
        let scale = self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE;
        ui.heading("Session context");
        ui.label(
            RichText::new("Live facts from the focused terminal")
                .small()
                .weak(),
        );
        let private = self.reference_private_title();
        let redact = self.config.ai_redact_secrets;
        let session = &self.session_manager.sessions()[self.session_manager.active_index()];
        let id = session.metadata.session_id.clone();
        let pid = session.get_shell_pid();
        let shell = session
            .shell
            .shell_program()
            .unwrap_or("Not reported")
            .to_owned();
        let owns_foreground = local_shell_owns_foreground(session);
        let (reported_cwd, cols, rows, latest, retained) = {
            let terminal = session.terminal.lock();
            let latest = terminal
                .command_records()
                .iter()
                .rev()
                .find(|record| record.start_mark_seen || record.complete);
            (
                terminal.current_working_dir.clone(),
                terminal.vt.screen.grid.row_len(),
                terminal.vt.screen.grid.rows(),
                latest.map(|record| {
                    (
                        inspector_context_text(
                            record
                                .command
                                .as_deref()
                                .unwrap_or("Command text not reported"),
                            private,
                            redact,
                            4096,
                        ),
                        command_outcome(record),
                        record.command_exact,
                    )
                }),
                latest.and_then(|record| terminal.command_output_preview(record, 8192)),
            )
        };
        let local_process_cwd = (session.purpose == crate::session::SessionPurpose::Interactive
            && session.shell.shell_program().is_some())
        .then(|| jterm_core::process::process_cwd(pid))
        .flatten();
        let (cwd, cwd_source) = if reported_cwd.is_some() {
            (reported_cwd, "Shell report")
        } else if local_process_cwd.is_some() {
            (local_process_cwd.clone(), "Local process")
        } else {
            // An SSH client's local cwd does not describe its remote shell.
            (None, "Not reported")
        };
        let browse_directory = (!private && owns_foreground)
            .then(|| verified_local_directory(cwd.as_deref(), local_process_cwd.as_deref()))
            .flatten();
        let displayed_cwd = inspector_context_text(
            cwd.as_deref().unwrap_or("Not reported by shell or process"),
            private,
            redact,
            4096,
        );
        let mode = self.config.effective_terminal_mode().label();
        let fields = [
            ("PRESENTATION", mode.to_owned()),
            ("DIRECTORY", displayed_cwd.clone()),
            ("DIRECTORY SOURCE", cwd_source.into()),
            (
                "SHELL",
                inspector_context_text(&shell, private, redact, 512),
            ),
            ("SESSION", id.clone()),
            ("PROCESS PID", pid.to_string()),
            ("GRID", format!("{cols} columns × {rows} rows")),
            (
                "INPUT OWNER",
                if owns_foreground {
                    "Local shell"
                } else {
                    "Foreground program"
                }
                .into(),
            ),
        ];
        ui.add_space(12.0);
        for (label, value) in &fields {
            ui.label(
                RichText::new(*label)
                    .size(10.0 * scale)
                    .color(rgb(color::CHROME_MUTED)),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(value)
                        .size(11.5 * scale)
                        .color(rgb(color::CHROME_TEXT)),
                )
                .wrap(),
            )
            .on_hover_text(value);
            ui.add_space(10.0);
        }
        ui.horizontal_wrapped(|ui| {
            if inspector_copy_button(ui, !private && cwd.is_some(), "context-dir", "Copy directory")
                .clicked()
            {
                ui.ctx().copy_text(displayed_cwd.clone());
            }
            if inspector_button(ui, browse_directory.is_some(), "Browse directory")
                .on_disabled_hover_text("Available when this directory matches the local shell process at its prompt. Use Files to choose another local or remote location.")
                .clicked()
            {
                if let Some(directory) = browse_directory {
                    self.reference_inspector.pending = Some(ReferenceInspectorRequest::RevealSessionDirectory {
                        session_id: id.clone(), directory,
                    });
                    self.return_focus_to_terminal(ui.ctx());
                    ui.ctx().request_repaint();
                }
            }
            if inspector_copy_button(ui, true, "context-details", "Copy session details").clicked()
            {
                ui.ctx().copy_text(
                    fields
                        .iter()
                        .map(|(key, value)| format!("{key}: {value}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
        });
        ui.separator();
        ui.strong("Latest command");
        if let Some((command, outcome, exact)) = latest {
            let (badge_bg, badge_border, badge_fg) = if outcome.starts_with("Exit 0") {
                (
                    Color32::from_rgba_unmultiplied(46, 160, 96, 36),
                    Color32::from_rgba_unmultiplied(88, 210, 134, 96),
                    Color32::from_rgb(132, 232, 168),
                )
            } else if outcome.starts_with("Exit ") {
                (
                    Color32::from_rgba_unmultiplied(220, 82, 82, 42),
                    Color32::from_rgba_unmultiplied(245, 118, 118, 108),
                    Color32::from_rgb(252, 148, 148),
                )
            } else if outcome.starts_with("Running") {
                (
                    Color32::from_rgba_unmultiplied(92, 126, 240, 42),
                    Color32::from_rgba_unmultiplied(120, 152, 255, 110),
                    Color32::from_rgb(176, 198, 255),
                )
            } else {
                (
                    Color32::from_rgba_unmultiplied(255, 255, 255, 14),
                    shell::rgba(shell::token::BORDER),
                    rgb(color::CHROME_MUTED),
                )
            };
            ui.add_space(4.0);
            egui::Frame::NONE
                .fill(Color32::from_rgb(10, 15, 26))
                .stroke(Stroke::new(1.0, shell::rgba(shell::token::BORDER)))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            RichText::new(&command)
                                .monospace()
                                .color(Color32::from_rgb(224, 234, 255)),
                        )
                        .wrap(),
                    );
                });
            ui.add_space(4.0);
            egui::Frame::NONE
                .fill(badge_bg)
                .stroke(Stroke::new(1.0, badge_border))
                .corner_radius(egui::CornerRadius::same(9))
                .inner_margin(egui::Margin::symmetric(7, 2))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(&outcome)
                            .size((9.0 * scale).max(9.0))
                            .color(badge_fg),
                    );
                });
            if !exact && !private {
                ui.label(
                    RichText::new("Command text reconstructed from the terminal")
                        .small()
                        .weak(),
                );
            }
            let output = retained
                .as_ref()
                .map(|output| inspector_context_text(&output.text, private, redact, 8192));
            if let Some(output) = output.as_deref().filter(|text| !text.trim().is_empty()) {
                ui.add_space(4.0);
                egui::Frame::NONE
                    .fill(Color32::from_rgb(10, 15, 26))
                    .stroke(Stroke::new(1.0, shell::rgba(shell::token::BORDER)))
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        egui::ScrollArea::vertical()
                            .id_salt(("reference-context-output", &id))
                            .max_height(180.0)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(output)
                                            .monospace()
                                            .color(Color32::from_rgb(206, 218, 240)),
                                    )
                                    .wrap(),
                                );
                            });
                    });
                if retained
                    .as_ref()
                    .is_some_and(|output| output.recent_rows_only)
                {
                    ui.label(RichText::new("Showing recent output").small().weak());
                } else if retained.as_ref().is_some_and(|output| output.truncated) {
                    ui.label(
                        RichText::new("Output preview is truncated to 8 KiB")
                            .small()
                            .weak(),
                    );
                }
            } else {
                ui.label(
                    RichText::new("No retained output for this command")
                        .small()
                        .weak(),
                );
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if inspector_copy_button(ui, !private, "context-command", "Copy command").clicked()
                {
                    ui.ctx().copy_text(command);
                }
                if inspector_copy_button(
                    ui,
                    !private && output.as_ref().is_some_and(|text| !text.is_empty()),
                    "context-output",
                    "Copy output preview",
                )
                .clicked()
                {
                    ui.ctx().copy_text(output.unwrap_or_default());
                }
            });
        } else {
            ui.label("No command lifecycle has been reported yet. Run a command in a shell with OSC 133 integration to see its exit status, duration and captured output.");
        }
        ui.separator();
        ui.strong("AI context settings");
        ui.label(format!(
            "AI features: {} · command-context sharing: {} · secret redaction: {}",
            if self.config.ai_enabled { "on" } else { "off" },
            if self.config.ai_share_command_context {
                "on"
            } else {
                "off"
            },
            if redact { "on" } else { "off" }
        ));
        if inspector_button(ui, true, "Configure AI and privacy…").clicked() {
            self.config_panel.open_ai(&self.config);
        }
    }

    fn render_reference_agent(&mut self, ui: &mut egui::Ui) {
        let fixture = conversation::fixture_enabled();
        let scale = self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE;
        if fixture {
            crate::reference_conversation_ui::draw_inspector(
                ui,
                &conversation::acceptance_fixture().inspector,
                true,
                scale,
            );
            return;
        }
        let enabled = self.config.experimental_task_sidebar;
        let private = self.reference_private_title();
        let redact = self.config.ai_redact_secrets;
        ui.horizontal_wrapped(|ui| {
            if inspector_button(ui, enabled, "New task")
                .on_disabled_hover_text("Enable the Tasks dashboard in Settings → AI")
                .clicked()
            {
                self.open_task_composer();
                self.reference_request_sidebar_view(sidebar::SidebarView::Tasks, ui.ctx());
            }
            if inspector_button(ui, enabled, "Task dashboard")
                .on_disabled_hover_text("Enable the Tasks dashboard in Settings → AI")
                .clicked()
            {
                self.reference_request_sidebar_view(sidebar::SidebarView::Tasks, ui.ctx());
            }
            if inspector_button(ui, true, "Conversation library").clicked() {
                self.open_agent_sessions();
            }
        });
        if !enabled {
            ui.label(
                RichText::new("Enable Agent Tasks in Settings to start a task.")
                    .small()
                    .weak(),
            );
            if inspector_button(ui, true, "Configure Agent features…").clicked() {
                self.config_panel.open_ai(&self.config);
            }
        }
        let tasks: Vec<_> = self
            .task_manager
            .tasks()
            .iter()
            .filter(|task| task.status != crate::agent::TaskStatus::Archived)
            .map(|task| {
                (
                    task.id,
                    inspector_context_text(&task.title, private, redact, 256),
                )
            })
            .collect();
        let selected = conversation::observed_inspector_task(
            self.task_manager.tasks(),
            self.task_sidebar.selected,
        )
        .map(|task| task.id);
        self.task_sidebar.selected = selected;
        if !tasks.is_empty() {
            let selected_title = selected
                .and_then(|id| tasks.iter().find(|(candidate, _)| *candidate == id))
                .map(|(_, title)| title.as_str())
                .unwrap_or("Choose task");
            let response = egui::ComboBox::from_id_salt("reference-agent-task-selector")
                .popup_style(crate::theme::configure_popup_style.into())
                .width(ui.available_width())
                .selected_text(selected_title)
                .show_ui(ui, |ui| {
                    for (id, title) in &tasks {
                        let response =
                            ui.selectable_value(&mut self.task_sidebar.selected, Some(*id), title);
                        remember_inspector_control(ui, &response);
                    }
                });
            remember_inspector_control(ui, &response.response);
        }
        let selected = self.task_sidebar.selected;
        if let Some(id) = selected {
            self.render_hosted_repair(ui, id);
        }
        if let Some(id) = selected {
            let task = self.task_manager.get(id);
            let terminal = task
                .and_then(|task| task.terminal_session_id.as_deref())
                .is_some_and(|session| self.session_manager.index_of(session).is_some());
            let validation = task
                .and_then(|task| task.validation.terminal_session_id.as_deref())
                .is_some_and(|session| self.session_manager.index_of(session).is_some());
            ui.push_id(("reference-agent-task-actions", id), |ui| {
                ui.horizontal_wrapped(|ui| {
                    if inspector_button(ui, terminal, "Agent terminal")
                        .on_disabled_hover_text("No live Agent terminal is attached to this task")
                        .clicked()
                    {
                        self.task_sidebar.pending_action =
                            Some(crate::app::tasks::TaskSidebarAction::FocusTerminal(id));
                    }
                    if inspector_button(ui, validation, "Validation output")
                        .on_disabled_hover_text("This task has no retained validation terminal")
                        .clicked()
                    {
                        self.task_sidebar.pending_action =
                            Some(crate::app::tasks::TaskSidebarAction::FocusValidation(id));
                    }
                    if inspector_button(ui, true, "Review diff").clicked() {
                        self.task_sidebar.pending_action =
                            Some(crate::app::tasks::TaskSidebarAction::ReviewDiff(id));
                    }
                });
            });
            ui.label(
                RichText::new(
                    "Start, approvals, replies and validation are available in the task dashboard.",
                )
                .small()
                .weak(),
            );
        } else {
            ui.add_space(8.0);
            ui.strong("No visible Agent tasks");
            ui.label(RichText::new("Start or select a task").small().weak());
            if inspector_button(ui, true, "Open terminal assistant").clicked() {
                let session_id = self.session_manager.sessions()
                    [self.session_manager.active_index()]
                .metadata
                .session_id
                .clone();
                self.agent_panel.open(&self.config, session_id);
            }
        }
        ui.add_space(12.0);
        let mut model =
            conversation::observed_task_inspector(self.task_manager.tasks(), selected, |id| {
                let task = self.task_manager.get(id);
                crate::agent::DashboardActivity {
                    has_agent_terminal: task
                        .and_then(|task| task.terminal_session_id.as_deref())
                        .is_some_and(|session| self.session_manager.index_of(session).is_some()),
                    has_validation_terminal: task
                        .and_then(|task| task.validation.terminal_session_id.as_deref())
                        .is_some_and(|session| self.session_manager.index_of(session).is_some()),
                    has_active_agent_stream: self.task_manager.has_active_agent_event_stream(id),
                    native_preparing: self.agent_runtime.has_preparing(id),
                }
            });
        if let Some(session) = selected
            .and_then(|id| self.task_manager.get(id))
            .and_then(|task| task.terminal_session_id.as_deref())
            .and_then(|id| self.session_manager.index_of(id))
            .and_then(|index| self.session_manager.sessions().get(index))
        {
            let terminal = session.terminal.lock();
            if let Some(output) = terminal
                .command_records()
                .iter()
                .rev()
                .find(|record| record.start_mark_seen || record.complete)
                .and_then(|record| terminal.command_output_preview(record, 8192))
                .filter(|output| !output.text.trim().is_empty())
            {
                model.output.push_str(if output.recent_rows_only {
                    "\n\nRecent agent terminal output\n"
                } else {
                    "\n\nAgent terminal preview\n"
                });
                model.output.push_str(&output.text);
                if output.truncated {
                    model.output.push_str("\n[Output preview truncated]");
                }
            }
        }
        model.title = inspector_context_text(&model.title, private, redact, 256);
        model.output = inspector_context_text(&model.output, private, redact, 8192);
        for (label, value) in &mut model.metadata {
            let sensitive = matches!(label.as_str(), "Workspace" | "Branch");
            *value = inspector_context_text(value, private && sensitive, redact, 4096);
        }
        if let Some(step) = &mut model.current_step {
            step.title = inspector_context_text(&step.title, false, redact, 512);
            step.detail = inspector_context_text(&step.detail, private, redact, 4096);
        }
        for step in &mut model.queue {
            step.title = inspector_context_text(&step.title, private, redact, 512);
            step.detail = inspector_context_text(&step.detail, false, redact, 4096);
        }
        crate::reference_conversation_ui::draw_inspector(ui, &model, false, scale);
    }

    pub(crate) fn render_reference_canvas_header(&mut self, ui: &mut egui::Ui) {
        if self.ai_chat_panel.is_open || self.agent_sessions.workspace_task.is_some() {
            let (title, subtitle) = if self.ai_chat_panel.is_open {
                (
                    self.ai_chat_panel.workspace_title().to_owned(),
                    "API conversation".to_owned(),
                )
            } else {
                self.agent_sessions
                    .workspace_task
                    .and_then(|id| self.task_manager.get(id))
                    .map(|task| {
                        (
                            task.title.clone(),
                            format!("{} · {}", task.provider.display_name(), task.status.label()),
                        )
                    })
                    .unwrap_or_else(|| ("Agent task".into(), String::new()))
            };
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(
                    ui.available_width(),
                    self.reference_layout(ui.ctx()).header.height,
                ),
                egui::Sense::hover(),
            );
            let content = rect.shrink2(egui::vec2(22.0, 7.0));
            let button_width = |label: &str| {
                ui.painter()
                    .layout_no_wrap(
                        label.to_owned(),
                        egui::TextStyle::Button.resolve(ui.style()),
                        ui.visuals().text_color(),
                    )
                    .size()
                    .x
                    + 2.0 * ui.spacing().button_padding.x
            };
            let actions_width = (button_width("Context")
                + if self.ai_chat_panel.is_open {
                    ui.spacing().item_spacing.x + button_width("New")
                } else {
                    0.0
                })
            .min(content.width());
            let actions = egui::Rect::from_min_max(
                egui::pos2(content.right() - actions_width, content.top()),
                content.max,
            );
            let heading = egui::Rect::from_min_max(
                content.min,
                egui::pos2((actions.left() - 8.0).max(content.left()), content.bottom()),
            );
            shell::bounded_ui_at(ui, heading, |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(crate::review_text::visible_bounded(&title, 160))
                            .strong(),
                    )
                    .truncate(),
                );
                ui.add(egui::Label::new(egui::RichText::new(subtitle).weak()).truncate());
            });
            shell::bounded_ui_at(ui, actions, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Context").clicked() {
                        self.reference_inspector.pending = Some(ReferenceInspectorRequest::Tab(
                            ReferenceInspectorTab::Context,
                        ));
                    }
                    if self.ai_chat_panel.is_open && ui.button("New").clicked() {
                        self.ai_chat_panel.open_workspace_chat(None, &self.config);
                    }
                });
            });
            ui.advance_cursor_after_rect(rect);
            return;
        }
        let scale = self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE;
        let title = if conversation::fixture_enabled() {
            conversation::acceptance_fixture().title
        } else {
            self.tab_title(self.tabs.active_index())
        };
        let full_title = if title.starts_with("Workspace / ") {
            title.clone()
        } else {
            format!("Workspace / {title}")
        };
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(
                ui.available_width(),
                self.reference_layout(ui.ctx()).header.height,
            ),
            egui::Sense::hover(),
        );

        ui.painter().line_segment(
            [rect.left_bottom(), rect.right_bottom()],
            Stroke::new(1.0, rgb(color::LIGHT_BORDER)),
        );
        let chat_context = self.chat_reading_context();
        let mut chat_action = None;
        shell::bounded_ui_at(ui, rect.shrink2(egui::vec2(14.0, 8.0)), |ui| {
            ui.visuals_mut().override_text_color = Some(rgb(color::CANVAS_TEXT));
            let origin = ui.max_rect().min;
            let title_width = (ui.available_width()
                - 3.0 * shell::HEADER_ACTION_SIZE
                - 2.0 * shell::HEADER_ACTION_GAP
                - 8.0)
                .max(0.0);
            let title_rect =
                egui::Rect::from_min_size(origin, egui::vec2(title_width, 18.0 * scale));
            let font = FontId::proportional(shell::type_size::PAGE_TITLE * scale);
            let editor = self.tab_editor_heading(self.tabs.active_index(), &title);
            let compact = editor.map(|h| {
                h.compact(|label| {
                    ui.painter()
                        .layout_no_wrap(label.to_owned(), font.clone(), rgb(color::CANVAS_TEXT))
                        .size()
                        .x
                        <= title_width
                })
            });
            let mut heading = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(title_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            let mut text = RichText::new(compact.as_deref().unwrap_or(&full_title))
                .font(font)
                .strong();
            if let Some(ink) = crate::app::tabs::editor_color(
                editor,
                ui.visuals(),
                rgb(color::ACCENT),
                rgb(color::CANVAS),
            ) {
                text = text.color(ink);
            }
            let response = heading
                .add(egui::Label::new(text).truncate().halign(egui::Align::Min))
                .on_hover_text(editor.map_or_else(
                    || full_title.clone(),
                    |h| format!("Workspace / {}", h.tooltip()),
                ));
            if let Some(heading) = editor {
                ui.ctx().accesskit_node_builder(response.id, |node| {
                    node.set_value(heading.tooltip());
                });
            }
            let subtitle = egui::Rect::from_min_size(
                origin + egui::vec2(0.0, 18.0 * scale),
                egui::vec2(title_width, 13.0 * scale),
            );
            let mut detail = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(subtitle)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            if let Some(context) = &chat_context {
                detail.set_clip_rect(subtitle.intersect(ui.clip_rect()));
                detail.spacing_mut().button_padding = egui::vec2(3.0, 0.0);
                detail.spacing_mut().interact_size.y = 13.0 * scale;
                let live = detail
                    .add(egui::Button::new(RichText::new("↓").size(11.0 * scale)).frame(false))
                    .on_hover_text("Go live");
                if live.clicked() {
                    chat_action = Some(true);
                }
                if detail
                    .add(
                        egui::Button::new(
                            RichText::new(format!("↑ {}", context.3)).size(11.0 * scale),
                        )
                        .frame(false)
                        .truncate(),
                    )
                    .on_hover_text(format!("Jump to command start\n{}", context.3))
                    .clicked()
                {
                    chat_action = Some(false);
                }
            } else {
                detail.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "{} session · Local",
                            self.config.effective_terminal_mode().label()
                        ))
                        .size(11.0 * scale)
                        .color(rgb(color::CHROME_MUTED)),
                    )
                    .truncate()
                    .halign(egui::Align::Min),
                );
            }
            ui.scope_builder(
                    egui::UiBuilder::new().max_rect(egui::Rect::from_min_max(
                        egui::pos2(
                            ui.max_rect().right()
                                - 3.0 * shell::HEADER_ACTION_SIZE
                                - 2.0 * shell::HEADER_ACTION_GAP,
                            origin.y,
                        ),
                        ui.max_rect().max,
                    )),
                    |ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = shell::HEADER_ACTION_GAP;
                            let group = ui.max_rect();
                            let more = header_action(ui, Icon::More, "Session tools");
                            let visible = egui::Popup::menu(&more)
                                .show(|ui| {
                                    let session=&self.session_manager.sessions()[self.session_manager.active_index()];
                                    let ticket=session.shell.view_ticket();let attached=session.shell.view_attached();
                                    if ui.button(if attached{"Detach terminal view"}else{"Reattach terminal view"}).clicked(){
                                        self.change_terminal_view(ui.ctx(),ticket,!attached);ui.close();
                                    }
                                    if ui.button("Open read-only observer").clicked() {
                                        // This header belongs to the currently selected pane.
                                        // Capture its generation now; no deferred active-pane lookup.
                                        self.open_read_only_observer(self.session_manager.active_index());
                                        ui.close();
                                    }
                                    if ui.button("Command launcher").clicked() {
                                        self.open_command_palette(ui.ctx());
                                        ui.close();
                                    }
                                    if ui
                                        .button(if self.block_bar_user_hidden {
                                            "Show block controls"
                                        } else {
                                            "Hide block controls"
                                        })
                                        .clicked()
                                    {
                                        self.block_bar_user_hidden = !self.block_bar_user_hidden;
                                        ui.close();
                                    }
                                    for (key, label) in [
                                        ("reference:status", "Session status bar"),
                                        ("reference:shell-updates", "Shell updates"),
                                    ] {
                                        let id = egui::Id::new(key);
                                        let mut value = ui.ctx().data_mut(|data| {
                                            data.get_temp::<bool>(id).unwrap_or(false)
                                        });
                                        if ui.checkbox(&mut value, label).changed() {
                                            ui.ctx().data_mut(|data| data.insert_temp(id, value));
                                        }
                                    }
                                    ui.menu_button("Export session…", |ui| {
                                        ui.set_max_width(300.0);
                                        ui.label("Save retained completed command blocks to a private local export file.");
                                        let reason = if self.reference_private_title() {
                                            Some("Reveal this private tab before exporting its terminal content")
                                        } else if !self.config.command_cards_enabled() {
                                            Some("Use Block or Chat presentation to export command blocks")
                                        } else if self.pending_session_export.is_some() {
                                            Some("A session export is already in progress")
                                        } else {
                                            let session = &self.session_manager.sessions()[self.session_manager.active_index()];
                                            let terminal = session.terminal.lock();
                                            if terminal.is_alt_buffer_active() {
                                                Some("Return to the shell before exporting command blocks")
                                            } else if !terminal.command_records().iter().any(|record| record.complete) {
                                                Some("No completed command blocks have been retained in this session")
                                            } else {
                                                None
                                            }
                                        };
                                        if let Some(reason) = reason {
                                            ui.label(RichText::new(reason).small().weak());
                                        }
                                        for (label, format) in [
                                            ("Export Markdown", crate::block_export::SessionExportFormat::Markdown),
                                            ("Export JSON", crate::block_export::SessionExportFormat::Json),
                                        ] {
                                            if inspector_button(ui, reason.is_none(), label).clicked() {
                                                self.block_export_session(format);
                                                ui.close();
                                            }
                                        }
                                    });
                                })
                                .is_some();
                            if header_action(ui, Icon::Search, "Search terminal").clicked() {
                                self.search_state.open();
                            }
                            if header_action(ui, Icon::Plus, "New terminal session").clicked() {
                                self.new_tab();
                            }
                            crate::ui::remember_reference_chrome_scope(
                                ui.ctx(),
                                ui.id().with("reference-header-keyboard-scope"),
                                group,
                                visible,
                            );
                        });
                    },
                );
        });
        if let (Some(context), Some(live)) = (&chat_context, chat_action) {
            self.activate_chat_reading_context(ui.ctx(), context, live);
        }
        // The header was already allocated at its shared fixed height. The
        // overlay's smaller controls must not pull the parent cursor back to
        // their measured minimum and change terminal rows/composer budgeting.
        ui.advance_cursor_after_rect(rect);
    }
}

#[cfg(test)]
mod reference_panel_tests {
    use super::{
        command_outcome, inspector_context_text, verified_local_directory, workspace_identity,
    };
    use crate::terminal::TerminalState;

    fn key_press(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn window_controls_ignore_terminal_keys_even_with_stale_focus() {
        for key in [egui::Key::Space, egui::Key::Enter] {
            let ctx = egui::Context::default();
            ctx.run_ui(Default::default(), |ui| {
                ui.add(super::window_control_button("−")).request_focus();
            })
            .drop_without_applying_deltas();
            let events = vec![key_press(key)];
            let input = egui::RawInput {
                events: events.clone(),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                let button = ui.add(super::window_control_button("−"));
                assert!(!button.clicked(), "{key:?} activated Minimize");
                assert!(!button.has_focus());
                assert_eq!(ui.input(|i| i.events.clone()), events);
            })
            .drop_without_applying_deltas();
        }
    }

    #[test]
    fn window_controls_skip_tab_navigation_but_accept_explicit_accessibility_clicks() {
        use egui::accesskit::{Action, ActionRequest, TreeId};
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut target = None;
        let input = egui::RawInput {
            events: vec![key_press(egui::Key::Tab)],
            ..Default::default()
        };
        ctx.run_ui(input, |ui| {
            for glyph in ["×", "−", "□"] {
                let button = ui.add(super::window_control_button(glyph));
                assert!(!button.has_focus(), "Tab focused {glyph}");
                if glyph == "−" {
                    target = Some(button.id.accesskit_id());
                }
            }
            assert!(ui.button("Next").has_focus());
        })
        .drop_without_applying_deltas();
        let input = egui::RawInput {
            events: vec![egui::Event::AccessKitActionRequest(ActionRequest {
                action: Action::Click,
                target_tree: TreeId::ROOT,
                target_node: target.unwrap(),
                data: None,
            })],
            ..Default::default()
        };
        ctx.run_ui(input, |ui| {
            for glyph in ["×", "−", "□"] {
                let button = ui.add(super::window_control_button(glyph));
                assert_eq!(button.clicked(), glyph == "−");
            }
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn topbar_identity_uses_measured_glyph_bounds_before_mode_controls() {
        for font in [14.0, 32.0, 72.0] {
            for width in [854.0, 855.0, 1000.0, 1356.0] {
                let ctx = egui::Context::default();
                let scale = font / crate::config::DEFAULT_FONT_SIZE;
                let layout =
                    crate::glass_shell::Layout::for_size(width, 850.0).with_chrome_font_size(font);
                let settings_left = width - 8.0 - 32.0 - 6.0 - 32.0;
                let mode_width = crate::glass_shell::MODE_CONTROL_MIN_WIDTH * scale.max(1.0);
                let row_left = settings_left - 8.0 - 4.0 * mode_width - 3.0 * 4.0;
                let mode_left = if row_left >= 104.0 {
                    row_left
                } else {
                    settings_left - 8.0 - 32.0
                };
                let mut painted = None;
                let output = ctx.run_ui(Default::default(), |ui| {
                    painted = super::paint_topbar_title(
                        ui,
                        layout.titlebar.height,
                        scale,
                        mode_left - 12.0,
                    );
                });
                output.drop_without_applying_deltas();
                if let Some(rect) = painted {
                    assert!(rect.right() <= mode_left - 12.0);
                }
                let measured = ctx.fonts_mut(|fonts| {
                    fonts.layout_no_wrap(
                        "Ember".into(),
                        egui::FontId::proportional(16.0 * scale),
                        egui::Color32::WHITE,
                    )
                });
                assert_eq!(
                    painted.is_some(),
                    132.0 + measured.size().x <= mode_left - 12.0,
                    "identity visibility follows measured glyphs, not an old title-width heuristic"
                );
                if let Some(rect) = painted {
                    assert_eq!(rect.size(), measured.size());
                }
                let icon =
                    egui::Rect::from_min_size(egui::pos2(104.0, 0.0), egui::vec2(20.0, 20.0));
                if icon.right() <= mode_left - 12.0 {
                    assert!(!icon
                        .intersect(egui::Rect::from_min_size(
                            egui::pos2(mode_left, 0.0),
                            egui::vec2(32.0, 32.0)
                        ))
                        .is_positive());
                }
            }
        }
    }

    #[test]
    fn private_context_hides_directory_command_and_output_before_copy() {
        for source in ["/home/private/project", "echo secret", "sensitive output"] {
            assert_eq!(
                inspector_context_text(source, true, false, 128),
                "Hidden for private tab"
            );
        }
    }

    #[test]
    fn context_browse_requires_the_visible_directory_in_the_local_process_namespace() {
        use std::path::PathBuf;
        assert_eq!(
            verified_local_directory(Some("/remote/project"), Some("/local/project")),
            None
        );
        assert_eq!(
            verified_local_directory(Some("/remote/project"), None),
            None
        );
        assert_eq!(verified_local_directory(None, Some("relative")), None);
        assert_eq!(
            verified_local_directory(None, Some("/local/project")),
            Some(PathBuf::from("/local/project"))
        );
        assert_eq!(
            verified_local_directory(Some("/local/project"), Some("/local/project")),
            Some(PathBuf::from("/local/project"))
        );
    }

    #[test]
    fn workspace_caption_uses_active_directory_and_keeps_remote_client_cwd_out() {
        let (caption, tooltip) = workspace_identity(
            false,
            Some("/projects/alpha"),
            Some("/projects/beta"),
            true,
            "Session 2",
            true,
        );
        assert_eq!(caption, "beta");
        assert_eq!(tooltip, "Local shell directory: /projects/beta");
        let (caption, tooltip) = workspace_identity(
            false,
            Some("/remote/beta"),
            Some("/local/alpha"),
            false,
            "SSH session",
            true,
        );
        assert_eq!(caption, "beta");
        assert_eq!(tooltip, "Shell-reported directory: /remote/beta");
        let (caption, tooltip) = workspace_identity(
            false,
            None,
            Some("/local/alpha"),
            false,
            "SSH session",
            true,
        );
        assert_eq!(caption, "SSH session");
        assert!(!tooltip.contains("alpha"));
        assert!(tooltip.contains("Directory not reported"));
        assert_eq!(
            workspace_identity(
                true,
                Some("/remote/beta"),
                Some("/local/alpha"),
                false,
                "secret session",
                true,
            ),
            ("Private workspace".into(), "Private workspace".into())
        );
    }

    #[test]
    fn context_preview_redacts_secrets_and_bounds_untrusted_text() {
        let secret = "AKIAIOSFODNN7EXAMPLE";
        let source = format!("token {secret}\nstatus\u{202e}{}\u{1b}", "界".repeat(100));
        let preview = inspector_context_text(&source, false, true, 128);
        assert!(!preview.contains(secret));
        assert!(!preview.contains('\u{202e}'));
        assert!(!preview.contains('\u{1b}'));
        assert!(preview.contains('\n'));
        assert!(preview.len() <= 128);
        assert!(inspector_context_text(secret, false, false, 128).contains(secret));
    }

    #[test]
    fn context_command_outcome_uses_reported_failure_and_duration() {
        let mut terminal = TerminalState::new(40, 5);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B;jsh_id=ctx-7\x07false\r\n\x1b]133;C;jsh_id=ctx-7;cmdline_url=false\x07");
        assert_eq!(
            command_outcome(terminal.command_records().back().unwrap()),
            "Running"
        );
        terminal.process_input(b"\x1b]133;D;7;jsh_id=ctx-7;duration_ms=42\x07");
        let mut record = terminal.command_records().back().unwrap().clone();
        assert_eq!(command_outcome(&record), "Exit 7 · 42 ms");
        record.exit_code = None;
        record.duration_ms = None;
        assert_eq!(command_outcome(&record), "Finished · exit not reported");
    }
}
