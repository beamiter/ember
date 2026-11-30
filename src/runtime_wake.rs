//! Frontend adapter. Runtime workers only receive the shared wake handle.
use eframe::egui::{Context, ViewportId};
use jterm_core::runtime_wake::WakeSink;
use std::time::Duration;

pub fn egui_wake(context: Context) -> WakeSink {
    // PTY events are ready before the wake. A short nonzero delay requests
    // one egui paint. The root window owns the PTY across viewports.
    WakeSink::new(move || {
        context.request_repaint_after_for(Duration::from_millis(1), ViewportId::ROOT);
    })
}

#[cfg(all(target_os = "linux", feature = "eva-handoff-recovery"))]
mod workspace {
    use super::WakeSink;
    use jterm_core::{
        agent_task::AgentRuntimeManager,
        agent_workspace::{watch_native_catalog_hint, NativeCatalogWatch},
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    pub(crate) struct WorkspaceWake {
        pending_catalog: Arc<AtomicBool>,
        wake_for_refresh: Arc<AtomicBool>,
        _watch: Option<NativeCatalogWatch>,
    }

    impl WorkspaceWake {
        pub(crate) fn attach(runtime: &AgentRuntimeManager, ui: WakeSink) -> Option<Self> {
            if !runtime.needs_host_poll() {
                return None;
            }
            let pending_catalog = Arc::new(AtomicBool::new(false));
            // Wake the first real catalog query and explicitly invalidated
            // refreshes. Periodic unchanged replies keep existing cheap logic.
            let wake_for_refresh = Arc::new(AtomicBool::new(true));
            let reply_interest = wake_for_refresh.clone();
            let reply_ui = ui.clone();
            runtime.set_hosted_reply_wake(WakeSink::new(move || {
                if reply_interest.load(Ordering::Acquire) {
                    reply_ui.wake();
                }
            }));
            let dirty = pending_catalog.clone();
            let watch = watch_native_catalog_hint(WakeSink::new(move || {
                if !dirty.swap(true, Ordering::AcqRel) {
                    ui.wake();
                }
            }));
            if let Err(error) = &watch {
                log::debug!("Workspace native catalog wake unavailable: {error}");
            }
            Some(Self {
                pending_catalog,
                wake_for_refresh,
                _watch: watch.ok(),
            })
        }

        pub(crate) fn take_catalog_hint(&self) -> bool {
            let changed = self.pending_catalog.swap(false, Ordering::AcqRel);
            if changed {
                self.wake_for_refresh.store(true, Ordering::Release);
            }
            changed
        }

        pub(crate) fn finish_poll(&self, refresh_pending: bool) {
            if !refresh_pending {
                self.wake_for_refresh.store(false, Ordering::Release);
            }
        }
    }
}

#[cfg(all(target_os = "linux", feature = "eva-handoff-recovery"))]
pub(crate) use workspace::WorkspaceWake;
